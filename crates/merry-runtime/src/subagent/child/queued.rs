//! Async queued-child waiter task acquiring `(batch, tree)` permits in strict lock order.

use super::{
    super::{
        SubagentManager, SubagentStatusLabel,
        manager::ChildRunState,
        manager_helpers::QueuedChildStart,
        slot_pool::{ChildSlotController, TreeAcquireKind, TreeWaiterGuard},
    },
    ChildLoopLaunch, error_info, run_child_loop_body,
};
use std::sync::Arc;

pub(super) fn spawn_queued_child_waiter(
    manager: SubagentManager,
    mut item: QueuedChildStart,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Strict lock order: acquire batch semaphore first (when bounded), then tree semaphore.
        let batch_permit = if let Some(held) = item.held_batch_permit.take() {
            Some(held)
        } else if let Some(bsem) = item.batch_sem.take() {
            let acquired = tokio::select! {
                biased;
                () = item.cancellation_token.cancelled() => None,
                () = manager.inner.session_token.cancelled() => None,
                res = bsem.acquire_owned() => res.ok(),
            };
            match acquired {
                Some(permit) => Some(permit),
                None => {
                    manager
                        .mark_cancelled_and_schedule(&item.agent_id, item.run_epoch)
                        .await;
                    drop(item.waiter_guard.take());
                    return;
                }
            }
        } else {
            None
        };

        let mut waiter_guard: TreeWaiterGuard = item
            .waiter_guard
            .take()
            .unwrap_or_else(|| manager.inner.tree_slot_pool.register_startup_waiter());

        let Some(tree_permit) = manager
            .inner
            .tree_slot_pool
            .acquire_tree_cancellable(
                &item.cancellation_token,
                Some(&manager.inner.session_token),
                None,
                TreeAcquireKind::StartupWaiter,
            )
            .await
        else {
            drop(batch_permit);
            manager
                .mark_cancelled_and_schedule(&item.agent_id, item.run_epoch)
                .await;
            waiter_guard.finish();
            return;
        };
        waiter_guard.mark_acquired();

        let slot_controller = ChildSlotController::new(
            Arc::clone(&manager.inner.tree_slot_pool),
            batch_permit,
            tree_permit,
        );

        let transitioned = {
            let mut state = manager.inner.state.lock().await;
            if !manager.inner.session_token.is_cancelled()
                && !item.cancellation_token.is_cancelled()
                && let Some(agent) = state.agents.get_mut(&item.agent_id)
                && agent.run_epoch == item.run_epoch
                && agent.status == SubagentStatusLabel::Queued
                && matches!(agent.run_state, ChildRunState::PendingStart)
            {
                agent.status = SubagentStatusLabel::Running;
                agent.summary = "child running".to_owned();
                agent.started_at = Some(tokio::time::Instant::now());
                true
            } else {
                false
            }
        };
        if !transitioned {
            slot_controller.release_permanently();
            manager
                .mark_cancelled_and_schedule(&item.agent_id, item.run_epoch)
                .await;
            waiter_guard.finish();
            return;
        }

        let prepared = match manager
            .build_child_agent_prepared(
                &item.agent_id,
                item.task.clone(),
                item.task_anchor.clone(),
                None,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                manager
                    .commit_pre_start_status(
                        &item.agent_id,
                        item.run_epoch,
                        SubagentStatusLabel::Failed,
                        "child runtime start failed",
                        error_info("subagent_start_error", error.to_string()),
                    )
                    .await;
                slot_controller.release_permanently();
                waiter_guard.finish();
                return;
            }
        };

        let launch = {
            let mut state = manager.inner.state.lock().await;
            let still_live = !manager.inner.session_token.is_cancelled()
                && !item.cancellation_token.is_cancelled()
                && state.agents.get(&item.agent_id).is_some_and(|agent| {
                    agent.status == SubagentStatusLabel::Running
                        && agent.run_epoch == item.run_epoch
                        && matches!(agent.run_state, ChildRunState::PendingStart)
                });
            if !still_live {
                drop(state);
                let _ = Box::pin(prepared.agent.close()).await;
                slot_controller.release_permanently();
                manager
                    .mark_cancelled_and_schedule(&item.agent_id, item.run_epoch)
                    .await;
                waiter_guard.finish();
                return;
            }
            let Some(agent) = state.agents.get_mut(&item.agent_id) else {
                drop(state);
                let _ = Box::pin(prepared.agent.close()).await;
                slot_controller.release_permanently();
                manager
                    .mark_cancelled_and_schedule(&item.agent_id, item.run_epoch)
                    .await;
                waiter_guard.finish();
                return;
            };
            agent.task = prepared.task.clone();
            agent.agent = Some(prepared.agent.clone());
            agent.generation_config = Some(prepared.generation_config.clone());
            agent.resolved_model = prepared.resolved_model;
            agent.context_window_tokens = prepared.context_window_tokens;
            agent.inherits_parent_primary_model = prepared.inherits_parent_primary_model;
            agent.pinned_reasoning_effort = prepared.pinned_reasoning_effort;
            agent.synced_parent_settings_epoch = prepared.synced_parent_settings_epoch;
            ChildLoopLaunch {
                agent_id: item.agent_id,
                task_id: item.task_id,
                run_epoch: item.run_epoch,
                task: prepared.task.clone(),
                prompt: prepared.task.task().to_owned(),
                token: item.cancellation_token,
                agent: prepared.agent,
                generation_config: prepared.generation_config,
                activity_hub: prepared.activity_hub,
                event_tx: agent.event_tx.clone(),
                slot_controller: Some(slot_controller),
                reported_usage_baseline: agent.usage,
            }
        };
        waiter_guard.finish();
        run_child_loop_body(manager, launch).await;
    })
}
