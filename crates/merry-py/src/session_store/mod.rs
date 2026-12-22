//! Native zero-GIL session stores and Python `SessionStore` resolution.

mod adapter;
mod bridge;
mod codec;

use crate::error;
use adapter::PySessionStoreAdapter;
use merry::{FileSessionStore, InMemorySessionStore, SessionId, SessionStore};
use pyo3::{intern, prelude::*, types::PyString};
use pyo3_async_runtimes::{TaskLocals, tokio::future_into_py, tokio::get_current_locals};
use std::sync::Arc;
use tokio::sync::watch;

/// Rust-native filesystem session store exposed directly to Python (zero GIL callbacks).
#[pyclass(name = "FileSessionStore")]
pub(crate) struct PyFileSessionStore {
    inner: Arc<FileSessionStore>,
}

impl PyFileSessionStore {
    pub(crate) fn arc_store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.inner) as Arc<dyn SessionStore>
    }
}

#[pymethods]
impl PyFileSessionStore {
    #[new]
    fn new(path: String) -> PyResult<Self> {
        validate_store_path(&path)?;
        Ok(Self {
            inner: Arc::new(FileSessionStore::new(path)),
        })
    }

    fn path(&self) -> String {
        self.inner.sessions_dir().to_string_lossy().into_owned()
    }

    fn contains_session<'py>(
        &self,
        py: Python<'py>,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        native_contains_session(py, self.arc_store(), session_id)
    }

    fn delete_session<'py>(
        &self,
        py: Python<'py>,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        native_delete_session(py, self.arc_store(), session_id)
    }

    fn is_locked<'py>(&self, py: Python<'py>, session_id: String) -> PyResult<Bound<'py, PyAny>> {
        native_is_locked(py, self.arc_store(), session_id)
    }
}

/// Rust-native in-memory session store exposed directly to Python (zero GIL callbacks).
#[pyclass(name = "InMemorySessionStore")]
pub(crate) struct PyInMemorySessionStore {
    inner: Arc<InMemorySessionStore>,
}

impl PyInMemorySessionStore {
    pub(crate) fn arc_store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.inner) as Arc<dyn SessionStore>
    }
}

#[pymethods]
impl PyInMemorySessionStore {
    #[new]
    fn new() -> Self {
        Self {
            inner: Arc::new(InMemorySessionStore::new()),
        }
    }

    fn contains_session<'py>(
        &self,
        py: Python<'py>,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        native_contains_session(py, self.arc_store(), session_id)
    }

    fn delete_session<'py>(
        &self,
        py: Python<'py>,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        native_delete_session(py, self.arc_store(), session_id)
    }

    fn is_locked<'py>(&self, py: Python<'py>, session_id: String) -> PyResult<Bound<'py, PyAny>> {
        native_is_locked(py, self.arc_store(), session_id)
    }
}

#[derive(Clone)]
struct CustomPyStoreHandle {
    py_store: Arc<Py<PyAny>>,
    adapter: Arc<PySessionStoreAdapter>,
    locals_tx: Arc<watch::Sender<Option<TaskLocals>>>,
}

/// Configured session store tracked across `PyAgentBuilder`, `PyAgent`, and `PyAgentRun`.
#[derive(Clone)]
pub(crate) struct ConfiguredStore {
    store: Arc<dyn SessionStore>,
    custom: Option<CustomPyStoreHandle>,
}

impl ConfiguredStore {
    pub(crate) fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    /// Stores captured `TaskLocals` in the watched channel without holding the GIL across the lock.
    pub(crate) fn set_locals(&self, py: Python<'_>, locals: TaskLocals) {
        if let Some(custom) = &self.custom {
            let previous = py.detach(|| custom.locals_tx.send_replace(Some(locals)));
            drop(previous);
        }
    }

    /// Captures the active loop if called inside asyncio; otherwise clears a closed cached loop.
    pub(crate) fn sync_refresh_or_clear_closed_locals(&self, py: Python<'_>) {
        let Some(custom) = &self.custom else {
            return;
        };
        if let Ok(locals) = get_current_locals(py) {
            self.set_locals(py, locals);
            return;
        }
        let existing = py.detach(|| custom.locals_tx.borrow().clone());
        if let Some(locals) = existing {
            let closed = bridge::is_loop_closed(&locals.event_loop(py));
            drop(locals);
            if closed {
                let previous = py.detach(|| custom.locals_tx.send_replace(None));
                drop(previous);
            }
        }
    }

    /// Clears the watched `TaskLocals` (called from Tokio without holding the GIL).
    pub(crate) fn clear_locals(&self) {
        if let Some(custom) = &self.custom {
            let _ = custom.locals_tx.send_replace(None);
        }
    }
}

/// Drop guard that clears a temporary custom adapter's `TaskLocals` on completion or error.
pub(crate) struct TempLocalsGuard(Arc<watch::Sender<Option<TaskLocals>>>);

impl Drop for TempLocalsGuard {
    fn drop(&mut self) {
        let _ = self.0.send_replace(None);
    }
}

/// Resolves a store argument into a long-lived [`ConfiguredStore`].
pub(crate) fn resolve_configured_store(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    existing: Option<&ConfiguredStore>,
) -> PyResult<ConfiguredStore> {
    if let Some(native) = try_extract_native_store(py, obj)? {
        return Ok(ConfiguredStore {
            store: native,
            custom: None,
        });
    }
    if let Some(existing) = existing
        && let Some(custom) = &existing.custom
        && obj.is(custom.py_store.bind(py))
    {
        return Ok(existing.clone());
    }
    let locals_tx = Arc::new(watch::Sender::new(None));
    let adapter = PySessionStoreAdapter::try_new(py, obj, Arc::clone(&locals_tx))
        .map_err(error::config_message_to_py)?;
    Ok(ConfiguredStore {
        store: Arc::clone(&adapter) as Arc<dyn SessionStore>,
        custom: Some(CustomPyStoreHandle {
            py_store: Arc::new(obj.clone().unbind()),
            adapter,
            locals_tx,
        }),
    })
}

/// Resolves a store argument for a one-shot async operation (`save_session` / test seeding).
///
/// Reuses the configured adapter when `obj` is the identical Python object (`py_obj.is(...)`)
/// so incremental cursors remain valid; otherwise creates a temporary adapter paired with a
/// [`TempLocalsGuard`] that releases its loop reference when the operation finishes.
pub(crate) fn resolve_store_for_operation(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    configured: Option<&ConfiguredStore>,
    locals: &TaskLocals,
) -> PyResult<(Arc<dyn SessionStore>, Option<TempLocalsGuard>)> {
    if let Some(native) = try_extract_native_store(py, obj)? {
        return Ok((native, None));
    }
    if let Some(configured) = configured
        && let Some(custom) = &configured.custom
        && obj.is(custom.py_store.bind(py))
    {
        return Ok((Arc::clone(&custom.adapter) as Arc<dyn SessionStore>, None));
    }
    let locals_tx = Arc::new(watch::Sender::new(Some(locals.clone())));
    let adapter = PySessionStoreAdapter::try_new(py, obj, Arc::clone(&locals_tx))
        .map_err(error::config_message_to_py)?;
    Ok((
        adapter as Arc<dyn SessionStore>,
        Some(TempLocalsGuard(locals_tx)),
    ))
}

pub(super) fn try_extract_native_store_object(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> Option<Arc<dyn SessionStore>> {
    if let Ok(file_store) = obj.extract::<PyRef<'_, PyFileSessionStore>>() {
        return Some(file_store.arc_store());
    }
    if let Ok(mem_store) = obj.extract::<PyRef<'_, PyInMemorySessionStore>>() {
        return Some(mem_store.arc_store());
    }
    if let Some(cls) = codec::lookup_loaded_class(py, "merry._session_store", "FileSessionStore")
        && obj.is_instance(&cls).unwrap_or(false)
        && let Ok(native) = obj.getattr(intern!(py, "_native"))
        && let Ok(file_store) = native.extract::<PyRef<'_, PyFileSessionStore>>()
    {
        return Some(file_store.arc_store());
    }
    if let Some(cls) =
        codec::lookup_loaded_class(py, "merry._session_store", "InMemorySessionStore")
        && obj.is_instance(&cls).unwrap_or(false)
        && let Ok(native) = obj.getattr(intern!(py, "_native"))
        && let Ok(mem_store) = native.extract::<PyRef<'_, PyInMemorySessionStore>>()
    {
        return Some(mem_store.arc_store());
    }
    None
}

fn try_extract_native_store(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<Option<Arc<dyn SessionStore>>> {
    if let Ok(path_str) = obj.cast::<PyString>() {
        let path = path_str
            .to_str()
            .map_err(|_| error::config_message_to_py("session store path must be valid UTF-8"))?
            .to_owned();
        validate_store_path(&path)?;
        return Ok(Some(Arc::new(FileSessionStore::new(path))));
    }
    Ok(try_extract_native_store_object(py, obj))
}

fn validate_store_path(path: &str) -> PyResult<()> {
    if path.trim().is_empty() {
        return Err(error::config_message_to_py(
            "session store path must not be blank",
        ));
    }
    if path.contains('\0') {
        return Err(error::config_message_to_py(
            "session store path must not contain NUL bytes",
        ));
    }
    Ok(())
}

fn parse_session_id(session_id: &str) -> PyResult<SessionId> {
    SessionId::new(session_id).map_err(|err| error::config_message_to_py(err.to_string()))
}

fn native_contains_session<'py>(
    py: Python<'py>,
    store: Arc<dyn SessionStore>,
    session_id: String,
) -> PyResult<Bound<'py, PyAny>> {
    let session_id = parse_session_id(&session_id)?;
    future_into_py(py, async move {
        store
            .contains_session(&session_id)
            .await
            .map_err(error::session_store_error_to_py)
    })
}

fn native_delete_session<'py>(
    py: Python<'py>,
    store: Arc<dyn SessionStore>,
    session_id: String,
) -> PyResult<Bound<'py, PyAny>> {
    let session_id = parse_session_id(&session_id)?;
    future_into_py(py, async move {
        store
            .delete_session(&session_id)
            .await
            .map_err(error::session_store_error_to_py)
    })
}

fn native_is_locked<'py>(
    py: Python<'py>,
    store: Arc<dyn SessionStore>,
    session_id: String,
) -> PyResult<Bound<'py, PyAny>> {
    let session_id = parse_session_id(&session_id)?;
    future_into_py(py, async move {
        store
            .is_session_reserved(&session_id)
            .await
            .map_err(error::session_store_error_to_py)
    })
}
