//! Decodes `apply_patch` envelopes and unified patch arguments into timeline views.

use crate::{
    apply_patch_argument::{PatchArgumentSectionKind, section_header},
    tui::state::{
        MAX_EXPANDED_PATCH_LINES, PatchChangeView, PatchLineKind, PatchLineView,
        PatchOperationView, TimelineItem,
    },
};
use merry::tools::{
    APPLY_PATCH_TOOL, WorkspacePatchOperationKind, WorkspacePatchSuccess,
    WorkspacePatchSuccessLineKind,
};
use std::collections::HashMap;

pub(super) fn parse_apply_patch_view(
    output: &str,
    patch_argument: Option<&str>,
) -> Option<TimelineItem> {
    // The envelope type is owned by the tool crate, so a field cannot drift
    // between the writer and this reader.
    let output = serde_json::from_str::<WorkspacePatchSuccess>(output).ok()?;
    if !output.ok || output.tool != APPLY_PATCH_TOOL {
        return None;
    }
    let parsed_patch = patch_argument.map(parse_apply_patch_argument);
    let changes = output
        .changes
        .into_iter()
        .map(|change| {
            let operation = match change.op {
                WorkspacePatchOperationKind::Add => PatchOperationView::Add,
                WorkspacePatchOperationKind::Update => PatchOperationView::Update,
                WorkspacePatchOperationKind::Delete => PatchOperationView::Delete,
                // An operation recorded by a newer build still describes a
                // change to a file, so it renders as the historical default
                // instead of falling back to the raw result.
                WorkspacePatchOperationKind::Unknown => PatchOperationView::Update,
            };
            let patch_lines = change
                .lines
                .iter()
                .filter_map(envelope_line_view)
                .collect::<Vec<_>>();
            // Envelopes recorded before the tool echoed hunk lines fall back to
            // the lines of the pending call's own patch argument.
            let mut patch_lines = if patch_lines.is_empty() {
                parsed_patch
                    .as_ref()
                    .and_then(|parsed| parsed.change_lines(&change.path))
                    .cloned()
                    .unwrap_or_default()
            } else {
                patch_lines
            };
            let hunk_added = patch_lines
                .iter()
                .filter(|line| line.kind == PatchLineKind::Add)
                .count();
            let hunk_removed = patch_lines
                .iter()
                .filter(|line| line.kind == PatchLineKind::Remove)
                .count();
            // A delete reports no hunk lines because the whole file leaves at
            // once, so the file's own line count is the honest removal count.
            let (added, removed) = if operation == PatchOperationView::Delete {
                (0, change.lines_before)
            } else {
                (hunk_added, hunk_removed)
            };
            let omitted_lines = patch_lines.len().saturating_sub(MAX_EXPANDED_PATCH_LINES);
            patch_lines.truncate(MAX_EXPANDED_PATCH_LINES);
            PatchChangeView {
                path: change.path,
                operation,
                added,
                removed,
                hunks: change.hunks,
                lines_before: change.lines_before,
                lines_after: change.lines_after,
                bytes_before: change.bytes_before,
                bytes_after: change.bytes_after,
                lines: patch_lines,
                omitted_lines,
            }
        })
        .collect::<Vec<_>>();
    Some(TimelineItem::Patch {
        changes,
        expanded: false,
    })
}

/// Maps one envelope line onto the timeline's line view.
fn envelope_line_view(line: &merry::tools::WorkspacePatchSuccessLine) -> Option<PatchLineView> {
    let kind = match line.kind {
        WorkspacePatchSuccessLineKind::Context => PatchLineKind::Context,
        WorkspacePatchSuccessLineKind::Remove => PatchLineKind::Remove,
        WorkspacePatchSuccessLineKind::Add => PatchLineKind::Add,
        // A line kind this build does not know is left out of the preview
        // instead of hiding the rest of the change.
        WorkspacePatchSuccessLineKind::Unknown => return None,
    };
    Some(PatchLineView {
        kind,
        old_line: line.old_line,
        new_line: line.new_line,
        text: line.text.clone(),
    })
}

#[derive(Debug, Default, Clone)]
struct ParsedPatchArgument {
    changes: HashMap<String, Vec<PatchLineView>>,
}

impl ParsedPatchArgument {
    fn change_lines(&self, path: &str) -> Option<&Vec<PatchLineView>> {
        self.changes.get(path)
    }
}

fn parse_apply_patch_argument(patch: &str) -> ParsedPatchArgument {
    let mut parsed = ParsedPatchArgument::default();
    let mut current_path: Option<String> = None;
    let mut current_lines = Vec::new();
    let mut line_numbers = PatchLineNumbers::default();

    for line in patch.lines() {
        if let Some((kind, path)) = section_header(line) {
            flush_patch_change(&mut parsed, &mut current_path, &mut current_lines);
            current_path = Some(path.to_owned());
            line_numbers = match kind {
                // A created file is numbered from its first line, while an
                // updated or deleted file starts from the hunk headers.
                PatchArgumentSectionKind::Add => PatchLineNumbers {
                    old_next: None,
                    new_next: Some(1),
                },
                PatchArgumentSectionKind::Update | PatchArgumentSectionKind::Delete => {
                    PatchLineNumbers::default()
                }
            };
            continue;
        }
        if line.starts_with("*** ") {
            continue;
        }
        if line.starts_with("@@") {
            if let Some(parsed_numbers) = parse_unified_hunk_header(line) {
                line_numbers = parsed_numbers;
            }
            continue;
        }
        let Some((prefix, text)) = line.split_at_checked(1) else {
            continue;
        };
        match prefix {
            " " => current_lines.push(line_numbers.context(text.to_owned())),
            "+" => current_lines.push(line_numbers.add(text.to_owned())),
            "-" => current_lines.push(line_numbers.remove(text.to_owned())),
            _ => {}
        }
    }

    flush_patch_change(&mut parsed, &mut current_path, &mut current_lines);
    parsed
}

fn flush_patch_change(
    parsed: &mut ParsedPatchArgument,
    current_path: &mut Option<String>,
    current_lines: &mut Vec<PatchLineView>,
) {
    let Some(path) = current_path.take() else {
        current_lines.clear();
        return;
    };
    let lines = std::mem::take(current_lines);
    parsed.changes.insert(path, lines);
}

#[derive(Debug, Default, Clone, Copy)]
struct PatchLineNumbers {
    old_next: Option<usize>,
    new_next: Option<usize>,
}

impl PatchLineNumbers {
    fn context(&mut self, text: String) -> PatchLineView {
        let old_line = self.old_next;
        let new_line = self.new_next;
        self.advance_old();
        self.advance_new();
        PatchLineView {
            kind: PatchLineKind::Context,
            old_line,
            new_line,
            text,
        }
    }

    fn add(&mut self, text: String) -> PatchLineView {
        let new_line = self.new_next;
        self.advance_new();
        PatchLineView::add(text, new_line)
    }

    fn remove(&mut self, text: String) -> PatchLineView {
        let old_line = self.old_next;
        self.advance_old();
        PatchLineView::remove(text, old_line)
    }

    fn advance_old(&mut self) {
        if let Some(line) = self.old_next.as_mut() {
            *line += 1;
        }
    }

    fn advance_new(&mut self) {
        if let Some(line) = self.new_next.as_mut() {
            *line += 1;
        }
    }
}

fn parse_unified_hunk_header(line: &str) -> Option<PatchLineNumbers> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "@@" {
        return None;
    }
    let old_next = parse_hunk_start(parts.next()?, '-')?;
    let new_next = parse_hunk_start(parts.next()?, '+')?;
    Some(PatchLineNumbers {
        old_next: Some(old_next),
        new_next: Some(new_next),
    })
}

fn parse_hunk_start(value: &str, prefix: char) -> Option<usize> {
    let value = value.strip_prefix(prefix)?;
    let start = value.split_once(',').map_or(value, |(start, _)| start);
    start.parse().ok()
}
