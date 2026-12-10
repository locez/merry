//! Validated provider-level HTTP headers and JSON request-body extensions.

use merry_core::SessionId;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
};
use thiserror::Error;

const MAX_CUSTOM_HEADERS: usize = 64;
const MAX_HEADER_NAME_BYTES: usize = 256;
const MAX_HEADER_VALUE_BYTES: usize = 4_096;
/// Maximum container nesting depth for `extra_body` (root object = depth 1).
pub const MAX_EXTRA_BODY_DEPTH: usize = 8;
const MAX_EXTRA_BODY_BYTES: usize = 64 * 1024;
const SESSION_ID_PLACEHOLDER: &str = "${session_id}";
const FORBIDDEN_HEADERS: [&str; 8] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "trailer",
    "upgrade",
    "content-type",
];

/// Errors raised while validating [`ProviderHeaders`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct ProviderHeadersError(String);

/// Concrete HTTP header ready to attach to an outbound provider request.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedHttpHeader {
    /// Header name (static for Merry defaults, owned for custom headers).
    pub name: Cow<'static, str>,
    /// Concrete header value.
    pub value: String,
    /// Whether the HTTP client should mark this header value sensitive.
    pub sensitive: bool,
}

impl fmt::Debug for ResolvedHttpHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedHttpHeader")
            .field("name", &self.name)
            .field(
                "value",
                if self.sensitive {
                    &"<redacted>"
                } else {
                    &self.value
                },
            )
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

/// Validated custom HTTP headers attached to a provider configuration.
///
/// Values may contain `${session_id}`, resolved from
/// [`crate::ModelStreamContext::session_id`] and omitted when absent.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProviderHeaders(BTreeMap<String, String>);

impl ProviderHeaders {
    /// Validates and builds a [`ProviderHeaders`] collection.
    pub fn new<I, K, V>(entries: I) -> Result<Self, ProviderHeadersError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut map = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (raw_name, raw_value) in entries {
            let (name, value) = (raw_name.into(), raw_value.into());
            if map.len() >= MAX_CUSTOM_HEADERS {
                return Err(ProviderHeadersError(format!(
                    "provider headers exceed the maximum of {MAX_CUSTOM_HEADERS} entries"
                )));
            }
            if name.is_empty()
                || name.len() > MAX_HEADER_NAME_BYTES
                || !name.bytes().all(is_http_tchar)
            {
                return Err(ProviderHeadersError(format!(
                    "provider header name {name:?} is invalid"
                )));
            }
            let lower = name.to_ascii_lowercase();
            if FORBIDDEN_HEADERS.contains(&lower.as_str()) {
                return Err(ProviderHeadersError(format!(
                    "provider header {name:?} is reserved for HTTP transport framing"
                )));
            }
            if !seen.insert(lower) {
                return Err(ProviderHeadersError(format!(
                    "provider headers contain duplicate header name {name:?}"
                )));
            }
            validate_header_value(&name, &value)?;
            map.insert(name, value);
        }
        Ok(Self(map))
    }

    /// Returns `true` when no custom headers are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Resolves all headers for the given optional session context.
    #[must_use]
    pub fn resolve(&self, session_id: Option<&SessionId>) -> Vec<(&str, Cow<'_, str>)> {
        self.0
            .iter()
            .filter_map(|(name, value)| {
                if value.contains(SESSION_ID_PLACEHOLDER) {
                    session_id.map(|id| {
                        (
                            name.as_str(),
                            Cow::Owned(value.replace(SESSION_ID_PLACEHOLDER, id.as_str())),
                        )
                    })
                } else {
                    Some((name.as_str(), Cow::Borrowed(value.as_str())))
                }
            })
            .collect()
    }

    /// Merges resolved custom headers onto a provider's default header list.
    pub fn apply_to(&self, headers: &mut Vec<ResolvedHttpHeader>, session_id: Option<&SessionId>) {
        for (name, value) in self.resolve(session_id) {
            if let Some(existing) = headers
                .iter_mut()
                .find(|h| h.name.eq_ignore_ascii_case(name))
            {
                existing.value = value.into_owned();
                existing.sensitive = true;
            } else {
                headers.push(ResolvedHttpHeader {
                    name: Cow::Owned(name.to_owned()),
                    value: value.into_owned(),
                    sensitive: true,
                });
            }
        }
    }
}

impl fmt::Debug for ProviderHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for name in self.0.keys() {
            map.entry(name, &"<redacted>");
        }
        map.finish()
    }
}

/// Errors raised while validating [`ProviderExtraBody`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct ProviderExtraBodyError(String);

/// Validated static JSON object recursively merged into inference request bodies.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProviderExtraBody(BTreeMap<String, Value>);

impl ProviderExtraBody {
    /// Validates and constructs a [`ProviderExtraBody`] from top-level fields.
    pub fn new(fields: BTreeMap<String, Value>) -> Result<Self, ProviderExtraBodyError> {
        for (key, value) in &fields {
            if key.is_empty() {
                return Err(ProviderExtraBodyError(
                    "provider extra_body must not contain an empty top-level key".to_owned(),
                ));
            }
            if key == "stream" {
                return Err(ProviderExtraBodyError(
                    "provider extra_body cannot set top-level \"stream\"".to_owned(),
                ));
            }
            validate_json_depth(value, 2)?;
        }
        if !fields.is_empty() {
            let bytes = serde_json::to_vec(&fields)
                .map_err(|e| ProviderExtraBodyError(format!("invalid extra_body: {e}")))?;
            if bytes.len() > MAX_EXTRA_BODY_BYTES {
                return Err(ProviderExtraBodyError(format!(
                    "provider extra_body exceeds maximum serialized size of {MAX_EXTRA_BODY_BYTES} bytes"
                )));
            }
        }
        Ok(Self(fields))
    }

    /// Returns `true` when no `extra_body` fields are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Recursively merges JSON objects onto `body` (with `self` winning on conflict).
    pub fn apply_to(&self, body: &mut Value) {
        let Some(target) = body.as_object_mut() else {
            return;
        };
        for (key, value) in &self.0 {
            merge_json_entry(target, key, value);
        }
    }
}

impl fmt::Debug for ProviderExtraBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        f.debug_struct("ProviderExtraBody")
            .field("keys", &keys)
            .finish()
    }
}

fn validate_header_value(name: &str, value: &str) -> Result<(), ProviderHeadersError> {
    if value.is_empty() || value.trim() != value {
        return Err(ProviderHeadersError(format!(
            "provider header {name:?} value must be non-empty and trimmed"
        )));
    }
    if value.len() > MAX_HEADER_VALUE_BYTES {
        return Err(ProviderHeadersError(format!(
            "provider header {name:?} exceeds maximum of {MAX_HEADER_VALUE_BYTES} bytes"
        )));
    }
    if !value.bytes().all(|b| matches!(b, b'\t' | 0x20..=0x7E)) {
        return Err(ProviderHeadersError(format!(
            "provider header {name:?} value contains invalid characters"
        )));
    }
    let (mut cursor, mut static_bytes, mut placeholders) = (0usize, 0usize, 0usize);
    while let Some(rel) = value[cursor..].find("${") {
        let start = cursor + rel;
        static_bytes = static_bytes.saturating_add(start - cursor);
        let rest = &value[start + 2..];
        let Some(end) = rest.find('}') else {
            return Err(ProviderHeadersError(format!(
                "provider header {name:?} contains an unclosed placeholder; only \"${{session_id}}\" is supported"
            )));
        };
        let inner = &rest[..end];
        if inner != "session_id" {
            return Err(ProviderHeadersError(format!(
                "provider header {name:?} contains an unsupported placeholder; only \"${{session_id}}\" is supported"
            )));
        }
        placeholders = placeholders.saturating_add(1);
        cursor = start + 2 + end + 1;
    }
    static_bytes = static_bytes.saturating_add(value.len() - cursor);
    if static_bytes.saturating_add(placeholders.saturating_mul(SessionId::MAX_LEN))
        > MAX_HEADER_VALUE_BYTES
    {
        return Err(ProviderHeadersError(format!(
            "provider header {name:?} resolved value may exceed {MAX_HEADER_VALUE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_json_depth(value: &Value, depth: usize) -> Result<(), ProviderExtraBodyError> {
    if matches!(value, Value::Object(_) | Value::Array(_)) && depth > MAX_EXTRA_BODY_DEPTH {
        return Err(ProviderExtraBodyError(format!(
            "provider extra_body exceeds maximum nesting depth of {MAX_EXTRA_BODY_DEPTH}"
        )));
    }
    match value {
        Value::Object(map) => {
            for child in map.values() {
                validate_json_depth(child, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_json_depth(item, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn merge_json_entry(target: &mut serde_json::Map<String, Value>, key: &str, overlay: &Value) {
    match (target.get_mut(key), overlay) {
        (Some(Value::Object(dst)), Value::Object(src)) => {
            for (k, v) in src {
                merge_json_entry(dst, k, v);
            }
        }
        _ => {
            target.insert(key.to_owned(), overlay.clone());
        }
    }
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn headers_validate_resolve_replace_and_redact() {
        for bad in ["", "Bad Name", "Host", "content-type", "Transfer-Encoding"] {
            assert!(ProviderHeaders::new([(bad, "ok")]).is_err(), "{bad:?}");
        }
        assert!(ProviderHeaders::new([("X-A", "1"), ("x-a", "2")]).is_err());
        for bad in ["", " lead", "trail ", "bad\nval", "中文"] {
            assert!(ProviderHeaders::new([("X-A", bad)]).is_err(), "{bad:?}");
        }
        assert!(
            ProviderHeaders::new((0..=MAX_CUSTOM_HEADERS).map(|i| (format!("X-{i}"), "v")))
                .is_err()
        );
        assert!(ProviderHeaders::new([("X-Fit", "${session_id}".repeat(32))]).is_ok());
        assert!(ProviderHeaders::new([("X-Big", "${session_id}".repeat(33))]).is_err());

        let err = ProviderHeaders::new([("X-Auth", "secret-${sessionId}")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported placeholder") && !err.contains("secret-"));
        let unclosed = ProviderHeaders::new([("X-Auth", "secret-${session_id")])
            .unwrap_err()
            .to_string();
        assert!(!unclosed.contains("secret-"));

        let hdrs = ProviderHeaders::new([
            ("user-agent", "custom/${session_id}"),
            ("X-Static", "secret-val"),
        ])
        .unwrap();
        assert!(!format!("{hdrs:?}").contains("secret-val"));

        let mut base = vec![ResolvedHttpHeader {
            name: Cow::Borrowed("User-Agent"),
            value: "merry/0.1.5".to_owned(),
            sensitive: false,
        }];
        hdrs.apply_to(&mut base, None);
        assert_eq!(base.len(), 2);
        assert_eq!(base[0].value, "merry/0.1.5");
        assert!(base[1].sensitive && !format!("{:?}", base[1]).contains("secret-val"));

        let sid = SessionId::new("sess-1").unwrap();
        hdrs.apply_to(&mut base, Some(&sid));
        assert_eq!(base[0].value, "custom/sess-1");
        assert!(base[0].sensitive);
    }

    #[test]
    fn extra_body_validates_bounds_merges_and_redacts() {
        assert!(ProviderExtraBody::new(BTreeMap::from([("".into(), json!(1))])).is_err());
        assert!(ProviderExtraBody::new(BTreeMap::from([("stream".into(), json!(false))])).is_err());

        let mut nested = json!(1);
        for _ in 0..(MAX_EXTRA_BODY_DEPTH - 1) {
            nested = json!([nested]);
        }
        assert!(ProviderExtraBody::new(BTreeMap::from([("a".into(), nested.clone())])).is_ok());
        assert!(
            ProviderExtraBody::new(BTreeMap::from([("a".into(), json!({ "b": nested }))])).is_err()
        );
        assert!(
            ProviderExtraBody::new(BTreeMap::from([(
                "blob".into(),
                json!("x".repeat(MAX_EXTRA_BODY_BYTES + 1))
            )]))
            .is_err()
        );

        let extra = ProviderExtraBody::new(BTreeMap::from([
            ("store".into(), json!(true)),
            ("text".into(), json!({ "verbosity": "low" })),
            ("nullable".into(), Value::Null),
            ("meta".into(), json!({ "tok": "secret-body" })),
        ]))
        .unwrap();
        assert!(
            format!("{extra:?}").contains("meta") && !format!("{extra:?}").contains("secret-body")
        );

        let mut body = json!({
            "store": false,
            "text": { "format": { "type": "json_schema" } },
            "nullable": "before"
        });
        extra.apply_to(&mut body);
        assert_eq!(body["store"], json!(true));
        assert_eq!(body["text"]["format"]["type"], json!("json_schema"));
        assert_eq!(body["text"]["verbosity"], json!("low"));
        assert_eq!(body["nullable"], Value::Null);
    }
}
