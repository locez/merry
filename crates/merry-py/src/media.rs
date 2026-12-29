//! Zero-base64 native PyO3 media extraction and off-GIL runtime conversion.

use crate::error::{
    config_message_to_py as cfg_err, protocol_message_to_py as proto_err,
    runtime_error_to_py as rt_err,
};
use merry::{
    Agent, TaskInput,
    binding::ToolInvocationResult,
    media::{ArtifactId, MediaKind, MimeType, UserMediaInput, UserMessageInput},
    runtime::RuntimeError,
};
use pyo3::{
    buffer::PyBuffer,
    exceptions::PyTypeError,
    prelude::*,
    types::{PyByteArray, PyBytes, PyString},
};
use std::{convert::Infallible, path::PathBuf, sync::Arc};

/// Returns native Python `bytes` from async Tokio futures without intermediate copies.
pub(crate) struct PyBytesOut(pub(crate) Arc<[u8]>);
impl<'py> IntoPyObject<'py> for PyBytesOut {
    type Target = PyBytes;
    type Output = Bound<'py, PyBytes>;
    type Error = Infallible;
    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        Ok(PyBytes::new(py, &self.0))
    }
}

pub(crate) enum RawSource {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
    Url(String),
    Ref(String),
}
pub(crate) struct RawMedia(RawSource, Option<String>, Option<String>, Option<String>);
pub(crate) type ToolBatches = (Option<Vec<Vec<RawMedia>>>, Option<Vec<Vec<ArtifactId>>>);
type Tuple<'py> = (
    String,
    Bound<'py, PyAny>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn bad(r: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidUserImageInput { reason: r.into() }
}
fn py_str(o: &Bound<'_, PyAny>, f: &str) -> PyResult<String> {
    let s = o
        .cast::<PyString>()
        .map_err(|_| PyTypeError::new_err(format!("{f} must be str")))?;
    s.to_str()
        .map(str::to_owned)
        .map_err(|_| cfg_err(format!("{f} must be UTF-8")))
}
fn py_bytes(py: Python<'_>, o: &Bound<'_, PyAny>) -> PyResult<Arc<[u8]>> {
    if let Ok(b) = o.cast::<PyBytes>() {
        return Ok(Arc::from(b.as_bytes()));
    }
    if let Ok(ba) = o.cast::<PyByteArray>() {
        return Ok(Arc::from(ba.to_vec()));
    }
    let msg = "media bytes must be bytes, bytearray, or memoryview";
    Ok(Arc::from(
        PyBuffer::<u8>::get(o)
            .map_err(|_| PyTypeError::new_err(msg))?
            .to_vec(py)?,
    ))
}

pub(crate) fn extract_raw_media(py: Python<'_>, o: &Bound<'_, PyAny>) -> PyResult<RawMedia> {
    let (kind, payload, mt, name, label): Tuple<'_> = o.extract()?;
    let src = match kind.as_str() {
        "path" => {
            let p = py_str(&payload, "media path")?;
            if p.trim().is_empty() || p.contains('\0') {
                return Err(cfg_err("media path must not be blank or contain NUL"));
            }
            RawSource::Path(PathBuf::from(p))
        }
        "bytes" => RawSource::Bytes(py_bytes(py, &payload)?),
        "url" => RawSource::Url(py_str(&payload, "media url")?),
        "ref" => RawSource::Ref(py_str(&payload, "artifact_id")?),
        _ => return Err(proto_err(format!("unsupported media kind: {kind}"))),
    };
    Ok(RawMedia(src, mt, name, label))
}

pub(crate) fn extract_raw_media_list(
    py: Python<'_>,
    items: Option<Vec<Bound<'_, PyAny>>>,
) -> PyResult<Vec<RawMedia>> {
    items
        .unwrap_or_default()
        .iter()
        .map(|i| extract_raw_media(py, i))
        .collect()
}

pub(crate) fn parse_artifact_id(v: &str) -> PyResult<ArtifactId> {
    ArtifactId::new(v).map_err(|e| cfg_err(e.to_string()))
}

fn map_batches<I, O>(
    batches: Option<Vec<Vec<I>>>,
    n: usize,
    name: &str,
    mut f: impl FnMut(I) -> PyResult<O>,
) -> PyResult<Option<Vec<Vec<O>>>> {
    let Some(b) = batches else { return Ok(None) };
    if b.len() != n {
        return Err(proto_err(format!("{name} length mismatch")));
    }
    b.into_iter()
        .map(|v| v.into_iter().map(&mut f).collect())
        .collect::<PyResult<_>>()
        .map(Some)
}

pub(crate) fn extract_tool_batches(
    py: Python<'_>,
    n: usize,
    m: Option<Vec<Vec<Bound<'_, PyAny>>>>,
    a: Option<Vec<Vec<String>>>,
) -> PyResult<ToolBatches> {
    let mb = map_batches(m, n, "media_batches", |x| extract_raw_media(py, &x))?;
    let ab = map_batches(a, n, "artifact_batches", |id| parse_artifact_id(&id))?;
    Ok((mb, ab))
}

impl RawMedia {
    pub(crate) fn into_user_media(self, idx: usize) -> Result<UserMediaInput, RuntimeError> {
        let RawMedia(src, mt, name, label) = self;
        let parsed = mt
            .as_deref()
            .map(|s| MimeType::new(s).map_err(|e| bad(e.to_string())))
            .transpose()?;
        let lbl = |m: Option<&MimeType>| {
            label.unwrap_or_else(|| {
                let tag = match m.map(MimeType::media_kind) {
                    Some(MediaKind::Image) => "Image",
                    Some(MediaKind::Audio) => "Audio",
                    Some(MediaKind::Video) => "Video",
                    Some(MediaKind::Document) => "Document",
                    Some(MediaKind::Binary) | None => "Media",
                };
                format!("[{tag} #{idx}]")
            })
        };
        match src {
            RawSource::Path(p) => {
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .and_then(MimeType::from_extension);
                let inf = parsed.clone().or(ext);
                UserMediaInput::from_file_path(&lbl(inf.as_ref()), p, parsed)
            }
            RawSource::Bytes(b) => {
                let m = parsed.ok_or_else(|| bad("media_type is required"))?;
                let mut u = UserMediaInput::from_bytes(&lbl(Some(&m)), m, b)?;
                if let Some(n) = name {
                    if n.trim().is_empty() || n.chars().any(char::is_control) {
                        return Err(bad("media filename must be non-blank and control-free"));
                    }
                    u.filename = Some(n);
                }
                Ok(u)
            }
            RawSource::Url(u) => {
                let m = parsed.ok_or_else(|| bad("media_type is required"))?;
                UserMediaInput::from_remote_url(&lbl(Some(&m)), m, u)
            }
            RawSource::Ref(id) => {
                let aid = ArtifactId::new(&id).map_err(|e| bad(e.to_string()))?;
                let l = lbl(parsed.as_ref());
                let m = parsed
                    .unwrap_or_else(|| MimeType::new("application/octet-stream").expect("static"));
                UserMediaInput::from_artifact(&l, m, aid)
            }
        }
    }
}

fn convert(raw: Vec<RawMedia>) -> Result<Vec<UserMediaInput>, RuntimeError> {
    raw.into_iter()
        .enumerate()
        .map(|(i, x)| x.into_user_media(i + 1))
        .collect()
}
pub(crate) fn build_task_input(
    task: String,
    raw: Vec<RawMedia>,
) -> Result<TaskInput, RuntimeError> {
    if raw.is_empty() {
        return Ok(TaskInput::Text(task));
    }
    Ok(TaskInput::Message(UserMessageInput::new(
        &task,
        convert(raw)?,
    )?))
}
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, RuntimeError> + Send + 'static,
) -> PyResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| cfg_err(format!("media task failed: {e}")))?
        .map_err(rt_err)
}
pub(crate) async fn build_task_input_async(
    task: String,
    raw: Vec<RawMedia>,
) -> PyResult<TaskInput> {
    if raw.is_empty() {
        Ok(TaskInput::Text(task))
    } else {
        blocking(move || build_task_input(task, raw)).await
    }
}

pub(crate) async fn attach_tool_media(
    agent: &Agent,
    results: Vec<ToolInvocationResult>,
    m: Option<Vec<Vec<RawMedia>>>,
    a: Option<Vec<Vec<ArtifactId>>>,
) -> PyResult<Vec<ToolInvocationResult>> {
    let (mut m_it, mut a_it, h) = (
        m.into_iter().flatten(),
        a.into_iter().flatten(),
        agent.media(),
    );
    let mut out = Vec::with_capacity(results.len());
    for mut r in results {
        if let Some(raw) = m_it.next()
            && !raw.is_empty()
        {
            let mut ing = Vec::with_capacity(raw.len());
            for item in blocking(move || convert(raw)).await? {
                let s = h.ingest(item).await.map_err(rt_err)?;
                let id = s
                    .artifact_id
                    .ok_or_else(|| cfg_err("ingested media has no id"))?;
                ing.push(UserMediaInput::from_artifact(&s.label, s.mime_type, id).map_err(rt_err)?);
            }
            r = r.with_media(ing);
        }
        if let Some(arts) = a_it.next()
            && !arts.is_empty()
        {
            r = r.with_artifacts(arts);
        }
        out.push(r);
    }
    Ok(out)
}
