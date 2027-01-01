//! Full result artifact of a successful `apply_patch` call.
//!
//! These types are the single definition of that payload: the tool serializes
//! them and presentation consumers deserialize them, so a field cannot drift
//! between the writer and a reader in another crate. The model receives a
//! separate operation summary.

use std::{borrow::Cow, fmt::Write as _};

use serde::{Deserialize, Serialize};

/// Shared character budget for the bounded diff snippet in `apply_patch` `model_text`.
pub(crate) const MAX_PATCH_MODEL_DIFF_CHARS: usize = 3_000;

/// Successful `apply_patch` result with one entry per changed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePatchSuccess {
    pub ok: bool,
    pub tool: String,
    pub changes: Vec<WorkspacePatchSuccessChange>,
}

impl WorkspacePatchSuccess {
    pub(crate) fn model_text(&self, model_paths: &[(String, Option<String>)]) -> String {
        let notice = |n: usize| format!("... (+{n} more diff lines omitted)");
        let mut text = "Applied patch:".to_owned();
        let (mut total_diff, mut reserved) = (0usize, text.chars().count());
        let mut entries = Vec::with_capacity(self.changes.len());
        for (change, (display, moved_display)) in self.changes.iter().zip(model_paths) {
            let dest = moved_display.as_deref().or(change.moved_to.as_deref());
            let (op, lines) = match change.op {
                WorkspacePatchOperationKind::Add => ("added", change.lines.as_slice()),
                WorkspacePatchOperationKind::Update => (
                    if dest.is_some() { "moved" } else { "updated" },
                    change.lines.as_slice(),
                ),
                WorkspacePatchOperationKind::Delete => ("deleted", [].as_slice()),
                WorkspacePatchOperationKind::Unknown => ("changed", [].as_slice()),
            };
            let target = match dest {
                Some(dest) => Cow::Owned(format!("{display} -> {dest}")),
                None => Cow::Borrowed(display.as_str()),
            };
            let (b, a, ign) = (
                change.lines_before,
                change.lines_after,
                change.ignored_context_hunks,
            );
            let header = if ign > 0 {
                format!("{op} {target} ({b} -> {a} lines) (ignored {ign} context-only hunks)")
            } else {
                format!("{op} {target} ({b} -> {a} lines)")
            };
            reserved += 1 + header.chars().count();
            total_diff += lines
                .iter()
                .filter(|l| l.kind != WorkspacePatchSuccessLineKind::Unknown)
                .count();
            entries.push((header, lines));
        }
        let mut budget = MAX_PATCH_MODEL_DIFF_CHARS.saturating_sub(reserved);
        let (mut rendered, mut omitted) = (0usize, 0usize);
        for (header, lines) in entries {
            let _ = write!(text, "\n{header}");
            if omitted > 0 {
                continue;
            }
            let (mut last_old, mut last_new) = (None, None);
            for line in lines {
                let Some(formatted) = format_diff_line(line) else {
                    continue;
                };
                let sep =
                    line_jumped(last_old, line.old_line) || line_jumped(last_new, line.new_line);
                let left = total_diff - rendered - 1;
                let tail = usize::from(left > 0) * (1 + notice(left).chars().count());
                let cost = usize::from(sep) * 4 + 1 + formatted.chars().count();
                if cost.saturating_add(tail) > budget {
                    omitted = total_diff - rendered;
                    break;
                }
                if sep {
                    text.push_str("\n---");
                    (last_old, last_new) = (None, None);
                }
                (last_old, last_new) = (line.old_line.or(last_old), line.new_line.or(last_new));
                let _ = write!(text, "\n{formatted}");
                budget -= cost;
                rendered += 1;
            }
        }
        if omitted > 0 {
            let _ = write!(text, "\n{}", notice(omitted));
        }
        text
    }
}

fn line_jumped(prev: Option<usize>, curr: Option<usize>) -> bool {
    matches!((prev, curr), (Some(p), Some(c)) if p.checked_add(1) != Some(c))
}

fn format_diff_line(line: &WorkspacePatchSuccessLine) -> Option<String> {
    let (marker, num) = match line.kind {
        WorkspacePatchSuccessLineKind::Context => (" ", line.new_line.or(line.old_line)),
        WorkspacePatchSuccessLineKind::Remove => (" -", line.old_line.or(line.new_line)),
        WorkspacePatchSuccessLineKind::Add => (" +", line.new_line.or(line.old_line)),
        WorkspacePatchSuccessLineKind::Unknown => return None,
    };
    Some(format!("{:>4}{marker} {}", num.unwrap_or(0), line.text))
}

/// One file change inside a successful `apply_patch` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePatchSuccessChange {
    /// Workspace-relative path using `/` separators.
    pub path: String,
    /// Destination path when the file was renamed via `*** Move to:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    /// File operation that produced this change.
    pub op: WorkspacePatchOperationKind,
    pub hunks: usize,
    pub lines_before: usize,
    pub lines_after: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
    /// Context-only hunks that were dropped from this file's update sections.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ignored_context_hunks: usize,
    /// Hunk lines of the change, empty for an add or delete.
    #[serde(default)]
    pub lines: Vec<WorkspacePatchSuccessLine>,
}

/// File operation that produced a successful change entry.
///
/// A delete and an update that empties a file both end at zero bytes, so the
/// envelope names the operation instead of leaving callers to infer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspacePatchOperationKind {
    Add,
    Update,
    Delete,
    /// An operation this build does not know.
    ///
    /// The tool never writes this variant, but a session recorded by a newer
    /// build must still be readable, so an unknown operation is preserved
    /// instead of failing the whole result.
    #[serde(other)]
    Unknown,
}

/// One line of a change entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePatchSuccessLine {
    pub kind: WorkspacePatchSuccessLineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<usize>,
    pub text: String,
}

/// Kind of one line inside a change entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspacePatchSuccessLineKind {
    Context,
    Remove,
    Add,
    /// A kind this build does not know.
    ///
    /// The serialized envelope is stored output that a newer runtime
    /// may extend, so an unknown kind is preserved as a line the reader ignores
    /// instead of failing the whole result.
    #[serde(other)]
    Unknown,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::{
        WorkspacePatchOperationKind, WorkspacePatchSuccess, WorkspacePatchSuccessChange,
        WorkspacePatchSuccessLine, WorkspacePatchSuccessLineKind,
    };

    #[test]
    fn success_envelope_round_trips_every_field() {
        let envelope = WorkspacePatchSuccess {
            ok: true,
            tool: "apply_patch".to_owned(),
            changes: vec![WorkspacePatchSuccessChange {
                path: "dir/note.txt".to_owned(),
                moved_to: Some("dir/renamed.txt".to_owned()),
                op: WorkspacePatchOperationKind::Update,
                hunks: 1,
                lines_before: 3,
                lines_after: 3,
                bytes_before: 22,
                bytes_after: 24,
                ignored_context_hunks: 2,
                lines: vec![WorkspacePatchSuccessLine {
                    kind: WorkspacePatchSuccessLineKind::Add,
                    old_line: None,
                    new_line: Some(2),
                    text: "newer".to_owned(),
                }],
            }],
        };

        let json = serde_json::to_string(&envelope).expect("envelope should serialize");
        let restored: WorkspacePatchSuccess =
            serde_json::from_str(&json).expect("serialized envelope should deserialize");

        assert_eq!(restored, envelope);
        assert_eq!(restored.changes[0].op, WorkspacePatchOperationKind::Update);
    }

    #[test]
    fn success_envelope_requires_op_and_line_counts() {
        for missing in [
            r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"hello.txt","hunks":1,"lines_before":0,"lines_after":1,"bytes_before":0,"bytes_after":12}]}"#,
            r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"hello.txt","op":"update","hunks":1,"lines_after":1,"bytes_before":0,"bytes_after":12}]}"#,
            r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"hello.txt","op":"update","hunks":1,"lines_before":0,"bytes_before":0,"bytes_after":12}]}"#,
        ] {
            assert!(
                serde_json::from_str::<WorkspacePatchSuccess>(missing).is_err(),
                "missing required field must be rejected: {missing}"
            );
        }
    }

    #[test]
    fn success_envelope_keeps_an_unknown_line_kind_readable() {
        let json = r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"note.txt","op":"update","hunks":1,"lines_before":1,"lines_after":1,"bytes_before":1,"bytes_after":2,
            "lines":[{"kind":"something-new","text":"line"}]}]}"#;

        let restored: WorkspacePatchSuccess =
            serde_json::from_str(json).expect("future line kinds should not fail the result");

        assert_eq!(
            restored.changes[0].lines[0].kind,
            WorkspacePatchSuccessLineKind::Unknown
        );
    }

    #[test]
    fn success_envelope_keeps_an_unknown_operation_readable() {
        let json = r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"note.txt","op":"something-new","hunks":1,"lines_before":1,"lines_after":1,"bytes_before":1,"bytes_after":2}]}"#;

        let restored: WorkspacePatchSuccess =
            serde_json::from_str(json).expect("future operations should not fail the result");

        assert_eq!(restored.changes[0].op, WorkspacePatchOperationKind::Unknown);
    }

    #[test]
    fn success_envelope_omits_absent_optional_fields_when_serializing() {
        let envelope = WorkspacePatchSuccess {
            ok: true,
            tool: "apply_patch".to_owned(),
            changes: vec![WorkspacePatchSuccessChange {
                path: "gone.txt".to_owned(),
                moved_to: None,
                op: WorkspacePatchOperationKind::Delete,
                hunks: 0,
                lines_before: 4,
                lines_after: 0,
                bytes_before: 30,
                bytes_after: 0,
                ignored_context_hunks: 0,
                lines: Vec::new(),
            }],
        };

        let value = serde_json::to_value(&envelope).expect("envelope should serialize");

        assert_eq!(
            value,
            serde_json::json!({
                "ok": true,
                "tool": "apply_patch",
                "changes": [{
                    "path": "gone.txt",
                    "op": "delete",
                    "hunks": 0,
                    "lines_before": 4,
                    "lines_after": 0,
                    "bytes_before": 30,
                    "bytes_after": 0,
                    "lines": []
                }]
            }),
            "the wire shape must stay stable for existing consumers"
        );
    }
}
