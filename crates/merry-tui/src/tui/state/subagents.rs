//! Subagent projection updates stored on `TuiState`.
//!
//! Unifies all three subagent update entry points (`upsert_subagent`,
//! `update_subagent_activity`, `apply_subagent_status_views`) through a single
//! scope-routing helper so dotted descendants (`agent-1.1`, `agent-1.1.2`)
//! never pollute Root's timeline, flat `self.subagents`, Tasks dock, or tab
//! bar, while rolling up active counts and abnormal/quota-blocked badges onto
//! their top-level ancestor and retaining full descendant metadata for
//! fractal drilldown inspection.

use crate::tui::{
    overlay::Overlay,
    state::{SubagentCrewView, TimelineItem, TuiState},
    subagent_view::{DescendantRollup, SubagentEntry, SubagentPhase},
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum SubagentScopeRoute {
    /// Direct child of this `TuiState` (belongs in `self.subagents` and timeline).
    Direct,
    /// Deeper descendant rolled up onto direct child `ancestor_id`.
    Descendant { ancestor_id: String },
    /// Outside this scoped child `TuiState`'s subtree.
    OutsideScope,
}

fn classify_subagent_id(owner: Option<&str>, agent_id: &str) -> SubagentScopeRoute {
    match owner {
        None => match agent_id.split_once('.') {
            Some((ancestor, rest)) if !ancestor.is_empty() && !rest.is_empty() => {
                SubagentScopeRoute::Descendant {
                    ancestor_id: ancestor.to_owned(),
                }
            }
            _ => SubagentScopeRoute::Direct,
        },
        Some(owner_id) => {
            let Some(rest) = agent_id
                .strip_prefix(owner_id)
                .and_then(|tail| tail.strip_prefix('.'))
                .filter(|tail| !tail.is_empty())
            else {
                return SubagentScopeRoute::OutsideScope;
            };
            match rest.split_once('.') {
                Some((direct_suffix, deeper))
                    if !direct_suffix.is_empty() && !deeper.is_empty() =>
                {
                    SubagentScopeRoute::Descendant {
                        ancestor_id: format!("{owner_id}.{direct_suffix}"),
                    }
                }
                _ => SubagentScopeRoute::Direct,
            }
        }
    }
}

pub(crate) fn is_strict_descendant_of(candidate: &str, ancestor: &str) -> bool {
    candidate
        .strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('.') && rest.len() > 1)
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

    /// Looks up a subagent across both direct (`depth = 1`) entries and retained
    /// nested descendants (`depth >= 2`).
    pub(crate) fn subagent_entry_any(&self, agent_id: &str) -> Option<&SubagentEntry> {
        self.subagent_by_id(agent_id)
            .or_else(|| self.subagent_descendants.get(agent_id))
    }

    pub(crate) fn subagent_entry_any_mut(&mut self, agent_id: &str) -> Option<&mut SubagentEntry> {
        if let Some(entry) = self
            .subagents
            .iter_mut()
            .find(|entry| entry.agent_id == agent_id)
        {
            return Some(entry);
        }
        self.subagent_descendants.get_mut(agent_id)
    }

    /// Returns true when `agent_id` is a deeper descendant (not a direct child)
    /// relative to this `TuiState`'s scope owner.
    pub(crate) fn is_descendant_subagent_id(&self, agent_id: &str) -> bool {
        !matches!(
            classify_subagent_id(self.subagent_scope_owner.as_deref(), agent_id),
            SubagentScopeRoute::Direct
        )
    }

    /// Returns all retained descendants strictly beneath `owner_id`.
    pub(crate) fn retained_descendants_under(&self, owner_id: &str) -> Vec<SubagentEntry> {
        self.subagent_descendants
            .values()
            .filter(|entry| is_strict_descendant_of(&entry.agent_id, owner_id))
            .cloned()
            .collect()
    }

    pub(crate) fn has_active_subagents(&self) -> bool {
        self.subagents.iter().any(SubagentEntry::has_active_work)
    }

    /// Returns whether any subagent (or pending spawn placeholder) in `crew`
    /// still has active work.
    pub(crate) fn is_subagent_crew_active(&self, crew: &SubagentCrewView) -> bool {
        if crew.agent_ids.is_empty() {
            return !crew.pending_labels.is_empty();
        }
        crew.agent_ids.iter().any(|id| {
            self.subagent_by_id(id)
                .is_some_and(SubagentEntry::has_active_work)
        })
    }

    /// Updates timeline cache versioning for a touched subagent/crew index and
    /// auto-clears any transient crew notice once every agent in the crew settles.
    fn finish_subagent_timeline_update(&mut self, index: usize) {
        let should_clear = matches!(
            self.timeline.get(index),
            Some(TimelineItem::SubagentCrew(crew))
                if crew.has_transient_notice() && !self.is_subagent_crew_active(crew)
        );
        if should_clear {
            self.mutate_timeline_item(index, |slot| match slot {
                TimelineItem::SubagentCrew(crew) if crew.has_transient_notice() => {
                    crew.notice = None;
                    true
                }
                _ => false,
            });
        } else {
            self.bump_timeline_version(index);
        }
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
            && !entry.has_active_work()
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
                self.finish_subagent_timeline_update(prev);
            }
            self.finish_subagent_timeline_update(crew_timeline_index);
            return;
        }
        self.upsert_subagent(SubagentUpdate {
            crew_timeline_index: Some(crew_timeline_index),
            ..update
        });
    }

    /// Inserts or updates a projected subagent card and bumps its timeline version.
    pub(crate) fn upsert_subagent(&mut self, update: SubagentUpdate) {
        let agent_id = update.agent_id.clone();
        let task_id = update.task_id.clone();
        let phase = update.phase;
        let crew_timeline_index = update.crew_timeline_index;
        let bumped = self.apply_routed_subagent(
            &agent_id,
            &task_id,
            phase,
            crew_timeline_index,
            true,
            move |entry| apply_subagent_update_fields(entry, update),
        );
        if let Some(index) = bumped {
            self.finish_subagent_timeline_update(index);
        }
        self.sync_open_subagent_inspect_children();
    }

    pub(crate) fn update_subagent_activity(
        &mut self,
        snapshots: &[merry::events::SubagentActivitySnapshot],
    ) {
        let mut bumped = Vec::new();
        for snapshot in snapshots {
            let agent_id = snapshot.subagent_id.as_str();
            let task_id = snapshot.task_id.as_str();
            if let Some(index) = self.apply_routed_subagent(
                agent_id,
                task_id,
                snapshot.phase.into(),
                None,
                true,
                |entry| {
                    if !task_id.is_empty() {
                        entry.task_id = task_id.to_owned();
                    }
                    entry.apply_activity(snapshot);
                },
            ) {
                bumped.push(index);
            }
        }
        for index in bumped {
            self.finish_subagent_timeline_update(index);
        }
        self.sync_open_subagent_inspect_children();
    }

    pub(crate) fn apply_subagent_status_views(
        &mut self,
        views: &[merry::events::SubagentStatusView],
    ) {
        let mut bumped = Vec::new();
        for view in views {
            self.apply_status_view_recursive(view, &mut bumped);
        }
        for index in bumped {
            self.finish_subagent_timeline_update(index);
        }
        self.sync_open_subagent_inspect_children();
    }

    /// Syncs retained descendant entries from an ancestor `TuiState` into this
    /// scoped child `TuiState` without pushing orphan `TimelineItem::Subagent`
    /// rows onto the child's timeline.
    pub(crate) fn sync_scoped_descendants(
        &mut self,
        entries: &[SubagentEntry],
        ensure_crew_visible: bool,
    ) {
        if entries.is_empty() {
            return;
        }
        let mut bumped = Vec::new();
        for source in entries {
            if let Some(index) = self.apply_routed_subagent(
                &source.agent_id,
                &source.task_id,
                source.phase,
                None,
                false,
                |target| merge_retained_entry(target, source),
            ) {
                bumped.push(index);
            }
        }
        if ensure_crew_visible && let Some(index) = self.attach_missing_direct_children_to_crew() {
            bumped.push(index);
        }
        for index in bumped {
            self.finish_subagent_timeline_update(index);
        }
    }

    /// Refreshes any open `SubagentTakeoverOverlay`'s child state with the latest
    /// retained descendants under the inspected node.
    pub(crate) fn sync_open_subagent_inspect_children(&mut self) {
        let Some(owner_id) = self.inspected_subagent_id() else {
            return;
        };
        if owner_id.is_empty() {
            return;
        }
        let descendants = self.retained_descendants_under(&owner_id);
        if descendants.is_empty() {
            return;
        }
        if let Some(Overlay::SubagentInspect(view)) = self.overlay_mut() {
            view.child_state_mut()
                .sync_scoped_descendants(&descendants, true);
        }
    }

    fn apply_status_view_recursive(
        &mut self,
        view: &merry::events::SubagentStatusView,
        bumped: &mut Vec<usize>,
    ) {
        let agent_id = view.agent_id.as_str();
        let task_id = view.task_id.as_str();
        if let Some(index) = self.apply_routed_subagent(
            agent_id,
            task_id,
            view.status.clone().into(),
            None,
            true,
            |entry| {
                if !task_id.is_empty() {
                    entry.task_id = task_id.to_owned();
                }
                entry.apply_status_view(view);
            },
        ) {
            bumped.push(index);
        }
        for child in &view.children {
            self.apply_status_view_recursive(child, bumped);
        }
    }

    /// Unified scope-routing and rollup aggregation helper for all subagent
    /// projection entry points.
    fn apply_routed_subagent<F>(
        &mut self,
        agent_id: &str,
        task_id: &str,
        initial_phase: SubagentPhase,
        crew_timeline_index: Option<usize>,
        allow_timeline_insert: bool,
        apply: F,
    ) -> Option<usize>
    where
        F: FnOnce(&mut SubagentEntry),
    {
        match classify_subagent_id(self.subagent_scope_owner.as_deref(), agent_id) {
            SubagentScopeRoute::OutsideScope => None,
            SubagentScopeRoute::Descendant { ancestor_id } => {
                if let Some(existing) = self.subagent_descendants.get_mut(agent_id) {
                    apply(existing);
                } else {
                    let mut entry = SubagentEntry::new(
                        agent_id.to_owned(),
                        task_id.to_owned(),
                        initial_phase,
                        String::new(),
                    );
                    apply(&mut entry);
                    self.subagent_descendants.insert(agent_id.to_owned(), entry);
                }
                self.recompute_intermediate_descendant_rollups(agent_id, &ancestor_id);
                self.recompute_descendant_rollup(&ancestor_id)
            }
            SubagentScopeRoute::Direct => {
                let mut bumped = if let Some(pos) = self
                    .subagents
                    .iter()
                    .position(|entry| entry.agent_id == agent_id)
                {
                    let entry = &mut self.subagents[pos];
                    apply(entry);
                    if let Some(index) = crew_timeline_index {
                        entry.timeline_index = Some(index);
                    }
                    entry.timeline_index
                } else {
                    let timeline_index = match crew_timeline_index {
                        Some(index) => Some(index),
                        None if allow_timeline_insert => {
                            let index = self.timeline.len();
                            self.push_timeline_item(TimelineItem::Subagent {
                                agent_id: agent_id.to_owned(),
                                task_id: task_id.to_owned(),
                            });
                            Some(index)
                        }
                        None => None,
                    };
                    let mut entry = SubagentEntry::new(
                        agent_id.to_owned(),
                        task_id.to_owned(),
                        initial_phase,
                        String::new(),
                    );
                    apply(&mut entry);
                    entry.timeline_index = timeline_index;
                    self.subagents.push(entry);
                    crew_timeline_index
                };
                if let Some(rollup_index) = self.recompute_descendant_rollup(agent_id) {
                    bumped = bumped.or(Some(rollup_index));
                }
                bumped
            }
        }
    }

    fn compute_rollup_for(&self, owner_id: &str, reported_active: usize) -> DescendantRollup {
        let mut rollup = DescendantRollup::default();
        for desc in self.subagent_descendants.values() {
            if !is_strict_descendant_of(&desc.agent_id, owner_id) {
                continue;
            }
            rollup.total += 1;
            if desc.phase.is_active() {
                rollup.active += 1;
            } else if desc.phase == SubagentPhase::Failed {
                rollup.failed += 1;
            } else if desc.phase == SubagentPhase::Blocked {
                rollup.blocked += 1;
                if desc.is_quota_blocked() {
                    rollup.quota_blocked += 1;
                }
            }
        }
        if rollup.total == 0 {
            rollup.active = reported_active;
        }
        rollup
    }

    fn recompute_intermediate_descendant_rollups(&mut self, agent_id: &str, root_ancestor: &str) {
        let mut cursor: Option<&str> = Some(agent_id);
        while let Some(id) = cursor {
            if id == root_ancestor || id.is_empty() {
                break;
            }
            if let Some(reported) = self
                .subagent_descendants
                .get(id)
                .map(|entry| entry.reported_active_children)
            {
                let rollup = self.compute_rollup_for(id, reported);
                if let Some(entry) = self.subagent_descendants.get_mut(id) {
                    entry.descendants = rollup;
                }
            }
            cursor = id.rsplit_once('.').map(|(parent, _)| parent);
        }
    }

    fn recompute_descendant_rollup(&mut self, ancestor_id: &str) -> Option<usize> {
        let reported = self
            .subagents
            .iter()
            .find(|entry| entry.agent_id == ancestor_id)?
            .reported_active_children;
        let rollup = self.compute_rollup_for(ancestor_id, reported);
        let entry = self
            .subagents
            .iter_mut()
            .find(|entry| entry.agent_id == ancestor_id)?;
        if rollup.active > 0 {
            entry.closed = false;
        }
        if entry.descendants != rollup {
            entry.descendants = rollup;
            entry.timeline_index
        } else {
            None
        }
    }

    fn attach_missing_direct_children_to_crew(&mut self) -> Option<usize> {
        let missing_ids: Vec<String> = self
            .subagents
            .iter()
            .filter(|entry| {
                !self.timeline.iter().any(|item| match item {
                    TimelineItem::SubagentCrew(crew) => {
                        crew.agent_ids.iter().any(|id| id == &entry.agent_id)
                    }
                    TimelineItem::Subagent { agent_id, .. } => agent_id == &entry.agent_id,
                    _ => false,
                })
            })
            .map(|entry| entry.agent_id.clone())
            .collect();
        if missing_ids.is_empty() {
            return None;
        }

        let pending_crew_idx = self.timeline.iter().rposition(|item| {
            matches!(item, TimelineItem::SubagentCrew(crew) if !crew.pending_labels.is_empty())
        });
        let crew_idx = if let Some(idx) = pending_crew_idx {
            self.mutate_timeline_item(idx, |slot| {
                let TimelineItem::SubagentCrew(crew) = slot else {
                    return false;
                };
                for id in &missing_ids {
                    if !crew.agent_ids.iter().any(|existing| existing == id) {
                        crew.agent_ids.push(id.clone());
                    }
                }
                if crew.agent_ids.len() >= crew.pending_labels.len() {
                    crew.pending_labels.clear();
                }
                true
            });
            idx
        } else {
            let idx = self.timeline.len();
            self.push_timeline_item(TimelineItem::SubagentCrew(SubagentCrewView {
                agent_ids: missing_ids.clone(),
                pending_labels: Vec::new(),
                notice: None,
                collapsed: false,
            }));
            idx
        };

        for entry in &mut self.subagents {
            if missing_ids.iter().any(|id| id == &entry.agent_id) {
                entry.timeline_index = Some(crew_idx);
            }
        }
        Some(crew_idx)
    }
}

fn apply_subagent_update_fields(entry: &mut SubagentEntry, update: SubagentUpdate) {
    let role = update.role.filter(|r| !r.trim().is_empty());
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
}

fn merge_retained_entry(target: &mut SubagentEntry, source: &SubagentEntry) {
    let timeline_index = target.timeline_index;
    *target = source.clone();
    target.timeline_index = timeline_index;
}
