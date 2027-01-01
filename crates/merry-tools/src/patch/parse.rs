//! Parser for the `apply_patch` envelope.
//!
//! The grammar is small and deliberately strict, so most failures here are
//! patch-text mistakes. Each error therefore names the offending text and what
//! was expected instead of only reporting that the patch is invalid.

use std::collections::BTreeMap;

use crate::errors::{ERROR_PATCH_NOOP, ERROR_PATCH_SYNTAX};

use super::{
    diagnostic::single_line_preview,
    types::{
        PatchAnchor, WorkspacePatch, WorkspacePatchFile, WorkspacePatchHunk, WorkspacePatchLine,
        WorkspacePatchOperation,
    },
};

const BEGIN_WORKSPACE: &str = "*** Begin Workspace Patch";
const END_WORKSPACE: &str = "*** End Workspace Patch";
const BEGIN_STANDARD: &str = "*** Begin Patch";
const END_STANDARD: &str = "*** End Patch";
const ADD_PREFIX: &str = "*** Add File: ";
const UPDATE_PREFIX: &str = "*** Update File: ";
const DELETE_PREFIX: &str = "*** Delete File: ";
const MOVE_TO_PREFIX: &str = "*** Move to: ";

/// Longest patch line preview embedded in a parse error.
const PREVIEW_CHARS: usize = 96;

/// File section kinds accepted by the patch grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Add,
    Update,
    Delete,
}

impl SectionKind {
    fn marker(self) -> &'static str {
        match self {
            Self::Add => ADD_PREFIX,
            Self::Update => UPDATE_PREFIX,
            Self::Delete => DELETE_PREFIX,
        }
    }

    /// Splits a `*** Add File:`, `*** Update File:`, or `*** Delete File:`
    /// header into its kind and the raw path that follows it.
    ///
    /// Every place that decides whether a line starts a new file section uses
    /// this, so adding another section kind cannot leave a body parser that
    /// still swallows the new header as content.
    fn from_header(line: &str) -> Option<(Self, &str)> {
        [Self::Add, Self::Update, Self::Delete]
            .into_iter()
            .find_map(|kind| line.strip_prefix(kind.marker()).map(|path| (kind, path)))
    }
}

#[derive(Debug)]
pub(super) struct WorkspacePatchParseError {
    pub(super) code: &'static str,
    pub(super) message: String,
    pub(super) path: Option<String>,
}

impl WorkspacePatchParseError {
    /// Creates a failure for a patch body that does not follow the grammar.
    fn syntax(message: impl Into<String>, path: Option<String>) -> Self {
        Self {
            code: ERROR_PATCH_SYNTAX,
            message: message.into(),
            path,
        }
    }

    /// Creates a failure for a patch that would change nothing.
    fn noop(message: impl Into<String>, path: Option<String>) -> Self {
        Self {
            code: ERROR_PATCH_NOOP,
            message: message.into(),
            path,
        }
    }
}

pub(super) fn parse_apply_patch(
    raw_patch: &str,
) -> Result<WorkspacePatch, WorkspacePatchParseError> {
    let raw_patch = raw_patch.strip_prefix('\u{feff}').unwrap_or(raw_patch);
    let lines = raw_patch.lines().collect::<Vec<_>>();
    let mut index = 0;
    skip_blank_patch_lines(&lines, &mut index);

    let end = match patch_line(lines.get(index).copied()) {
        Some(BEGIN_WORKSPACE) => END_WORKSPACE,
        Some(BEGIN_STANDARD) => END_STANDARD,
        Some(first) => {
            return Err(WorkspacePatchParseError::syntax(
                format!(
                    "workspace patch must start with `*** Begin Patch` (or `*** Begin Workspace Patch`); the first non-blank line is `{}`",
                    single_line_preview(first, PREVIEW_CHARS),
                ),
                None,
            ));
        }
        None => {
            return Err(WorkspacePatchParseError::syntax(
                "workspace patch must not be empty; send one `*** Begin Patch` ... `*** End Patch` envelope with the file sections inside it",
                None,
            ));
        }
    };
    index += 1;

    let mut files: Vec<WorkspacePatchFile> = Vec::new();
    let mut file_index_by_path: BTreeMap<String, usize> = BTreeMap::new();
    loop {
        skip_blank_patch_lines(&lines, &mut index);
        let Some(line) = patch_line(lines.get(index).copied()) else {
            return Err(WorkspacePatchParseError::syntax(
                format!("workspace patch must end with `{end}`"),
                None,
            ));
        };
        if line == end {
            index += 1;
            skip_blank_patch_lines(&lines, &mut index);
            if index != lines.len() {
                let trailing = lines.get(index).copied().unwrap_or_default();
                return Err(WorkspacePatchParseError::syntax(
                    format!(
                        "workspace patch must not contain text after `{end}`; found `{}`",
                        single_line_preview(trailing, PREVIEW_CHARS),
                    ),
                    None,
                ));
            }
            break;
        }
        if line == BEGIN_WORKSPACE || line == BEGIN_STANDARD {
            return Err(WorkspacePatchParseError::syntax(
                "workspace patch contains a duplicate begin marker; provide exactly one patch envelope",
                None,
            ));
        }

        let Some((kind, path)) = SectionKind::from_header(line) else {
            return Err(WorkspacePatchParseError::syntax(
                format!(
                    "workspace patch expected `*** Add File: <path>`, `*** Update File: <path>`, or `*** Delete File: <path>`; found `{}`",
                    single_line_preview(line, PREVIEW_CHARS),
                ),
                None,
            ));
        };
        let path = path.trim();
        if path.is_empty() {
            return Err(WorkspacePatchParseError::syntax(
                format!(
                    "workspace patch {} section must name a path inside the workspace",
                    kind.marker().trim(),
                ),
                None,
            ));
        }
        let path = path.to_owned();
        index += 1;

        let operation = match kind {
            SectionKind::Add => WorkspacePatchOperation::Add {
                lines: parse_apply_patch_add_lines(&lines, &mut index, &path, end)?,
            },
            SectionKind::Update => {
                let (move_to, hunks) = parse_apply_patch_update(&lines, &mut index, &path, end)?;
                WorkspacePatchOperation::Update { move_to, hunks }
            }
            SectionKind::Delete => {
                parse_apply_patch_delete_section(&lines, &mut index, &path, end)?;
                WorkspacePatchOperation::Delete
            }
        };

        match file_index_by_path.get(&path).copied() {
            None => {
                file_index_by_path.insert(path.clone(), files.len());
                files.push(WorkspacePatchFile {
                    path,
                    operation,
                    ignored_context_hunks: 0,
                });
            }
            // Repeated update sections for one file are a common shape when a
            // caller edits distant regions, so they merge into a single file
            // plan that still fails as a whole when any hunk misses.
            Some(existing) => match (&mut files[existing].operation, operation) {
                (
                    WorkspacePatchOperation::Update { move_to, hunks },
                    WorkspacePatchOperation::Update {
                        move_to: add_move,
                        hunks: additional,
                    },
                ) => {
                    if move_to.is_some() && add_move.is_some() {
                        let m = format!(
                            "workspace patch moves `{path}` more than once; use at most one `*** Move to:` directive per file"
                        );
                        return Err(WorkspacePatchParseError::syntax(m, Some(path)));
                    }
                    *move_to = move_to.take().or(add_move);
                    hunks.extend(additional);
                }
                (WorkspacePatchOperation::Add { .. }, WorkspacePatchOperation::Add { .. }) => {
                    return Err(WorkspacePatchParseError::syntax(
                        format!(
                            "workspace patch adds `{path}` more than once; use one {ADD_PREFIX}section per new file"
                        ),
                        Some(path),
                    ));
                }
                _ => {
                    return Err(WorkspacePatchParseError::syntax(
                        format!(
                            "workspace patch mixes Add File, Update File, or Delete File sections for `{path}`; use one section per file and merge its hunks into that section"
                        ),
                        Some(path),
                    ));
                }
            },
        }
    }

    if files.is_empty() {
        return Err(WorkspacePatchParseError::syntax(
            "workspace patch must contain at least one file section (`*** Add File:`, `*** Update File:`, or `*** Delete File:`)",
            None,
        ));
    }

    for f in &files {
        let WorkspacePatchOperation::Update {
            move_to: Some(d),
            hunks,
        } = &f.operation
        else {
            continue;
        };
        if d == &f.path && !hunks.iter().any(WorkspacePatchHunk::has_edit) {
            let m = format!(
                "workspace patch moves `{}` to the same path with no edits, so nothing would change",
                f.path
            );
            return Err(WorkspacePatchParseError::noop(m, Some(f.path.clone())));
        }
    }

    if !files.iter().any(WorkspacePatchFile::has_edit) {
        return Err(WorkspacePatchParseError::noop(
            "workspace patch contains no `+` or `-` lines, so nothing would change. Send the added or removed lines as `+`/`-` hunk lines to edit the file, or use `read_file` when you only need to inspect the current content",
            match files.as_slice() {
                [file] => Some(file.path.clone()),
                _ => None,
            },
        ));
    }

    for file in &mut files {
        if let WorkspacePatchOperation::Update { hunks, .. } = &mut file.operation {
            let (mut merged, mut carry, mut trailing) = (Vec::new(), Vec::new(), 0);
            for mut h in std::mem::take(hunks) {
                carry.append(&mut h.anchors);
                if h.has_edit() {
                    (h.anchors, trailing) = (std::mem::take(&mut carry), 0);
                    merged.push(h);
                } else {
                    carry.push(PatchAnchor::ContextLines(h.old_text(true, "\n")));
                    trailing += 1;
                }
            }
            (file.ignored_context_hunks, *hunks) = (trailing, merged);
        }
    }
    files.retain(WorkspacePatchFile::has_edit);

    Ok(WorkspacePatch { files })
}

fn parse_move_to_header(line: &str) -> Option<&str> {
    line.strip_prefix(MOVE_TO_PREFIX)
        .or_else(|| (line == MOVE_TO_PREFIX.trim_end()).then_some(""))
}

fn reject_non_update_move_to(line: &str, path: &str) -> Result<(), WorkspacePatchParseError> {
    if parse_move_to_header(line).is_some() {
        let m = "workspace patch `*** Move to:` is only valid immediately after `*** Update File:`";
        return Err(WorkspacePatchParseError::syntax(m, Some(path.to_owned())));
    }
    Ok(())
}

fn parse_apply_patch_update(
    lines: &[&str],
    index: &mut usize,
    path: &str,
    end: &str,
) -> Result<(Option<String>, Vec<WorkspacePatchHunk>), WorkspacePatchParseError> {
    let move_to =
        if let Some(raw) = patch_line(lines.get(*index).copied()).and_then(parse_move_to_header) {
            let dest = raw.trim();
            if dest.is_empty() {
                let m = "workspace patch *** Move to: directive must name a destination path";
                return Err(WorkspacePatchParseError::syntax(m, Some(path.to_owned())));
            }
            *index += 1;
            Some(dest.to_owned())
        } else {
            None
        };
    let (mut hunks, mut current, mut anc) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(line) = patch_line(lines.get(*index).copied()) {
        if line == end || SectionKind::from_header(line).is_some() {
            break;
        }
        if parse_move_to_header(line).is_some() {
            let msg = if move_to.is_some() {
                format!(
                    "workspace patch update section for `{path}` contains duplicate `*** Move to:` directives"
                )
            } else {
                format!(
                    "workspace patch `*** Move to:` directive for `{path}` must appear immediately after `*** Update File:`"
                )
            };
            return Err(WorkspacePatchParseError::syntax(msg, Some(path.to_owned())));
        }
        if line.trim().is_empty() && current.is_empty() {
            *index += 1;
            continue;
        }
        if let Some(after) = line.strip_prefix("@@") {
            push_apply_patch_hunk(&mut hunks, &mut anc, &mut current);
            if !is_unified_diff_range(after) && !after.trim().is_empty() {
                let h = after.strip_prefix(' ').unwrap_or(after).into();
                anc.push(PatchAnchor::Header(h));
            }
            *index += 1;
            continue;
        }
        let Some((prefix, text)) = line.split_at_checked(1) else {
            return Err(WorkspacePatchParseError::syntax(
                "workspace patch hunk line must start with a space, `+`, or `-`; found a blank line where a hunk line was expected (prefix context lines with one space)",
                Some(path.to_owned()),
            ));
        };
        match prefix {
            " " => current.push(WorkspacePatchLine::Context(text.to_owned())),
            "-" => current.push(WorkspacePatchLine::Remove(text.to_owned())),
            "+" => current.push(WorkspacePatchLine::Add(text.to_owned())),
            _ => {
                return Err(WorkspacePatchParseError::syntax(
                    format!(
                        "workspace patch hunk line must start with a space, `+`, or `-`; found `{}`",
                        single_line_preview(line, PREVIEW_CHARS),
                    ),
                    Some(path.to_owned()),
                ));
            }
        }
        *index += 1;
    }
    push_apply_patch_hunk(&mut hunks, &mut anc, &mut current);
    if !anc.is_empty() {
        let msg = format!("update section for `{path}` has a trailing `@@` anchor with no hunk");
        return Err(WorkspacePatchParseError::syntax(msg, Some(path.to_owned())));
    }

    if move_to.is_none() && hunks.is_empty() {
        return Err(WorkspacePatchParseError::syntax(
            format!(
                "workspace patch update section for `{path}` contains no hunk lines; send `@@` followed by context, `+`, or `-` lines"
            ),
            Some(path.to_owned()),
        ));
    }
    Ok((move_to, hunks))
}

fn parse_apply_patch_add_lines(
    lines: &[&str],
    index: &mut usize,
    path: &str,
    end: &str,
) -> Result<Vec<String>, WorkspacePatchParseError> {
    let mut contents = Vec::new();
    while let Some(line) = patch_line(lines.get(*index).copied()) {
        if line == end || SectionKind::from_header(line).is_some() {
            break;
        }
        reject_non_update_move_to(line, path)?;

        // Tolerate model formatting whitespace; an intentional empty file line
        // still uses a `+` prefix and is preserved in `contents`.
        if line.trim().is_empty() {
            *index += 1;
            continue;
        }

        let Some((prefix, text)) = line.split_at_checked(1) else {
            return Err(WorkspacePatchParseError::syntax(
                "workspace patch add lines must start with `+`; found a blank line",
                Some(path.to_owned()),
            ));
        };
        if prefix != "+" {
            return Err(WorkspacePatchParseError::syntax(
                format!(
                    "workspace patch add lines must start with `+`; found `{}`",
                    single_line_preview(line, PREVIEW_CHARS),
                ),
                Some(path.to_owned()),
            ));
        }
        contents.push(text.to_owned());
        *index += 1;
    }

    if contents.is_empty() {
        return Err(WorkspacePatchParseError::syntax(
            format!(
                "workspace patch add section for `{path}` contains no `+` lines; every line of the new file needs a `+` prefix"
            ),
            Some(path.to_owned()),
        ));
    }

    Ok(contents)
}

/// Consumes a `*** Delete File:` section, which has no hunk body.
fn parse_apply_patch_delete_section(
    lines: &[&str],
    index: &mut usize,
    path: &str,
    end: &str,
) -> Result<(), WorkspacePatchParseError> {
    while let Some(line) = patch_line(lines.get(*index).copied()) {
        if line == end || SectionKind::from_header(line).is_some() {
            return Ok(());
        }
        reject_non_update_move_to(line, path)?;
        if line.trim().is_empty() {
            *index += 1;
            continue;
        }

        return Err(WorkspacePatchParseError::syntax(
            format!(
                "workspace patch delete section for `{path}` must not contain content lines; found `{}`",
                single_line_preview(line, PREVIEW_CHARS),
            ),
            Some(path.to_owned()),
        ));
    }
    Ok(())
}

/// Moves the accumulated hunk lines into the section's hunk list.
///
/// Context-only hunks are kept here on purpose: the caller decides whether to
/// drop them next to real edits or to report a patch that changes nothing.
fn push_apply_patch_hunk(
    hunks: &mut Vec<WorkspacePatchHunk>,
    pending_anchors: &mut Vec<PatchAnchor>,
    current: &mut Vec<WorkspacePatchLine>,
) {
    if current.is_empty() {
        return;
    }
    hunks.push(WorkspacePatchHunk {
        anchors: std::mem::take(pending_anchors),
        lines: std::mem::take(current),
    });
}

fn is_unified_diff_range(s: &str) -> bool {
    let mut p = s.split_ascii_whitespace();
    let d = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    let ok = |t: Option<&str>, c| {
        t.and_then(|t| t.strip_prefix(c))
            .is_some_and(|r| r.split_once(',').map_or(d(r), |(a, b)| d(a) && d(b)))
    };
    s.starts_with(" -") && ok(p.next(), '-') && ok(p.next(), '+') && p.next() == Some("@@")
}

fn patch_line(line: Option<&str>) -> Option<&str> {
    line.map(|line| line.strip_suffix('\r').unwrap_or(line))
}

fn skip_blank_patch_lines(lines: &[&str], index: &mut usize) {
    while matches!(patch_line(lines.get(*index).copied()), Some(line) if line.trim().is_empty()) {
        *index += 1;
    }
}
