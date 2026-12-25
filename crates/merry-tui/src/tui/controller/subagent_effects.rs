//! Subagent effect dispatch separated from `controller/effects.rs`.
//!
//! Uses `CodingSessionHandle`'s recursive descendant facade APIs
//! (`subagent_tree_snapshot`, `inspect_subagent_descendant`,
//! `send_subagent_descendant_message`, `cancel_subagent_descendant`) and
//! guarantees stale live event streams are always cleared before rebinding.

use crate::tui::{
    runtime::TuiRuntimeSession,
    state::{TimelineItem, TuiState},
};

pub(in crate::tui) type SubagentLiveStream = (
    String,
    tokio::sync::broadcast::Receiver<merry::events::RuntimeEvent>,
);

pub(super) async fn dispatch_show_tasks(session: &TuiRuntimeSession, state: &mut TuiState) {
    let processes = session.handle().background_processes();
    state.sync_background_processes(processes.clone());
    let subagents = session.handle().subagent_tree_snapshot().await;
    if let Some(views) = subagents.as_deref() {
        state.apply_subagent_status_views(views);
    }
    state.push_timeline_item(TimelineItem::LocalCommand {
        title: "Tasks".to_owned(),
        body: crate::tui::tasks::tasks_body(&processes, subagents.as_deref()),
    });
}

pub(in crate::tui) async fn dispatch_refresh_subagents(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    subagent_live_stream: &mut Option<SubagentLiveStream>,
) {
    state.sync_background_processes(session.handle().background_processes());
    if let Some(views) = session.handle().subagent_tree_snapshot().await {
        state.apply_subagent_status_views(&views);
    }
    let target_id = state.inspected_subagent_id();
    // Always clear any stream bound to a different agent FIRST so navigation
    // transitions never leak stale events or leave a dead receiver attached.
    if subagent_live_stream
        .as_ref()
        .is_some_and(|(bound_id, _)| target_id.as_deref() != Some(bound_id.as_str()))
    {
        *subagent_live_stream = None;
    }
    let Some(agent_id) = target_id else {
        *subagent_live_stream = None;
        return;
    };
    let Ok(id) = merry::events::SubagentId::new(&agent_id) else {
        *subagent_live_stream = None;
        return;
    };
    match session.handle().inspect_subagent_descendant(&id).await {
        Some(inspect) => {
            state.apply_subagent_status_views(std::slice::from_ref(&inspect.status));
            state.load_subagent_inspect_transcript(&agent_id, &inspect.task, &inspect.transcript);
            *subagent_live_stream = Some((agent_id, inspect.events));
        }
        None => {
            *subagent_live_stream = None;
        }
    }
}

pub(in crate::tui) async fn dispatch_send_subagent_message(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    agent_id: String,
    message: String,
    subagent_live_stream: &mut Option<SubagentLiveStream>,
) {
    let Ok(id) = merry::events::SubagentId::new(&agent_id) else {
        return;
    };
    let already_subscribed = subagent_live_stream
        .as_ref()
        .is_some_and(|(current_id, _)| current_id == &agent_id);
    if !already_subscribed {
        *subagent_live_stream = None;
        if let Some(inspect) = session.handle().inspect_subagent_descendant(&id).await {
            state.apply_subagent_status_views(std::slice::from_ref(&inspect.status));
            *subagent_live_stream = Some((agent_id.clone(), inspect.events));
        }
    }
    if let Err(error) = session
        .handle()
        .send_subagent_descendant_message(&id, message)
        .await
    {
        state.apply_subagent_live_event(
            &agent_id,
            merry::events::RuntimeEvent::RunFailed {
                diagnostic: merry::events::ErrorInfo::new(
                    "subagent_message_failed",
                    &error.to_string(),
                )
                .expect("static diagnostic code is valid"),
                source: merry::events::RuntimeEventSource::new(
                    session.metadata.session_id.clone(),
                    0,
                ),
            },
        );
    } else if let Some(views) = session.handle().subagent_tree_snapshot().await {
        state.apply_subagent_status_views(&views);
    }
}

pub(in crate::tui) async fn dispatch_cancel_subagent(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    agent_id: String,
) {
    if let Ok(id) = merry::events::SubagentId::new(&agent_id) {
        let _ = session.handle().cancel_subagent_descendant(&id).await;
        if let Some(views) = session.handle().subagent_tree_snapshot().await {
            state.apply_subagent_status_views(&views);
        }
    }
}
