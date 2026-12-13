//! Runtime-owned structured final output contract.

use crate::tool_input_validation::{
    CompiledToolInputValidator, ToolInputValidationError, ToolInputValidatorError,
};
use merry_core::{CoreError, PendingToolCall, ToolCallId, ToolInputSchema, ToolName, ToolSpec};
use merry_llm::{ModelError, ModelResponseFormat, ModelStructuredOutputFormat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{collections::BTreeSet, fmt, sync::Arc};
use thiserror::Error;

type OutputValidator = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Reserved provider-visible tool name used for structured terminal output.
pub const FINAL_OUTPUT_TOOL_NAME: &str = "merry_final_output";

/// Transport strategy for structured final output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    /// Use `NativeSchema` when no regular tools are registered and the active
    /// provider declares `supports_structured_output()`; otherwise fall back to `Tool`.
    Auto,
    /// Render a synthetic `merry_final_output` tool call (default).
    #[default]
    Tool,
    /// Send a provider-native JSON Schema response format (`json_schema` / `output_config.format`).
    NativeSchema,
    /// Send a provider-native JSON object response format (`json_object`) and validate
    /// the returned JSON against the contract schema in runtime.
    JsonObject,
}

/// Resolved per-run structured-output transport locked at run startup to keep
/// `stable_prefix_hash` immutable across steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedStructuredOutputMode {
    Tool,
    NativeSchema,
    JsonObject,
}

const fn default_strict() -> bool {
    true
}

/// Configuration options for [`FinalOutputContract`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredOutputConfig {
    /// Transport mode for structured final output.
    #[serde(default)]
    pub mode: StructuredOutputMode,
    /// Whether strict schema adherence and field-description checks are enforced.
    #[serde(default = "default_strict")]
    pub strict: bool,
    /// Opt-in flag allowing a single outer ```` ```json ... ``` ```` fence to be
    /// stripped before parsing native structured output.
    #[serde(default)]
    pub lenient_fence: bool,
}

impl Default for StructuredOutputConfig {
    fn default() -> Self {
        Self {
            mode: StructuredOutputMode::Tool,
            strict: true,
            lenient_fence: false,
        }
    }
}

impl StructuredOutputConfig {
    /// Creates a default structured-output configuration (`Tool`, `strict = true`, `lenient_fence = false`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            mode: StructuredOutputMode::Tool,
            strict: true,
            lenient_fence: false,
        }
    }

    /// Sets the structured-output transport mode.
    #[must_use]
    pub const fn with_mode(mut self, mode: StructuredOutputMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets whether strict schema adherence is requested.
    #[must_use]
    pub const fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Sets whether a single outer markdown code fence may be stripped when parsing
    /// native structured output.
    #[must_use]
    pub const fn with_lenient_fence(mut self, lenient_fence: bool) -> Self {
        self.lenient_fence = lenient_fence;
        self
    }
}

/// Runtime-owned final-output contract supporting tool and provider-native modes.
#[derive(Clone)]
pub struct FinalOutputContract {
    tool_spec: ToolSpec,
    input_validator: CompiledToolInputValidator,
    output_validator: Option<OutputValidator>,
    config: StructuredOutputConfig,
}

impl fmt::Debug for FinalOutputContract {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FinalOutputContract")
            .field("tool_spec", &self.tool_spec)
            .field("input_validator", &self.input_validator)
            .field("output_validator", &self.output_validator.is_some())
            .field("config", &self.config)
            .finish()
    }
}

impl PartialEq for FinalOutputContract {
    fn eq(&self, other: &Self) -> bool {
        self.tool_spec == other.tool_spec && self.config == other.config
    }
}

impl FinalOutputContract {
    /// Creates a strict `Tool`-mode final-output contract from a JSON object schema.
    pub fn new(schema: ToolInputSchema) -> Result<Self, FinalOutputContractError> {
        Self::with_config(schema, StructuredOutputConfig::default())
    }

    /// Creates a final-output contract with explicit mode, strictness, and fence options.
    pub fn with_config(
        schema: ToolInputSchema,
        config: StructuredOutputConfig,
    ) -> Result<Self, FinalOutputContractError> {
        if !schema.is_object_schema() {
            return Err(FinalOutputContractError::RootSchemaMustBeObject);
        }
        let schema = schema.require_object()?;
        if config.strict && config.mode != StructuredOutputMode::JsonObject {
            let value = serde_json::to_value(schema.as_schema()).map_err(|source| {
                FinalOutputContractError::SchemaSerialization {
                    message: source.to_string(),
                }
            })?;
            validate_schema_field_descriptions(&value)?;
        }
        let tool_spec = ToolSpec::new(
            ToolName::new(FINAL_OUTPUT_TOOL_NAME)?,
            "Submit the final structured output when the task is complete.",
            schema,
        )?
        .with_strict(config.strict);
        let input_validator = CompiledToolInputValidator::compile(tool_spec.input_schema())?;

        Ok(Self {
            tool_spec,
            input_validator,
            output_validator: None,
            config,
        })
    }

    /// Adds a typed output decoder used before the final output is recorded.
    ///
    /// Runtime still records the raw JSON as the authoritative final-output
    /// artifact. The decoder only provides an additional application-level
    /// validity check so a structured-output retry can happen inside the same
    /// runtime loop and session.
    #[must_use]
    pub fn with_output_decoder<T>(mut self) -> Self
    where
        T: DeserializeOwned,
    {
        self.output_validator = Some(Arc::new(|json| {
            serde_json::from_str::<T>(json)
                .map(|_| ())
                .map_err(|source| source.to_string())
        }));
        self
    }

    /// Borrows the reserved tool name.
    #[must_use]
    pub fn tool_name(&self) -> &ToolName {
        self.tool_spec.name()
    }

    /// Borrows the provider-visible synthetic tool specification.
    #[must_use]
    pub fn tool_spec(&self) -> &ToolSpec {
        &self.tool_spec
    }

    /// Returns the structured-output configuration for this contract.
    #[must_use]
    pub const fn config(&self) -> StructuredOutputConfig {
        self.config
    }

    /// Returns the configured structured-output mode.
    #[must_use]
    pub const fn mode(&self) -> StructuredOutputMode {
        self.config.mode
    }

    /// Returns whether strict schema enforcement is enabled.
    #[must_use]
    pub const fn strict(&self) -> bool {
        self.config.strict
    }

    /// Returns whether single markdown code fence stripping is enabled.
    #[must_use]
    pub const fn lenient_fence(&self) -> bool {
        self.config.lenient_fence
    }

    pub(crate) fn validate_call(
        &self,
        call: &PendingToolCall,
    ) -> Result<(), ToolInputValidationError> {
        self.input_validator.validate_call(call)
    }

    pub(crate) fn validate_json_value(
        &self,
        value: &Value,
    ) -> Result<(), ToolInputValidationError> {
        self.input_validator.validate_value(value)
    }

    pub(crate) fn validate_output(&self, json: &str) -> Result<(), String> {
        self.output_validator
            .as_ref()
            .map_or(Ok(()), |validator| validator(json))
    }
}

/// Run-locked pair of a [`FinalOutputContract`] and its resolved transport mode.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedFinalOutputContract {
    contract: FinalOutputContract,
    mode: ResolvedStructuredOutputMode,
}

impl ResolvedFinalOutputContract {
    pub(crate) fn new(contract: FinalOutputContract, mode: ResolvedStructuredOutputMode) -> Self {
        Self { contract, mode }
    }

    pub(crate) fn contract(&self) -> &FinalOutputContract {
        &self.contract
    }

    pub(crate) const fn mode(&self) -> ResolvedStructuredOutputMode {
        self.mode
    }

    pub(crate) fn response_format(&self) -> Result<Option<ModelResponseFormat>, ModelError> {
        match self.mode {
            ResolvedStructuredOutputMode::Tool => Ok(None),
            ResolvedStructuredOutputMode::NativeSchema => {
                let format = ModelStructuredOutputFormat::new(
                    FINAL_OUTPUT_TOOL_NAME,
                    self.contract.tool_spec().input_schema().as_schema().clone(),
                )?
                .with_strict(self.contract.strict());
                Ok(Some(ModelResponseFormat::StructuredOutput(format)))
            }
            ResolvedStructuredOutputMode::JsonObject => Ok(Some(ModelResponseFormat::JsonObject)),
        }
    }
}

/// Parsed and validated provider-native final output ready for durable recording.
pub(crate) struct ParsedNativeFinalOutput {
    pub(crate) normalized_json: String,
}

/// Parses, optionally strips a single outer markdown fence, validates against the
/// JSON Schema and optional typed decoder, and normalizes native assistant output.
pub(crate) fn parse_and_validate_native_final_output(
    contract: &FinalOutputContract,
    raw_text: &str,
) -> Result<ParsedNativeFinalOutput, String> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return Err("structured output was empty".to_owned());
    }
    let (candidate, stripped_fence) = if contract.lenient_fence() {
        match strip_single_json_fence(trimmed) {
            Some(inner) => (inner, true),
            None => (trimmed, false),
        }
    } else {
        (trimmed, false)
    };
    if stripped_fence {
        tracing::debug!(
            stripped_fence = true,
            "stripped single markdown code fence from native structured output"
        );
    }

    let value: Value = serde_json::from_str(candidate)
        .map_err(|source| format!("structured output is not valid JSON: {source}"))?;
    if !value.is_object() {
        return Err("structured output must be a JSON object".to_owned());
    }
    contract
        .validate_json_value(&value)
        .map_err(|error| error.message())?;
    let normalized_json = serde_json::to_string(&value)
        .map_err(|source| format!("structured output could not be serialized: {source}"))?;
    contract.validate_output(&normalized_json)?;
    Ok(ParsedNativeFinalOutput { normalized_json })
}

/// Strips a single outer markdown fence (` ``` ` or ` ```json `) with no leading/trailing
/// prose and no nested fences. Returns `None` if the input is not a single fenced block.
fn strip_single_json_fence(trimmed: &str) -> Option<&str> {
    let after_open = trimmed.strip_prefix("```")?;
    let newline_pos = after_open.find('\n')?;
    let info = after_open[..newline_pos].trim();
    if !info.is_empty() && !info.eq_ignore_ascii_case("json") {
        return None;
    }
    let body_and_close = &after_open[newline_pos + 1..];
    let body = body_and_close.strip_suffix("```")?;
    // Require closing fence to sit on its own line (preceded by newline) and forbid nested fences.
    let body = body.strip_suffix('\n')?;
    let body = body.strip_suffix('\r').unwrap_or(body);
    if body.contains("```") {
        return None;
    }
    Some(body.trim())
}

/// Structured final output recorded by the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalOutput {
    call_id: Option<ToolCallId>,
    json: String,
}

impl FinalOutput {
    pub(crate) fn new(call_id: Option<ToolCallId>, json: String) -> Self {
        Self { call_id, json }
    }

    /// Borrows the model/provider-originated final-output tool call id when recorded
    /// via `Tool` mode, or `None` for provider-native structured output.
    #[must_use]
    pub fn call_id(&self) -> Option<&ToolCallId> {
        self.call_id.as_ref()
    }

    /// Borrows the exact JSON payload.
    #[must_use]
    pub fn json(&self) -> &str {
        &self.json
    }
}

/// Errors raised while constructing a final-output contract.
#[derive(Debug, Error)]
pub enum FinalOutputContractError {
    /// Core validation failed.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Schema serialization failed.
    #[error("final output schema could not be serialized: {message}")]
    SchemaSerialization { message: String },
    /// Schema compilation failed.
    #[error("final output schema could not be compiled: {message}")]
    SchemaCompilation { message: String },
    /// Structured final output is represented by one provider-visible object
    /// tool call, so scalar and array root schemas are not supported.
    #[error("final output schema root must describe a JSON object")]
    RootSchemaMustBeObject,
    /// An object field is missing a useful provider-facing description.
    #[error("final output schema field {field} must include a description")]
    MissingFieldDescription { field: String },
}

impl From<ToolInputValidatorError> for FinalOutputContractError {
    fn from(source: ToolInputValidatorError) -> Self {
        Self::SchemaCompilation {
            message: source.to_string(),
        }
    }
}

fn validate_schema_field_descriptions(value: &Value) -> Result<(), FinalOutputContractError> {
    fn walk(
        root: &Value,
        schema: &Value,
        path: &str,
        visited_refs: &mut BTreeSet<String>,
    ) -> Result<(), FinalOutputContractError> {
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
            && visited_refs.insert(reference.to_owned())
        {
            let target = reference
                .strip_prefix('#')
                .and_then(|pointer| root.pointer(pointer))
                .ok_or_else(|| FinalOutputContractError::MissingFieldDescription {
                    field: format!("{path} ({reference})"),
                })?;
            walk(root, target, path, visited_refs)?;
        }

        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (field, field_schema) in properties {
                if field == "type" {
                    continue;
                }
                let field_path = format!("{path}.{field}");
                let has_description = field_schema
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|description| !description.trim().is_empty());
                if !has_description {
                    return Err(FinalOutputContractError::MissingFieldDescription {
                        field: field_path
                            .strip_prefix("$.")
                            .unwrap_or(&field_path)
                            .to_owned(),
                    });
                }
                walk(root, field_schema, &field_path, visited_refs)?;
            }
        }

        if let Some(items) = schema.get("items") {
            walk(root, items, &format!("{path}[]"), visited_refs)?;
        }

        for keyword in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
                for (index, branch) in branches.iter().enumerate() {
                    walk(
                        root,
                        branch,
                        &format!("{path}.{keyword}[{index}]"),
                        visited_refs,
                    )?;
                }
            }
        }

        if let Some(definitions) = schema.get("$defs").and_then(Value::as_object) {
            for (name, definition) in definitions {
                walk(
                    root,
                    definition,
                    &format!("{path}.$defs.{name}"),
                    visited_refs,
                )?;
            }
        }

        Ok(())
    }

    walk(value, value, "$", &mut BTreeSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_core::ToolInputSchema;
    use schemars::Schema;
    use serde_json::json;

    fn schema(value: serde_json::Value) -> ToolInputSchema {
        ToolInputSchema::new(Schema::try_from(value).expect("valid schema"))
            .expect("valid tool input schema")
    }

    #[test]
    fn final_output_contract_uses_reserved_provider_portable_tool_name() {
        let contract = FinalOutputContract::new(schema(json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "Short final summary."
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        })))
        .expect("contract should build");

        assert_eq!(contract.tool_name().as_str(), "merry_final_output");
        assert_eq!(contract.tool_spec().name().as_str(), "merry_final_output");
        assert!(
            contract
                .tool_spec()
                .description()
                .contains("final structured output")
        );
    }

    #[test]
    fn final_output_contract_rejects_schema_without_field_descriptions() {
        let error = FinalOutputContract::new(schema(json!({
            "type": "object",
            "properties": {
                "summary": { "type": "string" }
            },
            "required": ["summary"],
            "additionalProperties": false
        })))
        .expect_err("schema field descriptions are required");

        assert_eq!(
            error.to_string(),
            "final output schema field summary must include a description"
        );
    }

    #[test]
    fn final_output_contract_rejects_nested_field_without_description() {
        let error = FinalOutputContract::new(schema(json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "object",
                    "description": "Structured final summary.",
                    "properties": {
                        "status": { "type": "string" }
                    }
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        })))
        .expect_err("nested schema field descriptions are required");

        assert_eq!(
            error.to_string(),
            "final output schema field summary.status must include a description"
        );
    }

    #[test]
    fn final_output_contract_rejects_scalar_root_schema_explicitly() {
        let error = FinalOutputContract::new(schema(json!({"type": "string"})))
            .expect_err("structured final output must use an object schema");

        assert!(matches!(
            error,
            FinalOutputContractError::RootSchemaMustBeObject
        ));
    }

    #[test]
    fn non_strict_and_json_object_relax_field_descriptions_and_propagate_tool_strict() {
        let no_desc = schema(json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary"]
        }));

        let non_strict_tool = FinalOutputContract::with_config(
            no_desc.clone(),
            StructuredOutputConfig::new()
                .with_mode(StructuredOutputMode::Tool)
                .with_strict(false),
        )
        .expect("strict=false relaxes field descriptions");
        assert!(!non_strict_tool.tool_spec().strict());

        let json_object = FinalOutputContract::with_config(
            no_desc,
            StructuredOutputConfig::new().with_mode(StructuredOutputMode::JsonObject),
        )
        .expect("JsonObject relaxes field descriptions");
        assert_eq!(json_object.mode(), StructuredOutputMode::JsonObject);
    }

    #[test]
    fn lenient_fence_strips_only_single_outer_json_fence() {
        let base_schema = schema(json!({
            "type": "object",
            "properties": {
                "summary": { "type": "string", "description": "Summary." }
            },
            "required": ["summary"],
            "additionalProperties": false
        }));
        let strict_contract = FinalOutputContract::with_config(
            base_schema.clone(),
            StructuredOutputConfig::new().with_mode(StructuredOutputMode::NativeSchema),
        )
        .expect("strict contract");
        let fenced = "```json\n{\"summary\": \"ok\"}\n```";
        assert!(parse_and_validate_native_final_output(&strict_contract, fenced).is_err());

        let lenient_contract = FinalOutputContract::with_config(
            base_schema,
            StructuredOutputConfig::new()
                .with_mode(StructuredOutputMode::NativeSchema)
                .with_lenient_fence(true),
        )
        .expect("lenient contract");
        let parsed = parse_and_validate_native_final_output(&lenient_contract, fenced)
            .expect("single json fence strips cleanly");
        assert_eq!(parsed.normalized_json, r#"{"summary":"ok"}"#);

        // Leading prose or nested fences must still be rejected.
        let with_prose = "Here is the JSON:\n```json\n{\"summary\":\"ok\"}\n```";
        assert!(parse_and_validate_native_final_output(&lenient_contract, with_prose).is_err());
        let double_fence = "```json\n{\"summary\":\"ok\"}\n```\n```json\n{\"summary\":\"2\"}\n```";
        assert!(parse_and_validate_native_final_output(&lenient_contract, double_fence).is_err());
    }
}
