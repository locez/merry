//! Cancellable PyO3 coroutine bridge, `TaskLocals` tracking, and GIL-safe drop-release.

use super::{bad, sanitize_py_err};
use merry::SessionStoreError as StoreErr;
use pyo3::{intern, prelude::*, types::PyString};
use pyo3_async_runtimes::TaskLocals;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use tokio::sync::{oneshot, watch};

type PyOutcome = Result<Py<PyAny>, PyErr>;
type Tx = oneshot::Sender<PyOutcome>;
type Rx = oneshot::Receiver<PyOutcome>;
type SharedState = Arc<Mutex<CancelState>>;
type LocalsTx = watch::Sender<Option<TaskLocals>>;
type PyRes<'py> = PyResult<Bound<'py, PyAny>>;
static DROP_TASKS: OnceLock<Mutex<HashMap<usize, Py<PyAny>>>> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn drop_tasks() -> MutexGuard<'static, HashMap<usize, Py<PyAny>>> {
    lock(DROP_TASKS.get_or_init(Default::default))
}
fn py_flag(o: &Bound<'_, PyAny>, n: &Bound<'_, PyString>, d: bool) -> bool {
    o.call_method0(n).and_then(|v| v.extract()).unwrap_or(d)
}
pub(super) fn is_loop_closed(lp: &Bound<'_, PyAny>) -> bool {
    py_flag(lp, intern!(lp.py(), "is_closed"), true)
}

enum CancelState {
    Pending,
    Started(Py<PyAny>),
    Cancelled,
}

/// Acquires live `TaskLocals`, dispatches a Python coroutine cancellably, and parses its result.
pub(super) async fn invoke_py_coro<T>(
    locals_tx: &LocalsTx,
    rel: bool,
    build: impl FnOnce(Python<'_>) -> Result<Py<PyAny>, StoreErr>,
    parse: impl FnOnce(Python<'_>, &Bound<'_, PyAny>) -> Result<T, StoreErr>,
    map_err: impl FnOnce(Python<'_>, &PyErr) -> StoreErr,
) -> Result<T, StoreErr> {
    let mut rx = locals_tx.subscribe();
    let locals = loop {
        if let Some(l) = rx.borrow_and_update().clone() {
            break l;
        }
        let e = |_| bad("event loop unavailable");
        rx.changed().await.map_err(e)?;
    };
    let no_py = || bad("Python interpreter unavailable");
    let fut = Python::try_attach(|py| {
        let lp = locals.event_loop(py);
        if is_loop_closed(&lp) {
            return Err(bad("Python asyncio event loop is closed"));
        }
        let (tx, rx) = oneshot::channel();
        let state = Arc::new(Mutex::new(CancelState::Pending));
        let kind = StartKind::Scheduled(build(py)?, Arc::clone(&state), tx, rel);
        let starter = CoroStarter(locals.clone(), Some(kind));
        let cb = Py::new(py, starter).map_err(|e| bad(sanitize_py_err(py, &e)))?;
        if let Err(err) = lp.call_method1(intern!(py, "call_soon_threadsafe"), (&cb,)) {
            if let Some(StartKind::Scheduled(c, ..)) = cb.borrow_mut(py).1.take() {
                close_if_coro(py, c.bind(py));
            }
            return Err(bad(sanitize_py_err(py, &err)));
        }
        Ok(PyCancellableFuture {
            rx,
            cancel_state: state,
            locals,
            release_if_orphaned: rel,
            completed: false,
        })
    })
    .ok_or_else(no_py)??;
    let e = |_| bad("event loop closed before completion");
    let out = fut.await.map_err(e)?;
    Python::try_attach(|py| match out {
        Ok(val) => parse(py, val.bind(py)),
        Err(err) => Err(map_err(py, &err)),
    })
    .ok_or_else(no_py)?
}
/// Schedules best-effort `lock_obj.release()` from `Drop` via `Python::try_attach`.
pub(super) fn schedule_drop_release(lk: Py<PyAny>, locals_tx: &LocalsTx) {
    let _ = Python::try_attach(|py| {
        if let Some(l) = py.detach(|| locals_tx.borrow().clone()) {
            schedule_drop_with_locals(py, lk, &l);
        }
    });
}
fn schedule_drop_with_locals(py: Python<'_>, lk: Py<PyAny>, locals: &TaskLocals) {
    let lp = locals.event_loop(py);
    if is_loop_closed(&lp) || !py_flag(&lp, intern!(py, "is_running"), false) {
        return;
    }
    let starter = CoroStarter(locals.clone(), Some(StartKind::DropRelease(lk)));
    if let Ok(cb) = Py::new(py, starter) {
        let _ = lp.call_method1(intern!(py, "call_soon_threadsafe"), (cb,));
    }
}
struct PyCancellableFuture {
    rx: Rx,
    cancel_state: SharedState,
    locals: TaskLocals,
    release_if_orphaned: bool,
    completed: bool,
}
impl Future for PyCancellableFuture {
    type Output = Result<PyOutcome, oneshot::error::RecvError>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let r = Pin::new(&mut self.rx).poll(cx);
        self.completed |= r.is_ready();
        r
    }
}
impl Drop for PyCancellableFuture {
    fn drop(&mut self) {
        self.rx.close();
        let task = match std::mem::replace(&mut *lock(&self.cancel_state), CancelState::Cancelled) {
            CancelState::Started(t) => Some(t),
            _ => None,
        };
        if self.completed {
            return;
        }
        let mut orph = None;
        if self.release_if_orphaned {
            orph = self.rx.try_recv().ok().and_then(Result::ok);
        }
        if orph.is_some() || task.is_some() {
            let _ = Python::try_attach(|py| {
                if let Some(lk) = orph {
                    schedule_drop_with_locals(py, lk, &self.locals);
                } else if let Some(t) = &task {
                    let lp = self.locals.event_loop(py);
                    if !is_loop_closed(&lp)
                        && let Ok(c) = t.bind(py).getattr(intern!(py, "cancel"))
                    {
                        let _ = lp.call_method1(intern!(py, "call_soon_threadsafe"), (c,));
                    }
                }
                drop(task);
            });
        }
    }
}
enum StartKind {
    Scheduled(Py<PyAny>, SharedState, Tx, bool),
    DropRelease(Py<PyAny>),
}
#[pyclass]
struct CoroStarter(TaskLocals, Option<StartKind>);
#[pymethods]
impl CoroStarter {
    fn __call__(&mut self, py: Python<'_>) {
        let Some(kind) = self.1.take() else { return };
        let (coro, state, tx, release_if_orphaned) = match kind {
            StartKind::DropRelease(lk) => return spawn_drop_release(py, lk.bind(py), &self.0),
            StartKind::Scheduled(c, s, tx, r) => (c, s, tx, r),
        };
        if py.detach(|| matches!(&*lock(&state), CancelState::Cancelled)) {
            return close_if_coro(py, coro.bind(py));
        }
        let task = match create_task(py, &self.0, coro.bind(py)) {
            Ok(t) => t,
            Err(e) => {
                close_if_coro(py, coro.bind(py));
                let _ = tx.send(Err(e));
                return;
            }
        };
        let cancel = || drop(task.call_method0(intern!(py, "cancel")));
        let kind = TaskDoneKind::Scheduled {
            tx: Some(tx),
            release_if_orphaned,
            locals: self.0.clone(),
        };
        let Ok(cb) = Py::new(py, TaskDone { kind }) else {
            return cancel();
        };
        if let Err(e) = task.call_method1(intern!(py, "add_done_callback"), (&cb,)) {
            cancel();
            if let TaskDoneKind::Scheduled { tx, .. } = &mut cb.borrow_mut(py).kind
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(Err(e));
            }
            return;
        }
        let h = task.clone().unbind();
        if py.detach(|| set_started(&state, h)).is_some() {
            cancel();
        }
    }
}
impl Drop for CoroStarter {
    fn drop(&mut self) {
        if let Some(StartKind::Scheduled(c, ..)) = self.1.take() {
            let _ = Python::try_attach(|py| close_if_coro(py, c.bind(py)));
        }
    }
}
enum TaskDoneKind {
    Scheduled {
        tx: Option<Tx>,
        release_if_orphaned: bool,
        locals: TaskLocals,
    },
    DropRelease,
}
#[pyclass]
struct TaskDone {
    kind: TaskDoneKind,
}
#[pymethods]
impl TaskDone {
    fn __call__(&mut self, py: Python<'_>, task: &Bound<'_, PyAny>) {
        match &mut self.kind {
            TaskDoneKind::Scheduled {
                tx,
                release_if_orphaned: rel,
                locals,
            } => {
                let Some(tx) = tx.take() else { return };
                let r = task.call_method0(intern!(py, "result")).map(Bound::unbind);
                if let Err(Ok(lk)) = tx.send(r)
                    && *rel
                {
                    spawn_drop_release(py, lk.bind(py), locals);
                }
            }
            TaskDoneKind::DropRelease => {
                let key = task.as_ptr() as usize;
                if py.detach(|| drop_tasks().remove(&key)).is_some()
                    && !py_flag(task, intern!(py, "cancelled"), false)
                {
                    let _ = task.call_method0(intern!(py, "exception"));
                }
            }
        }
    }
}
fn set_started(state: &SharedState, h: Py<PyAny>) -> Option<Py<PyAny>> {
    let mut g = lock(state);
    if matches!(&*g, CancelState::Cancelled) {
        return Some(h);
    }
    *g = CancelState::Started(h);
    None
}
fn spawn_drop_release(py: Python<'_>, lk: &Bound<'_, PyAny>, locals: &TaskLocals) {
    if !is_loop_closed(&locals.event_loop(py))
        && let Ok(coro) = lk.call_method0(intern!(py, "release"))
    {
        let Ok(task) = create_task(py, locals, &coro) else {
            return close_if_coro(py, &coro);
        };
        let (key, tref) = (task.as_ptr() as usize, task.clone().unbind());
        py.detach(|| drop_tasks().insert(key, tref));
        let kind = TaskDoneKind::DropRelease;
        let cb = Py::new(py, TaskDone { kind });
        let add = cb.and_then(|c| task.call_method1(intern!(py, "add_done_callback"), (&c,)));
        if add.is_err() {
            drop(py.detach(|| drop_tasks().remove(&key)));
        }
    }
}
fn create_task<'py>(py: Python<'py>, l: &TaskLocals, c: &Bound<'py, PyAny>) -> PyRes<'py> {
    let f = l.event_loop(py).getattr(intern!(py, "create_task"))?;
    let ctx = l.context(py);
    if ctx.is_none() {
        return f.call1((c,));
    }
    let copy = ctx.call_method0(intern!(py, "copy"))?;
    copy.call_method1(intern!(py, "run"), (&f, c))
}
fn close_if_coro(py: Python<'_>, o: &Bound<'_, PyAny>) {
    if let Ok(c) = o.getattr(intern!(py, "close")) {
        let _ = c.is_callable().then(|| c.call0());
    }
}
