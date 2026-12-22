//! Cancellable PyO3 coroutine scheduling, `TaskLocals` acquisition, and safe drop-release.
//!
//! Never holds the GIL across `.await`, `watch::Receiver`, or Rust mutex locks.
//! Uses pure typed `#[pyclass]` callbacks (no `eval` / `PyModule::from_code`).

use merry::SessionStoreError;
use pyo3::{intern, prelude::*};
use pyo3_async_runtimes::TaskLocals;
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::{oneshot, watch};

static NEXT_DROP_TASK_ID: AtomicU64 = AtomicU64::new(1);
static PENDING_DROP_RELEASE_TASKS: OnceLock<Mutex<HashMap<u64, Py<PyAny>>>> = OnceLock::new();

fn drop_release_tasks() -> &'static Mutex<HashMap<u64, Py<PyAny>>> {
    PENDING_DROP_RELEASE_TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remove_drop_task(py: Python<'_>, task_id: u64) {
    let removed = py.detach(|| {
        drop_release_tasks()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&task_id)
    });
    drop(removed);
}

enum CancelState {
    Pending,
    Started(Py<PyAny>),
    CancelledBeforeStart,
}

/// Acquires live `TaskLocals`, dispatches a Python coroutine cancellably, and parses its result.
pub(super) async fn invoke_py_coro<T, F, P, E>(
    locals_tx: &watch::Sender<Option<TaskLocals>>,
    release_if_orphaned: bool,
    build_coro: F,
    parse_result: P,
    map_err: E,
) -> Result<T, SessionStoreError>
where
    F: FnOnce(Python<'_>) -> Result<Py<PyAny>, SessionStoreError>,
    P: FnOnce(Python<'_>, &Bound<'_, PyAny>) -> Result<T, SessionStoreError>,
    E: FnOnce(Python<'_>, &PyErr) -> SessionStoreError,
{
    let locals = acquire_locals(locals_tx).await?;
    let future = Python::try_attach(|py| {
        if is_loop_closed(&locals.event_loop(py)) {
            return Err(SessionStoreError::backend(
                "Python asyncio event loop is closed",
            ));
        }
        let coro = build_coro(py)?;
        schedule_coro(py, &locals, coro, release_if_orphaned)
    })
    .ok_or_else(|| SessionStoreError::backend("Python interpreter is unavailable"))??;

    let outcome = future.await.map_err(|_| {
        SessionStoreError::backend(
            "Python asyncio event loop closed before session store operation completed",
        )
    })?;

    Python::try_attach(|py| match outcome {
        Ok(value) => {
            let parsed = parse_result(py, value.bind(py));
            drop(value);
            parsed
        }
        Err(err) => Err(map_err(py, &err)),
    })
    .ok_or_else(|| SessionStoreError::backend("Python interpreter is unavailable"))?
}

fn schedule_drop_release_with_locals(py: Python<'_>, lock_obj: Py<PyAny>, locals: &TaskLocals) {
    let event_loop = locals.event_loop(py);
    if !is_loop_closed(&event_loop) && is_loop_running(&event_loop) {
        let cb = DropReleaseCallback {
            lock_obj: Some(lock_obj),
            event_loop: event_loop.clone().unbind(),
            context: locals.context(py).unbind(),
        };
        if let Ok(cb) = Py::new(py, cb) {
            let _ = event_loop.call_method1(intern!(py, "call_soon_threadsafe"), (cb,));
        }
    } else {
        drop(lock_obj);
    }
}

/// Schedules best-effort `lock_obj.release()` from `Drop` via `Python::try_attach`.
pub(super) fn schedule_drop_release(
    lock_obj: Py<PyAny>,
    locals_tx: &watch::Sender<Option<TaskLocals>>,
) {
    let _ = Python::try_attach(|py| {
        let locals = py.detach(|| locals_tx.borrow().clone());
        if let Some(locals) = locals {
            schedule_drop_release_with_locals(py, lock_obj, &locals);
        } else {
            drop(lock_obj);
        }
    });
}

pub(crate) fn is_loop_closed(event_loop: &Bound<'_, PyAny>) -> bool {
    event_loop
        .call_method0(intern!(event_loop.py(), "is_closed"))
        .and_then(|v| v.extract::<bool>())
        .unwrap_or(true)
}

fn is_loop_running(event_loop: &Bound<'_, PyAny>) -> bool {
    event_loop
        .call_method0(intern!(event_loop.py(), "is_running"))
        .and_then(|v| v.extract::<bool>())
        .unwrap_or(false)
}

async fn acquire_locals(
    locals_tx: &watch::Sender<Option<TaskLocals>>,
) -> Result<TaskLocals, SessionStoreError> {
    let mut rx = locals_tx.subscribe();
    if let Some(locals) = rx.borrow_and_update().clone() {
        return Ok(locals);
    }
    loop {
        rx.changed()
            .await
            .map_err(|_| SessionStoreError::backend("Python asyncio event loop is unavailable"))?;
        if let Some(locals) = rx.borrow_and_update().clone() {
            return Ok(locals);
        }
    }
}

fn schedule_coro(
    py: Python<'_>,
    locals: &TaskLocals,
    coro: Py<PyAny>,
    release_if_orphaned: bool,
) -> Result<PyCancellableFuture, SessionStoreError> {
    let (tx, rx) = oneshot::channel();
    let cancel_state = Arc::new(Mutex::new(CancelState::Pending));
    let event_loop = locals.event_loop(py);
    let cb = Py::new(
        py,
        ScheduleCoroutineCallback {
            coro: Some(coro),
            event_loop: event_loop.clone().unbind(),
            context: locals.context(py).unbind(),
            cancel_state: Arc::clone(&cancel_state),
            tx: Some(tx),
            release_if_orphaned,
        },
    )
    .map_err(|err| SessionStoreError::backend(super::codec::sanitize_py_err(py, &err)))?;

    if let Err(err) = event_loop.call_method1(intern!(py, "call_soon_threadsafe"), (&cb,)) {
        if let Some(coro) = cb.borrow_mut(py).coro.take() {
            close_if_coroutine(py, coro.bind(py));
            drop(coro);
        }
        return Err(SessionStoreError::backend(super::codec::sanitize_py_err(
            py, &err,
        )));
    }
    Ok(PyCancellableFuture {
        rx,
        cancel_state,
        locals: locals.clone(),
        release_if_orphaned,
        completed: false,
    })
}

struct PyCancellableFuture {
    rx: oneshot::Receiver<Result<Py<PyAny>, PyErr>>,
    cancel_state: Arc<Mutex<CancelState>>,
    locals: TaskLocals,
    release_if_orphaned: bool,
    completed: bool,
}

impl Future for PyCancellableFuture {
    type Output = Result<Result<Py<PyAny>, PyErr>, oneshot::error::RecvError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.rx).poll(cx) {
            Poll::Ready(result) => {
                self.completed = true;
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for PyCancellableFuture {
    fn drop(&mut self) {
        self.rx.close();
        let task_to_cancel = {
            let mut guard = self
                .cancel_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match std::mem::replace(&mut *guard, CancelState::CancelledBeforeStart) {
                CancelState::Started(task) => Some(task),
                CancelState::Pending | CancelState::CancelledBeforeStart => None,
            }
        };
        if self.completed {
            return;
        }
        if self.release_if_orphaned
            && let Ok(Ok(orphaned)) = self.rx.try_recv()
        {
            let _ = Python::try_attach(|py| {
                schedule_drop_release_with_locals(py, orphaned, &self.locals);
                drop(task_to_cancel);
            });
            return;
        }
        if let Some(task) = task_to_cancel {
            let _ = Python::try_attach(|py| {
                let event_loop = self.locals.event_loop(py);
                if !is_loop_closed(&event_loop)
                    && let Ok(cancel_fn) = task.bind(py).getattr(intern!(py, "cancel"))
                {
                    let _ =
                        event_loop.call_method1(intern!(py, "call_soon_threadsafe"), (cancel_fn,));
                }
                drop(task);
            });
        }
    }
}

#[pyclass]
struct ScheduleCoroutineCallback {
    coro: Option<Py<PyAny>>,
    event_loop: Py<PyAny>,
    context: Py<PyAny>,
    cancel_state: Arc<Mutex<CancelState>>,
    tx: Option<oneshot::Sender<Result<Py<PyAny>, PyErr>>>,
    release_if_orphaned: bool,
}

#[pymethods]
impl ScheduleCoroutineCallback {
    fn __call__(&mut self, py: Python<'_>) -> PyResult<()> {
        let Some(coro) = self.coro.take() else {
            return Ok(());
        };
        let Some(tx) = self.tx.take() else {
            close_if_coroutine(py, coro.bind(py));
            return Ok(());
        };
        let cancelled = py.detach(|| {
            matches!(
                &*self
                    .cancel_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
                CancelState::CancelledBeforeStart
            )
        });
        if cancelled {
            close_if_coroutine(py, coro.bind(py));
            return Ok(());
        }

        let task = match create_task_in_context(
            py,
            self.event_loop.bind(py),
            self.context.bind(py),
            coro.bind(py),
        ) {
            Ok(task) => task,
            Err(err) => {
                close_if_coroutine(py, coro.bind(py));
                let _ = tx.send(Err(err));
                return Ok(());
            }
        };

        let done_cb = match Py::new(
            py,
            TaskDoneCallback {
                tx: None,
                release_if_orphaned: self.release_if_orphaned,
                event_loop: self.event_loop.clone_ref(py),
                context: self.context.clone_ref(py),
            },
        ) {
            Ok(done_cb) => done_cb,
            Err(err) => {
                let _ = task.call_method0(intern!(py, "cancel"));
                let _ = tx.send(Err(err));
                return Ok(());
            }
        };
        done_cb.borrow_mut(py).tx = Some(tx);
        if let Err(err) = task.call_method1(intern!(py, "add_done_callback"), (&done_cb,)) {
            let _ = task.call_method0(intern!(py, "cancel"));
            if let Some(tx) = done_cb.borrow_mut(py).tx.take() {
                let _ = tx.send(Err(err));
            }
            return Ok(());
        }

        let task_handle = task.clone().unbind();
        let rejected = py.detach(|| {
            let mut guard = self
                .cancel_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match &*guard {
                CancelState::CancelledBeforeStart => Some(task_handle),
                CancelState::Pending | CancelState::Started(_) => {
                    *guard = CancelState::Started(task_handle);
                    None
                }
            }
        });
        if let Some(handle) = rejected {
            drop(handle);
            let _ = task.call_method0(intern!(py, "cancel"));
        }
        Ok(())
    }
}

impl Drop for ScheduleCoroutineCallback {
    fn drop(&mut self) {
        if let Some(coro) = self.coro.take() {
            let _ = Python::try_attach(|py| {
                close_if_coroutine(py, coro.bind(py));
                drop(coro);
            });
        }
    }
}

#[pyclass]
struct TaskDoneCallback {
    tx: Option<oneshot::Sender<Result<Py<PyAny>, PyErr>>>,
    release_if_orphaned: bool,
    event_loop: Py<PyAny>,
    context: Py<PyAny>,
}

#[pymethods]
impl TaskDoneCallback {
    fn __call__(&mut self, py: Python<'_>, task: &Bound<'_, PyAny>) -> PyResult<()> {
        let result = task.call_method0(intern!(py, "result")).map(Bound::unbind);
        if let Some(tx) = self.tx.take()
            && let Err(Ok(orphaned)) = tx.send(result)
            && self.release_if_orphaned
        {
            spawn_drop_release(
                py,
                orphaned.bind(py),
                self.event_loop.bind(py),
                self.context.bind(py),
            );
        }
        Ok(())
    }
}

#[pyclass]
struct DropReleaseCallback {
    lock_obj: Option<Py<PyAny>>,
    event_loop: Py<PyAny>,
    context: Py<PyAny>,
}

#[pymethods]
impl DropReleaseCallback {
    fn __call__(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(lock_obj) = self.lock_obj.take() {
            spawn_drop_release(
                py,
                lock_obj.bind(py),
                self.event_loop.bind(py),
                self.context.bind(py),
            );
        }
        Ok(())
    }
}

#[pyclass]
struct DropReleaseDoneCallback {
    task_id: u64,
}

#[pymethods]
impl DropReleaseDoneCallback {
    fn __call__(&self, py: Python<'_>, task: &Bound<'_, PyAny>) -> PyResult<()> {
        remove_drop_task(py, self.task_id);
        let cancelled = task
            .call_method0(intern!(py, "cancelled"))
            .and_then(|v| v.extract::<bool>())
            .unwrap_or(false);
        if !cancelled {
            let _ = task.call_method0(intern!(py, "exception"));
        }
        Ok(())
    }
}

fn spawn_drop_release(
    py: Python<'_>,
    lock_obj: &Bound<'_, PyAny>,
    event_loop: &Bound<'_, PyAny>,
    context: &Bound<'_, PyAny>,
) {
    if is_loop_closed(event_loop) {
        return;
    }
    let Ok(coro) = lock_obj.call_method0(intern!(py, "release")) else {
        return;
    };
    let task = match create_task_in_context(py, event_loop, context, &coro) {
        Ok(task) => task,
        Err(_) => {
            close_if_coroutine(py, &coro);
            return;
        }
    };
    let task_id = NEXT_DROP_TASK_ID.fetch_add(1, Ordering::Relaxed);
    let task_ref = task.clone().unbind();
    py.detach(|| {
        drop_release_tasks()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(task_id, task_ref);
    });
    let added = Py::new(py, DropReleaseDoneCallback { task_id }).and_then(|cb| {
        task.call_method1(intern!(py, "add_done_callback"), (&cb,))
            .map(|_| ())
    });
    if added.is_err() {
        remove_drop_task(py, task_id);
    }
}

fn create_task_in_context<'py>(
    py: Python<'py>,
    event_loop: &Bound<'py, PyAny>,
    context: &Bound<'py, PyAny>,
    coro: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let create_task = event_loop.getattr(intern!(py, "create_task"))?;
    if context.is_none() {
        create_task.call1((coro,))
    } else {
        let copied = context.call_method0(intern!(py, "copy"))?;
        copied.call_method1(intern!(py, "run"), (&create_task, coro))
    }
}

fn close_if_coroutine(py: Python<'_>, obj: &Bound<'_, PyAny>) {
    if let Ok(close) = obj.getattr(intern!(py, "close"))
        && close.is_callable()
    {
        let _ = close.call0();
    }
}
