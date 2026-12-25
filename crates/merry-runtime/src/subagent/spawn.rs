//! Batch admission, hierarchical ID allocation, and slot reservation for [`SubagentManager::spawn`].

use super::events::{PersistedSubagentRecord, to_public_subagent_status};
use super::manager::{ManagedSubagent, SubagentManager};
use super::manager_helpers::{QueuedChildStart, ReservedChildStart};
use super::protocol::{
    RejectedSubagentView, SpawnSubagentsOutput, SpawnedSubagentStatusLabel, SpawnedSubagentView,
};
use super::slot_pool::{ChildSlotController, LentTreeSlotPermit, TREE_ACTIVE_SAFETY_VALVE};
use super::{SubagentLimitBehavior, SubagentStatusLabel, SubagentTaskSpec};
use crate::{RuntimeError, TaskAnchor};
use merry_core::{SubagentId, SubagentTaskId};
use std::sync::{Arc, atomic::Ordering};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

impl SubagentManager {
    fn next_child_ids(&self) -> Result<(SubagentId, SubagentTaskId), RuntimeError> {
        let number = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        if self.inner.depth == 0 {
            return Ok((
                SubagentId::new(&format!("agent-{number}"))?,
                SubagentTaskId::new(&format!("task-{number}"))?,
            ));
        }
        let parent_id = self
            .inner
            .owner_agent_id
            .get()
            .map(SubagentId::as_str)
            .unwrap_or_else(|| self.inner.parent_session_id.as_str());
        let parent_suffix = parent_id
            .strip_prefix("agent-")
            .or_else(|| parent_id.strip_prefix("subagent-"))
            .unwrap_or(parent_id);
        Ok((
            SubagentId::new(&format!("{parent_id}.{number}"))?,
            SubagentTaskId::new(&format!("task-{parent_suffix}.{number}"))?,
        ))
    }

    /// Accepts a batch of child tasks, starting only the initial bounded slice.
    pub async fn spawn(
        &self,
        tasks: Vec<SubagentTaskSpec>,
        max_concurrency: Option<usize>,
        parent_token: CancellationToken,
    ) -> Result<SpawnSubagentsOutput, RuntimeError> {
        let (output, leftover) = self
            .spawn_with_lent_permit(tasks, max_concurrency, parent_token, None)
            .await?;
        debug_assert!(leftover.is_none());
        Ok(output)
    }

    pub(super) async fn spawn_with_lent_permit(
        &self,
        tasks: Vec<SubagentTaskSpec>,
        max_concurrency: Option<usize>,
        parent_token: CancellationToken,
        mut lent_permit: Option<LentTreeSlotPermit>,
    ) -> Result<(SpawnSubagentsOutput, Option<LentTreeSlotPermit>), RuntimeError> {
        if self.inner.depth >= self.inner.max_depth {
            return Ok((
                SpawnSubagentsOutput::reject_all(
                    tasks.len(),
                    "maximum subagent delegation depth reached",
                ),
                lent_permit,
            ));
        }
        let (enabled, config) = self.policy();
        if !enabled {
            return Ok((
                SpawnSubagentsOutput::reject_all(tasks.len(), "subagent spawning is disabled"),
                lent_permit,
            ));
        }
        let mut inherited_tasks = Vec::with_capacity(tasks.len());
        let mut rejected = Vec::new();
        for (task_index, task) in tasks.into_iter().enumerate() {
            if let Err(error) = super::spec::validate_task_max_model_turns(
                task.max_model_turns(),
                config.min_model_turns(),
                config.max_model_turns(),
            ) {
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: error.to_string(),
                });
                continue;
            }
            match self.apply_parent_capabilities(task) {
                Ok(task) => inherited_tasks.push((task_index, task)),
                Err(error) => rejected.push(RejectedSubagentView {
                    task_index,
                    reason: error.to_string(),
                }),
            }
        }
        let task_inputs = inherited_tasks
            .into_iter()
            .map(|(task_index, task)| {
                TaskAnchor::new(task.task())
                    .map(|task_anchor| (task_index, task, task_anchor))
                    .map_err(RuntimeError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;

        if task_inputs.is_empty() {
            return Ok((
                SpawnSubagentsOutput::immediate(Vec::new(), rejected),
                lent_permit,
            ));
        }

        let batch_max_concurrency = max_concurrency
            .unwrap_or(task_inputs.len())
            .min(task_inputs.len());
        let batch_sem = (batch_max_concurrency > 0 && batch_max_concurrency < task_inputs.len())
            .then(|| Arc::new(Semaphore::new(batch_max_concurrency)));

        let mut spawned = Vec::with_capacity(task_inputs.len());
        let mut to_start = Vec::new();
        let mut to_queue = Vec::new();
        let mut state = self.inner.state.lock().await;
        let (enabled, config) = self.policy();
        let max_threads = config.max_threads();
        let limit_behavior = config.limit_behavior();

        for (task_index, task, task_anchor) in task_inputs {
            if !enabled {
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: "subagent spawning is disabled".to_owned(),
                });
                continue;
            }
            let Some(active_guard) = self.inner.tree_slot_pool.try_reserve_active() else {
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: format!(
                        "maximum active subagents across tree ({TREE_ACTIVE_SAFETY_VALVE}) reached"
                    ),
                });
                continue;
            };

            if batch_max_concurrency == 0 {
                if limit_behavior == SubagentLimitBehavior::Fail {
                    drop(active_guard);
                    rejected.push(RejectedSubagentView {
                        task_index,
                        reason: format!(
                            "maximum concurrent subagents ({max_threads}) reached (limit_behavior = fail)"
                        ),
                    });
                    continue;
                }
                let (agent_id, task_id) = self.next_child_ids()?;
                let child_token = parent_token.child_token();
                let managed = ManagedSubagent::new(
                    agent_id.clone(),
                    task_id.clone(),
                    task.clone(),
                    task_anchor,
                    SubagentStatusLabel::Queued,
                    child_token,
                )
                .with_active_guard(Some(Arc::new(active_guard)));
                state.agents.insert(agent_id.clone(), managed);
                spawned.push(SpawnedSubagentView {
                    agent_id,
                    task_id,
                    display_name: task.display_name().map(str::to_owned),
                    role: task.role().map(str::to_owned),
                    status: SpawnedSubagentStatusLabel::Queued,
                    task_anchor: task.task().to_owned(),
                });
                continue;
            }

            // Strict lock order: batch semaphore first (when bounded), tree semaphore second.
            let (batch_acquired, held_batch_permit) = match &batch_sem {
                Some(bsem) => match Arc::clone(bsem).try_acquire_owned() {
                    Ok(permit) => (true, Some(permit)),
                    Err(_) => (false, None),
                },
                None => (true, None),
            };
            let (acquired_lent, acquired_fresh) = if batch_acquired {
                if let Some(lent) = lent_permit.take() {
                    (Some(lent), None)
                } else {
                    (None, self.inner.tree_slot_pool.try_acquire_tree())
                }
            } else {
                (None, None)
            };
            let starts_now = acquired_lent.is_some() || acquired_fresh.is_some();

            if !starts_now && limit_behavior == SubagentLimitBehavior::Fail {
                drop(held_batch_permit);
                drop(active_guard);
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: format!(
                        "maximum concurrent subagents ({max_threads}) reached (limit_behavior = fail)"
                    ),
                });
                continue;
            }

            let (agent_id, task_id) = self.next_child_ids()?;
            let child_token = parent_token.child_token();
            let acquired_tree_permit = acquired_lent
                .map(LentTreeSlotPermit::into_child_permit)
                .or(acquired_fresh);
            let managed_status = if starts_now {
                SubagentStatusLabel::Running
            } else {
                SubagentStatusLabel::Queued
            };
            let managed = ManagedSubagent::new(
                agent_id.clone(),
                task_id.clone(),
                task.clone(),
                task_anchor.clone(),
                managed_status,
                child_token.clone(),
            )
            .with_active_guard(Some(Arc::new(active_guard)));
            state.agents.insert(agent_id.clone(), managed);

            spawned.push(SpawnedSubagentView {
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                display_name: task.display_name().map(str::to_owned),
                role: task.role().map(str::to_owned),
                status: if starts_now {
                    SpawnedSubagentStatusLabel::Running
                } else {
                    SpawnedSubagentStatusLabel::Queued
                },
                task_anchor: task.task().to_owned(),
            });

            if let Some(tree_permit) = acquired_tree_permit {
                let slot_controller = ChildSlotController::new(
                    Arc::clone(&self.inner.tree_slot_pool),
                    held_batch_permit,
                    tree_permit,
                );
                to_start.push(ReservedChildStart {
                    agent_id,
                    task_id,
                    run_epoch: 1,
                    task,
                    task_anchor,
                    cancellation_token: child_token,
                    slot_controller,
                });
            } else {
                // Only tasks already holding their batch slot (or unbounded batch) wait directly
                // on `tree_sem`; register `TreeWaiterGuard` synchronously before spawning so
                // immediate `update_policy` expansion on `current_thread` observes them.
                let waiter_guard =
                    batch_acquired.then(|| self.inner.tree_slot_pool.register_startup_waiter());
                to_queue.push(QueuedChildStart {
                    agent_id,
                    task_id,
                    run_epoch: 1,
                    task,
                    task_anchor,
                    cancellation_token: child_token,
                    batch_sem: (!batch_acquired).then(|| batch_sem.clone()).flatten(),
                    held_batch_permit,
                    waiter_guard,
                });
            }
        }
        let spawned_records = spawned
            .iter()
            .filter_map(|view| {
                let agent = state.agents.get(&view.agent_id)?;
                Some((view.clone(), PersistedSubagentRecord::from_managed(agent)))
            })
            .collect::<Vec<_>>();
        drop(state);

        if let Some(sink) = self.attached_event_sink() {
            let mut records = Vec::with_capacity(spawned_records.len());
            for (view, record) in spawned_records {
                sink.emit_journal_payload(merry_core::RuntimeJournalPayload::SubagentSpawned {
                    agent_id: view.agent_id.clone(),
                    task_id: view.task_id.clone(),
                    task_anchor: view.task_anchor.clone(),
                    display_name: view.display_name.clone(),
                    role: view.role.clone(),
                })
                .await;
                if matches!(view.status, SpawnedSubagentStatusLabel::Queued) {
                    sink.emit_journal_payload(
                        merry_core::RuntimeJournalPayload::SubagentStatusChanged {
                            agent_id: view.agent_id.clone(),
                            task_id: view.task_id.clone(),
                            status: to_public_subagent_status(&SubagentStatusLabel::Queued),
                        },
                    )
                    .await;
                }
                records.push(record);
            }
            sink.upsert_persisted_subagents(records).await;
        }

        self.spawn_queued_waiters(to_queue).await;
        self.start_reserved_children(to_start).await;

        Ok((
            SpawnSubagentsOutput::immediate(spawned, rejected),
            lent_permit,
        ))
    }
}
