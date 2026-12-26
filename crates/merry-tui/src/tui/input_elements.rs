//! Atomic composer elements (large pastes, image attachments, and quoted `!` shell outputs).

use crate::tui::{input::DraftImage, user_shell::UserShellId};
use merry::coding::RuntimeError;
use merry::events::{UserImageInput, user_image_label};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub(crate) range: Range<usize>,
    pub(crate) placeholder: String,
    pub(crate) payload: InputElementPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputElementPayload {
    LargePaste { content: String },
    Image { image: DraftImage },
    ShellOutput { id: UserShellId, content: String },
}

pub(crate) fn contains_image(elements: &[InputElement]) -> bool {
    elements
        .iter()
        .any(|element| matches!(element.payload, InputElementPayload::Image { .. }))
}

pub(crate) fn contains_shell_output(elements: &[InputElement]) -> bool {
    elements
        .iter()
        .any(|element| matches!(element.payload, InputElementPayload::ShellOutput { .. }))
}

pub(crate) fn image_count(elements: &[InputElement]) -> usize {
    elements
        .iter()
        .filter(|element| matches!(element.payload, InputElementPayload::Image { .. }))
        .count()
}

pub(crate) fn shell_output_ids(elements: &[InputElement]) -> Vec<UserShellId> {
    let mut items: Vec<(usize, UserShellId)> = elements
        .iter()
        .filter_map(|element| match element.payload {
            InputElementPayload::ShellOutput { id, .. } => Some((element.range.start, id)),
            InputElementPayload::LargePaste { .. } | InputElementPayload::Image { .. } => None,
        })
        .collect();
    items.sort_by_key(|(start, _)| *start);
    items.into_iter().map(|(_, id)| id).collect()
}

pub(crate) fn collect_submission_images(
    elements: &[InputElement],
) -> Result<Vec<UserImageInput>, RuntimeError> {
    elements
        .iter()
        .filter_map(|element| match &element.payload {
            InputElementPayload::Image { image } => Some(image),
            InputElementPayload::LargePaste { .. } | InputElementPayload::ShellOutput { .. } => {
                None
            }
        })
        .enumerate()
        .map(|(offset, image)| {
            UserImageInput::png(
                &user_image_label(offset + 1)?,
                image.shared_png_bytes(),
                image.width(),
                image.height(),
            )
        })
        .collect()
}

pub(crate) fn rendered_slice(
    text: &str,
    elements: &[InputElement],
    range: Range<usize>,
    expand_inline: bool,
) -> String {
    if elements.is_empty() {
        return text[range].to_owned();
    }

    let mut overlapping = elements
        .iter()
        .filter(|element| ranges_overlap(&range, &element.range))
        .collect::<Vec<_>>();
    overlapping.sort_by_key(|element| element.range.start);
    let mut rendered = String::with_capacity(range.len());
    let mut cursor = range.start;
    for element in overlapping {
        let elem_start = element.range.start.max(range.start);
        let elem_end = element.range.end.min(range.end);
        if elem_start > cursor {
            rendered.push_str(&text[cursor..elem_start]);
        }
        match &element.payload {
            InputElementPayload::LargePaste { content } => rendered.push_str(content),
            InputElementPayload::Image { .. } if expand_inline => {
                rendered.push_str(&element.placeholder);
            }
            InputElementPayload::Image { .. } => {}
            InputElementPayload::ShellOutput { content, .. } if expand_inline => {
                rendered.push_str(content);
            }
            InputElementPayload::ShellOutput { .. } => {}
        }
        cursor = elem_end;
    }
    if cursor < range.end {
        rendered.push_str(&text[cursor..range.end]);
    }
    rendered
}

pub(crate) fn atomic_range_for_left(
    elements: &[InputElement],
    cursor: usize,
) -> Option<Range<usize>> {
    elements
        .iter()
        .find(|element| cursor > element.range.start && cursor <= element.range.end)
        .map(|element| element.range.clone())
}

pub(crate) fn atomic_range_for_right(
    elements: &[InputElement],
    cursor: usize,
) -> Option<Range<usize>> {
    elements
        .iter()
        .find(|element| cursor >= element.range.start && cursor < element.range.end)
        .map(|element| element.range.clone())
}

pub(crate) fn replace_range_atomic(
    text: &mut String,
    cursor: &mut usize,
    elements: &mut Vec<InputElement>,
    range: Range<usize>,
    value: &str,
) {
    let range = expanded_edit_range(elements, range);
    let old_end = range.end;
    let old_len = range.end - range.start;
    let removed_image = elements.iter().any(|element| {
        ranges_overlap(&range, &element.range)
            && matches!(&element.payload, InputElementPayload::Image { .. })
    });

    text.replace_range(range.clone(), value);
    *cursor = range.start + value.len();

    let mut retained = Vec::with_capacity(elements.len());
    for mut element in elements.drain(..) {
        if ranges_overlap(&range, &element.range) {
            continue;
        }
        if element.range.start >= old_end {
            element.range.start = shifted_index(element.range.start, old_len, value.len());
            element.range.end = shifted_index(element.range.end, old_len, value.len());
        }
        retained.push(element);
    }
    *elements = retained;

    if removed_image {
        renumber_images(text, elements);
    }
}

pub(crate) fn expanded_edit_range(
    elements: &[InputElement],
    mut range: Range<usize>,
) -> Range<usize> {
    loop {
        let previous = range.clone();
        for element in elements {
            if edit_touches_element(&range, &element.range) {
                range.start = range.start.min(element.range.start);
                range.end = range.end.max(element.range.end);
            }
        }
        if range == previous {
            return range;
        }
    }
}

fn renumber_images(text: &mut String, elements: &mut [InputElement]) {
    let image_indices = elements
        .iter()
        .enumerate()
        .filter_map(|(index, element)| {
            matches!(&element.payload, InputElementPayload::Image { .. }).then_some(index)
        })
        .collect::<Vec<_>>();

    for (offset, index) in image_indices.into_iter().enumerate() {
        let desired = user_image_label(offset + 1).expect("positive image label index");
        if elements[index].placeholder == desired {
            continue;
        }
        let old_range = elements[index].range.clone();
        let old_len = old_range.end - old_range.start;
        text.replace_range(old_range.clone(), &desired);
        for (other_index, element) in elements.iter_mut().enumerate() {
            if other_index != index && element.range.start >= old_range.end {
                element.range.start = shifted_index(element.range.start, old_len, desired.len());
                element.range.end = shifted_index(element.range.end, old_len, desired.len());
            }
        }
        elements[index].range = old_range.start..old_range.start + desired.len();
        elements[index].placeholder = desired;
    }
}

pub(crate) fn highlighted_placeholders_in(
    elements: &[InputElement],
    visible_text: &str,
) -> Vec<String> {
    elements
        .iter()
        .filter(|element| {
            matches!(
                &element.payload,
                InputElementPayload::Image { .. } | InputElementPayload::ShellOutput { .. }
            ) && visible_text.contains(&element.placeholder)
        })
        .map(|element| element.placeholder.clone())
        .collect()
}

pub(crate) fn atom_ranges(elements: &[InputElement]) -> Vec<Range<usize>> {
    elements
        .iter()
        .map(|element| element.range.clone())
        .collect()
}

fn edit_touches_element(edit: &Range<usize>, element: &Range<usize>) -> bool {
    if edit.is_empty() {
        return edit.start > element.start && edit.start < element.end;
    }
    ranges_overlap(edit, element)
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn shifted_index(index: usize, old_len: usize, new_len: usize) -> usize {
    if new_len >= old_len {
        index + (new_len - old_len)
    } else {
        index - (old_len - new_len)
    }
}
