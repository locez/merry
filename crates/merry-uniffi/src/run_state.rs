//! Single-consumer async lease guard shared by `MerryAgentRun` and `MerryInteractiveRun`.
//!
//! Ensures at most one async stream operation holds mutable access to the
//! underlying owned run/stream at a time without ever holding a `std::sync::Mutex`
//! guard across `.await`, while allowing cooperative `cancel`/`close` to wait
//! for the active lease to restore.

use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub(crate) struct ExclusiveState<T> {
    label: &'static str,
    inner: Mutex<Option<T>>,
    changed: Notify,
}

impl<T> ExclusiveState<T> {
    pub(crate) fn new(label: &'static str, value: T) -> Self {
        Self {
            label,
            inner: Mutex::new(Some(value)),
            changed: Notify::new(),
        }
    }
}

pub(crate) struct StateLease<T> {
    state: Arc<ExclusiveState<T>>,
    value: Option<T>,
}

impl<T> StateLease<T> {
    pub(crate) fn try_take(state: Arc<ExclusiveState<T>>) -> Result<Self, String> {
        let value = state
            .inner
            .lock()
            .map_err(|_| format!("{} state is poisoned", state.label))?
            .take()
            .ok_or_else(|| format!("{} operation is already in progress", state.label))?;
        Ok(Self {
            state,
            value: Some(value),
        })
    }

    pub(crate) async fn wait_take(state: Arc<ExclusiveState<T>>) -> Result<Self, String> {
        let value = loop {
            let notified = state.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let taken = state
                .inner
                .lock()
                .map_err(|_| format!("{} state is poisoned", state.label))?
                .take();
            if let Some(value) = taken {
                break value;
            }
            notified.await;
        };
        Ok(Self {
            state,
            value: Some(value),
        })
    }

    pub(crate) fn value_mut(&mut self) -> Result<&mut T, String> {
        self.value
            .as_mut()
            .ok_or_else(|| format!("{} lease has already been restored", self.state.label))
    }

    pub(crate) fn restore(mut self) -> Result<(), String> {
        let Some(value) = self.value.take() else {
            return Ok(());
        };
        restore_value(&self.state, value)
    }
}

impl<T> Drop for StateLease<T> {
    fn drop(&mut self) {
        let Some(value) = self.value.take() else {
            return;
        };
        let _ = restore_value(&self.state, value);
    }
}

fn restore_value<T>(state: &ExclusiveState<T>, value: T) -> Result<(), String> {
    let mut guard = state
        .inner
        .lock()
        .map_err(|_| format!("{} state is poisoned", state.label))?;
    if guard.is_some() {
        return Err(format!("{} state was restored more than once", state.label));
    }
    *guard = Some(value);
    state.changed.notify_waiters();
    Ok(())
}
