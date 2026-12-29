use merry_runtime::{
    MAX_USER_IMAGE_DIMENSION, MAX_USER_IMAGE_PIXELS, MAX_USER_IMAGE_PNG_BYTES,
    MAX_USER_IMAGE_TOTAL_PNG_BYTES, MAX_USER_IMAGES, RuntimeError, StepInput, UserMediaInput,
    UserMessageInput, user_image_label,
};
use std::sync::Arc;

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn png_bytes(length: usize) -> Arc<[u8]> {
    assert!(length >= PNG_SIGNATURE.len());
    let mut bytes = vec![0; length];
    bytes[..PNG_SIGNATURE.len()].copy_from_slice(&PNG_SIGNATURE);
    bytes.into()
}

fn image(index: usize) -> UserMediaInput {
    UserMediaInput::png(
        &user_image_label(index).expect("positive image index"),
        png_bytes(PNG_SIGNATURE.len()),
        2,
        3,
    )
    .expect("valid test image")
}

#[test]
fn user_message_input_preserves_validated_images_and_text_compatibility() {
    let message =
        UserMessageInput::new("inspect [Image #1]", vec![image(1)]).expect("valid image message");
    let input = StepInput::from_user_messages([message.clone()]).expect("valid step input");

    assert_eq!(message.text(), "inspect [Image #1]");
    assert_eq!(message.media().len(), 1);
    assert_eq!(message.media()[0].label(), "[Image #1]");
    assert_eq!(
        message.media()[0].inline_bytes(),
        Some(PNG_SIGNATURE.as_slice())
    );
    assert_eq!(message.media()[0].width, Some(2));
    assert_eq!(message.media()[0].height, Some(3));
    assert_eq!(input.text(), "inspect [Image #1]");
    assert_eq!(input.texts(), ["inspect [Image #1]"]);
    assert_eq!(input.user_messages(), [message]);

    let text_only = StepInput::user_text("hello").expect("existing text constructor remains valid");
    assert!(text_only.user_messages()[0].media().is_empty());
}

#[test]
fn user_media_allows_blank_text_and_auto_labels() {
    assert_eq!(user_image_label(1).expect("first label"), "[Image #1]");
    assert!(user_image_label(0).is_err());

    let media_only = UserMessageInput::new("   ", vec![image(1)]).expect("media-only allowed");
    assert_eq!(media_only.text(), "[Image #1]");
    let unlabeled_text =
        UserMessageInput::new("inspect this", vec![image(1)]).expect("label optional");
    assert_eq!(unlabeled_text.text(), "inspect this");
}

#[test]
fn user_message_input_enforces_image_count_limit() {
    let images = (1..=MAX_USER_IMAGES + 1).map(image).collect::<Vec<_>>();
    let text = (1..=MAX_USER_IMAGES + 1)
        .map(|index| user_image_label(index).expect("positive label index"))
        .collect::<Vec<_>>()
        .join(" ");

    let error = UserMessageInput::new(&text, images).expect_err("count over limit must reject");
    assert!(
        error
            .to_string()
            .contains(&format!("at most {MAX_USER_IMAGES}"))
    );
    let many_ok = (1..=25).map(image).collect::<Vec<_>>();
    assert!(UserMessageInput::new("25 images", many_ok).is_ok());
}

#[test]
fn user_image_input_enforces_single_png_and_allows_large_non_png_bytes() {
    let single_error =
        UserMediaInput::png("[Image #1]", png_bytes(MAX_USER_IMAGE_PNG_BYTES + 1), 1, 1)
            .expect_err("single encoded PNG over limit must reject");
    assert!(single_error.to_string().contains("10 MiB"));

    // >20 MiB audio in-memory Bytes is accepted (delivery enforces provider limits, not UserMessageInput).
    let mut wav = vec![0u8; MAX_USER_IMAGE_TOTAL_PNG_BYTES + 5 * 1024 * 1024];
    wav[..4].copy_from_slice(b"RIFF");
    wav[8..12].copy_from_slice(b"WAVE");
    let audio = UserMediaInput::from_bytes(
        "long.wav",
        merry_core::MimeType::new("audio/wav").expect("valid mime"),
        wav,
    )
    .expect("large wav accepted");
    assert!(UserMessageInput::new("transcribe", vec![audio]).is_ok());
}

#[test]
fn user_image_input_enforces_dimension_and_pixel_limits() {
    let dimension_error = UserMediaInput::png(
        "[Image #1]",
        png_bytes(PNG_SIGNATURE.len()),
        MAX_USER_IMAGE_DIMENSION + 1,
        1,
    )
    .expect_err("dimension over limit must reject");
    assert!(dimension_error.to_string().contains("8000"));

    let height = u32::try_from(MAX_USER_IMAGE_PIXELS / u64::from(MAX_USER_IMAGE_DIMENSION) + 1)
        .expect("pixel test height fits u32");
    let pixel_error = UserMediaInput::png(
        "[Image #1]",
        png_bytes(PNG_SIGNATURE.len()),
        MAX_USER_IMAGE_DIMENSION,
        height,
    )
    .expect_err("pixel count over limit must reject");
    assert!(pixel_error.to_string().contains("32 million pixels"));
}

#[test]
fn user_image_input_rejects_non_png_and_zero_dimensions() {
    assert!(UserMediaInput::png("[Image #1]", Arc::<[u8]>::from([1, 2, 3]), 1, 1).is_err());
    assert!(UserMediaInput::png("[Image #1]", png_bytes(PNG_SIGNATURE.len()), 0, 1).is_err());
}

#[test]
fn user_message_input_sanitizes_line_endings_and_control_characters() {
    let message = UserMessageInput::text_only("first\r\nsecond\rthird\n\titem\x07\x1b\0")
        .expect("CR/CRLF normalize to LF and other controls are stripped");
    assert_eq!(message.text(), "first\nsecond\nthird\n\titem");

    let step = StepInput::user_text("a\r\nb\rc\x07").expect("StepInput sanitizes freeform text");
    assert_eq!(step.text(), "a\nb\nc");

    let rejected = UserMessageInput::text_only("\u{0}\x07\x1b")
        .expect_err("control-only input becomes blank and stays rejected");
    assert!(matches!(rejected, RuntimeError::InvalidStepInput { .. }));
}
