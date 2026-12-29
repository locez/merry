//! Atomic composer elements (large pastes, image attachments, and quoted `!` shell outputs).

use super::{DraftImage, TextInput};
use crate::tui::user_shell::UserShellId;
use merry::coding::RuntimeError;
use merry::events::{UserMediaInput, user_image_label};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InputElement {
    pub(super) range: Range<usize>,
    pub(super) placeholder: String,
    pub(super) payload: InputElementPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InputElementPayload {
    LargePaste { content: String },
    Image { image: DraftImage },
    ShellOutput { id: UserShellId, content: String },
}

use InputElementPayload as P;

impl TextInput {
    pub(crate) fn contains_image(&self) -> bool {
        self.elements
            .iter()
            .any(|e| matches!(e.payload, P::Image { .. }))
    }

    pub(crate) fn contains_shell_output(&self) -> bool {
        self.elements
            .iter()
            .any(|e| matches!(e.payload, P::ShellOutput { .. }))
    }

    pub(super) fn image_count(&self) -> usize {
        self.elements
            .iter()
            .filter(|e| matches!(e.payload, P::Image { .. }))
            .count()
    }

    pub(crate) fn shell_output_ids(&self) -> Vec<UserShellId> {
        let mut items: Vec<_> = self
            .elements
            .iter()
            .filter_map(|e| match e.payload {
                P::ShellOutput { id, .. } => Some((e.range.start, id)),
                _ => None,
            })
            .collect();
        items.sort_by_key(|(s, _)| *s);
        items.into_iter().map(|(_, id)| id).collect()
    }

    pub(super) fn image_only_count(&self) -> usize {
        self.elements
            .iter()
            .filter(|e| matches!(&e.payload, P::Image { image } if image.is_image()))
            .count()
    }

    pub(super) fn collect_submission_images(&self) -> Result<Vec<UserMediaInput>, RuntimeError> {
        let mut image_index = 0usize;
        self.elements
            .iter()
            .filter_map(|e| match &e.payload {
                P::Image { image } => Some((e.placeholder.as_str(), image)),
                _ => None,
            })
            .map(|(placeholder, img)| {
                if img.is_image() {
                    image_index += 1;
                    let lbl = user_image_label(image_index)?;
                    Ok(img.to_labeled_media(&lbl))
                } else {
                    Ok(img.to_labeled_media(placeholder))
                }
            })
            .collect()
    }

    pub(super) fn rendered_slice(&self, range: Range<usize>, expand_inline: bool) -> String {
        if self.elements.is_empty() {
            return self.text[range].to_owned();
        }
        let mut hit: Vec<_> = self
            .elements
            .iter()
            .filter(|e| overlaps(&range, &e.range))
            .collect();
        hit.sort_by_key(|e| e.range.start);
        let (mut out, mut cur) = (String::with_capacity(range.len()), range.start);
        for el in hit {
            let (s, e) = (el.range.start.max(range.start), el.range.end.min(range.end));
            if s > cur {
                out.push_str(&self.text[cur..s]);
            }
            match &el.payload {
                P::LargePaste { content } => out.push_str(content),
                P::Image { .. } if expand_inline => out.push_str(&el.placeholder),
                P::ShellOutput { content, .. } if expand_inline => out.push_str(content),
                P::Image { .. } | P::ShellOutput { .. } => {}
            }
            cur = e;
        }
        if cur < range.end {
            out.push_str(&self.text[cur..range.end]);
        }
        out
    }

    pub(super) fn atomic_range_for_left(&self) -> Option<Range<usize>> {
        self.elements
            .iter()
            .find(|e| self.cursor > e.range.start && self.cursor <= e.range.end)
            .map(|e| e.range.clone())
    }

    pub(super) fn atomic_range_for_right(&self) -> Option<Range<usize>> {
        self.elements
            .iter()
            .find(|e| self.cursor >= e.range.start && self.cursor < e.range.end)
            .map(|e| e.range.clone())
    }

    pub(super) fn replace_range_atomic(&mut self, range: Range<usize>, value: &str) {
        self.preferred_column = None;
        let range = self.expanded_edit_range(range);
        let (old_end, old_len) = (range.end, range.end - range.start);
        let rm_img = self
            .elements
            .iter()
            .any(|e| overlaps(&range, &e.range) && matches!(e.payload, P::Image { .. }));
        self.text.replace_range(range.clone(), value);
        self.cursor = range.start + value.len();

        let mut kept = Vec::with_capacity(self.elements.len());
        for mut el in self.elements.drain(..) {
            if overlaps(&range, &el.range) {
                continue;
            }
            if el.range.start >= old_end {
                el.range.start = shift(el.range.start, old_len, value.len());
                el.range.end = shift(el.range.end, old_len, value.len());
            }
            kept.push(el);
        }
        self.elements = kept;
        if rm_img {
            renumber_images(&mut self.text, &mut self.elements);
        }
    }

    pub(super) fn expanded_edit_range(&self, mut range: Range<usize>) -> Range<usize> {
        loop {
            let prev = range.clone();
            for e in &self.elements {
                let hit = if range.is_empty() {
                    range.start > e.range.start && range.start < e.range.end
                } else {
                    overlaps(&range, &e.range)
                };
                if hit {
                    range.start = range.start.min(e.range.start);
                    range.end = range.end.max(e.range.end);
                }
            }
            if range == prev {
                return range;
            }
        }
    }

    pub(super) fn highlighted_placeholders_in(&self, visible: &str) -> Vec<String> {
        self.elements
            .iter()
            .filter(|e| {
                matches!(e.payload, P::Image { .. } | P::ShellOutput { .. })
                    && visible.contains(&e.placeholder)
            })
            .map(|e| e.placeholder.clone())
            .collect()
    }

    pub(crate) fn atom_ranges(&self) -> Vec<Range<usize>> {
        self.elements.iter().map(|e| e.range.clone()).collect()
    }
}

fn renumber_images(text: &mut String, elements: &mut [InputElement]) {
    let idxs: Vec<_> = elements
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            matches!(&e.payload, P::Image { image } if image.is_image()).then_some(i)
        })
        .collect();
    for (off, idx) in idxs.into_iter().enumerate() {
        let want = user_image_label(off + 1).expect("positive image label index");
        if elements[idx].placeholder == want {
            continue;
        }
        let old = elements[idx].range.clone();
        let old_len = old.end - old.start;
        text.replace_range(old.clone(), &want);
        for (j, el) in elements.iter_mut().enumerate() {
            if j != idx && el.range.start >= old.end {
                el.range.start = shift(el.range.start, old_len, want.len());
                el.range.end = shift(el.range.end, old_len, want.len());
            }
        }
        elements[idx].range = old.start..old.start + want.len();
        elements[idx].placeholder = want;
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn shift(idx: usize, old_len: usize, new_len: usize) -> usize {
    if new_len >= old_len {
        idx + (new_len - old_len)
    } else {
        idx - (old_len - new_len)
    }
}
