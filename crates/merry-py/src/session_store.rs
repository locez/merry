//! Native zero-GIL session stores and Python `SessionStore` adapter/codec.

mod bridge;

use crate::error::{config_message_to_py as cfg_err, session_store_error_to_py as se};
use merry::{
    FileSessionStore, InMemorySessionStore, SessionBlobEntry as BlobEntry,
    SessionBlobKey as BlobKey, SessionBlobPrefix as BlobPrefix, SessionId,
    SessionReservation as Res, SessionReservationGuard, SessionStore,
    SessionStoreError as StoreErr, SessionStoreFuture,
};
use pyo3::types::{PyBool, PyBytes, PyString};
use pyo3::{intern, prelude::*};
use pyo3_async_runtimes::TaskLocals as Locals;
use pyo3_async_runtimes::tokio::{future_into_py, get_current_locals};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

type LocalsTx = Arc<watch::Sender<Option<Locals>>>;
type PyFut<'py> = PyResult<Bound<'py, PyAny>>;
type StoreFut<'a, T = ()> = SessionStoreFuture<'a, Result<T, StoreErr>>;

fn bad(msg: impl Into<String>) -> StoreErr {
    StoreErr::backend(msg)
}
fn py_sid(sid: &str) -> PyResult<SessionId> {
    SessionId::new(sid).map_err(|e| cfg_err(e.to_string()))
}

/// Unified Rust-native session store (`FileSessionStore` / `InMemorySessionStore`).
#[pyclass(name = "NativeSessionStore")]
pub(crate) struct PyNativeSessionStore(Arc<dyn SessionStore>, Option<String>);
#[pymethods]
impl PyNativeSessionStore {
    #[staticmethod]
    fn file(path: String) -> PyResult<Self> {
        validate_path(&path)?;
        Ok(Self(Arc::new(FileSessionStore::new(&path)), Some(path)))
    }
    #[staticmethod]
    fn memory() -> Self {
        Self(Arc::new(InMemorySessionStore::new()), None)
    }
    fn path(&self) -> Option<String> {
        self.1.clone()
    }
    fn contains_session<'py>(&self, py: Python<'py>, session_id: &str) -> PyFut<'py> {
        let (s, id) = (Arc::clone(&self.0), py_sid(session_id)?);
        future_into_py(py, async move { s.contains_session(&id).await.map_err(se) })
    }
    fn delete_session<'py>(&self, py: Python<'py>, session_id: &str) -> PyFut<'py> {
        let (s, id) = (Arc::clone(&self.0), py_sid(session_id)?);
        future_into_py(py, async move { s.delete_session(&id).await.map_err(se) })
    }
    fn is_locked<'py>(&self, py: Python<'py>, session_id: &str) -> PyFut<'py> {
        let (s, id) = (Arc::clone(&self.0), py_sid(session_id)?);
        future_into_py(
            py,
            async move { s.is_session_reserved(&id).await.map_err(se) },
        )
    }
}

/// Configured session store tracked across `PyAgentBuilder`, `PyAgent`, and `PyAgentRun`.
#[derive(Clone)]
pub(crate) struct ConfiguredStore(Arc<dyn SessionStore>, Option<(Arc<Py<PyAny>>, LocalsTx)>);
impl ConfiguredStore {
    pub(crate) fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.0)
    }
    pub(crate) fn set_locals(&self, py: Python<'_>, locals: Locals) {
        if let Some((_, tx)) = &self.1 {
            drop(py.detach(|| tx.send_replace(Some(locals))));
        }
    }
    pub(crate) fn clear_locals(&self) {
        if let Some((_, tx)) = &self.1 {
            let _ = tx.send_replace(None);
        }
    }
}
pub(crate) fn refresh(py: Python<'_>, s: Option<&ConfiguredStore>, off: bool) -> PyResult<Locals> {
    let locals = get_current_locals(py)?;
    if !off && let Some(s) = s {
        s.set_locals(py, locals.clone());
    }
    Ok(locals)
}
pub(crate) fn sync_refresh(py: Python<'_>, st: Option<&ConfiguredStore>, closed: bool) {
    if let Some((_, tx)) = st.filter(|_| !closed).and_then(|s| s.1.as_ref()) {
        if let Ok(locals) = get_current_locals(py) {
            drop(py.detach(|| tx.send_replace(Some(locals))));
        } else if let Some(l) = py.detach(|| tx.borrow().clone()) {
            let gone = bridge::is_loop_closed(&l.event_loop(py));
            drop(l);
            if gone {
                drop(py.detach(|| tx.send_replace(None)));
            }
        }
    }
}
pub(crate) struct TempLocalsGuard(LocalsTx);
impl Drop for TempLocalsGuard {
    fn drop(&mut self) {
        let _ = self.0.send_replace(None);
    }
}
pub(crate) fn resolve_store(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    existing: Option<&ConfiguredStore>,
    initial: Option<&Locals>,
) -> PyResult<(ConfiguredStore, Option<TempLocalsGuard>)> {
    if let Ok(s) = obj.cast::<PyString>() {
        let p = s.to_str().map_err(|_| cfg_err("path must be UTF-8"))?;
        validate_path(p)?;
        let fs: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(p));
        return Ok((ConfiguredStore(fs, None), None));
    }
    if let Some(store) = extract_native_obj(py, obj) {
        return Ok((ConfiguredStore(store, None), None));
    }
    if let Some(ex) = existing.filter(|e| e.1.as_ref().is_some_and(|(o, _)| obj.is(o.bind(py)))) {
        return Ok((ex.clone(), None));
    }
    let tx = Arc::new(watch::Sender::new(initial.cloned()));
    let adapter = PySessionStoreAdapter::try_new(py, obj, Arc::clone(&tx)).map_err(cfg_err)?;
    let custom = (Arc::new(obj.clone().unbind()), Arc::clone(&tx));
    let cfg = ConfiguredStore(adapter as Arc<dyn SessionStore>, Some(custom));
    Ok((cfg, initial.is_some().then_some(TempLocalsGuard(tx))))
}
fn native_ref(o: &Bound<'_, PyAny>) -> Option<Arc<dyn SessionStore>> {
    let n = o.extract::<PyRef<'_, PyNativeSessionStore>>().ok()?;
    Some(Arc::clone(&n.0))
}
fn extract_native_obj(py: Python<'_>, obj: &Bound<'_, PyAny>) -> Option<Arc<dyn SessionStore>> {
    if let Some(s) = native_ref(obj) {
        return Some(s);
    }
    for c in ["FileSessionStore", "InMemorySessionStore"] {
        if lookup_class(py, "merry._session_store", c)
            .is_some_and(|cls| obj.is_instance(&cls).unwrap_or(false))
        {
            return py_attr(obj, intern!(py, "_native")).and_then(|i| native_ref(&i));
        }
    }
    None
}
fn validate_path(path: &str) -> PyResult<()> {
    if path.trim().is_empty() || path.contains('\0') {
        return Err(cfg_err("path must not be blank or contain NUL"));
    }
    Ok(())
}

struct PySessionStoreAdapter {
    py_store: Py<PyAny>,
    locals_tx: LocalsTx,
    supports_blobs: bool,
    has_contains_session: bool,
    store_identity: Option<String>,
}
impl fmt::Debug for PySessionStoreAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PySessionStoreAdapter")
    }
}
impl PySessionStoreAdapter {
    fn try_new(py: Python<'_>, obj: &Bound<'_, PyAny>, tx: LocalsTx) -> Result<Arc<Self>, String> {
        for m in "read_journal append_journal replace_journal delete_session".split(' ') {
            if !has_callable(obj, m) {
                return Err(format!("session store must implement callable '{m}'"));
            }
        }
        let call0 = |n| {
            obj.call_method0(n)
                .map_err(|e| format!("{n}(): {}", sanitize_py_err(py, &e)))
        };
        let sb = call0(intern!(py, "supports_blobs"))?;
        let supports_blobs = py_bool(&sb).ok_or("supports_blobs() must return bool")?;
        let id_v = call0(intern!(py, "store_identity"))?;
        let ok = |s: &String| !s.trim().is_empty() && !s.chars().any(char::is_control);
        let msg = "store_identity() must return None or a non-blank str without control chars";
        let store_identity = (!id_v.is_none())
            .then(|| py_str_exact(&id_v).filter(ok).ok_or(msg))
            .transpose()?;
        let has_contains_session = has_callable(obj, "contains_session");
        Ok(Arc::new(Self {
            py_store: obj.clone().unbind(),
            locals_tx: tx,
            supports_blobs,
            has_contains_session,
            store_identity,
        }))
    }
    async fn call<T>(
        &self,
        sid: &SessionId,
        m: &'static str,
        pol: Policy,
        rel: bool,
        inv: impl FnOnce(Python<'_>, &Bound<'_, PyAny>, &Bound<'_, PyString>) -> PyResult<Py<PyAny>>,
        parse: impl FnOnce(Python<'_>, &Bound<'_, PyAny>) -> Result<T, StoreErr>,
    ) -> Result<T, StoreErr> {
        bridge::invoke_py_coro(
            &self.locals_tx,
            rel,
            |py| {
                let (s, n) = (self.py_store.bind(py), PyString::intern(py, m));
                let map = |e: PyErr| map_py_err(py, &e, sid, pol);
                if !matches!(pol, Policy::Backend) && !s.hasattr(&n).map_err(map)? {
                    return Err(pol.missing());
                }
                inv(py, s, &n).map_err(map)
            },
            parse,
            |py, err| map_py_err(py, err, sid, pol),
        )
        .await
    }
}

macro_rules! fwd {
    ($f:ident($($a:ident: $t:ty),*) -> $r:ty; $m:literal, $p:expr, |$py:pat_param| ($($x:expr),*), $parse:expr) => {
        fn $f<'a>(&'a self, id: &'a SessionId $(, $a: $t)*) -> StoreFut<'a, $r> {
            Box::pin(self.call(id, $m, $p, false, |$py, s, n| Ok(s.call_method1(n, (id.as_str(), $($x),*))?.unbind()), $parse))
        }
    };
    (@id $self:ident, $id:ident; $m:literal, $p:expr, $rel:expr, $parse:expr) => {
        Box::pin($self.call($id, $m, $p, $rel, |_, s, n| Ok(s.call_method1(n, ($id.as_str(),))?.unbind()), $parse))
    };
}
impl SessionStore for PySessionStoreAdapter {
    fwd!(read_journal() -> Option<Vec<u8>>; "read_journal", Policy::Backend, |_| (), |_, v| parse_bytes(v, "read_journal"));
    fwd!(append_journal(h: &'a [u8], c: &'a [u8]) -> (); "append_journal", Policy::Backend, |py| (PyBytes::new(py, h), PyBytes::new(py, c)), |_, _| Ok(()));
    fwd!(replace_journal(d: &'a [u8]) -> (); "replace_journal", Policy::Backend, |py| (PyBytes::new(py, d)), |_, _| Ok(()));
    fwd!(delete_session() -> (); "delete_session", Policy::Backend, |_| (), |_, _| Ok(()));
    fwd!(put_blob(k: &'a BlobKey, d: &'a [u8]) -> (); "put_blob", Policy::Unsupported("put_blob"), |py| (k.as_str(), PyBytes::new(py, d)), |_, _| Ok(()));
    fwd!(get_blob(k: &'a BlobKey) -> Option<Vec<u8>>; "get_blob", Policy::Unsupported("get_blob"), |_| (k.as_str()), |_, v| parse_bytes(v, "get_blob"));
    fwd!(list_blobs(p: &'a BlobPrefix) -> Vec<BlobEntry>; "list_blobs", Policy::Unsupported("list_blobs"), |_| (p.as_str()), parse_blobs);
    fwd!(delete_blob(k: &'a BlobKey) -> (); "delete_blob", Policy::Unsupported("delete_blob"), |_| (k.as_str()), |_, _| Ok(()));
    fwd!(is_session_reserved() -> bool; "is_locked", Policy::Lock, |_| (), |_, v| parse_bool(v, "is_locked"));
    fn contains_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, bool> {
        if !self.has_contains_session {
            return Box::pin(async move { Ok(self.read_journal(id).await?.is_some()) });
        }
        fwd!(@id self, id; "contains_session", Policy::Backend, false, |_, v| parse_bool(v, "contains_session"))
    }
    fn supports_blobs(&self) -> bool {
        self.supports_blobs
    }
    fn reserve_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, Res> {
        fwd!(@id self, id; "acquire_lock", Policy::Lock, true, |_, v| parse_lock(&self.locals_tx, id, v))
    }
    fn store_identity(&self) -> Option<String> {
        self.store_identity.clone()
    }
    fn subagents_store(&self, pid: &SessionId) -> Option<Arc<dyn SessionStore>> {
        Python::try_attach(|py| {
            let (s, m) = (self.py_store.bind(py), intern!(py, "subagents_store"));
            if !s.hasattr(m).unwrap_or(false) {
                return None;
            }
            let val = s
                .call_method1(m, (pid.as_str(),))
                .map_err(|e| tracing::warn!(parent_session_id = %pid, error = %sanitize_py_err(py, &e), "subagents_store() failed"))
                .ok()
                .filter(|v| !v.is_none())?;
            if let Some(native) = extract_native_obj(py, &val) {
                return Some(native);
            }
            Self::try_new(py, &val, Arc::clone(&self.locals_tx))
                .map(|c| c as Arc<dyn SessionStore>)
                .map_err(|r| tracing::warn!(parent_session_id = %pid, error = %r, "subagents_store() invalid"))
                .ok()
        })
        .flatten()
    }
}

struct PyLockGuard {
    lock_obj: Option<Py<PyAny>>,
    locals_tx: LocalsTx,
    session_id: SessionId,
    released: AtomicBool,
}
impl fmt::Debug for PyLockGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PyLockGuard({})", self.session_id)
    }
}
impl SessionReservationGuard for PyLockGuard {
    fn release(mut self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move {
            if !self.released.swap(true, Ordering::AcqRel)
                && let Some(lk) = self.lock_obj.take()
            {
                let (sid, tx) = (&self.session_id, &self.locals_tx);
                let map = |py: Python<'_>, e: &PyErr| map_py_err(py, e, sid, Policy::Backend);
                let build = |py: Python<'_>| {
                    let r = lk.bind(py).call_method0(intern!(py, "release"));
                    r.map(Bound::unbind).map_err(|e| map(py, &e))
                };
                let res = bridge::invoke_py_coro(tx, false, build, |_, _| Ok(()), map).await;
                if let Err(err) = res {
                    tracing::warn!(session_id = %sid, error = %err, "failed to release Python lock");
                }
                let _ = Python::try_attach(|_| drop(lk));
            }
        })
    }
}
impl Drop for PyLockGuard {
    fn drop(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel)
            && let Some(lk) = self.lock_obj.take()
        {
            bridge::schedule_drop_release(lk, &self.locals_tx);
        }
    }
}

#[derive(Clone, Copy)]
enum Policy {
    Backend,
    Lock,
    Unsupported(&'static str),
}
impl Policy {
    fn missing(self) -> StoreErr {
        match self {
            Self::Lock => StoreErr::LockUnsupported,
            Self::Unsupported(operation) => StoreErr::Unsupported { operation },
            Self::Backend => bad("custom session store method is not implemented"),
        }
    }
}
fn parse_lock(tx: &LocalsTx, id: &SessionId, v: &Bound<'_, PyAny>) -> Result<Res, StoreErr> {
    if v.is_none() || !has_callable(v, "release") {
        let m = "acquire_lock() must return a SessionLock with callable release()";
        return Err(bad(m));
    }
    Ok(Res::new(PyLockGuard {
        lock_obj: Some(v.clone().unbind()),
        locals_tx: Arc::clone(tx),
        session_id: id.clone(),
        released: AtomicBool::new(false),
    }))
}
fn py_attr<'py>(o: &Bound<'py, PyAny>, n: &Bound<'py, PyString>) -> Option<Bound<'py, PyAny>> {
    o.getattr(n).ok()
}
fn has_callable(o: &Bound<'_, PyAny>, m: &str) -> bool {
    o.getattr(m).is_ok_and(|a| a.is_callable())
}
fn py_bool(v: &Bound<'_, PyAny>) -> Option<bool> {
    v.cast::<PyBool>().ok().map(|b| b.is_true())
}
fn parse_bool(val: &Bound<'_, PyAny>, m: &str) -> Result<bool, StoreErr> {
    py_bool(val).ok_or_else(|| bad(format!("{m}() must return bool")))
}
fn parse_bytes(val: &Bound<'_, PyAny>, m: &str) -> Result<Option<Vec<u8>>, StoreErr> {
    if val.is_none() {
        return Ok(None);
    }
    let e = |_| bad(format!("{m}() must return bytes or None"));
    Ok(Some(val.cast::<PyBytes>().map_err(e)?.as_bytes().to_vec()))
}
fn parse_blobs(py: Python<'_>, val: &Bound<'_, PyAny>) -> Result<Vec<BlobEntry>, StoreErr> {
    let e = |m: &str| bad(format!("list_blobs() {m}"));
    let bad_ty = val.is_instance_of::<PyString>()
        || val.is_instance_of::<PyBytes>()
        || val.is_instance_of::<pyo3::types::PyByteArray>();
    let iter = (!bad_ty).then(|| val.try_iter().ok()).flatten();
    let iter = iter.ok_or_else(|| e("must return an iterable of SessionBlobEntry"))?;
    iter.map(|item| {
        let it = item.map_err(|x| bad(format!("list_blobs(): {}", sanitize_py_err(py, &x))))?;
        let k = py_attr(&it, intern!(py, "key")).and_then(|x| py_str_exact(&x));
        let ks = k.ok_or_else(|| e("item.key must be UTF-8 str"))?;
        let ke = |x| bad(format!("list_blobs() invalid blob key: {x}"));
        let key = BlobKey::new(ks).map_err(ke)?;
        let sz = py_attr(&it, intern!(py, "size_bytes")).filter(|s| !s.is_instance_of::<PyBool>());
        let sz = sz.and_then(|s| s.extract::<u64>().ok());
        let size_bytes = sz.ok_or_else(|| e("item.size_bytes must be non-negative int"))?;
        Ok(BlobEntry { key, size_bytes })
    })
    .collect()
}
fn map_py_err(py: Python<'_>, err: &PyErr, sid: &SessionId, policy: Policy) -> StoreErr {
    let is_cls = |m, n| lookup_class(py, m, n).is_some_and(|c| err.is_instance(py, &c));
    if is_cls("merry._errors", "MerrySessionLockedError") {
        let session_id = sid.clone();
        return StoreErr::SessionAlreadyReserved { session_id };
    }
    if err.is_instance_of::<pyo3::exceptions::PyNotImplementedError>(py) {
        if matches!(policy, Policy::Backend) {
            return bad(sanitize_py_err(py, err));
        }
        return policy.missing();
    }
    if is_cls("merry._session_store", "SessionStoreBackendError") {
        let v = err.value(py);
        let r = py_attr(v, intern!(py, "retryable")).and_then(|x| py_bool(&x));
        let m = py_attr(v, intern!(py, "message")).and_then(|x| py_str_exact(&x));
        let raw = m.or_else(|| py_to_str(v)).unwrap_or_default();
        let message = sanitize_msg(&raw, "Python session store backend error");
        let retryable = r.unwrap_or(false);
        return StoreErr::Backend {
            message,
            retryable,
            source: None,
        };
    }
    bad(sanitize_py_err(py, err))
}
fn lookup_class<'py>(py: Python<'py>, module: &str, name: &str) -> Option<Bound<'py, PyAny>> {
    let sys = py.import(intern!(py, "sys")).ok()?;
    let mods = sys.getattr(intern!(py, "modules")).ok()?;
    mods.get_item(module).ok()?.getattr(name).ok()
}
fn py_str_exact(obj: &Bound<'_, PyAny>) -> Option<String> {
    obj.cast::<PyString>()
        .ok()?
        .to_str()
        .ok()
        .map(str::to_owned)
}
fn py_to_str(obj: &Bound<'_, PyAny>) -> Option<String> {
    obj.str().ok()?.to_str().ok().map(str::to_owned)
}
fn sanitize_py_err(py: Python<'_>, err: &PyErr) -> String {
    let ty_obj = err.get_type(py).name().ok();
    let ty = ty_obj
        .as_ref()
        .and_then(|s| s.to_str().ok())
        .unwrap_or("PythonError");
    let raw = match py_to_str(err.value(py)).filter(|d| !d.trim().is_empty()) {
        Some(d) => format!("{ty}: {d}"),
        None => ty.to_owned(),
    };
    sanitize_msg(&raw, "Python session store operation failed")
}
fn sanitize_msg(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if !ch.is_control() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        if out.len() >= 512 && out.chars().count() >= 512 {
            break;
        }
    }
    let t = out.trim();
    if t.is_empty() { fallback } else { t }.to_owned()
}
