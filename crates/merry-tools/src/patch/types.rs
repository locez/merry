use std::borrow::Cow;

use crate::errors::{
    BlockingToolError, DomainError, ERROR_PATCH_SYNTAX, ERROR_PREIMAGE_ABSENT,
    ERROR_PREIMAGE_AMBIGUOUS,
};

use super::{
    diagnostic::{describe_preimage_ambiguity, describe_preimage_miss, line_number_at_byte},
    envelope::{WorkspacePatchSuccessLine, WorkspacePatchSuccessLineKind},
};

/// Counts the lines of UTF-8 file content.
///
/// The count matches how a reader sees the file rather than how many newline
/// bytes it holds: `str::lines()` ignores a trailing `\r`, so CRLF content
/// reports the same count as LF content, and empty content reports zero lines.
pub(super) fn count_file_lines(content: &str) -> usize {
    content.lines().count()
}

#[derive(Debug)]
pub(super) struct WorkspacePatch {
    pub(super) files: Vec<WorkspacePatchFile>,
}

#[derive(Debug)]
pub(super) struct WorkspacePatchFile {
    pub(super) path: String,
    pub(super) operation: WorkspacePatchOperation,
    /// Number of context-only hunks dropped from this file's update sections.
    pub(super) ignored_context_hunks: usize,
}

impl WorkspacePatchFile {
    /// Reports whether this file section changes any content or path.
    pub(super) fn has_edit(&self) -> bool {
        match &self.operation {
            WorkspacePatchOperation::Add { .. } | WorkspacePatchOperation::Delete => true,
            WorkspacePatchOperation::Update { move_to, hunks } => {
                move_to.as_deref().is_some_and(|dest| dest != self.path)
                    || hunks.iter().any(WorkspacePatchHunk::has_edit)
            }
        }
    }

    pub(super) fn target_paths(&self) -> impl Iterator<Item = &str> {
        let dest = match &self.operation {
            WorkspacePatchOperation::Update { move_to, .. } => move_to.as_deref(),
            _ => None,
        };
        std::iter::once(self.path.as_str()).chain(dest)
    }
}

#[derive(Debug)]
pub(super) enum WorkspacePatchOperation {
    Add {
        lines: Vec<String>,
    },
    Update {
        move_to: Option<String>,
        hunks: Vec<WorkspacePatchHunk>,
    },
    Delete,
}

#[derive(Debug)]
pub(super) enum PatchAnchor {
    Header(String),
    ContextLines(String),
}

#[derive(Debug)]
pub(super) struct WorkspacePatchHunk {
    pub(super) anchors: Vec<PatchAnchor>,
    pub(super) lines: Vec<WorkspacePatchLine>,
}

impl WorkspacePatchHunk {
    pub(super) fn has_edit(&self) -> bool {
        self.lines.iter().any(|line| {
            matches!(
                line,
                WorkspacePatchLine::Remove(_) | WorkspacePatchLine::Add(_)
            )
        })
    }

    pub(super) fn old_text(&self, trailing_newline: bool, line_ending: &str) -> String {
        collect_patch_hunk_text(
            self.lines.iter().filter_map(|line| match line {
                WorkspacePatchLine::Context(text) | WorkspacePatchLine::Remove(text) => Some(text),
                WorkspacePatchLine::Add(_) => None,
            }),
            trailing_newline,
            line_ending,
        )
    }

    pub(super) fn new_text(&self, trailing_newline: bool, line_ending: &str) -> String {
        collect_patch_hunk_text(
            self.lines.iter().filter_map(|line| match line {
                WorkspacePatchLine::Context(text) | WorkspacePatchLine::Add(text) => Some(text),
                WorkspacePatchLine::Remove(_) => None,
            }),
            trailing_newline,
            line_ending,
        )
    }
}

#[derive(Debug)]
pub(super) enum WorkspacePatchLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Debug)]
pub(super) struct WorkspacePatchReplacement {
    pub(super) text: String,
    pub(super) preimage_bytes: usize,
    pub(super) replacement_bytes: usize,
    pub(super) lines: Vec<WorkspacePatchSuccessLine>,
}

fn is_pure_crlf(s: &str) -> bool {
    let b = s.as_bytes();
    s.contains("\r\n")
        && !b.iter().enumerate().any(|(i, &c)| {
            (c == b'\n' && (i == 0 || b[i - 1] != b'\r'))
                || (c == b'\r' && b.get(i + 1) != Some(&b'\n'))
        })
}

pub(super) fn build_patch_replacement(
    content: &str,
    hunks: &[WorkspacePatchHunk],
) -> Result<WorkspacePatchReplacement, BlockingToolError> {
    let mut replacement = content.to_owned();
    let trailing_newline = content.ends_with('\n');
    let le = if is_pure_crlf(content) { "\r\n" } else { "\n" };
    let mut preimage_bytes = 0usize;
    let mut replacement_bytes = 0usize;
    let mut lines = Vec::new();
    let mut applied_line_delta = 0i64;

    for hunk in hunks {
        let old_text = hunk.old_text(trailing_newline, le);
        let new_text = hunk.new_text(trailing_newline, le);
        if old_text.is_empty() {
            return Err(DomainError::new(
                ERROR_PATCH_SYNTAX,
                "workspace patch hunk has only + lines and no anchor; include at least one context line or removed line so the insert position is unambiguous",
            )
            .into());
        }
        let result = build_replacement(
            &replacement,
            &old_text,
            &new_text,
            hunk,
            le,
            applied_line_delta,
        )?;
        replacement = result.text;
        preimage_bytes = preimage_bytes.saturating_add(old_text.len());
        replacement_bytes = replacement_bytes.saturating_add(new_text.len());
        lines.extend(result.lines);
        applied_line_delta += line_delta_for_hunk(hunk);
    }

    Ok(WorkspacePatchReplacement {
        text: replacement,
        preimage_bytes,
        replacement_bytes,
        lines,
    })
}

pub(super) fn build_new_file_replacement(lines: &[String]) -> WorkspacePatchReplacement {
    let mut text = String::new();
    let mut success_lines = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        text.push_str(line);
        text.push('\n');
        success_lines.push(WorkspacePatchSuccessLine {
            kind: WorkspacePatchSuccessLineKind::Add,
            old_line: None,
            new_line: Some(index + 1),
            text: line.clone(),
        });
    }

    WorkspacePatchReplacement {
        preimage_bytes: 0,
        replacement_bytes: text.len(),
        text,
        lines: success_lines,
    }
}

fn collect_patch_hunk_text<'a>(
    lines: impl Iterator<Item = &'a String>,
    trailing_newline: bool,
    line_ending: &str,
) -> String {
    let mut output = String::new();
    for line in lines {
        output.push_str(line);
        output.push_str(line_ending);
    }
    if !output.is_empty() && !trailing_newline {
        output.truncate(output.len() - line_ending.len());
    }
    output
}

struct SingleHunkReplacement {
    text: String,
    lines: Vec<WorkspacePatchSuccessLine>,
}

fn build_replacement(
    content: &str,
    old_text: &str,
    new_text: &str,
    hunk: &WorkspacePatchHunk,
    le: &str,
    applied_line_delta: i64,
) -> Result<SingleHunkReplacement, BlockingToolError> {
    let Some(start) = (if hunk.anchors.is_empty() {
        content.find(old_text)
    } else {
        Some(locate_anchored(content, old_text, &hunk.anchors, le)?)
    }) else {
        return Err(DomainError::new(
            ERROR_PREIMAGE_ABSENT,
            format!(
                "workspace patch preimage was not found{}",
                describe_preimage_miss(content, old_text, 1)
            ),
        )
        .into());
    };

    let after_start = start + old_text.len();
    if hunk.anchors.is_empty() && content[after_start..].contains(old_text) {
        return Err(DomainError::new(
            ERROR_PREIMAGE_AMBIGUOUS,
            format!(
                "workspace patch preimage matched more than once{}",
                describe_preimage_ambiguity(content, old_text, start)
            ),
        )
        .into());
    }

    let mut replacement = String::with_capacity(
        content
            .len()
            .saturating_sub(old_text.len())
            .saturating_add(new_text.len()),
    );
    replacement.push_str(&content[..start]);
    replacement.push_str(new_text);
    replacement.push_str(&content[after_start..]);
    let new_start_line = line_number_at_byte(content, start);
    let old_start_line = old_line_number_before_applied_delta(new_start_line, applied_line_delta);
    Ok(SingleHunkReplacement {
        text: replacement,
        lines: success_lines_for_hunk(old_start_line, new_start_line, hunk),
    })
}

fn locate_anchored(
    c: &str,
    old: &str,
    anchors: &[PatchAnchor],
    le: &str,
) -> Result<usize, DomainError> {
    let (ln, err) = (|b| line_number_at_byte(c, b), DomainError::new);
    let pick = |kind, from, al: Option<usize>, hits: &[(usize, usize)], miss: &str, far| {
        let fl = ln(from);
        if hits.is_empty() {
            let d = describe_preimage_miss(&c[from..], miss, fl);
            let m = format!("patch {kind} not found{d}");
            return Err(err(ERROR_PREIMAGE_ABSENT, m));
        }
        let mut near = hits.to_vec();
        near.retain(|&(s, _)| al.is_none() || ln(s) <= fl + 30);
        match near.as_slice() {
            [only] => Ok(*only),
            [_, ..] => {
                let ls: Vec<_> = near.iter().take(5).map(|&(s, _)| ln(s)).collect();
                let m = format!("patch {kind} matched at lines {ls:?}");
                Err(err(ERROR_PREIMAGE_AMBIGUOUS, m))
            }
            [] if far => Ok(hits[0]),
            [] => {
                let (a, n) = (al.unwrap_or(1), ln(hits[0].0));
                let m = format!(
                    "not found within 30 lines of anchor at line {a}; next match is at line {n}"
                );
                Err(err(ERROR_PREIMAGE_ABSENT, m))
            }
        }
    };
    let mut prev: Option<(bool, usize, usize)> = None;
    for a in anchors {
        let f = match (prev, a) {
            (None, _) => 0,
            (Some((true, s, _)), PatchAnchor::ContextLines(_)) => s,
            (Some((_, _, e)), _) => e,
        };
        let (h, miss, hdr) = match a {
            PatchAnchor::Header(h) => (find_header(c, h, f), Cow::Borrowed(h.as_str()), true),
            PatchAnchor::ContextLines(t) => {
                let text = if le == "\r\n" {
                    Cow::Owned(t.replace('\n', "\r\n"))
                } else {
                    Cow::Borrowed(t.as_str())
                };
                (find_aligned(c, &text, le, f, 5), text, false)
            }
        };
        let (s, e) = pick("anchor", f, prev.map(|p| ln(p.1)), &h, &miss, h.len() == 1)?;
        prev = Some((hdr, s, e));
    }
    let (hdr, start, end) = prev.expect("anchors non-empty");
    let search = if hdr { start } else { end };
    let hits = find_aligned(c, old, le, search, 5);
    let far = hits.len() == 1 && find_aligned(c, old, le, 0, 2).len() == 1;
    pick("preimage", search, Some(ln(start)), &hits, old, far).map(|(p, _)| p)
}

fn find_header(c: &str, h: &str, from: usize) -> Vec<(usize, usize)> {
    let (trim, mut ex, mut lo, mut pos) = (h.trim_matches([' ', '\t']), vec![], vec![], from);
    for raw in c[from..].split_inclusive('\n') {
        let line = raw
            .strip_suffix('\n')
            .map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
        let end = pos + raw.len();
        ex.extend((line == h).then_some((pos, end)));
        lo.extend((line.trim_matches([' ', '\t']) == trim).then_some((pos, end)));
        pos = end;
    }
    if h != trim && !ex.is_empty() {
        return ex;
    }
    lo
}

fn find_aligned(c: &str, n: &str, le: &str, mut pos: usize, lim: usize) -> Vec<(usize, usize)> {
    let (mut out, b, nl) = (Vec::new(), c.as_bytes(), n.ends_with(le));
    while out.len() < lim
        && let Some(r) = c.get(pos..).and_then(|s| s.find(n))
    {
        let (s, e) = (pos + r, pos + r + n.len());
        let has_le = !nl && b.get(e..).is_some_and(|r| r.starts_with(le.as_bytes()));
        if (s == 0 || b[s - 1] == b'\n') && (nl || e == b.len() || has_le) {
            pos = e + usize::from(has_le) * le.len();
            out.push((s, pos));
        } else {
            pos = c[s..].find('\n').map_or(b.len() + 1, |o| s + o + 1);
        }
    }
    out
}

fn success_lines_for_hunk(
    old_start_line: usize,
    new_start_line: usize,
    hunk: &WorkspacePatchHunk,
) -> Vec<WorkspacePatchSuccessLine> {
    let mut old_line = old_start_line;
    let mut new_line = new_start_line;
    let mut lines = Vec::with_capacity(hunk.lines.len());

    for line in &hunk.lines {
        match line {
            WorkspacePatchLine::Context(text) => {
                lines.push(WorkspacePatchSuccessLine {
                    kind: WorkspacePatchSuccessLineKind::Context,
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    text: text.clone(),
                });
                old_line += 1;
                new_line += 1;
            }
            WorkspacePatchLine::Remove(text) => {
                lines.push(WorkspacePatchSuccessLine {
                    kind: WorkspacePatchSuccessLineKind::Remove,
                    old_line: Some(old_line),
                    new_line: None,
                    text: text.clone(),
                });
                old_line += 1;
            }
            WorkspacePatchLine::Add(text) => {
                lines.push(WorkspacePatchSuccessLine {
                    kind: WorkspacePatchSuccessLineKind::Add,
                    old_line: None,
                    new_line: Some(new_line),
                    text: text.clone(),
                });
                new_line += 1;
            }
        }
    }

    lines
}

fn old_line_number_before_applied_delta(new_line: usize, applied_line_delta: i64) -> usize {
    let old_line = (new_line as i64).saturating_sub(applied_line_delta);
    old_line.max(1) as usize
}

fn line_delta_for_hunk(hunk: &WorkspacePatchHunk) -> i64 {
    hunk.lines.iter().fold(0, |delta, line| match line {
        WorkspacePatchLine::Context(_) => delta,
        WorkspacePatchLine::Remove(_) => delta - 1,
        WorkspacePatchLine::Add(_) => delta + 1,
    })
}

pub(crate) fn stable_content_fingerprint(bytes: &[u8]) -> String {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let hash = bytes.iter().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    });
    format!("fnv1a64:{hash:016x}")
}
