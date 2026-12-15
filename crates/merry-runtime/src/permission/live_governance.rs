//! Shared live permission governance handle inherited across parent and child runtimes.

use crate::permission::{
    PermissionAdmissionSource, PermissionReviewMode, PermissionReviewRules, SessionReviewGuidance,
    WorkspaceReviewNotes,
};
use std::sync::{Arc, RwLock};

struct LivePermissionGovernanceInner {
    review_mode: RwLock<PermissionReviewMode>,
    admission_source: RwLock<Option<Arc<dyn PermissionAdmissionSource>>>,
    review_rules: PermissionReviewRules,
    review_guidance: SessionReviewGuidance,
    workspace_review_notes: WorkspaceReviewNotes,
}

/// Shared live permission governance handle propagated from a parent runtime to
/// its descendant subagents.
///
/// Parent updates to [`PermissionReviewMode`] or [`PermissionAdmissionSource`]
/// take effect immediately for all in-flight and newly spawned children sharing
/// this handle, while any child-applied ceiling monotonically narrows the
/// effective review mode so a stricter child can never be relaxed by a looser
/// parent.
#[derive(Clone)]
pub struct LivePermissionGovernance {
    inner: Arc<LivePermissionGovernanceInner>,
    review_mode_ceiling: Option<PermissionReviewMode>,
    can_mutate_parent: bool,
}

impl LivePermissionGovernance {
    /// Creates a new root live permission governance handle.
    #[must_use]
    pub fn new(
        review_mode: PermissionReviewMode,
        admission_source: Option<Arc<dyn PermissionAdmissionSource>>,
        review_rules: PermissionReviewRules,
        review_guidance: SessionReviewGuidance,
        workspace_review_notes: WorkspaceReviewNotes,
    ) -> Self {
        Self {
            inner: Arc::new(LivePermissionGovernanceInner {
                review_mode: RwLock::new(review_mode),
                admission_source: RwLock::new(admission_source),
                review_rules,
                review_guidance,
                workspace_review_notes,
            }),
            review_mode_ceiling: None,
            can_mutate_parent: true,
        }
    }

    /// Derives a child governance handle sharing live parent updates without
    /// granting permission to mutate parent or sibling governance state.
    #[must_use]
    pub fn derive_for_child(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            review_mode_ceiling: self.review_mode_ceiling,
            can_mutate_parent: false,
        }
    }

    /// Returns a derived child handle sharing the same underlying live state
    /// while enforcing a monotonic strictness cap (`strictest(live_mode, ceiling)`).
    #[must_use]
    pub fn with_narrowed_review_mode(&self, ceiling: PermissionReviewMode) -> Self {
        let combined = match self.review_mode_ceiling {
            Some(existing) => PermissionReviewMode::strictest(existing, ceiling),
            None => ceiling,
        };
        Self {
            inner: Arc::clone(&self.inner),
            review_mode_ceiling: Some(combined),
            can_mutate_parent: false,
        }
    }

    /// Returns the effective review mode after applying any monotonic child ceiling.
    #[must_use]
    pub fn effective_review_mode(&self) -> PermissionReviewMode {
        let live = *self
            .inner
            .review_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.review_mode_ceiling {
            Some(ceiling) => PermissionReviewMode::strictest(live, ceiling),
            None => live,
        }
    }

    /// Updates the shared live review mode for this governance tree.
    ///
    /// Derived child handles cannot mutate shared parent/sibling state.
    pub fn set_review_mode(&self, mode: PermissionReviewMode) {
        if !self.can_mutate_parent {
            return;
        }
        *self
            .inner
            .review_mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// Returns the current shared host admission source, if configured.
    #[must_use]
    pub fn admission_source(&self) -> Option<Arc<dyn PermissionAdmissionSource>> {
        self.inner
            .admission_source
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Updates the shared host admission source for this governance tree.
    ///
    /// Derived child handles cannot mutate shared parent/sibling state.
    pub fn set_admission_source(&self, source: Option<Arc<dyn PermissionAdmissionSource>>) {
        if !self.can_mutate_parent {
            return;
        }
        *self
            .inner
            .admission_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
    }

    /// Returns the immutable trusted custom rules for AI permission review.
    #[must_use]
    pub fn review_rules(&self) -> &PermissionReviewRules {
        &self.inner.review_rules
    }

    /// Returns the shared session-scoped review guidance handle.
    #[must_use]
    pub fn review_guidance(&self) -> &SessionReviewGuidance {
        &self.inner.review_guidance
    }

    /// Returns the shared live workspace review notes handle.
    #[must_use]
    pub fn workspace_review_notes(&self) -> &WorkspaceReviewNotes {
        &self.inner.workspace_review_notes
    }
}

#[cfg(test)]
mod tests {
    use super::LivePermissionGovernance;
    use crate::permission::{
        PermissionAdmissionContext, PermissionAdmissionDecision, PermissionAdmissionFuture,
        PermissionAdmissionSource, PermissionRequest, PermissionReviewMode, PermissionReviewRules,
        SessionReviewGuidance, WorkspaceReviewNotes,
    };
    use std::sync::Arc;

    struct DummyAdmissionSource;

    impl PermissionAdmissionSource for DummyAdmissionSource {
        fn review<'a>(
            &'a self,
            _request: PermissionRequest,
            _context: PermissionAdmissionContext,
        ) -> PermissionAdmissionFuture<'a> {
            Box::pin(async { Ok(PermissionAdmissionDecision::approved("ok")) })
        }
    }

    #[test]
    fn derived_child_handle_observes_parent_updates_but_cannot_mutate_parent_or_siblings() {
        let root = LivePermissionGovernance::new(
            PermissionReviewMode::DefaultForTrust,
            Some(Arc::new(DummyAdmissionSource)),
            PermissionReviewRules::default(),
            SessionReviewGuidance::default(),
            WorkspaceReviewNotes::default(),
        );
        let child_a = root.derive_for_child();
        let child_b = root.with_narrowed_review_mode(PermissionReviewMode::HostDecisionOnly);

        // Child mutation attempts must not alter root or sibling state.
        child_a.set_review_mode(PermissionReviewMode::DenyAll);
        child_a.set_admission_source(None);
        child_b.set_review_mode(PermissionReviewMode::FullyTrusted);
        child_b.set_admission_source(None);

        assert_eq!(
            root.effective_review_mode(),
            PermissionReviewMode::DefaultForTrust
        );
        assert_eq!(
            child_a.effective_review_mode(),
            PermissionReviewMode::DefaultForTrust
        );
        assert_eq!(
            child_b.effective_review_mode(),
            PermissionReviewMode::HostDecisionOnly
        );
        assert!(root.admission_source().is_some());
        assert!(child_a.admission_source().is_some());
        assert!(child_b.admission_source().is_some());

        // Root mutations propagate immediately while respecting child monotonic ceilings.
        root.set_review_mode(PermissionReviewMode::FullyTrusted);
        assert_eq!(
            child_a.effective_review_mode(),
            PermissionReviewMode::FullyTrusted
        );
        assert_eq!(
            child_b.effective_review_mode(),
            PermissionReviewMode::HostDecisionOnly
        );

        root.set_review_mode(PermissionReviewMode::DenyAll);
        root.set_admission_source(None);
        assert_eq!(
            child_a.effective_review_mode(),
            PermissionReviewMode::DenyAll
        );
        assert_eq!(
            child_b.effective_review_mode(),
            PermissionReviewMode::DenyAll
        );
        assert!(child_a.admission_source().is_none());
        assert!(child_b.admission_source().is_none());
    }
}
