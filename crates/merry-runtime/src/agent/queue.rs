//! Unified pending-input queue with delivery semantics (`NextBoundary` vs `AfterTurn`).

use super::AgentError;
use crate::{
    EphemeralContextScope, EphemeralTurnContext, PromptBlock, QueuedInputId, StepInput,
    UserMessageInput, prompt::merge_prompt_blocks,
};
use merry_core::{QueuedInputView, QueuedInputsView};
use std::collections::{HashMap, HashSet, VecDeque};

/// Controls when a queued user input is injected into an active turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDelivery {
    /// Inject at the next safe step boundary (after current model step or atomic tool wave).
    NextBoundary,
    /// Hold until the active turn completes cleanly, then dispatch as a follow-up.
    AfterTurn,
}

#[derive(Debug, Clone)]
enum QueueEntry {
    Pending {
        message: UserMessageInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        delivery: InputDelivery,
    },
    Accepted,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentInputRecord {
    pub(crate) id: QueuedInputId,
    pub(crate) text: String,
    pub(crate) delivery: InputDelivery,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentInputRecords {
    pub(crate) items: Vec<AgentInputRecord>,
    pub(crate) paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcceptedAgentInput {
    view: QueuedInputView,
    message: UserMessageInput,
    ephemeral_context: Option<EphemeralTurnContext>,
}

impl AcceptedAgentInput {
    #[must_use]
    pub(crate) fn view(&self) -> &QueuedInputView {
        &self.view
    }

    #[must_use]
    pub(crate) fn message(&self) -> &UserMessageInput {
        &self.message
    }

    #[must_use]
    pub(crate) fn ephemeral_context(&self) -> Option<&EphemeralTurnContext> {
        self.ephemeral_context.as_ref()
    }
}

/// Runtime-owned input queue supporting steering (`NextBoundary`), queued follow-ups
/// (`AfterTurn`), pause/resume, editing, removal, and reordering.
#[derive(Debug, Default)]
pub(crate) struct AgentInputQueue {
    next_id: u64,
    pending: VecDeque<QueuedInputId>,
    items: HashMap<QueuedInputId, QueueEntry>,
    paused: bool,
}

impl AgentInputQueue {
    #[must_use]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[must_use]
    pub(crate) fn can_auto_dispatch(&self) -> bool {
        !self.paused && !self.pending.is_empty()
    }

    #[must_use]
    pub(crate) fn has_delivery(&self, delivery: InputDelivery) -> bool {
        !self.paused
            && self.pending.iter().any(|id| {
                matches!(
                    self.items.get(id),
                    Some(QueueEntry::Pending { delivery: d, .. }) if *d == delivery
                )
            })
    }

    pub(crate) fn submit_message(
        &mut self,
        message: UserMessageInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        delivery: InputDelivery,
    ) -> Result<QueuedInputId, AgentError> {
        self.next_id = self.next_id.saturating_add(1);
        let id = QueuedInputId::from_u64(self.next_id);
        self.pending.push_back(id);
        self.items.insert(
            id,
            QueueEntry::Pending {
                message,
                ephemeral_context,
                delivery,
            },
        );
        Ok(id)
    }

    pub(crate) fn update(&mut self, id: QueuedInputId, text: &str) -> Result<(), AgentError> {
        let sanitized = crate::user_input::sanitize_freeform_text(text);
        if sanitized.trim().is_empty() {
            return Err(AgentError::InvalidInput {
                reason: "input text must not be blank",
            });
        }
        let message_slot = self.pending_message_mut(id)?;
        let images = message_slot.images().to_vec();
        *message_slot = UserMessageInput::new(&sanitized, images)?;
        Ok(())
    }

    pub(crate) fn remove(&mut self, id: QueuedInputId) -> Result<(), AgentError> {
        self.ensure_pending(id)?;
        let Some(index) = self.pending.iter().position(|candidate| *candidate == id) else {
            return Err(AgentError::UnknownInput);
        };
        self.pending.remove(index);
        self.items.insert(id, QueueEntry::Removed);
        if self.pending.is_empty() {
            self.paused = false;
        }
        Ok(())
    }

    pub(crate) fn replace_pending_order(
        &mut self,
        ordered: Vec<QueuedInputId>,
    ) -> Result<(), AgentError> {
        let current = self.pending.iter().copied().collect::<Vec<_>>();
        if ordered.len() != current.len() {
            return Err(AgentError::StalePendingOrder {
                reason: "input count changed",
            });
        }
        let mut seen = HashSet::with_capacity(ordered.len());
        for id in &ordered {
            if !seen.insert(*id) {
                return Err(AgentError::InvalidPendingOrder {
                    reason: "input order contains a duplicate item",
                });
            }
            self.ensure_pending(*id)?;
        }
        let current_set = current.into_iter().collect::<HashSet<_>>();
        if seen != current_set {
            return Err(AgentError::StalePendingOrder {
                reason: "input set changed",
            });
        }
        self.pending = VecDeque::from(ordered);
        Ok(())
    }

    pub(crate) fn set_paused(&mut self, paused: bool) -> bool {
        let effective = paused && !self.pending.is_empty();
        if self.paused == effective {
            return false;
        }
        self.paused = effective;
        true
    }

    pub(crate) fn pause_on_interrupt(&mut self) -> bool {
        if self.pending.is_empty() || self.paused {
            return false;
        }
        self.paused = true;
        true
    }

    /// Accepts all pending items (used when idle or explicitly flushed).
    pub(crate) fn accept_all_pending(&mut self) -> Vec<AcceptedAgentInput> {
        self.paused = false;
        let ids = std::mem::take(&mut self.pending);
        ids.into_iter()
            .enumerate()
            .filter_map(|(pos, id)| self.mark_accepted(id, pos))
            .collect()
    }

    /// Accepts only pending items matching `delivery`, keeping other items intact in order.
    pub(crate) fn accept_by_delivery(
        &mut self,
        delivery: InputDelivery,
    ) -> Vec<AcceptedAgentInput> {
        if self.paused {
            return Vec::new();
        }
        let mut remaining = VecDeque::with_capacity(self.pending.len());
        let mut selected = Vec::new();
        while let Some(id) = self.pending.pop_front() {
            let matches = matches!(
                self.items.get(&id),
                Some(QueueEntry::Pending { delivery: d, .. }) if *d == delivery
            );
            if matches {
                selected.push(id);
            } else {
                remaining.push_back(id);
            }
        }
        self.pending = remaining;
        selected
            .into_iter()
            .enumerate()
            .filter_map(|(pos, id)| self.mark_accepted(id, pos))
            .collect()
    }

    pub(crate) fn snapshot(&self) -> QueuedInputsView {
        QueuedInputsView {
            items: self
                .pending
                .iter()
                .enumerate()
                .filter_map(|(position, id)| match self.items.get(id)? {
                    QueueEntry::Pending { message, .. } => Some(QueuedInputView {
                        id: id.as_u64(),
                        text: message.text().to_owned(),
                        position,
                    }),
                    QueueEntry::Accepted | QueueEntry::Removed => None,
                })
                .collect(),
            paused: self.paused,
        }
    }

    pub(crate) fn input_records(&self) -> AgentInputRecords {
        AgentInputRecords {
            items: self
                .pending
                .iter()
                .filter_map(|id| match self.items.get(id)? {
                    QueueEntry::Pending {
                        message, delivery, ..
                    } => Some(AgentInputRecord {
                        id: *id,
                        text: message.text().to_owned(),
                        delivery: *delivery,
                    }),
                    QueueEntry::Accepted | QueueEntry::Removed => None,
                })
                .collect(),
            paused: self.paused,
        }
    }

    fn ensure_pending(&self, id: QueuedInputId) -> Result<(), AgentError> {
        match self.items.get(&id).ok_or(AgentError::UnknownInput)? {
            QueueEntry::Pending { .. } => Ok(()),
            QueueEntry::Accepted => Err(AgentError::AlreadyAccepted),
            QueueEntry::Removed => Err(AgentError::AlreadyRemoved),
        }
    }

    fn pending_message_mut(
        &mut self,
        id: QueuedInputId,
    ) -> Result<&mut UserMessageInput, AgentError> {
        match self.items.get_mut(&id).ok_or(AgentError::UnknownInput)? {
            QueueEntry::Pending { message, .. } => Ok(message),
            QueueEntry::Accepted => Err(AgentError::AlreadyAccepted),
            QueueEntry::Removed => Err(AgentError::AlreadyRemoved),
        }
    }

    fn mark_accepted(&mut self, id: QueuedInputId, position: usize) -> Option<AcceptedAgentInput> {
        let entry = self.items.get_mut(&id)?;
        let QueueEntry::Pending { .. } = entry else {
            return None;
        };
        let previous = std::mem::replace(entry, QueueEntry::Accepted);
        let QueueEntry::Pending {
            message,
            ephemeral_context,
            ..
        } = previous
        else {
            return None;
        };
        Some(AcceptedAgentInput {
            view: QueuedInputView {
                id: id.as_u64(),
                text: message.text().to_owned(),
                position,
            },
            message,
            ephemeral_context,
        })
    }
}

pub(crate) fn step_input_from_accepted(accepted: &[AcceptedAgentInput]) -> Option<StepInput> {
    let mut input =
        StepInput::from_user_messages(accepted.iter().map(|item| item.message().clone())).ok()?;
    let mut merged_blocks: Vec<PromptBlock> = Vec::new();
    let mut merged_scope = EphemeralContextScope::FirstStep;
    for item in accepted {
        if let Some(ctx) = item.ephemeral_context() {
            merge_prompt_blocks(&mut merged_blocks, ctx.blocks().iter().cloned());
            if ctx.scope() == EphemeralContextScope::AllSteps {
                merged_scope = EphemeralContextScope::AllSteps;
            }
        }
    }
    if !merged_blocks.is_empty()
        && let Ok(context) = EphemeralTurnContext::new(merged_blocks, merged_scope)
    {
        input = input.with_ephemeral_context(context);
    }
    Some(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UserImageInput, UserMessageInput};
    use std::sync::Arc;

    fn submit_text(queue: &mut AgentInputQueue, text: &str) -> Result<QueuedInputId, AgentError> {
        let message = UserMessageInput::text_only(text)?;
        queue.submit_message(message, None, InputDelivery::AfterTurn)
    }

    fn image_message(bytes: Arc<[u8]>) -> UserMessageInput {
        UserMessageInput::new(
            "inspect [Image #1]",
            vec![UserImageInput::png("[Image #1]", bytes, 2, 3).expect("valid image input")],
        )
        .expect("valid image message")
    }

    #[test]
    fn queue_update_remove_and_reorder_pending_items() {
        let mut queue = AgentInputQueue::default();
        let first = submit_text(&mut queue, "first").expect("valid first");
        let second = submit_text(&mut queue, "second").expect("valid second");

        queue
            .update(first, "updated")
            .expect("pending item updates");
        queue
            .replace_pending_order(vec![second, first])
            .expect("pending item reorders");
        queue.remove(first).expect("pending item removes");

        let snapshot = queue.snapshot();
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].id, second.as_u64());
        assert_eq!(snapshot.items[0].text, "second");
        assert_eq!(snapshot.items[0].position, 0);

        // Verify queue error variants for unknown, removed, duplicate, and stale orders.
        assert!(matches!(
            queue.remove(QueuedInputId::from_u64(999)),
            Err(AgentError::UnknownInput)
        ));
        assert!(matches!(
            queue.update(first, "again"),
            Err(AgentError::AlreadyRemoved)
        ));
        assert!(matches!(
            queue.replace_pending_order(vec![second, second]),
            Err(AgentError::StalePendingOrder { .. })
        ));
        let third = submit_text(&mut queue, "third").expect("valid third");
        assert!(matches!(
            queue.replace_pending_order(vec![second, second]),
            Err(AgentError::InvalidPendingOrder { .. })
        ));
        assert!(matches!(
            queue.replace_pending_order(vec![second, first]),
            Err(AgentError::AlreadyRemoved)
        ));
        assert!(matches!(
            queue.update(third, "   "),
            Err(AgentError::InvalidInput { .. })
        ));
    }

    #[test]
    fn queue_pause_blocks_auto_dispatch_and_accept_all_flushes_together() {
        let mut queue = AgentInputQueue::default();
        let first = submit_text(&mut queue, "first").expect("valid first");
        submit_text(&mut queue, "second").expect("valid second");

        assert!(queue.can_auto_dispatch());
        assert!(queue.set_paused(true));
        assert!(queue.snapshot().paused);
        assert!(!queue.can_auto_dispatch());

        queue.update(first, "first edited").expect("edit succeeds");
        assert!(queue.set_paused(false));
        assert!(queue.can_auto_dispatch());

        let accepted = queue.accept_all_pending();
        assert_eq!(
            accepted
                .iter()
                .map(|item| item.view().text.as_str())
                .collect::<Vec<_>>(),
            vec!["first edited", "second"]
        );
        assert!(!queue.has_pending());
        assert!(!queue.snapshot().paused);
    }

    #[test]
    fn queue_interrupt_pauses_pending_items_and_removing_last_unpauses() {
        let mut queue = AgentInputQueue::default();
        let id = submit_text(&mut queue, "follow up").expect("valid submit");

        assert!(queue.pause_on_interrupt());
        assert!(queue.snapshot().paused);
        assert!(!queue.can_auto_dispatch());
        assert_eq!(queue.snapshot().items[0].text, "follow up");

        queue.remove(id).expect("pending item removes");
        assert!(!queue.has_pending());
        assert!(!queue.snapshot().paused);
    }

    #[test]
    fn queue_rejects_edit_after_acceptance() {
        let mut queue = AgentInputQueue::default();
        let id = submit_text(&mut queue, "x").expect("valid submit");
        let accepted = queue.accept_all_pending();
        assert_eq!(accepted[0].view().text, "x");

        let err = queue
            .update(id, "changed")
            .expect_err("accepted item should not update");
        assert!(matches!(err, AgentError::AlreadyAccepted));
    }

    #[test]
    fn queue_accepts_full_image_message_but_projects_text_only_views() {
        let mut queue = AgentInputQueue::default();
        let message = image_message(Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]));
        queue
            .submit_message(message.clone(), None, InputDelivery::AfterTurn)
            .expect("valid image message should queue");

        let snapshot = queue.snapshot();
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].text, message.text());

        let accepted = queue.accept_all_pending();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].view().text, message.text());
        assert_eq!(accepted[0].message(), &message);
        let input = step_input_from_accepted(&accepted).expect("accepted input should compile");
        assert_eq!(input.user_messages(), [message]);
    }

    #[test]
    fn queue_text_update_preserves_images_and_revalidates_labels() {
        let mut queue = AgentInputQueue::default();
        let message = image_message(Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]));
        let id = queue
            .submit_message(message.clone(), None, InputDelivery::AfterTurn)
            .expect("valid image message should queue");

        queue
            .update(id, "updated [Image #1]")
            .expect("label-preserving update should succeed");
        let accepted = queue.accept_all_pending();
        assert_eq!(accepted[0].message().text(), "updated [Image #1]");
        assert_eq!(accepted[0].message().images(), message.images());

        let second_id = queue
            .submit_message(message, None, InputDelivery::AfterTurn)
            .expect("second image message should queue");
        assert!(queue.update(second_id, "label removed").is_err());
        assert_eq!(queue.snapshot().items[0].text, "inspect [Image #1]");
    }

    #[test]
    fn removing_pending_image_message_releases_image_bytes() {
        let bytes = Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]);
        let message = image_message(Arc::clone(&bytes));
        let mut queue = AgentInputQueue::default();
        let id = queue
            .submit_message(message, None, InputDelivery::AfterTurn)
            .expect("valid image message should queue");
        assert_eq!(Arc::strong_count(&bytes), 2);

        queue.remove(id).expect("pending message should remove");

        assert_eq!(Arc::strong_count(&bytes), 1);
    }

    #[test]
    fn queue_sanitizes_control_characters_and_rejects_control_only_input() {
        let mut queue = AgentInputQueue::default();
        let id = submit_text(&mut queue, "line1\r\nline2\rline3\x07\0")
            .expect("CR/CRLF normalize and control characters are stripped");
        assert_eq!(queue.snapshot().items[0].text, "line1\nline2\nline3");

        queue
            .update(id, "updated\r\nline2\rline3\x1b")
            .expect("updated CR/CRLF normalize and control characters are stripped");
        assert_eq!(queue.snapshot().items[0].text, "updated\nline2\nline3");

        let err = queue
            .update(id, "\x07\0\x1b")
            .expect_err("control-only update becomes blank and stays rejected");
        assert!(matches!(err, AgentError::InvalidInput { .. }));
        assert!(
            UserMessageInput::text_only("\x07\0\x1b").is_err(),
            "control-only submission must also be rejected"
        );
    }

    #[test]
    fn step_input_from_accepted_merges_burst_ephemeral_contexts_in_order_and_promotes_scope() {
        let mut queue = AgentInputQueue::default();
        queue
            .submit_message(
                UserMessageInput::text_only("first").expect("msg 1"),
                Some(
                    EphemeralTurnContext::new(
                        vec![
                            PromptBlock::new("shared", "v1").expect("block"),
                            PromptBlock::new("only_first", "a").expect("block"),
                        ],
                        EphemeralContextScope::FirstStep,
                    )
                    .expect("ctx 1"),
                ),
                InputDelivery::AfterTurn,
            )
            .expect("submit 1");
        queue
            .submit_message(
                UserMessageInput::text_only("second").expect("msg 2"),
                Some(
                    EphemeralTurnContext::new(
                        vec![
                            PromptBlock::new("shared", "v2").expect("block"),
                            PromptBlock::new("only_second", "b").expect("block"),
                        ],
                        EphemeralContextScope::AllSteps,
                    )
                    .expect("ctx 2"),
                ),
                InputDelivery::AfterTurn,
            )
            .expect("submit 2");

        let accepted = queue.accept_all_pending();
        let step_input = step_input_from_accepted(&accepted).expect("step input");
        let merged = step_input
            .ephemeral_context()
            .expect("merged ephemeral context");
        assert_eq!(merged.scope(), EphemeralContextScope::AllSteps);
        let pairs: Vec<(&str, &str)> = merged
            .blocks()
            .iter()
            .map(|b| (b.tag(), b.text()))
            .collect();
        assert_eq!(
            pairs,
            vec![("shared", "v2"), ("only_first", "a"), ("only_second", "b")]
        );
    }
}
