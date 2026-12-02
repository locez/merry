//! Runtime-owned capability retention, independent of host filesystem mechanics.

use super::{
    PermissionedProcessRunnerFactory, ProcessActionIntent, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerError, ProcessRunnerFuture,
};
use crate::{HostIntegration, PathAccess, PathAccessRule, PermissionRequest, RequestedCapability};
use merry_core::ApprovalScope;
use std::sync::{Arc, RwLock};

/// Backend facts that constrain retention of an approved path capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessPathGrantConstraint {
    /// No additional path constraint was found by the backend.
    Ordinary,
    /// The path belongs to metadata protected independently of ordinary grants.
    ProtectedMetadata,
}

/// A normalized approved path and the constraints found while materializing it.
#[derive(Debug, Clone)]
pub struct ProcessPathGrant {
    rule: PathAccessRule,
    constraint: ProcessPathGrantConstraint,
}

/// An adapter's prepared action runner and normalized capability evidence.
pub struct PreparedProcessPermission {
    runner: Arc<dyn ProcessRunner>,
    grants: Vec<ProcessPathGrant>,
}

impl PreparedProcessPermission {
    /// Packages an already validated runner without retaining its grants.
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>, grants: Vec<ProcessPathGrant>) -> Self {
        Self { runner, grants }
    }
}

impl ProcessPathGrant {
    /// Constructs backend evidence; this does not grant or retain any authority.
    #[must_use]
    pub fn new(rule: PathAccessRule, constraint: ProcessPathGrantConstraint) -> Self {
        Self { rule, constraint }
    }
}

/// Immutable capabilities retained by one runtime session.
#[derive(Debug, Clone, Default)]
pub struct ProcessSessionPermissionSnapshot {
    path_rules: Vec<PathAccessRule>,
    host_integrations: Vec<HostIntegration>,
    network_allowed: bool,
}

impl ProcessSessionPermissionSnapshot {
    /// Returns normalized, session-scoped path grants.
    #[must_use]
    pub fn path_rules(&self) -> &[PathAccessRule] {
        &self.path_rules
    }

    /// Returns explicitly approved native host integrations.
    #[must_use]
    pub fn host_integrations(&self) -> &[HostIntegration] {
        &self.host_integrations
    }

    /// Returns whether outbound network access was explicitly granted for this session.
    #[must_use]
    pub const fn network_allowed(&self) -> bool {
        self.network_allowed
    }
}

/// Read-only access supplied to process adapters; it cannot record a grant.
#[derive(Debug, Clone)]
pub struct ProcessSessionPermissionView {
    state: Arc<RwLock<ProcessSessionPermissionSnapshot>>,
}

impl ProcessSessionPermissionView {
    /// Captures capabilities for a preparation, failing closed on poisoned state.
    pub fn snapshot(&self) -> Result<ProcessSessionPermissionSnapshot, ProcessRunnerError> {
        self.state.read().map(|state| state.clone()).map_err(|_| {
            ProcessRunnerError::infrastructure("runtime session permission state lock was poisoned")
        })
    }
}

/// Capability state owned by a single runtime session, never a global store.
///
/// Ordinary paths, host integrations, outbound network, and reversible local
/// git mutations are retained only when explicitly approved with
/// [`ApprovalScope::Session`]. Explicitly reviewed paths and protected
/// metadata remain strictly once-only.
#[derive(Debug, Clone, Default)]
pub struct ProcessSessionPermissions {
    state: Arc<RwLock<ProcessSessionPermissionSnapshot>>,
}

impl ProcessSessionPermissions {
    /// Creates an empty, independent session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an independent session seeded with an immutable capability snapshot.
    ///
    /// Subsequent grants retained in the returned session stay isolated from any
    /// parent or sibling sessions that produced the snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: ProcessSessionPermissionSnapshot) -> Self {
        Self {
            state: Arc::new(RwLock::new(snapshot)),
        }
    }

    /// Creates an independent session seeded from a read-only parent permission view.
    ///
    /// # Errors
    ///
    /// Fails closed if the parent permission lock was poisoned.
    pub fn from_inherited_view(
        view: &ProcessSessionPermissionView,
    ) -> Result<Self, ProcessRunnerError> {
        Ok(Self::from_snapshot(view.snapshot()?))
    }

    /// Supplies a read-only view to an ordinary or permissioned process backend.
    #[must_use]
    pub fn view(&self) -> ProcessSessionPermissionView {
        ProcessSessionPermissionView {
            state: Arc::clone(&self.state),
        }
    }

    /// Wraps an adapter with runtime-owned approval retention. The adapter must
    /// consume this session's read-only view when constructing its runners.
    #[must_use]
    pub fn with_factory<Factory: PermissionedProcessRunnerFactory>(
        self,
        backend: Factory,
    ) -> SessionPermissionedProcessRunnerFactory<Factory> {
        SessionPermissionedProcessRunnerFactory {
            permissions: self,
            backend,
        }
    }

    /// Clears all retained session-scoped grants.
    ///
    /// Used when a live session replaces its process sandbox configuration so
    /// previously approved capabilities do not silently outlive a tightened
    /// baseline.
    ///
    /// # Errors
    ///
    /// Fails closed if the session permission lock was poisoned.
    pub fn clear(&self) -> Result<(), ProcessRunnerError> {
        let mut state = self.state.write().map_err(|_| {
            ProcessRunnerError::infrastructure("runtime session permission state lock was poisoned")
        })?;
        state.path_rules.clear();
        state.host_integrations.clear();
        state.network_allowed = false;
        Ok(())
    }

    /// Retains eligible ordinary path grants for the remainder of this session.
    ///
    /// Protected metadata and deny rules are filtered out and never retained.
    pub fn retain_path_grants(
        &self,
        grants: Vec<ProcessPathGrant>,
    ) -> Result<(), ProcessRunnerError> {
        let mut state = self.state.write().map_err(|_| {
            ProcessRunnerError::infrastructure("runtime session permission state lock was poisoned")
        })?;
        state
            .path_rules
            .extend(grants.into_iter().filter_map(|grant| {
                (grant.constraint == ProcessPathGrantConstraint::Ordinary
                    && grant.rule.access() != PathAccess::Deny)
                    .then_some(grant.rule)
            }));
        normalize_grants(&mut state.path_rules);
        Ok(())
    }

    fn retain(
        &self,
        request: &PermissionRequest,
        grants: Vec<ProcessPathGrant>,
    ) -> Result<(), ProcessRunnerError> {
        let mut state = self.state.write().map_err(|_| {
            ProcessRunnerError::infrastructure("runtime session permission state lock was poisoned")
        })?;
        state
            .path_rules
            .extend(grants.into_iter().filter_map(|grant| {
                (grant.constraint == ProcessPathGrantConstraint::Ordinary
                    && grant.rule.access() != PathAccess::Deny)
                    .then_some(grant.rule)
            }));
        normalize_grants(&mut state.path_rules);
        state
            .host_integrations
            .extend(
                request
                    .requested()
                    .iter()
                    .filter_map(|capability| match capability {
                        RequestedCapability::HostIntegration(integration) => Some(*integration),
                        _ => None,
                    }),
            );
        state.host_integrations.sort_unstable();
        state.host_integrations.dedup();
        if request.requests_network() {
            state.network_allowed = true;
        }
        Ok(())
    }
}

/// Runtime decorator that records approved capabilities, not OS mount policy.
#[derive(Debug, Clone)]
pub struct SessionPermissionedProcessRunnerFactory<Factory> {
    permissions: ProcessSessionPermissions,
    backend: Factory,
}

impl<Factory> SessionPermissionedProcessRunnerFactory<Factory> {
    /// Returns the adapter for backend-specific inspection, without write access
    /// to session permission state.
    #[must_use]
    pub fn backend(&self) -> &Factory {
        &self.backend
    }
}

impl<Factory: PermissionedProcessRunnerFactory> PermissionedProcessRunnerFactory
    for SessionPermissionedProcessRunnerFactory<Factory>
{
    fn validate_request(&self, request: &PermissionRequest) -> Result<(), ProcessRunnerError> {
        self.backend.validate_request(request)
    }

    fn request_capabilities_are_satisfied(
        &self,
        request: &PermissionRequest,
    ) -> Result<bool, ProcessRunnerError> {
        self.backend.request_capabilities_are_satisfied(request)
    }

    fn targets_protected_metadata(&self, request: &PermissionRequest) -> bool {
        self.backend.targets_protected_metadata(request)
    }

    fn runner_for(&self, request: &PermissionRequest) -> Arc<dyn ProcessRunner> {
        self.runner_for_decision(request, ApprovalScope::Once)
    }

    fn runner_for_decision(
        &self,
        request: &PermissionRequest,
        scope: ApprovalScope,
    ) -> Arc<dyn ProcessRunner> {
        let result = self
            .backend
            .prepare_approved_request(request)
            .and_then(|prepared| {
                if scope == ApprovalScope::Session {
                    self.permissions.retain(request, prepared.grants)?;
                }
                Ok(prepared.runner)
            });
        match result {
            Ok(runner) => runner,
            Err(error) => Arc::new(RejectedRunner(error)),
        }
    }
}

struct RejectedRunner(ProcessRunnerError);

impl ProcessRunner for RejectedRunner {
    fn run<'a>(
        &'a self,
        _intent: ProcessActionIntent,
        _context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async { Err(self.0.clone()) })
    }
}

fn normalize_grants(rules: &mut Vec<PathAccessRule>) {
    rules.sort_by(|left, right| {
        left.path()
            .components()
            .count()
            .cmp(&right.path().components().count())
            .then_with(|| left.path().cmp(right.path()))
            .then_with(|| {
                (left.access() != PathAccess::ReadWrite)
                    .cmp(&(right.access() != PathAccess::ReadWrite))
            })
    });
    let mut retained = Vec::with_capacity(rules.len());
    for rule in rules.drain(..) {
        if !retained.iter().any(|ancestor: &PathAccessRule| {
            rule.path().starts_with(ancestor.path()) && ancestor.access().covers(rule.access())
        }) {
            retained.push(rule);
        }
    }
    *rules = retained;
}

#[cfg(test)]
mod tests;
