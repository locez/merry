//! Subagent projection updates stored on `TuiState`.

use crate::tui::{
    state::{TimelineItem, TuiState},
    subagent_view::{SubagentEntry, SubagentPhase},
};

/// Typed payload for inserting or updating a projected subagent card.
pub(crate) struct SubagentUpdate {
    pub(crate) agent_id: String,
    pub(crate) task_id: String,
    pub(crate) display_name: Option<String>,
    pub(crate) role: Option<String>,
    pub(crate) crew_timeline_index: Option<usize>,
    pub(crate) phase: SubagentPhase,
    pub(crate) summary: String,
    pub(crate) changed_paths: Option<Vec<String>>,
    pub(crate) diagnostic: Option<String>,
}

impl SubagentUpdate {
    pub(crate) fn new(
        agent_id: impl Into<String>,
        task_id: impl Into<String>,
        phase: SubagentPhase,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            task_id: task_id.into(),
            display_name: None,
            role: None,
            crew_timeline_index: None,
            phase,
            summary: summary.into(),
            changed_paths: None,
            diagnostic: None,
        }
    }
}

impl TuiState {
    pub(crate) fn subagents(&self) -> &[SubagentEntry] {
        &self.subagents
    }

    pub(crate) fn subagent_by_id(&self, agent_id: &str) -> Option<&SubagentEntry> {
        self.subagents
            .iter()
            .find(|entry| entry.agent_id == agent_id)
    }

    pub(crate) fn has_active_subagents(&self) -> bool {
        self.subagents.iter().any(|entry| entry.phase.is_active())
    }

    /// Marks a finished subagent closed so it no longer occupies the top Tasks dock.
    ///
    /// Its timeline card remains clickable and re-waking the subagent automatically
    /// reopens it in the dock.
    pub(crate) fn close_subagent_from_dock(&mut self, agent_id: &str) {
        if let Some(entry) = self
            .subagents
            .iter_mut()
            .find(|entry| entry.agent_id == agent_id)
            && !entry.phase.is_active()
        {
            entry.closed = true;
        }
    }

    /// Binds an already-tracked subagent to a `SubagentCrew` card (filling missing
    /// metadata without clobbering live/terminal phase, conclusion, or diagnostic),
    /// or inserts a new crew-bound entry during session resume replay when absent.
    pub(crate) fn bind_or_insert_crew_subagent(
        &mut self,
        crew_timeline_index: usize,
        update: SubagentUpdate,
    ) {
        if let Some(entry) = self
            .subagents
            .iter_mut()
            .find(|e| e.agent_id == update.agent_id)
        {
            let prev = entry.timeline_index.replace(crew_timeline_index);
            if entry.task_id.is_empty() && !update.task_id.is_empty() {
                entry.task_id = update.task_id;
            }
            if entry.display_name.is_none() {
                entry.set_display_name(update.display_name);
            }
            if entry.role.is_none() {
                entry.role = update.role.filter(|r| !r.trim().is_empty());
            }
            if let Some(prev) = prev.filter(|&p| p != crew_timeline_index) {
                self.bump_timeline_version(prev);
            }
            self.bump_timeline_version(crew_timeline_index);
            return;
        }
        self.upsert_subagent(SubagentUpdate {
            crew_timeline_index: Some(crew_timeline_index),
            ..update
        });
    }

    /// Inserts or updates a projected subagent card and bumps its timeline version.
    pub(crate) fn upsert_subagent(&mut self, update: SubagentUpdate) {
        let role = update.role.filter(|r| !r.trim().is_empty());
        let crew_timeline_index = update.crew_timeline_index;
        if let Some(pos) = self
            .subagents
            .iter()
            .position(|entry| entry.agent_id == update.agent_id)
        {
            let timeline_index = {
                let entry = &mut self.subagents[pos];
                if !update.task_id.is_empty() {
                    entry.task_id = update.task_id;
                }
                entry.set_display_name(update.display_name);
                if let Some(role) = role {
                    entry.role = Some(role);
                }
                entry.phase = update.phase;
                if update.phase.is_active() {
                    entry.closed = false;
                    entry.conclusion = None;
                    entry.diagnostic = None;
                } else if update.phase != SubagentPhase::Completed {
                    entry.conclusion = None;
                } else {
                    entry.diagnostic = None;
                }
                if !update.summary.trim().is_empty() {
                    entry.summary = update.summary.clone();
                    entry.record_log(update.phase, update.summary);
                }
                if let Some(paths) = update.changed_paths {
                    entry.changed_paths = paths;
                }
                if let Some(diag) = update.diagnostic {
                    entry.diagnostic = Some(diag);
                }
                if let Some(index) = crew_timeline_index {
                    entry.timeline_index = Some(index);
                }
                entry.timeline_index
            };
            if let Some(index) = timeline_index {
                self.bump_timeline_version(index);
            }
            return;
        }

        let timeline_index = match crew_timeline_index {
            Some(index) => {
                self.bump_timeline_version(index);
                index
            }
            None => {
                let index = self.timeline.len();
                self.push_timeline_item(TimelineItem::Subagent {
                    agent_id: update.agent_id.clone(),
                    task_id: update.task_id.clone(),
                });
                index
            }
        };
        let mut entry = SubagentEntry::new(
            update.agent_id,
            update.task_id,
            update.phase,
            update.summary,
        );
        entry.set_display_name(update.display_name);
        entry.role = role;
        entry.timeline_index = Some(timeline_index);
        if let Some(paths) = update.changed_paths {
            entry.changed_paths = paths;
        }
        if let Some(diag) = update.diagnostic {
            entry.diagnostic = Some(diag);
        }
        self.subagents.push(entry);
    }

    pub(crate) fn update_subagent_activity(
        &mut self,
        snapshots: &[merry::events::SubagentActivitySnapshot],
    ) {
        let mut bumped = Vec::new();
        for snapshot in snapshots {
            let agent_id = snapshot.subagent_id.as_str().to_owned();
            let task_id = snapshot.task_id.as_str().to_owned();
            if let Some(entry) = self
                .subagents
                .iter_mut()
                .find(|entry| entry.agent_id == agent_id)
            {
                entry.task_id = task_id;
                entry.apply_activity(snapshot);
                if let Some(index) = entry.timeline_index {
                    bumped.push(index);
                }
            } else {
                let timeline_index = self.timeline.len();
                self.push_timeline_item(TimelineItem::Subagent {
                    agent_id: agent_id.clone(),
                    task_id: task_id.clone(),
                });
                let mut entry = SubagentEntry::new(
                    agent_id,
                    task_id,
                    snapshot.phase.into(),
                    snapshot.summary.clone(),
                );
                entry.run_epoch = snapshot.run_epoch;
                entry.timeline_index = Some(timeline_index);
                self.subagents.push(entry);
            }
        }
        for index in bumped {
            self.bump_timeline_version(index);
        }
    }

    pub(crate) fn apply_subagent_status_views(
        &mut self,
        views: &[merry::events::SubagentStatusView],
    ) {
        let mut bumped = Vec::new();
        for view in views {
            let agent_id = view.agent_id.as_str().to_owned();
            let task_id = view.task_id.as_str().to_owned();
            if let Some(entry) = self
                .subagents
                .iter_mut()
                .find(|entry| entry.agent_id == agent_id)
            {
                entry.task_id = task_id;
                entry.apply_status_view(view);
                if let Some(index) = entry.timeline_index {
                    bumped.push(index);
                }
            } else {
                let timeline_index = self.timeline.len();
                self.push_timeline_item(TimelineItem::Subagent {
                    agent_id: agent_id.clone(),
                    task_id: task_id.clone(),
                });
                let mut entry = SubagentEntry::new(
                    agent_id,
                    task_id,
                    view.status.clone().into(),
                    view.summary.clone(),
                );
                entry.apply_status_view(view);
                entry.timeline_index = Some(timeline_index);
                self.subagents.push(entry);
            }
        }
        for index in bumped {
            self.bump_timeline_version(index);
        }
    }
}
