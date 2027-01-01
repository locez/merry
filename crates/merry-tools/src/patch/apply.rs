use std::{
    fs,
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

use merry_runtime::{
    ActionExecutionEvidence, ToolExecutionError, ToolExecutionOutcome,
    WorkspacePatchExecutionEvidence,
};

#[cfg(test)]
use crate::trace::{
    maybe_run_patch_test_after_write_hook, maybe_run_patch_test_before_mutation_hook,
};
use crate::{
    APPLY_PATCH_TOOL,
    errors::{BlockingToolError, DomainError, ERROR_WRITE_FAILED, failed_outcome},
    file::read_bounded,
    path::{open_file_for_patch, open_file_for_patch_create_new, open_file_for_read},
};

use super::{
    envelope::{WorkspacePatchSuccess, WorkspacePatchSuccessChange},
    plan::{
        WorkspacePatchFileMode, WorkspacePatchFilePlan, WorkspacePatchPlan,
        read_patch_preimage_for_path,
    },
    types::count_file_lines,
};

pub(super) fn execute_apply_patch_plan(
    plan: WorkspacePatchPlan,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    if is_cancelled() {
        return Err(ToolExecutionError::Cancelled);
    }

    let mut written_changes = Vec::with_capacity(plan.changes.len());
    let mut evidence_changes = Vec::with_capacity(plan.changes.len());
    let mut model_paths = Vec::with_capacity(plan.changes.len());

    for change in plan.changes {
        if is_cancelled() {
            return Err(ToolExecutionError::Cancelled);
        }
        let relative_display = change.relative.display.clone();
        let model_display = change.relative.model_display().to_owned();
        let operation = change.mode.operation_kind();
        let ignored_context_hunks = change.ignored_context_hunks;
        let lines_before = change.lines_before;
        let content_after = match execute_apply_patch_file_plan(&change, is_cancelled) {
            Ok(content_after) => content_after,
            Err(PatchFileWriteError::Outcome(outcome)) => return Ok(*outcome),
            Err(PatchFileWriteError::Cancelled) => return Err(ToolExecutionError::Cancelled),
        };
        let lines_after = count_file_lines(&content_after);
        change
            .push_change_evidence_for(&content_after, &mut evidence_changes)
            .map_err(|error| {
                ToolExecutionError::infrastructure(format!(
                    "workspace patch execution evidence was invalid: {error}"
                ))
            })?;
        let (moved_to, moved_model) = match &change.move_to {
            Some(d) => (
                Some(d.relative.display.clone()),
                Some(d.relative.model_display().to_owned()),
            ),
            None => (None, None),
        };
        written_changes.push(WorkspacePatchSuccessChange {
            path: relative_display,
            moved_to,
            op: operation,
            hunks: change.hunks,
            lines_before,
            lines_after,
            bytes_before: change.bytes_before,
            bytes_after: content_after.len(),
            ignored_context_hunks,
            lines: change.lines,
        });
        model_paths.push((model_display, moved_model));
    }

    let evidence =
        WorkspacePatchExecutionEvidence::from_changes(evidence_changes).map_err(|error| {
            ToolExecutionError::infrastructure(format!(
                "workspace patch execution evidence was invalid: {error}"
            ))
        })?;
    let payload = WorkspacePatchSuccess {
        ok: true,
        tool: APPLY_PATCH_TOOL.to_owned(),
        changes: written_changes,
    };
    Ok(ToolExecutionOutcome::succeeded_json(
        serde_json::to_string(&payload).expect("workspace patch success envelope serializes"),
    )
    .with_model_text(payload.model_text(&model_paths))
    .with_execution_evidence(ActionExecutionEvidence::WorkspacePatch(evidence)))
}

enum PatchFileWriteError {
    Outcome(Box<ToolExecutionOutcome>),
    Cancelled,
}

/// Opens the planned file with the access mode its operation needs.
///
/// An update rewrites the file, so it opens read-write. A delete only reads the
/// file to verify its preimage and then unlinks it, so it opens read-only:
/// removal needs write permission on the parent directory, not on the file.
fn open_planned_patch_file(plan: &WorkspacePatchFilePlan) -> Result<fs::File, DomainError> {
    if plan.move_to.is_some() {
        return open_file_for_read(&plan.path);
    }
    match plan.mode {
        WorkspacePatchFileMode::CreateNew => open_file_for_patch_create_new(&plan.path),
        WorkspacePatchFileMode::UpdateExisting => open_file_for_patch(&plan.path),
        WorkspacePatchFileMode::DeleteExisting => open_file_for_read(&plan.path),
    }
}

fn execute_apply_patch_file_plan(
    plan: &WorkspacePatchFilePlan,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<String, PatchFileWriteError> {
    let relative_display = plan.relative.display.clone();
    if is_cancelled() {
        return Err(PatchFileWriteError::Cancelled);
    }

    #[cfg(test)]
    maybe_run_patch_test_before_mutation_hook(&plan.path);

    let mut file = match open_planned_patch_file(plan) {
        Ok(file) => file,
        Err(error) => {
            return Err(PatchFileWriteError::Outcome(Box::new(failed_outcome(
                APPLY_PATCH_TOOL,
                error.code,
                error.message,
                Some(relative_display),
            ))));
        }
    };
    // Re-read the preimage immediately before the mutation. This closes the
    // window between planning and acting: an edit, replacement, or removal that
    // landed after the plan was built must fail here instead of overwriting or
    // unlinking bytes the caller never saw. Updates, moves, and deletes share
    // it so a stale delete or move cannot report evidence for content it did
    // not remove.
    if plan.mode != WorkspacePatchFileMode::CreateNew {
        match read_bounded(&mut file, plan.max_read_bytes, is_cancelled) {
            Ok(bytes) if bytes == plan.content_before.as_bytes() => {}
            Ok(_) => {
                return Err(PatchFileWriteError::Outcome(Box::new(failed_outcome(
                    APPLY_PATCH_TOOL,
                    ERROR_WRITE_FAILED,
                    "workspace file changed after the patch was planned; re-read the target file and submit a fresh patch",
                    Some(relative_display),
                ))));
            }
            Err(BlockingToolError::Domain(error)) => {
                return Err(PatchFileWriteError::Outcome(Box::new(failed_outcome(
                    APPLY_PATCH_TOOL,
                    error.code,
                    error.message,
                    Some(relative_display),
                ))));
            }
            Err(BlockingToolError::Cancelled) => return Err(PatchFileWriteError::Cancelled),
        }
    }
    if plan.mode == WorkspacePatchFileMode::DeleteExisting {
        drop(file);
        return delete_apply_patch_file(plan, relative_display);
    }
    if let Some(dest) = &plan.move_to {
        drop(file);
        if is_cancelled() {
            return Err(PatchFileWriteError::Cancelled);
        }
        let dest_display = dest.relative.display.clone();
        let dest_file = open_file_for_patch_create_new(&dest.path).map_err(|error| {
            PatchFileWriteError::Outcome(Box::new(failed_outcome(
                APPLY_PATCH_TOOL,
                error.code,
                error.message,
                Some(dest_display.clone()),
            )))
        })?;
        let content_after =
            write_and_verify_patch_file(dest_file, &dest.path, &plan.replacement, dest_display)?;
        delete_apply_patch_file(plan, relative_display)?;
        return Ok(content_after);
    }
    write_and_verify_patch_file(file, &plan.path, &plan.replacement, relative_display)
}

fn write_and_verify_patch_file(
    mut file: fs::File,
    target_path: &Path,
    replacement: &str,
    display: String,
) -> Result<String, PatchFileWriteError> {
    let fail = |code, msg: &str| {
        PatchFileWriteError::Outcome(Box::new(failed_outcome(
            APPLY_PATCH_TOOL,
            code,
            msg,
            Some(display.clone()),
        )))
    };
    file.seek(SeekFrom::Start(0))
        .map_err(|_| fail(ERROR_WRITE_FAILED, "could not seek workspace file"))?;
    file.write_all(replacement.as_bytes())
        .map_err(|_| fail(ERROR_WRITE_FAILED, "could not write workspace file"))?;
    file.set_len(replacement.len() as u64)
        .map_err(|_| fail(ERROR_WRITE_FAILED, "could not truncate workspace file"))?;
    file.sync_all()
        .map_err(|_| fail(ERROR_WRITE_FAILED, "could not sync workspace file"))?;
    drop(file);

    #[cfg(test)]
    maybe_run_patch_test_after_write_hook(target_path);

    let content_after =
        match read_patch_preimage_for_path(target_path, replacement.len(), &|| false) {
            Ok(content) => content,
            Err(BlockingToolError::Domain(error)) => return Err(fail(error.code, &error.message)),
            Err(BlockingToolError::Cancelled) => {
                unreachable!("post-write readback is not cancellable")
            }
        };
    if content_after != replacement {
        return Err(fail(
            ERROR_WRITE_FAILED,
            "workspace patch verification failed after write",
        ));
    }
    Ok(content_after)
}

/// Unlinks a planned file whose preimage was verified immediately before this
/// call.
///
/// Deletion is verified the same way a write is: the plan recorded the exact
/// preimage and byte count, the caller compared the current bytes against it,
/// and success requires the path to be absent afterwards. A partial or blocked
/// removal therefore reports a failure instead of claiming the file is gone.
fn delete_apply_patch_file(
    plan: &WorkspacePatchFilePlan,
    relative_display: String,
) -> Result<String, PatchFileWriteError> {
    if fs::remove_file(&plan.path).is_err() {
        return Err(PatchFileWriteError::Outcome(Box::new(failed_outcome(
            APPLY_PATCH_TOOL,
            ERROR_WRITE_FAILED,
            "could not delete workspace file",
            Some(relative_display),
        ))));
    }

    #[cfg(test)]
    maybe_run_patch_test_after_write_hook(&plan.path);

    match fs::symlink_metadata(&plan.path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        _ => Err(PatchFileWriteError::Outcome(Box::new(failed_outcome(
            APPLY_PATCH_TOOL,
            ERROR_WRITE_FAILED,
            "workspace file still exists after delete",
            Some(relative_display),
        )))),
    }
}
