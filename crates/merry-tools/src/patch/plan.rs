use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use merry_core::PendingToolCall;
use merry_runtime::{
    ActionProposal, ActionProposalError, ActionProposalEvidence, PathAccessRule, ToolActionKind,
    ToolActionPreflight, ToolExecutionError, ToolExecutionOutcome, WorkspacePatchChangeEvidence,
    WorkspacePatchProposal,
};

use crate::{
    APPLY_PATCH_TOOL,
    errors::{
        BlockingToolError, DomainError, ERROR_FILE_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_FILE_TOO_LARGE, ERROR_INVALID_ARGUMENTS, ERROR_NOT_FILE, ERROR_NOT_UTF8,
        ERROR_PATCH_NOOP, ERROR_PATCH_SYNTAX, ERROR_PATH_DENIED, ERROR_PROPOSAL_MISMATCH,
        ERROR_READ_FAILED, PathValidationError, WORKSPACE_PATCH_PLAN_CHANGED_MESSAGE,
        failed_outcome, file_not_found_message,
    },
    external_tree::ExternalWriteKind,
    file::{decode_utf8, read_bounded},
    path::{
        NewWorkspacePath, ValidatedToolPath, open_file_for_read, resolve_existing_path,
        resolve_new_file_path,
    },
    state::WorkspaceToolState,
};

use super::{
    ApplyPatchInput,
    apply::execute_apply_patch_plan,
    envelope::{WorkspacePatchOperationKind, WorkspacePatchSuccessLine},
    parse::parse_apply_patch,
    permissions::{
        collect_patch_write_permission_requirement, ensure_not_denied_absolute_path,
        validate_patch_write_boundary,
    },
    types::{
        WorkspacePatchFile, WorkspacePatchHunk, WorkspacePatchOperation,
        build_new_file_replacement, build_patch_replacement, count_file_lines,
        stable_content_fingerprint,
    },
};

#[cfg(test)]
pub(crate) fn apply_patch_blocking(
    state: &WorkspaceToolState,
    args: ApplyPatchInput,
) -> ToolExecutionOutcome {
    apply_patch_blocking_checked(state, args, None, &[], &|| false)
        .expect("uncancelled workspace patch should not return cancellation")
}

pub(crate) fn propose_apply_patch_blocking_checked(
    state: &WorkspaceToolState,
    args: ApplyPatchInput,
    call: &PendingToolCall,
    approved_path_grants: &[PathAccessRule],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ToolActionPreflight, ToolExecutionError> {
    match plan_apply_patch_blocking_checked(state, args, approved_path_grants, is_cancelled) {
        Ok(WorkspacePatchPlanOutcome::Planned(plan)) => {
            let changes = plan
                .change_evidence()
                .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            let patch = WorkspacePatchProposal::from_changes(changes)
                .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            let subject = plan.subject();
            let proposal = ActionProposal::new(
                call,
                ToolActionKind::WorkspaceWrite,
                "workspace patch",
                subject.clone(),
                plan.summary(),
                ActionProposalEvidence::WorkspacePatch(patch),
            )
            .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            Ok(ToolActionPreflight::Proposal(proposal))
        }
        Ok(WorkspacePatchPlanOutcome::Failure(outcome)) => {
            Ok(ToolActionPreflight::Outcome(*outcome))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn apply_patch_blocking_checked(
    state: &WorkspaceToolState,
    args: ApplyPatchInput,
    approved_proposal: Option<&WorkspacePatchProposal>,
    approved_path_grants: &[PathAccessRule],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    match plan_apply_patch_blocking_checked(state, args, approved_path_grants, is_cancelled)? {
        WorkspacePatchPlanOutcome::Planned(plan) => {
            if let Some(approved) = approved_proposal
                && match_approved_patch_proposal(approved, &plan).is_err()
            {
                return Ok(proposal_mismatch_outcome(plan.subject()));
            }
            let paths = plan
                .changes
                .iter()
                .flat_map(|change| {
                    std::iter::once(change.path.clone())
                        .chain(change.move_to.as_ref().map(|dest| dest.path.clone()))
                })
                .collect::<Vec<_>>();
            let outcome = execute_apply_patch_plan(plan, is_cancelled)?;
            if let Some(policy) = &state.external_tree_policy
                && let Err(error) = policy.on_writes_committed(&paths)
            {
                tracing::warn!(
                    error = %error,
                    "external tree post-write hook reported an error after patch"
                );
            }
            Ok(outcome)
        }
        WorkspacePatchPlanOutcome::Failure(outcome) => Ok(*outcome),
    }
}

fn plan_apply_patch_blocking_checked(
    state: &WorkspaceToolState,
    args: ApplyPatchInput,
    approved_path_grants: &[PathAccessRule],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchPlanOutcome, ToolExecutionError> {
    if is_cancelled() {
        return Err(ToolExecutionError::Cancelled);
    }

    if args.patch.trim().is_empty() {
        return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
            failed_outcome(
                APPLY_PATCH_TOOL,
                ERROR_INVALID_ARGUMENTS,
                "workspace patch must not be empty",
                None::<String>,
            ),
        )));
    }

    if args.patch.contains('\0') {
        return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
            failed_outcome(
                APPLY_PATCH_TOOL,
                ERROR_INVALID_ARGUMENTS,
                "workspace patch must not contain NUL bytes",
                None::<String>,
            ),
        )));
    }

    if args.patch.len() > state.limits.max_patch_bytes {
        return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
            failed_outcome(
                APPLY_PATCH_TOOL,
                ERROR_INVALID_ARGUMENTS,
                "workspace patch payload exceeds the configured byte limit; retry with the smallest unique hunk needed for the edit",
                None::<String>,
            ),
        )));
    }

    let patch = match parse_apply_patch(&args.patch) {
        Ok(patch) => patch,
        Err(error) => {
            return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
                failed_outcome(APPLY_PATCH_TOOL, error.code, error.message, error.path),
            )));
        }
    };

    match collect_patch_write_permission_requirement(state, &patch.files, approved_path_grants) {
        Ok(Some(requirement)) => return Err(ToolExecutionError::permission_required(requirement)),
        Ok(None) => {}
        Err(error) => {
            return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
                failed_outcome(APPLY_PATCH_TOOL, error.code, error.message, None::<String>),
            )));
        }
    }

    let mut changes = Vec::with_capacity(patch.files.len());
    let mut planned_creates = BTreeSet::new();
    for file_patch in patch.files {
        if is_cancelled() {
            return Err(ToolExecutionError::Cancelled);
        }
        match plan_apply_patch_file(state, file_patch, is_cancelled) {
            Ok(change) => {
                let target = match (&change.mode, &change.move_to) {
                    (WorkspacePatchFileMode::CreateNew, _) => {
                        Some((&change.path, &change.relative.display))
                    }
                    (_, Some(d)) => Some((&d.path, &d.relative.display)),
                    _ => None,
                };
                if let Some((p, display)) = target
                    && !planned_creates.insert(p.clone())
                {
                    let msg = format!("workspace patch targets `{display}` more than once");
                    return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
                        failed_outcome(
                            APPLY_PATCH_TOOL,
                            ERROR_PATCH_SYNTAX,
                            msg,
                            Some(display.clone()),
                        ),
                    )));
                }
                changes.push(change);
            }
            Err(WorkspacePatchFilePlanError::Domain { error, path }) => {
                return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
                    failed_outcome(APPLY_PATCH_TOOL, error.code, error.message, Some(path)),
                )));
            }
            Err(WorkspacePatchFilePlanError::Path(error)) => {
                return Ok(WorkspacePatchPlanOutcome::Failure(Box::new(
                    failed_outcome(APPLY_PATCH_TOOL, error.code, error.message, error.path),
                )));
            }
            Err(WorkspacePatchFilePlanError::Cancelled) => {
                return Err(ToolExecutionError::Cancelled);
            }
        }
    }

    Ok(WorkspacePatchPlanOutcome::Planned(WorkspacePatchPlan {
        changes,
    }))
}

#[derive(Debug)]
enum WorkspacePatchPlanOutcome {
    Planned(WorkspacePatchPlan),
    Failure(Box<ToolExecutionOutcome>),
}

#[derive(Debug)]
pub(super) struct WorkspacePatchPlan {
    pub(super) changes: Vec<WorkspacePatchFilePlan>,
}

impl WorkspacePatchPlan {
    fn subject(&self) -> String {
        match self.changes.as_slice() {
            [change] => match &change.move_to {
                Some(dest) => format!("{} -> {}", change.relative.display, dest.relative.display),
                None => change.relative.display.clone(),
            },
            changes => format!("{} files", changes.len()),
        }
    }

    fn change_evidence(&self) -> Result<Vec<WorkspacePatchChangeEvidence>, ActionProposalError> {
        let mut evidence = Vec::with_capacity(self.changes.len());
        for change in &self.changes {
            change.push_change_evidence_for(&change.replacement, &mut evidence)?;
        }
        Ok(evidence)
    }

    fn summary(&self) -> String {
        match self.changes.as_slice() {
            [change] => change.summary(),
            changes => {
                let bytes_before = changes.iter().fold(0usize, |sum, change| {
                    sum.saturating_add(change.bytes_before)
                });
                let bytes_after = changes
                    .iter()
                    .fold(0usize, |sum, change| sum.saturating_add(change.bytes_after));
                let lines_before = changes.iter().fold(0usize, |sum, change| {
                    sum.saturating_add(change.lines_before)
                });
                let lines_after = changes
                    .iter()
                    .fold(0usize, |sum, change| sum.saturating_add(change.lines_after));
                format!(
                    "Apply workspace patch to {} files ({} -> {} lines, {} -> {} bytes).",
                    changes.len(),
                    lines_before,
                    lines_after,
                    bytes_before,
                    bytes_after
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkspacePatchFileMode {
    CreateNew,
    UpdateExisting,
    DeleteExisting,
}

impl WorkspacePatchFileMode {
    /// Names the operation recorded in the success envelope.
    pub(super) fn operation_kind(self) -> WorkspacePatchOperationKind {
        match self {
            Self::CreateNew => WorkspacePatchOperationKind::Add,
            Self::UpdateExisting => WorkspacePatchOperationKind::Update,
            Self::DeleteExisting => WorkspacePatchOperationKind::Delete,
        }
    }
}

#[derive(Debug)]
pub(super) struct WorkspacePatchMoveTarget {
    pub(super) relative: ValidatedToolPath,
    pub(super) path: PathBuf,
}

#[derive(Debug)]
pub(super) struct WorkspacePatchFilePlan {
    pub(super) relative: ValidatedToolPath,
    pub(super) path: PathBuf,
    pub(super) move_to: Option<WorkspacePatchMoveTarget>,
    pub(super) content_before: String,
    pub(super) replacement: String,
    pub(super) preimage_bytes: usize,
    pub(super) replacement_bytes: usize,
    pub(super) bytes_before: usize,
    pub(super) bytes_after: usize,
    /// Line counts of the planned preimage and replacement.
    ///
    /// They are stored beside the byte counts so every consumer of a plan
    /// reports the same numbers without rescanning the file content, and so a
    /// proposal summary cannot drift from the change it describes.
    pub(super) lines_before: usize,
    pub(super) lines_after: usize,
    pub(super) hunks: usize,
    pub(super) ignored_context_hunks: usize,
    pub(super) lines: Vec<WorkspacePatchSuccessLine>,
    pub(super) max_read_bytes: usize,
    pub(super) mode: WorkspacePatchFileMode,
}

impl WorkspacePatchFilePlan {
    /// Describes the planned change for proposal and audit text.
    ///
    /// Reviewers reason about a change in lines, so the summary leads with the
    /// line counts and keeps byte counts as the secondary file-size measure.
    fn summary(&self) -> String {
        if self.mode == WorkspacePatchFileMode::DeleteExisting {
            return format!(
                "Delete {} ({} lines, {} bytes).",
                self.relative.display, self.lines_before, self.bytes_before
            );
        }
        let counts = format!(
            "({} -> {} lines, {} -> {} bytes).",
            self.lines_before, self.lines_after, self.bytes_before, self.bytes_after
        );
        match &self.move_to {
            Some(dest) if self.hunks == 0 => format!(
                "Move {} -> {} ({} lines, {} bytes).",
                self.relative.display, dest.relative.display, self.lines_before, self.bytes_before
            ),
            Some(dest) => format!(
                "Move {} -> {} and apply {} hunk(s) {counts}",
                self.relative.display, dest.relative.display, self.hunks
            ),
            None => format!(
                "Apply {} hunk(s) in {} {counts}",
                self.hunks, self.relative.display
            ),
        }
    }

    pub(super) fn push_change_evidence_for(
        &self,
        content_after: &str,
        out: &mut Vec<WorkspacePatchChangeEvidence>,
    ) -> Result<(), ActionProposalError> {
        let mk = WorkspacePatchChangeEvidence::new;
        let (b, a) = (self.bytes_before, content_after.len());
        let bfp = stable_content_fingerprint(self.content_before.as_bytes());
        let afp = stable_content_fingerprint(content_after.as_bytes());
        if let Some(dest) = &self.move_to {
            let efp = stable_content_fingerprint(b"");
            out.push(mk(&self.relative.display, b, 0, b, 0, &bfp, &efp)?);
            out.push(mk(&dest.relative.display, 0, a, 0, a, &efp, &afp)?);
            return Ok(());
        }
        let (p, r) = (self.preimage_bytes, self.replacement_bytes);
        out.push(mk(&self.relative.display, p, r, b, a, &bfp, &afp)?);
        Ok(())
    }
}

fn match_approved_patch_proposal(
    approved: &WorkspacePatchProposal,
    plan: &WorkspacePatchPlan,
) -> Result<(), ()> {
    let planned_changes = plan.change_evidence().map_err(|_| ())?;
    (approved.changes() == planned_changes.as_slice())
        .then_some(())
        .ok_or(())
}

fn proposal_mismatch_outcome(path: String) -> ToolExecutionOutcome {
    failed_outcome(
        APPLY_PATCH_TOOL,
        ERROR_PROPOSAL_MISMATCH,
        WORKSPACE_PATCH_PLAN_CHANGED_MESSAGE,
        Some(path),
    )
}

fn plan_apply_patch_file(
    state: &WorkspaceToolState,
    file_patch: WorkspacePatchFile,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchFilePlan, WorkspacePatchFilePlanError> {
    match file_patch.operation {
        WorkspacePatchOperation::Add { lines } => {
            let relative = state
                .validate_path_argument(&file_patch.path)
                .map_err(WorkspacePatchFilePlanError::Path)?;
            let display = relative.display.clone();
            let path = resolve_validated_new_patch_path(state, &relative, is_cancelled)?;
            plan_new_apply_patch_file(relative, path, lines, state, is_cancelled)
                .map_err(|error| file_plan_error(error, display))
        }
        WorkspacePatchOperation::Update { move_to, hunks } => {
            let (relative, path) =
                resolve_existing_patch_path(state, &file_patch.path, is_cancelled)?;
            let move_to = move_to
                .map(|dest| {
                    resolve_move_target(state, &relative, &dest, hunks.is_empty(), is_cancelled)
                })
                .transpose()?;
            let display = relative.display.clone();
            plan_resolved_apply_patch_file(
                relative,
                path,
                move_to,
                hunks,
                file_patch.ignored_context_hunks,
                state,
                is_cancelled,
            )
            .map_err(|error| file_plan_error(error, display))
        }
        WorkspacePatchOperation::Delete => {
            let (relative, path) =
                resolve_existing_patch_path(state, &file_patch.path, is_cancelled)?;
            let display = relative.display.clone();
            plan_resolved_apply_patch_delete(relative, path, state, is_cancelled)
                .map_err(|error| file_plan_error(error, display))
        }
    }
}

fn resolve_move_target(
    state: &WorkspaceToolState,
    src: &ValidatedToolPath,
    dest_raw: &str,
    empty_hunks: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchMoveTarget, WorkspacePatchFilePlanError> {
    let relative = state
        .validate_path_argument(dest_raw)
        .map_err(WorkspacePatchFilePlanError::Path)?;
    if empty_hunks && relative.display == src.display {
        let msg = format!(
            "workspace patch moves `{}` to the same path with no edits, so nothing would change",
            src.display
        );
        return Err(WorkspacePatchFilePlanError::Domain {
            error: DomainError::new(ERROR_PATCH_NOOP, msg),
            path: src.display.clone(),
        });
    }
    let path = resolve_validated_new_patch_path(state, &relative, is_cancelled)?;
    Ok(WorkspacePatchMoveTarget { relative, path })
}

fn resolve_validated_new_patch_path(
    state: &WorkspaceToolState,
    relative: &ValidatedToolPath,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, WorkspacePatchFilePlanError> {
    let err = |error| WorkspacePatchFilePlanError::Domain {
        error,
        path: relative.display.clone(),
    };
    validate_patch_write_boundary(state, relative).map_err(err)?;
    if is_cancelled() {
        return Err(WorkspacePatchFilePlanError::Cancelled);
    }
    let path = match resolve_new_file_path(relative, std::iter::once(&state.root)).map_err(err)? {
        NewWorkspacePath::Missing(path) => path,
        NewWorkspacePath::Existing => {
            return Err(err(DomainError::new(
                ERROR_FILE_ALREADY_EXISTS,
                "workspace file already exists",
            )));
        }
    };
    ensure_not_denied_absolute_path(state, &path).map_err(err)?;
    Ok(path)
}

/// Resolves the workspace path of a file that a patch section edits or deletes.
fn resolve_existing_patch_path(
    state: &WorkspaceToolState,
    requested: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(ValidatedToolPath, PathBuf), WorkspacePatchFilePlanError> {
    let relative = state
        .validate_path_argument(requested)
        .map_err(WorkspacePatchFilePlanError::Path)?;
    let err = |error| WorkspacePatchFilePlanError::Domain {
        error,
        path: relative.display.clone(),
    };
    validate_patch_write_boundary(state, &relative).map_err(err)?;
    if is_cancelled() {
        return Err(WorkspacePatchFilePlanError::Cancelled);
    }
    let path = resolve_existing_path(&relative, std::iter::once(&state.root))
        .map_err(err)?
        .ok_or_else(|| {
            err(DomainError::new(
                ERROR_FILE_NOT_FOUND,
                file_not_found_message(&relative),
            ))
        })?;
    ensure_not_denied_absolute_path(state, &path).map_err(err)?;
    Ok((relative, path))
}

/// Maps a blocking tool error onto a file-plan failure for the requested path.
fn file_plan_error(error: BlockingToolError, path: String) -> WorkspacePatchFilePlanError {
    match error {
        BlockingToolError::Domain(error) => WorkspacePatchFilePlanError::Domain { error, path },
        BlockingToolError::Cancelled => WorkspacePatchFilePlanError::Cancelled,
    }
}

#[derive(Debug)]
enum WorkspacePatchFilePlanError {
    Path(PathValidationError),
    Domain { error: DomainError, path: String },
    Cancelled,
}

fn plan_resolved_apply_patch_file(
    relative: ValidatedToolPath,
    path: PathBuf,
    move_to: Option<WorkspacePatchMoveTarget>,
    hunks: Vec<WorkspacePatchHunk>,
    ignored_context_hunks: usize,
    state: &WorkspaceToolState,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchFilePlan, BlockingToolError> {
    let content = read_patch_preimage(&path, state, is_cancelled)?;

    if is_cancelled() {
        return Err(BlockingToolError::Cancelled);
    }

    let replacement = build_patch_replacement(&content, &hunks)?;
    check_write_limit(state, replacement.text.len())?;
    let len = replacement.text.len();
    if let Some(dest) = &move_to {
        authorize_external_write(state, ExternalWriteKind::Delete, &path, 0)?;
        authorize_external_write(state, ExternalWriteKind::Create, &dest.path, len)?;
    } else {
        authorize_external_write(state, ExternalWriteKind::Update, &path, len)?;
    }

    Ok(WorkspacePatchFilePlan {
        relative,
        path,
        move_to,
        lines_before: count_file_lines(&content),
        lines_after: count_file_lines(&replacement.text),
        bytes_before: content.len(),
        bytes_after: replacement.text.len(),
        preimage_bytes: replacement.preimage_bytes,
        replacement_bytes: replacement.replacement_bytes,
        hunks: hunks.len(),
        ignored_context_hunks,
        lines: replacement.lines,
        content_before: content,
        replacement: replacement.text,
        max_read_bytes: state.limits.max_read_bytes,
        mode: WorkspacePatchFileMode::UpdateExisting,
    })
}

/// Plans the removal of an existing file.
///
/// The plan keeps the preimage bytes and the file size so evidence, approval,
/// and write-time verification use the same contract as an update: the file is
/// read and compared before it is unlinked.
fn plan_resolved_apply_patch_delete(
    relative: ValidatedToolPath,
    path: PathBuf,
    state: &WorkspaceToolState,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchFilePlan, BlockingToolError> {
    let content = read_patch_preimage(&path, state, is_cancelled)?;

    if is_cancelled() {
        return Err(BlockingToolError::Cancelled);
    }
    authorize_external_write(state, ExternalWriteKind::Delete, &path, 0)?;

    Ok(WorkspacePatchFilePlan {
        lines_before: count_file_lines(&content),
        lines_after: 0,
        bytes_before: content.len(),
        bytes_after: 0,
        preimage_bytes: content.len(),
        replacement_bytes: 0,
        hunks: 0,
        ignored_context_hunks: 0,
        lines: Vec::new(),
        content_before: content,
        replacement: String::new(),
        relative,
        path,
        move_to: None,
        max_read_bytes: state.limits.max_read_bytes,
        mode: WorkspacePatchFileMode::DeleteExisting,
    })
}

fn plan_new_apply_patch_file(
    relative: ValidatedToolPath,
    path: PathBuf,
    lines: Vec<String>,
    state: &WorkspaceToolState,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WorkspacePatchFilePlan, BlockingToolError> {
    if is_cancelled() {
        return Err(BlockingToolError::Cancelled);
    }

    let replacement = build_new_file_replacement(&lines);
    check_write_limit(state, replacement.text.len())?;
    authorize_external_write(
        state,
        ExternalWriteKind::Create,
        &path,
        replacement.text.len(),
    )?;

    Ok(WorkspacePatchFilePlan {
        relative,
        path,
        move_to: None,
        lines_before: 0,
        lines_after: count_file_lines(&replacement.text),
        bytes_before: 0,
        bytes_after: replacement.text.len(),
        preimage_bytes: replacement.preimage_bytes,
        replacement_bytes: replacement.replacement_bytes,
        hunks: 1,
        ignored_context_hunks: 0,
        lines: replacement.lines,
        content_before: String::new(),
        replacement: replacement.text,
        max_read_bytes: state.limits.max_read_bytes,
        mode: WorkspacePatchFileMode::CreateNew,
    })
}

fn check_write_limit(state: &WorkspaceToolState, len: usize) -> Result<(), BlockingToolError> {
    if len > state.limits.max_write_bytes {
        let m = "workspace patch result exceeds the configured write limit";
        return Err(DomainError::new(ERROR_FILE_TOO_LARGE, m).into());
    }
    Ok(())
}

fn authorize_external_write(
    state: &WorkspaceToolState,
    kind: ExternalWriteKind,
    path: &Path,
    byte_len: usize,
) -> Result<(), BlockingToolError> {
    let Some(policy) = &state.external_tree_policy else {
        return Ok(());
    };
    policy
        .authorize_write(kind, path, byte_len)
        .map_err(|message| BlockingToolError::Domain(DomainError::new(ERROR_PATH_DENIED, message)))
}

fn read_patch_preimage(
    path: &Path,
    state: &WorkspaceToolState,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<String, BlockingToolError> {
    read_patch_preimage_for_path(path, state.limits.max_read_bytes, is_cancelled)
}

pub(super) fn read_patch_preimage_for_path(
    path: &Path,
    max_read_bytes: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<String, BlockingToolError> {
    if is_cancelled() {
        return Err(BlockingToolError::Cancelled);
    }

    let pre_open_metadata = fs::symlink_metadata(path).map_err(|_| {
        DomainError::new(
            ERROR_READ_FAILED,
            "could not inspect workspace file metadata",
        )
    })?;
    if pre_open_metadata.file_type().is_symlink() {
        return Err(DomainError::new(ERROR_PATH_DENIED, "workspace path uses a symlink").into());
    }
    if !pre_open_metadata.is_file() {
        return Err(
            DomainError::new(ERROR_NOT_FILE, "workspace path is not a regular file").into(),
        );
    }

    let mut file = open_file_for_read(path)?;
    let bytes = read_bounded(&mut file, max_read_bytes, is_cancelled)?;
    // A patch edits text, so a NUL byte means the caller is about to make
    // nonsense of a binary file. That is a patch decision rather than a read
    // policy, which is why `read_file` still returns such bytes.
    if bytes.contains(&0) {
        return Err(DomainError::new(ERROR_NOT_UTF8, "workspace file appears to be binary").into());
    }
    Ok(decode_utf8(bytes)?)
}
