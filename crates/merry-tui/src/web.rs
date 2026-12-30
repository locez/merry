//! CLI-owned adapters for the runtime-neutral local Web service.

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use merry::{
    coding::CodingSessionHandle,
    events::{SubagentId, SubagentStatus, SubagentStatusLabel, SubagentStatusView},
    observability::{
        SessionId, ToolCallId, ToolOutputPreview, TrajectoryEvent, TrajectoryHandle,
        TrajectorySnapshot,
    },
};
use merry_web::{
    WebAgentNode, WebAgentTree, WebAgentUsage, WebBackend, WebBackendError, WebServerConfig,
    WebServerError, WebServerHandle, WebSessionSummary, WebToolOutput,
};
use std::{
    net::{IpAddr, Ipv4Addr},
    process::Stdio,
};
use tokio::sync::broadcast;

const MAX_WEB_TOOL_OUTPUT_BYTES: usize = 1024 * 1024;

/// Adapts one session handle and its read-only trajectory handle to the local Web service.
pub(crate) struct RuntimeWebBackend {
    session: CodingSessionHandle,
    trajectory: TrajectoryHandle,
}

/// Owns the local Web service for the lifetime of one TUI session.
pub(crate) struct RuntimeWebService {
    session: CodingSessionHandle,
    trajectory: TrajectoryHandle,
    server: Option<WebServerHandle>,
}

impl RuntimeWebService {
    /// Creates an unstarted service bound to one session and trajectory handle.
    #[must_use]
    pub(crate) fn new(session: CodingSessionHandle, trajectory: TrajectoryHandle) -> Self {
        Self {
            session,
            trajectory,
            server: None,
        }
    }

    /// Starts the local service if it is not already running.
    async fn start(&mut self) -> Result<(), WebServerError> {
        if let Some(server) = self.server.as_ref()
            && !server.is_finished()
        {
            return Ok(());
        }
        if let Some(server) = self.server.take()
            && let Err(error) = server.shutdown().await
        {
            tracing::warn!(%error, "previous Web service task ended unexpectedly");
        }
        let server = start_server(self.session.clone(), self.trajectory.clone()).await?;
        self.server = Some(server);
        Ok(())
    }

    /// Returns a session page URL, starting the service when necessary.
    pub(crate) async fn session_url(
        &mut self,
        session_id: &SessionId,
    ) -> Result<String, WebServerError> {
        self.start().await?;
        let Some(server) = self.server.as_ref() else {
            return Err(WebServerError::NotRunning);
        };
        Ok(server.session_trajectory_url(session_id))
    }

    /// Gracefully shuts down the owned service.
    pub(crate) async fn shutdown(&mut self) -> Result<(), WebServerError> {
        let Some(server) = self.server.take() else {
            return Ok(());
        };
        server.shutdown().await
    }
}

async fn start_server(
    session: CodingSessionHandle,
    trajectory: TrajectoryHandle,
) -> Result<WebServerHandle, WebServerError> {
    let default_config = WebServerConfig::default();
    match merry_web::start(
        RuntimeWebBackend::new(session.clone(), trajectory.clone()),
        default_config,
    )
    .await
    {
        Err(WebServerError::Bind { source, .. })
            if source.kind() == std::io::ErrorKind::AddrInUse =>
        {
            merry_web::start(
                RuntimeWebBackend::new(session, trajectory),
                WebServerConfig::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            )
            .await
        }
        result => result,
    }
}

impl RuntimeWebBackend {
    /// Creates a backend bound to one session handle and trajectory handle.
    #[must_use]
    pub(crate) fn new(session: CodingSessionHandle, trajectory: TrajectoryHandle) -> Self {
        Self {
            session,
            trajectory,
        }
    }

    fn owns_session(&self, session_id: &SessionId) -> bool {
        self.trajectory.session_id() == session_id
    }
}

impl WebBackend for RuntimeWebBackend {
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<WebSessionSummary>, WebBackendError>> {
        let trajectory = self.trajectory.clone();
        async move {
            let snapshot = trajectory.trajectory_snapshot().await.map_err(|error| {
                tracing::debug!(error = %error, "trajectory snapshot read failed for session list");
                WebBackendError::Unavailable
            })?;
            Ok(vec![WebSessionSummary::from_snapshot(&snapshot)])
        }
        .boxed()
    }

    fn trajectory_snapshot(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let trajectory = self.trajectory.clone();
        async move {
            trajectory.trajectory_snapshot().await.map_err(|error| {
                tracing::debug!(error = %error, "trajectory snapshot read failed");
                WebBackendError::Unavailable
            })
        }
        .boxed()
    }

    fn trajectory_stream(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<
        '_,
        Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
    > {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let trajectory = self.trajectory.clone();
        async move {
            let (snapshot, receiver) =
                trajectory
                    .trajectory_subscription()
                    .await
                    .map_err(|error| {
                        tracing::debug!(error = %error, "trajectory subscription failed");
                        WebBackendError::Unavailable
                    })?;
            Ok(trajectory_stream(
                snapshot.clone(),
                receiver,
                snapshot.is_closed(),
            ))
        }
        .boxed()
    }

    fn tool_output(
        &self,
        session_id: &SessionId,
        call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let trajectory = self.trajectory.clone();
        let call_id = call_id.clone();
        async move {
            let preview = trajectory
                .read_tool_output_preview(&call_id, MAX_WEB_TOOL_OUTPUT_BYTES)
                .await
                .map_err(|error| {
                    tracing::debug!(error = %error, %call_id, "tool output read failed");
                    WebBackendError::Unavailable
                })?;
            preview
                .map(|preview| web_tool_output_from_preview(call_id, preview))
                .transpose()
        }
        .boxed()
    }

    fn agent_tree(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<WebAgentTree, WebBackendError>> {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let session = self.session.clone();
        let session_id = session_id.clone();
        async move {
            let views = session.subagent_tree_snapshot().await.unwrap_or_default();
            let nodes = web_agent_nodes_from_views(&views, None, 1);
            Ok(WebAgentTree::new(session_id, nodes))
        }
        .boxed()
    }

    fn agent_trajectory_snapshot(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let session = self.session.clone();
        let agent_id = agent_id.clone();
        async move {
            session
                .subagent_trajectory_snapshot(&agent_id)
                .await
                .ok_or(WebBackendError::AgentUnavailable)
        }
        .boxed()
    }

    fn agent_trajectory_stream(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> BoxFuture<
        '_,
        Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
    > {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let session = self.session.clone();
        let agent_id = agent_id.clone();
        async move {
            let (snapshot, receiver) = session
                .subagent_trajectory_subscription(&agent_id)
                .await
                .ok_or(WebBackendError::AgentUnavailable)?;
            Ok(trajectory_stream(
                snapshot.clone(),
                receiver,
                snapshot.is_closed(),
            ))
        }
        .boxed()
    }

    fn agent_tool_output(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
        call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        if !self.owns_session(session_id) {
            return async { Err(WebBackendError::SessionUnavailable) }.boxed();
        }
        let session = self.session.clone();
        let agent_id = agent_id.clone();
        let call_id = call_id.clone();
        async move {
            let Some(preview) = session
                .read_subagent_tool_output_preview(&agent_id, &call_id, MAX_WEB_TOOL_OUTPUT_BYTES)
                .await
                .map_err(|error| {
                    tracing::debug!(error = %error, %agent_id, %call_id, "subagent tool output read failed");
                    WebBackendError::Unavailable
                })?
            else {
                return Err(WebBackendError::AgentUnavailable);
            };
            preview
                .map(|preview| web_tool_output_from_preview(call_id, preview))
                .transpose()
        }
        .boxed()
    }
}

fn web_tool_output_from_preview(
    call_id: ToolCallId,
    preview: ToolOutputPreview,
) -> Result<WebToolOutput, WebBackendError> {
    let byte_length =
        u64::try_from(preview.byte_length()).map_err(|_| WebBackendError::Unavailable)?;
    Ok(WebToolOutput::new(
        call_id,
        preview.kind(),
        preview.content().to_owned(),
        preview.truncated(),
        byte_length,
    ))
}

fn map_subagent_status(status: &SubagentStatusLabel) -> SubagentStatus {
    match status {
        SubagentStatusLabel::Queued => SubagentStatus::Queued,
        SubagentStatusLabel::Running => SubagentStatus::Running,
        SubagentStatusLabel::Completed => SubagentStatus::Completed,
        SubagentStatusLabel::Failed => SubagentStatus::Failed,
        SubagentStatusLabel::Blocked => SubagentStatus::Blocked,
        SubagentStatusLabel::Cancelled => SubagentStatus::Cancelled,
    }
}

fn web_agent_nodes_from_views(
    views: &[SubagentStatusView],
    parent_agent_id: Option<&SubagentId>,
    depth: usize,
) -> Vec<WebAgentNode> {
    views
        .iter()
        .map(|view| WebAgentNode {
            agent_id: view.agent_id.clone(),
            parent_agent_id: parent_agent_id.cloned(),
            depth,
            display_name: view.display_name.clone(),
            role: view.role.clone(),
            model: view.model.clone(),
            status: map_subagent_status(&view.status),
            summary: view.summary.clone(),
            turns_used: view.turns_used,
            tool_calls: view.tool_calls,
            failed_tool_calls: view.failed_tool_calls,
            elapsed_ms: view.elapsed_ms,
            active_children: view.active_children,
            changed_paths: view.changed_paths.clone(),
            usage: view.usage.map(WebAgentUsage::from),
            diagnostic: view.diagnostics.clone(),
            children: web_agent_nodes_from_views(&view.children, Some(&view.agent_id), depth + 1),
        })
        .collect()
}

fn trajectory_stream(
    snapshot: TrajectorySnapshot,
    receiver: broadcast::Receiver<TrajectoryEvent>,
    closed: bool,
) -> BoxStream<'static, Result<TrajectoryEvent, WebBackendError>> {
    let initial =
        futures_util::stream::once(async move { Ok(TrajectoryEvent::Snapshot { snapshot }) });
    let updates = if closed {
        futures_util::stream::empty().boxed()
    } else {
        futures_util::stream::unfold(Some(receiver), |receiver| async move {
            let mut receiver = receiver?;
            match receiver.recv().await {
                Ok(event) => {
                    let terminal = matches!(&event, TrajectoryEvent::SessionClosed { .. });
                    Some((Ok(event), (!terminal).then_some(receiver)))
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    Some((Err(WebBackendError::ResyncRequired), None))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        })
        .boxed()
    };
    initial.chain(updates).boxed()
}

/// Opens a generated local Web URL with the platform browser launcher.
pub(crate) async fn open_in_browser(url: &str) -> Result<(), String> {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "linux") {
        ("xdg-open", vec![url])
    } else if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        // `start` is a cmd.exe builtin on Windows. The URL is generated from
        // the local server and a validated SessionId, so no user shell text
        // enters this deliberate platform adapter.
        ("cmd", vec!["/C", "start", "", url])
    } else {
        return Err("automatic browser opening is unsupported on this platform".to_owned());
    };

    tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|error| format!("browser launcher {program} failed: {error}"))
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("browser launcher {program} exited with {status}"))
            }
        })
}

#[cfg(test)]
mod tests {
    use super::{trajectory_stream, web_agent_nodes_from_views};
    use futures_util::StreamExt;
    use merry::{
        events::{
            ModelUsage, SubagentId, SubagentStatus, SubagentStatusLabel, SubagentStatusView,
            SubagentTaskId,
        },
        observability::{SessionId, TrajectoryEvent, TrajectorySnapshot},
    };
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn closed_trajectory_stream_ends_after_the_terminal_snapshot() {
        let session_id = SessionId::new("closed-session").expect("valid session id");
        let mut snapshot = TrajectorySnapshot::new(session_id);
        snapshot.mark_closed();
        let (_sender, receiver) = broadcast::channel(1);
        let mut stream = trajectory_stream(snapshot, receiver, true);

        assert!(matches!(
            stream.next().await,
            Some(Ok(TrajectoryEvent::Snapshot { snapshot })) if snapshot.is_closed()
        ));
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn web_agent_nodes_from_views_preserves_nested_hierarchy_and_usage() {
        let parent_id = SubagentId::new("agent-1").expect("valid id");
        let child_id = SubagentId::new("agent-1.1").expect("valid id");
        let mut child = SubagentStatusView::completed(
            child_id.clone(),
            SubagentTaskId::new("task-1.1").expect("valid task id"),
            "audited csp",
            vec!["crates/merry-web/src/assets.rs".to_owned()],
        );
        child.status = SubagentStatusLabel::Running;
        child.turns_used = 2;
        child.tool_calls = 3;

        let mut parent = SubagentStatusView::completed(
            parent_id.clone(),
            SubagentTaskId::new("task-1").expect("valid task id"),
            "delegated audit",
            Vec::new(),
        );
        parent.display_name = Some("researcher".to_owned());
        parent.role = Some("explore".to_owned());
        parent.usage = Some(ModelUsage::new(100, 50));
        parent.active_children = 1;
        parent.children = vec![child];

        let nodes = web_agent_nodes_from_views(&[parent], None, 1);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].agent_id, parent_id);
        assert_eq!(nodes[0].parent_agent_id, None);
        assert_eq!(nodes[0].depth, 1);
        assert_eq!(nodes[0].status, SubagentStatus::Completed);
        assert_eq!(nodes[0].usage.as_ref().map(|u| u.total_tokens), Some(150));
        assert_eq!(nodes[0].children.len(), 1);
        assert_eq!(nodes[0].children[0].agent_id, child_id);
        assert_eq!(nodes[0].children[0].parent_agent_id, Some(parent_id));
        assert_eq!(nodes[0].children[0].depth, 2);
        assert_eq!(nodes[0].children[0].status, SubagentStatus::Running);
    }
}
