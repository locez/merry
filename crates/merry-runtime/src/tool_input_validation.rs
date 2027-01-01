//! Runtime-owned JSON Schema validation for model-supplied tool arguments.

use merry_core::{ErrorInfo, PendingToolCall, ToolInputSchema, ToolName, ToolOutput};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use thiserror::Error;

/// Diagnostic code used when model-supplied arguments fail a registered schema.
pub(crate) const DIAGNOSTIC_TOOL_INPUT_SCHEMA_INVALID: &str = "tool_input_schema_invalid";
const TOOL_INPUT_SCHEMA_INVALID_MESSAGE: &str =
    "tool arguments did not match the registered input schema";
pub(crate) const MAX_EXPECTED_PROPERTIES: usize = 32;
pub(crate) const MAX_TOOL_VALIDATION_ERROR_BYTES: usize = 4096;

/// Precomputed, bounded summary of a tool's top-level expected parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ExpectedSchemaSummary {
    required: Vec<String>,
    properties: BTreeMap<String, String>,
    #[serde(rename = "additional_properties")]
    additional_properties_allowed: bool,
}

impl ExpectedSchemaSummary {
    fn from_schema(root: &Value) -> Self {
        let mut req = BTreeSet::new();
        if let Some(a) = root["required"].as_array() {
            req.extend(a.iter().filter_map(Value::as_str));
        }
        let mut properties = BTreeMap::new();
        if let Some(props) = root["properties"].as_object() {
            let mut keys: Vec<_> = props.keys().collect();
            keys.sort_unstable_by_key(|k| (!req.contains(k.as_str()), k.as_str()));
            for k in keys.into_iter().take(MAX_EXPECTED_PROPERTIES) {
                properties.insert(k.clone(), compact_type_hint(root, &props[k], 0));
            }
        }
        let mut required: Vec<_> = req.into_iter().map(str::to_owned).collect();
        required.truncate(MAX_EXPECTED_PROPERTIES);
        let additional_properties_allowed = root["additionalProperties"].as_bool().unwrap_or(true);
        Self {
            required,
            properties,
            additional_properties_allowed,
        }
    }

    fn hint_for(&self, violations: &[ToolInputViolation]) -> Option<String> {
        let key_err = violations.iter().any(|v| {
            let kw = v.schema_path.rsplit('/').next();
            (v.path == "$" || !v.schema_path.contains("/properties/"))
                && matches!(kw, Some("additionalProperties" | "required"))
        });
        let mut names: Vec<&str> = self.properties.keys().map(String::as_str).collect();
        if names.is_empty() {
            names.extend(self.required.iter().map(String::as_str));
        }
        (key_err && !names.is_empty()).then(|| format!("expected parameters: {}", names.join(", ")))
    }
}

/// Precompiled validator for one tool input schema.
#[derive(Clone)]
pub(crate) struct CompiledToolInputValidator {
    validator: Arc<jsonschema::Validator>,
    expected: Arc<ExpectedSchemaSummary>,
}

impl CompiledToolInputValidator {
    pub(crate) fn compile(schema: &ToolInputSchema) -> Result<Self, ToolInputValidatorError> {
        let root = schema.as_schema().as_value();
        let validator = jsonschema::options().build(root).map_err(|e| {
            ToolInputValidatorError::InvalidSchema {
                message: e.to_string(),
            }
        })?;
        Ok(Self {
            validator: Arc::new(validator),
            expected: Arc::new(ExpectedSchemaSummary::from_schema(root)),
        })
    }

    pub(crate) fn validate_call(
        &self,
        call: &PendingToolCall,
    ) -> Result<(), ToolInputValidationError> {
        self.validate_value(&Value::Object(call.arguments().as_object().clone()))
    }

    pub(crate) fn validate_value(&self, value: &Value) -> Result<(), ToolInputValidationError> {
        if self.validator.is_valid(value) {
            return Ok(());
        }
        let violations = self
            .validator
            .iter_errors(value)
            .map(|e| {
                let p = e.instance_path().as_str();
                ToolInputViolation {
                    path: if p.is_empty() { "$".into() } else { p.into() },
                    schema_path: e.schema_path().to_string(),
                    message: truncate_utf8(&e.to_string(), 256),
                }
            })
            .collect();
        Err(ToolInputValidationError {
            violations,
            expected: Arc::clone(&self.expected),
        })
    }
}

impl std::fmt::Debug for CompiledToolInputValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledToolInputValidator")
            .finish_non_exhaustive()
    }
}

/// Error raised while compiling a registered input schema.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum ToolInputValidatorError {
    #[error("tool input schema could not be compiled: {message}")]
    InvalidSchema { message: String },
}

/// Validation failure for one model-supplied tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolInputValidationError {
    violations: Vec<ToolInputViolation>,
    expected: Arc<ExpectedSchemaSummary>,
}

impl ToolInputValidationError {
    pub(crate) fn diagnostic(&self) -> ErrorInfo {
        ErrorInfo::new(
            DIAGNOSTIC_TOOL_INPUT_SCHEMA_INVALID,
            TOOL_INPUT_SCHEMA_INVALID_MESSAGE,
        )
        .expect("static tool input validation diagnostic is valid")
    }

    pub(crate) fn content_for_call(&self, call: &PendingToolCall) -> ToolOutput {
        ToolOutput::json(self.payload_for_call(call).to_string())
    }

    pub(crate) fn payload_for_call(&self, call: &PendingToolCall) -> Value {
        let id = Some(call.id().as_str());
        schema_failure_payload(call.name(), id, &self.violations, &self.expected)
    }

    pub(crate) fn message(&self) -> String {
        let fmt = |v: &ToolInputViolation| format!("{}: {}", v.path, v.message);
        let mut parts: Vec<_> = self.violations.iter().map(fmt).collect();
        parts.extend(self.expected.hint_for(&self.violations));
        if parts.is_empty() {
            return TOOL_INPUT_SCHEMA_INVALID_MESSAGE.to_owned();
        }
        format!("{TOOL_INPUT_SCHEMA_INVALID_MESSAGE}: {}", parts.join("; "))
    }
}

/// Builds a bounded failed tool-result artifact payload for invalid tool input.
pub(crate) fn schema_failure_payload(
    tool: &ToolName,
    call_id: Option<&str>,
    violations: &[ToolInputViolation],
    expected: &ExpectedSchemaSummary,
) -> Value {
    let msg = match expected.hint_for(violations) {
        Some(h) => truncate_utf8(&format!("{TOOL_INPUT_SCHEMA_INVALID_MESSAGE} ({h})"), 512),
        None => TOOL_INPUT_SCHEMA_INVALID_MESSAGE.to_owned(),
    };
    let mut items = violations[..violations.len().min(16)].to_vec();
    let mut exp = expected.clone();
    loop {
        let payload = json!({
            "ok": false, "tool": tool.as_str(), "call_id": call_id,
            "error": { "code": DIAGNOSTIC_TOOL_INPUT_SCHEMA_INVALID, "message": &msg, "violations": &items },
            "expected": &exp,
            "retry": { "instruction": "Call the tool again with arguments matching its JSON schema." }
        });
        if payload.to_string().len() <= MAX_TOOL_VALIDATION_ERROR_BYTES {
            return payload;
        }
        if items.len() > 1 {
            items.pop();
        } else if exp.properties.pop_last().is_none() && exp.required.pop().is_none() {
            return payload;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolInputViolation {
    path: String,
    schema_path: String,
    message: String,
}

fn compact_type_hint(root: &Value, s: &Value, depth: u8) -> String {
    if depth >= 4 {
        return "any".into();
    }
    if let Some(r) = s["$ref"].as_str()
        && let Some(t) = r.strip_prefix('#').and_then(|p| root.pointer(p))
    {
        return compact_type_hint(root, t, depth + 1);
    }
    if let Some(vals) = s["enum"].as_array() {
        return enum_hint(vals.iter());
    }
    let ty = match &s["type"] {
        Value::String(t) => Some(t.as_str()),
        Value::Array(a) => a.iter().filter_map(Value::as_str).find(|t| *t != "null"),
        _ => None,
    };
    if let Some(t) = ty {
        return match s.get("items").filter(|_| t == "array") {
            Some(i) => format!("array<{}>", compact_type_hint(root, i, depth + 1)),
            None => t.into(),
        };
    }
    if let Some(arr) = ["anyOf", "oneOf", "allOf"]
        .into_iter()
        .find_map(|k| s[k].as_array())
    {
        let act: Vec<_> = arr.iter().filter(|b| b["type"] != "null").collect();
        if !act.is_empty() && act.iter().all(|b| b.get("const").is_some()) {
            return enum_hint(act.iter().filter_map(|b| b.get("const")));
        }
        if let Some(first) = act.first() {
            return compact_type_hint(root, first, depth + 1);
        }
    }
    let obj = s["properties"].is_object();
    (if obj { "object" } else { "any" }).into()
}

fn enum_hint<'a>(vals: impl Iterator<Item = &'a Value>) -> String {
    let f = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let items: Vec<_> = vals.take(6).map(f).collect();
    format!("enum({})", items.join("|"))
}

fn truncate_utf8(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    format!("{}...", &s[..s.floor_char_boundary(max - 3)])
}
