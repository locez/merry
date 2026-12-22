//! Return value validation and exception mapping for custom Python [`merry::SessionStore`]s.

use merry::{SessionBlobEntry, SessionBlobKey, SessionId, SessionStoreError};
use pyo3::{
    exceptions::PyNotImplementedError,
    intern,
    prelude::*,
    types::{PyBool, PyByteArray, PyBytes, PyString},
};

const MAX_BACKEND_ERROR_CHARS: usize = 512;

#[derive(Clone, Copy)]
pub(super) enum NotImplementedPolicy {
    Backend,
    LockUnsupported,
    Unsupported(&'static str),
}

pub(super) fn parse_optional_bytes(
    val: &Bound<'_, PyAny>,
    method: &str,
) -> Result<Option<Vec<u8>>, SessionStoreError> {
    if val.is_none() {
        return Ok(None);
    }
    let bytes = val
        .cast::<PyBytes>()
        .map_err(|_| SessionStoreError::backend(format!("{method}() must return bytes or None")))?;
    Ok(Some(bytes.as_bytes().to_vec()))
}

pub(super) fn parse_bool(val: &Bound<'_, PyAny>, method: &str) -> Result<bool, SessionStoreError> {
    Ok(val
        .cast::<PyBool>()
        .map_err(|_| SessionStoreError::backend(format!("{method}() must return bool")))?
        .is_true())
}

pub(super) fn parse_session_lock(
    py: Python<'_>,
    val: &Bound<'_, PyAny>,
) -> Result<Py<PyAny>, SessionStoreError> {
    if val.is_none() {
        return Err(SessionStoreError::backend(
            "acquire_lock() must return a SessionLock with callable release()",
        ));
    }
    let release = val.getattr(intern!(py, "release")).map_err(|_| {
        SessionStoreError::backend(
            "acquire_lock() must return a SessionLock with callable release()",
        )
    })?;
    if !release.is_callable() {
        return Err(SessionStoreError::backend(
            "acquire_lock() lock.release must be callable",
        ));
    }
    Ok(val.clone().unbind())
}

pub(super) fn parse_blob_entries(
    py: Python<'_>,
    val: &Bound<'_, PyAny>,
) -> Result<Vec<SessionBlobEntry>, SessionStoreError> {
    if val.is_instance_of::<PyString>()
        || val.is_instance_of::<PyBytes>()
        || val.is_instance_of::<PyByteArray>()
    {
        return Err(SessionStoreError::backend(
            "list_blobs() must return an iterable of SessionBlobEntry",
        ));
    }
    let iter = val.try_iter().map_err(|_| {
        SessionStoreError::backend("list_blobs() must return an iterable of SessionBlobEntry")
    })?;
    let mut entries = Vec::new();
    for item in iter {
        let item = item.map_err(|err| {
            SessionStoreError::backend(format!(
                "list_blobs() iteration failed: {}",
                sanitize_py_err(py, &err)
            ))
        })?;
        let key_str = item
            .getattr(intern!(py, "key"))
            .map_err(|_| {
                SessionStoreError::backend("list_blobs() items must expose str attribute 'key'")
            })?
            .cast::<PyString>()
            .map_err(|_| SessionStoreError::backend("list_blobs() item.key must be a valid str"))?
            .to_str()
            .map_err(|_| SessionStoreError::backend("list_blobs() item.key must be valid UTF-8"))?
            .to_owned();
        let key = SessionBlobKey::new(key_str).map_err(|err| {
            SessionStoreError::backend(format!("list_blobs() returned invalid blob key: {err}"))
        })?;
        let size_obj = item.getattr(intern!(py, "size_bytes")).map_err(|_| {
            SessionStoreError::backend("list_blobs() items must expose int attribute 'size_bytes'")
        })?;
        if size_obj.is_instance_of::<PyBool>() {
            return Err(SessionStoreError::backend(
                "list_blobs() item.size_bytes must be a non-negative int",
            ));
        }
        let size_bytes = size_obj.extract::<u64>().map_err(|_| {
            SessionStoreError::backend("list_blobs() item.size_bytes must be a non-negative int")
        })?;
        entries.push(SessionBlobEntry { key, size_bytes });
    }
    Ok(entries)
}

pub(super) fn missing_method_error(policy: NotImplementedPolicy) -> SessionStoreError {
    match policy {
        NotImplementedPolicy::LockUnsupported => SessionStoreError::LockUnsupported,
        NotImplementedPolicy::Unsupported(operation) => {
            SessionStoreError::Unsupported { operation }
        }
        NotImplementedPolicy::Backend => {
            SessionStoreError::backend("custom session store method is not implemented")
        }
    }
}

pub(super) fn map_py_err_to_store_error(
    py: Python<'_>,
    err: &PyErr,
    session_id: &SessionId,
    policy: NotImplementedPolicy,
) -> SessionStoreError {
    if let Some(cls) = lookup_loaded_class(py, "merry._errors", "MerrySessionLockedError")
        && err.is_instance(py, &cls)
    {
        return SessionStoreError::SessionAlreadyReserved {
            session_id: session_id.clone(),
        };
    }
    if err.is_instance_of::<PyNotImplementedError>(py) {
        return match policy {
            NotImplementedPolicy::LockUnsupported => SessionStoreError::LockUnsupported,
            NotImplementedPolicy::Unsupported(operation) => {
                SessionStoreError::Unsupported { operation }
            }
            NotImplementedPolicy::Backend => SessionStoreError::backend(sanitize_py_err(py, err)),
        };
    }
    if let Some(cls) = lookup_loaded_class(py, "merry._session_store", "SessionStoreBackendError")
        && err.is_instance(py, &cls)
    {
        let value = err.value(py);
        let retryable = value
            .getattr(intern!(py, "retryable"))
            .ok()
            .and_then(|v| v.cast::<PyBool>().ok().map(|b| b.is_true()))
            .unwrap_or(false);
        let raw_msg = value
            .getattr(intern!(py, "message"))
            .ok()
            .and_then(|v| v.cast::<PyString>().ok()?.to_str().ok().map(str::to_owned))
            .or_else(|| value.str().ok()?.to_str().ok().map(str::to_owned))
            .unwrap_or_default();
        return SessionStoreError::Backend {
            message: sanitize_message(&raw_msg, "Python session store backend error"),
            retryable,
            source: None,
        };
    }
    SessionStoreError::backend(sanitize_py_err(py, err))
}

pub(super) fn lookup_loaded_class<'py>(
    py: Python<'py>,
    module_name: &str,
    class_name: &str,
) -> Option<Bound<'py, PyAny>> {
    py.import(intern!(py, "sys"))
        .ok()?
        .getattr(intern!(py, "modules"))
        .ok()?
        .get_item(module_name)
        .ok()?
        .getattr(class_name)
        .ok()
}

pub(super) fn sanitize_py_err(py: Python<'_>, err: &PyErr) -> String {
    let type_name = err
        .get_type(py)
        .name()
        .ok()
        .and_then(|s| s.to_str().ok().map(str::to_owned))
        .unwrap_or_else(|| "PythonError".to_owned());
    let detail = err
        .value(py)
        .str()
        .ok()
        .and_then(|s| s.to_str().ok().map(str::to_owned))
        .unwrap_or_default();
    let combined = if detail.trim().is_empty() {
        type_name
    } else {
        format!("{type_name}: {detail}")
    };
    sanitize_message(&combined, "Python session store operation failed")
}

fn sanitize_message(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch.is_control() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
                count += 1;
            }
        } else {
            out.push(ch);
            count += 1;
        }
        if count >= MAX_BACKEND_ERROR_CHARS {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}
