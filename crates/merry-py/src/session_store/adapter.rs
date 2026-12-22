//! `PySessionStoreAdapter` and `PySessionReservationGuard` implementing Rust session store traits.

use super::{
    bridge,
    codec::{
        NotImplementedPolicy, map_py_err_to_store_error, missing_method_error, parse_blob_entries,
        parse_bool, parse_optional_bytes, parse_session_lock, sanitize_py_err,
    },
    try_extract_native_store_object,
};
use merry::{
    SessionBlobEntry, SessionBlobKey, SessionBlobPrefix, SessionId, SessionReservation,
    SessionReservationGuard, SessionStore, SessionStoreError, SessionStoreFuture,
};
use pyo3::{
    call::PyCallArgs,
    intern,
    prelude::*,
    types::{PyBool, PyBytes, PyString},
};
use pyo3_async_runtimes::TaskLocals;
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

const REQUIRED_METHODS: [&str; 4] = [
    "read_journal",
    "append_journal",
    "replace_journal",
    "delete_session",
];

/// Rust [`SessionStore`] adapter forwarding async calls to a custom Python store object.
pub(crate) struct PySessionStoreAdapter {
    py_store: Py<PyAny>,
    locals_tx: Arc<watch::Sender<Option<TaskLocals>>>,
    supports_blobs: bool,
    has_contains_session: bool,
    store_identity: Option<String>,
}

impl fmt::Debug for PySessionStoreAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PySessionStoreAdapter")
            .field("supports_blobs", &self.supports_blobs)
            .field("has_contains_session", &self.has_contains_session)
            .field("store_identity", &self.store_identity)
            .finish_non_exhaustive()
    }
}

impl PySessionStoreAdapter {
    pub(crate) fn try_new(
        py: Python<'_>,
        py_store: &Bound<'_, PyAny>,
        locals_tx: Arc<watch::Sender<Option<TaskLocals>>>,
    ) -> Result<Arc<Self>, String> {
        for method in REQUIRED_METHODS {
            let attr = py_store.getattr(method).map_err(|_| {
                format!(
                    "session store must be a path string, FileSessionStore, InMemorySessionStore, or SessionStore implementing callable '{method}'"
                )
            })?;
            if !attr.is_callable() {
                return Err(format!(
                    "custom session store attribute '{method}' must be callable"
                ));
            }
        }
        let supports_blobs = py_store
            .call_method0(intern!(py, "supports_blobs"))
            .map_err(|err| {
                format!(
                    "custom session store supports_blobs() failed: {}",
                    sanitize_py_err(py, &err)
                )
            })?
            .cast::<PyBool>()
            .map_err(|_| "custom session store supports_blobs() must return bool".to_owned())?
            .is_true();

        let identity_val = py_store
            .call_method0(intern!(py, "store_identity"))
            .map_err(|err| {
                format!(
                    "custom session store store_identity() failed: {}",
                    sanitize_py_err(py, &err)
                )
            })?;
        let store_identity = if identity_val.is_none() {
            None
        } else {
            let identity = identity_val
                .cast::<PyString>()
                .map_err(|_| {
                    "custom session store store_identity() must return str or None".to_owned()
                })?
                .to_str()
                .map_err(|_| {
                    "custom session store store_identity() must be valid UTF-8".to_owned()
                })?
                .to_owned();
            if identity.trim().is_empty() || identity.chars().any(char::is_control) {
                return Err(
                    "custom session store store_identity() must be non-blank without control characters"
                        .to_owned(),
                );
            }
            Some(identity)
        };

        let has_contains_session = py_store
            .getattr(intern!(py, "contains_session"))
            .is_ok_and(|attr| attr.is_callable());

        Ok(Arc::new(Self {
            py_store: py_store.clone().unbind(),
            locals_tx,
            supports_blobs,
            has_contains_session,
            store_identity,
        }))
    }

    async fn call<T>(
        &self,
        session_id: &SessionId,
        policy: NotImplementedPolicy,
        release_if_orphaned: bool,
        build: impl FnOnce(Python<'_>, &Bound<'_, PyAny>) -> PyResult<Option<Py<PyAny>>>,
        parse: impl FnOnce(Python<'_>, &Bound<'_, PyAny>) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError> {
        bridge::invoke_py_coro(
            &self.locals_tx,
            release_if_orphaned,
            |py| match build(py, self.py_store.bind(py)) {
                Ok(Some(coro)) => Ok(coro),
                Ok(None) => Err(missing_method_error(policy)),
                Err(err) => Err(map_py_err_to_store_error(py, &err, session_id, policy)),
            },
            parse,
            |py, err| map_py_err_to_store_error(py, err, session_id, policy),
        )
        .await
    }
}

fn call_req<'py, A: PyCallArgs<'py>>(
    store: &Bound<'py, PyAny>,
    method: &Bound<'py, PyString>,
    args: A,
) -> PyResult<Option<Py<PyAny>>> {
    Ok(Some(store.call_method1(method, args)?.unbind()))
}

fn call_opt<'py, A: PyCallArgs<'py>>(
    store: &Bound<'py, PyAny>,
    method: &Bound<'py, PyString>,
    args: A,
) -> PyResult<Option<Py<PyAny>>> {
    if !store.hasattr(method)? {
        return Ok(None);
    }
    Ok(Some(store.call_method1(method, args)?.unbind()))
}

impl SessionStore for PySessionStoreAdapter {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Backend,
            false,
            |py, s| call_req(s, intern!(py, "read_journal"), (session_id.as_str(),)),
            |_, v| parse_optional_bytes(v, "read_journal"),
        ))
    }

    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Backend,
            false,
            |py, s| {
                call_req(
                    s,
                    intern!(py, "append_journal"),
                    (
                        session_id.as_str(),
                        PyBytes::new(py, header),
                        PyBytes::new(py, commit),
                    ),
                )
            },
            |_, _| Ok(()),
        ))
    }

    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Backend,
            false,
            |py, s| {
                call_req(
                    s,
                    intern!(py, "replace_journal"),
                    (session_id.as_str(), PyBytes::new(py, data)),
                )
            },
            |_, _| Ok(()),
        ))
    }

    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Backend,
            false,
            |py, s| call_req(s, intern!(py, "delete_session"), (session_id.as_str(),)),
            |_, _| Ok(()),
        ))
    }

    fn contains_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move {
            if !self.has_contains_session {
                return Ok(self.read_journal(session_id).await?.is_some());
            }
            self.call(
                session_id,
                NotImplementedPolicy::Backend,
                false,
                |py, s| call_req(s, intern!(py, "contains_session"), (session_id.as_str(),)),
                |_, v| parse_bool(v, "contains_session"),
            )
            .await
        })
    }

    fn supports_blobs(&self) -> bool {
        self.supports_blobs
    }

    fn put_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Unsupported("put_blob"),
            false,
            |py, s| {
                call_opt(
                    s,
                    intern!(py, "put_blob"),
                    (session_id.as_str(), key.as_str(), PyBytes::new(py, data)),
                )
            },
            |_, _| Ok(()),
        ))
    }

    fn get_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Unsupported("get_blob"),
            false,
            |py, s| {
                call_opt(
                    s,
                    intern!(py, "get_blob"),
                    (session_id.as_str(), key.as_str()),
                )
            },
            |_, v| parse_optional_bytes(v, "get_blob"),
        ))
    }

    fn list_blobs<'a>(
        &'a self,
        session_id: &'a SessionId,
        prefix: &'a SessionBlobPrefix,
    ) -> SessionStoreFuture<'a, Result<Vec<SessionBlobEntry>, SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Unsupported("list_blobs"),
            false,
            |py, s| {
                call_opt(
                    s,
                    intern!(py, "list_blobs"),
                    (session_id.as_str(), prefix.as_str()),
                )
            },
            parse_blob_entries,
        ))
    }

    fn delete_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::Unsupported("delete_blob"),
            false,
            |py, s| {
                call_opt(
                    s,
                    intern!(py, "delete_blob"),
                    (session_id.as_str(), key.as_str()),
                )
            },
            |_, _| Ok(()),
        ))
    }

    fn reserve_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        Box::pin(async move {
            let lock_obj = self
                .call(
                    session_id,
                    NotImplementedPolicy::LockUnsupported,
                    true,
                    |py, s| call_opt(s, intern!(py, "acquire_lock"), (session_id.as_str(),)),
                    parse_session_lock,
                )
                .await?;
            Ok(SessionReservation::new(PySessionReservationGuard {
                lock_obj: Some(lock_obj),
                locals_tx: Arc::clone(&self.locals_tx),
                session_id: session_id.clone(),
                released: AtomicBool::new(false),
            }))
        })
    }

    fn is_session_reserved<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(self.call(
            session_id,
            NotImplementedPolicy::LockUnsupported,
            false,
            |py, s| call_opt(s, intern!(py, "is_locked"), (session_id.as_str(),)),
            |_, v| parse_bool(v, "is_locked"),
        ))
    }

    fn store_identity(&self) -> Option<String> {
        self.store_identity.clone()
    }

    fn subagents_store(&self, parent_session_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        Python::try_attach(|py| {
            let store = self.py_store.bind(py);
            let method = intern!(py, "subagents_store");
            if !store.hasattr(method).unwrap_or(false) {
                return None;
            }
            let value = match store.call_method1(method, (parent_session_id.as_str(),)) {
                Ok(val) => val,
                Err(err) => {
                    tracing::warn!(
                        parent_session_id = %parent_session_id,
                        error = %sanitize_py_err(py, &err),
                        "Python subagents_store() raised an exception; disabling subagent persistence"
                    );
                    return None;
                }
            };
            if value.is_none() {
                return None;
            }
            if let Some(native) = try_extract_native_store_object(py, &value) {
                return Some(native);
            }
            match PySessionStoreAdapter::try_new(py, &value, Arc::clone(&self.locals_tx)) {
                Ok(child) => Some(child as Arc<dyn SessionStore>),
                Err(reason) => {
                    tracing::warn!(
                        parent_session_id = %parent_session_id,
                        error = %reason,
                        "Python subagents_store() returned an invalid store; disabling subagent persistence"
                    );
                    None
                }
            }
        })
        .flatten()
    }
}

struct PySessionReservationGuard {
    lock_obj: Option<Py<PyAny>>,
    locals_tx: Arc<watch::Sender<Option<TaskLocals>>>,
    session_id: SessionId,
    released: AtomicBool,
}

impl fmt::Debug for PySessionReservationGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PySessionReservationGuard")
            .field("session_id", &self.session_id)
            .field("released", &self.released.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl SessionReservationGuard for PySessionReservationGuard {
    fn release(mut self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move {
            if self.released.swap(true, Ordering::AcqRel) {
                return;
            }
            let Some(lock_obj) = self.lock_obj.take() else {
                return;
            };
            let outcome = bridge::invoke_py_coro(
                &self.locals_tx,
                false,
                |py| {
                    lock_obj
                        .bind(py)
                        .call_method0(intern!(py, "release"))
                        .map(Bound::unbind)
                        .map_err(|err| {
                            map_py_err_to_store_error(
                                py,
                                &err,
                                &self.session_id,
                                NotImplementedPolicy::Backend,
                            )
                        })
                },
                |_, _| Ok(()),
                |py, err| {
                    map_py_err_to_store_error(
                        py,
                        err,
                        &self.session_id,
                        NotImplementedPolicy::Backend,
                    )
                },
            )
            .await;
            if let Err(err) = outcome {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "failed to release Python session lock"
                );
            }
            let _ = Python::try_attach(|_py| drop(lock_obj));
        })
    }
}

impl Drop for PySessionReservationGuard {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(lock_obj) = self.lock_obj.take() {
            bridge::schedule_drop_release(lock_obj, &self.locals_tx);
        }
    }
}
