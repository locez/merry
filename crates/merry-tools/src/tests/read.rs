use super::*;
use crate::read::{
    MAX_EMBEDDED_IMAGE_DIMENSION, MAX_EMBEDDED_IMAGE_PIXELS, MAX_IMAGE_SOURCE_BYTES, png_crc32,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{Delay, DynamicImage, Frame, ImageFormat, Rgba, RgbaImage};
use std::io::Cursor;

fn encoded_image(format: ImageFormat, width: u32, height: u32, color: Rgba<u8>) -> Vec<u8> {
    let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(width, height, color));
    let mut bytes = Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, format)
        .expect("image fixture should encode");
    bytes.into_inner()
}

fn animated_gif_fixture() -> Vec<u8> {
    let first = RgbaImage::from_pixel(2, 2, Rgba([255, 0, 0, 255]));
    let second = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 255, 255]));
    let mut bytes = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut bytes)
        .encode_frames([
            Frame::from_parts(first, 0, 0, Delay::from_numer_denom_ms(1, 1)),
            Frame::from_parts(second, 0, 0, Delay::from_numer_denom_ms(1, 1)),
        ])
        .expect("animated gif fixture should encode");
    bytes
}

fn png_with_forged_ihdr_dimensions(width: u32, height: u32) -> Vec<u8> {
    let mut png = encoded_image(ImageFormat::Png, 1, 1, Rgba([1, 2, 3, 255]));
    png[16..20].copy_from_slice(&width.to_be_bytes());
    png[20..24].copy_from_slice(&height.to_be_bytes());
    let crc = png_crc32(&png[12..29]);
    png[29..33].copy_from_slice(&crc.to_be_bytes());
    png
}

#[test]
fn read_file_returns_requested_line_window_without_host_root() {
    let temp = TempWorkspace::new("read-window");
    temp.write_text("dir/note.txt", "one\ntwo\nthree\nfour\nfive\n");
    let tools = tools_for(temp.path());
    let outcome = read_text_range_outcome(&tools, "dir/note.txt", 3, 2);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        json_content(&outcome),
        json!({
            "ok": true,
            "tool": READ_FILE_TOOL,
            "path": "dir/note.txt",
            "start_line": 3,
            "end_line": 4,
            "lines": 2,
            "bytes": 11,
            "truncated": true,
            "content": "three\nfour\n"
        })
    );
    assert!(
        !outcome
            .content()
            .as_str()
            .contains(temp.path().to_str().expect("temp path utf8"))
    );
}

#[test]
fn read_file_defaults_to_complete_file_when_it_fits_line_budget() {
    let temp = TempWorkspace::new("read-complete-file");
    let tools = tools_for(temp.path());

    for line_count in [559, 2_000] {
        let content = (1..=line_count)
            .map(|line| format!("line-{line}\n"))
            .collect::<String>();
        temp.write_text("note.txt", &content);

        let outcome = read_outcome(&tools, "note.txt");
        let payload = json_content(&outcome);

        assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
        assert_eq!(payload["start_line"], 1);
        assert_eq!(payload["end_line"], line_count);
        assert_eq!(payload["lines"], line_count);
        assert_eq!(payload["bytes"], content.len());
        assert_eq!(payload["content"], content);
        assert_eq!(payload["truncated"], false);
    }
}

#[test]
fn read_file_defaults_to_a_bounded_first_window() {
    let temp = TempWorkspace::new("read-default-window");
    let content = (1..=2_005)
        .map(|line| format!("line-{line}\n"))
        .collect::<String>();
    temp.write_text("large.txt", &content);
    let tools = tools_for(temp.path());

    let outcome = read_outcome(&tools, "large.txt");
    let payload = json_content(&outcome);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(payload["start_line"], 1);
    assert_eq!(payload["lines"], 2_000);
    assert_eq!(payload["end_line"], 2_000);
    assert_eq!(payload["truncated"], true);
    assert!(
        payload["content"]
            .as_str()
            .expect("content text")
            .contains("line-2000\n")
    );
    assert!(
        !payload["content"]
            .as_str()
            .expect("content text")
            .contains("line-2001\n")
    );
}

fn tools_with_read_limits(
    root: &std::path::Path,
    max_read_bytes: usize,
    max_read_lines: usize,
) -> WorkspaceTools {
    WorkspaceTools::new(WorkspaceToolsConfig::new(root.to_path_buf()).with_limits(
        WorkspaceToolLimits {
            max_read_bytes,
            max_read_lines,
            ..WorkspaceToolLimits::default()
        },
    ))
    .expect("workspace tools should construct")
}

#[test]
fn read_file_reads_a_range_from_a_file_larger_than_the_read_limit() {
    let temp = TempWorkspace::new("read-large-file-range");
    temp.write_text("large.txt", &"0123456789\n".repeat(20));
    let tools = tools_with_read_limits(temp.path(), 32, 2);

    let outcome = read_text_range_outcome(&tools, "large.txt", 1, 2);
    let payload = json_content(&outcome);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(payload["lines"], 2);
    assert_eq!(payload["content"], "0123456789\n0123456789\n");
}

#[test]
fn read_file_skips_past_max_read_bytes_without_charging_skipped_prefix() {
    let temp = TempWorkspace::new("read-skip-past-limit");
    let numbered: String = (1..=20).map(|n| format!("line-{n:02}----\n")).collect();
    temp.write_text("tight.txt", &numbered);
    let t = tools_with_read_limits(temp.path(), 32, 5);
    let tight = json_content(&read_text_range_outcome(&t, "tight.txt", 15, 2));
    assert_eq!(tight["start_line"], 15);
    assert_eq!(tight["end_line"], 16);
    assert_eq!(tight["truncated"], true);
    assert_eq!(tight["content"], "line-15----\nline-16----\n");

    let pad = "x".repeat(70);
    let big: String = (1..=14_505)
        .map(|n| format!("row-{n:05}-{pad}\n"))
        .collect();
    assert!(big.len() > 1024 * 1024);
    temp.write_text("big.txt", &big);
    let late = read_text_range_outcome(&tools_for(temp.path()), "big.txt", 14_500, 2);
    assert_eq!(late.status(), ToolCallResultStatus::Succeeded);
    let j = json_content(&late);
    assert_eq!(j["start_line"], 14_500);
    assert_eq!(j["end_line"], 14_501);
    assert_eq!(j["truncated"], true);
    assert!(j["content"].as_str().unwrap().starts_with("row-14500-"));
}

#[test]
fn read_file_truncates_oversized_single_line_on_utf8_boundary() {
    let temp = TempWorkspace::new("read-oversized-line");
    // 2 ASCII + 6000 * 3-byte UTF-8 + '\n' = 18003 bytes; 16 KiB lands inside a char.
    temp.write_text("min.txt", &format!("ab{}\ntail\n", "你".repeat(6_000)));
    let out = read_outcome(&tools_for(temp.path()), "min.txt");
    assert_eq!(out.status(), ToolCallResultStatus::Succeeded);
    let j = json_content(&out);
    let body = j["content"].as_str().unwrap();
    assert_eq!(j["lines"], 2);
    assert_eq!(j["truncated"], true);
    assert!(body.contains("... [line truncated; 18003 bytes total]\ntail\n"));
    assert_eq!(
        body.split("... [line truncated;").next().unwrap().len(),
        16_382
    );

    let tight = read_outcome(&tools_with_read_limits(temp.path(), 20, 10), "min.txt");
    assert_eq!(tight.status(), ToolCallResultStatus::Succeeded);
    let tj = json_content(&tight);
    assert_eq!(tj["lines"], 1);
    assert_eq!(tj["truncated"], true);
    assert!(
        tj["content"]
            .as_str()
            .unwrap()
            .ends_with("18003 bytes total]\n")
    );
}

#[test]
fn read_file_truncates_mid_range_at_max_read_bytes_with_continuation_hint() {
    let temp = TempWorkspace::new("read-mid-range-byte-cap");
    temp.write_text("five.txt", &"0123456789\n".repeat(5));
    temp.write_text("exact.txt", &"0123456789\n".repeat(2));

    let mid = read_text_range_outcome(
        &tools_with_read_limits(temp.path(), 25, 5),
        "five.txt",
        1,
        5,
    );
    assert_eq!(mid.status(), ToolCallResultStatus::Succeeded);
    let mj = json_content(&mid);
    assert_eq!(mj["lines"], 2);
    assert_eq!(mj["end_line"], 2);
    assert_eq!(mj["bytes"], 22);
    assert_eq!(mj["truncated"], true);
    let hint = "[truncated: more file content remains; read from line 3]";
    assert!(mid.model_content().unwrap().as_str().ends_with(hint));

    let exact_tools = tools_with_read_limits(temp.path(), 22, 5);
    let exact = json_content(&read_text_range_outcome(&exact_tools, "exact.txt", 1, 5));
    let full = json_content(&read_text_range_outcome(&exact_tools, "five.txt", 1, 5));
    assert_eq!(exact["truncated"], false);
    assert_eq!(full["truncated"], true);
}

#[test]
fn read_file_rejects_ranges_outside_configured_limits() {
    let temp = TempWorkspace::new("read-range-validation");
    temp.write_text("note.txt", "one\ntwo\n");
    let tools = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path().to_path_buf()).with_limits(WorkspaceToolLimits {
            max_read_lines: 2,
            ..WorkspaceToolLimits::default()
        }),
    )
    .expect("workspace tools should construct");
    let executor = ReadFileExecutor {
        state: Arc::clone(&tools.state),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime should build");

    for arguments in [
        json!({ "path": "note.txt", "start_line": 0, "max_lines": 1 }),
        json!({ "path": "note.txt", "start_line": 1, "max_lines": 3 }),
    ] {
        let outcome = runtime
            .block_on(executor.execute(pending_call(arguments), ToolExecutionContext::default()))
            .expect("invalid range should resolve as a failed outcome");
        assert_failed_json(
            &outcome,
            ERROR_INVALID_ARGUMENTS,
            Some("note.txt"),
            temp.path(),
        );
    }
}

#[test]
fn read_file_reports_missing_and_non_utf8_failures() {
    let temp = TempWorkspace::new("read-failures");
    temp.write_bytes("binary.bin", &[0xff, 0xfe, 0xfd]);
    temp.write_text("visible.txt", "ok\n");
    let tools = tools_for(temp.path());

    assert_failed_json(
        &read_outcome(&tools, "missing.txt"),
        ERROR_FILE_NOT_FOUND,
        Some("missing.txt"),
        temp.path(),
    );
    assert_failed_json(
        &read_outcome(&tools, "binary.bin"),
        ERROR_NOT_UTF8,
        Some("binary.bin"),
        temp.path(),
    );
    assert_failed_json(
        &read_outcome(&tools, ".secret"),
        ERROR_FILE_NOT_FOUND,
        Some(".secret"),
        temp.path(),
    );
}

#[cfg(unix)]
#[test]
fn read_file_rejects_symlink_without_following_it() {
    let temp = TempWorkspace::new("read-symlink");
    temp.write_text("target.txt", "secret\n");
    symlink(temp.path().join("target.txt"), temp.path().join("link.txt"))
        .expect("symlink should be created");
    let tools = tools_for(temp.path());

    let outcome = read_outcome(&tools, "link.txt");
    assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        outcome.diagnostic().expect("diagnostic").code(),
        ERROR_PATH_DENIED
    );
}

#[test]
fn read_file_executor_returns_cancelled_when_token_is_cancelled() {
    let temp = TempWorkspace::new("read-cancelled");
    temp.write_text("note.txt", "ok\n");
    let tools = tools_for(temp.path());
    let executor = ReadFileExecutor {
        state: Arc::clone(&tools.state),
    };
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime should build");

    let err = runtime
        .block_on(executor.execute(
            pending_call(json!({ "path": "note.txt" })),
            ToolExecutionContext::new(token),
        ))
        .expect_err("cancelled execution should return cancellation error");

    assert!(matches!(err, ToolExecutionError::Cancelled));
}

#[test]
fn read_file_enforces_read_scope_and_forbidden_paths_while_allowing_resource_roots() {
    let temp = TempWorkspace::new("read-scope");
    let skills = TempWorkspace::new("read-scope-skills");
    temp.write_text("allowed/ok.txt", "allowed content\n");
    temp.write_text("allowed/secret.txt", "secret content\n");
    temp.write_text("other/denied.txt", "denied content\n");
    skills.write_text("SKILL.md", "skill doc\n");

    let tools = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path())
            .with_readonly_resource_roots(vec![skills.path().to_path_buf()])
            .with_read_scope(Some(vec![std::path::PathBuf::from("allowed")]))
            .with_forbidden_paths(vec![std::path::PathBuf::from("allowed/secret.txt")]),
    )
    .expect("scoped tools should build");

    assert_eq!(
        read_outcome(&tools, "allowed/ok.txt").status(),
        ToolCallResultStatus::Succeeded
    );
    assert_eq!(
        read_outcome(&tools, "allowed/secret.txt")
            .diagnostic()
            .expect("diagnostic")
            .code(),
        ERROR_PATH_DENIED
    );
    assert_eq!(
        read_outcome(&tools, "other/denied.txt")
            .diagnostic()
            .expect("diagnostic")
            .code(),
        ERROR_PATH_DENIED
    );
    assert_eq!(
        read_outcome(&tools, "SKILL.md").status(),
        ToolCallResultStatus::Succeeded
    );
}

#[test]
fn read_file_reads_png_jpeg_gif_webp_and_animated_gif_first_frame() {
    let temp = TempWorkspace::new("read-file-images");
    let tools = tools_for(temp.path());

    for (name, format, expected_format, expected_mime) in [
        ("assets/sample.png", ImageFormat::Png, "png", "image/png"),
        ("assets/sample.jpg", ImageFormat::Jpeg, "jpeg", "image/jpeg"),
        ("assets/sample.gif", ImageFormat::Gif, "gif", "image/gif"),
        (
            "assets/sample.webp",
            ImageFormat::WebP,
            "webp",
            "image/webp",
        ),
    ] {
        let source = encoded_image(format, 3, 2, Rgba([10, 20, 30, 255]));
        temp.write_bytes(name, &source);

        let outcome = read_outcome(&tools, name);
        assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
        assert_eq!(outcome.media().len(), 1);
        let attached = &outcome.media()[0];
        assert_eq!(attached.label(), name);
        assert_eq!(attached.mime_type().as_str(), expected_mime);
        assert_eq!((attached.width, attached.height), (Some(3), Some(2)));
        assert_eq!(attached.inline_bytes(), Some(source.as_slice()));

        let payload = json_content(&outcome);
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["tool"], READ_FILE_TOOL);
        assert_eq!(payload["kind"], "image");
        assert_eq!(payload["source_format"], expected_format);
        assert_eq!(payload["resized"], false);
    }

    temp.write_bytes("assets/anim.gif", &animated_gif_fixture());
    let anim = read_outcome(&tools, "assets/anim.gif");
    assert_eq!(anim.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(anim.media()[0].mime_type().as_str(), "image/png");
    let decoded = image::load_from_memory(anim.media()[0].inline_bytes().expect("inline png"))
        .expect("normalized PNG should decode")
        .to_rgba8();
    assert_eq!(decoded.get_pixel(0, 0), &Rgba([255, 0, 0, 255]));
}

#[test]
fn read_file_auto_downscales_oversized_screenshots_preserving_aspect_ratio() {
    let temp = TempWorkspace::new("read-file-downscale");
    let large = encoded_image(ImageFormat::Png, 3_000, 1_500, Rgba([12, 34, 56, 255]));
    temp.write_bytes("wide.png", &large);
    let tools = tools_for(temp.path());

    let outcome = read_outcome(&tools, "wide.png");
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(outcome.media().len(), 1);
    let attached = &outcome.media()[0];
    let (w, h) = (attached.width.expect("w"), attached.height.expect("h"));
    assert!(w <= MAX_EMBEDDED_IMAGE_DIMENSION && h <= MAX_EMBEDDED_IMAGE_DIMENSION);
    assert!(u64::from(w) * u64::from(h) <= MAX_EMBEDDED_IMAGE_PIXELS);
    let ratio_in = 3_000.0 / 1_500.0;
    let ratio_out = f64::from(w) / f64::from(h);
    assert!((ratio_in - ratio_out).abs() < 0.05);

    let payload = json_content(&outcome);
    assert_eq!(payload["resized"], true);
    assert_eq!(payload["source_width"], 3_000);
    assert_eq!(payload["source_height"], 1_500);
    assert_eq!(payload["width"], w);
    assert_eq!(payload["height"], h);
    assert!(
        outcome
            .model_content()
            .expect("model text")
            .as_str()
            .contains("resized to")
    );
}

#[test]
fn read_file_keeps_svg_and_png_prefixed_svg_on_text_path_and_rejects_corrupt_or_bomb_images() {
    let temp = TempWorkspace::new("read-file-svg-and-guards");
    temp.write_text("icon.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n");
    let mut adobe_svg = encoded_image(ImageFormat::Png, 2, 2, Rgba([0, 0, 0, 255]));
    adobe_svg.extend_from_slice(b"<?xml version=\"1.0\"?><svg><rect/></svg>\n");
    temp.write_bytes("adobe.svg", &adobe_svg);
    temp.write_bytes("corrupt.png", b"\x89PNG\r\n\x1a\nnot-valid-chunks");
    temp.write_bytes("bomb.png", &png_with_forged_ihdr_dimensions(10_000, 10_000));
    let oversized_path = temp.path().join("huge.png");
    let mut file = File::create(&oversized_path).expect("sparse file");
    file.write_all(b"\x89PNG\r\n\x1a\n")
        .expect("png signature should write");
    file.set_len(u64::try_from(MAX_IMAGE_SOURCE_BYTES + 1).expect("limit fits u64"))
        .expect("sparse file resize");
    let tools = tools_for(temp.path());

    let svg = read_outcome(&tools, "icon.svg");
    assert_eq!(svg.status(), ToolCallResultStatus::Succeeded);
    assert!(svg.media().is_empty());
    assert!(
        json_content(&svg)["content"]
            .as_str()
            .expect("svg text content")
            .contains("<svg")
    );

    let adobe = read_outcome(&tools, "adobe.svg");
    assert_eq!(adobe.status(), ToolCallResultStatus::Succeeded);
    assert!(adobe.media().is_empty());
    assert!(
        json_content(&adobe)["content"]
            .as_str()
            .expect("adobe svg text content")
            .contains("<svg><rect/></svg>")
    );

    assert_failed_json(
        &read_outcome(&tools, "corrupt.png"),
        ERROR_INVALID_IMAGE,
        Some("corrupt.png"),
        temp.path(),
    );
    assert_failed_json(
        &read_outcome(&tools, "bomb.png"),
        ERROR_IMAGE_TOO_LARGE,
        Some("bomb.png"),
        temp.path(),
    );
    assert_failed_json(
        &read_outcome(&tools, "huge.png"),
        ERROR_IMAGE_TOO_LARGE,
        Some("huge.png"),
        temp.path(),
    );
}

#[test]
fn normalize_image_for_delivery_falls_back_to_jpeg_q85_for_noisy_rgba_and_checks_guards() {
    let (w, h) = (900_u32, 700_u32);
    let mut img = RgbaImage::new(w, h);
    let mut state = 0x1234_5678_9abc_def0_u64;
    for (x, y, px) in img.enumerate_pixels_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let alpha = if x < 16 && y < 16 {
            0
        } else {
            ((state >> 48) as u8) | 0x80
        };
        *px = Rgba([
            (state >> 16) as u8,
            (state >> 24) as u8,
            (state >> 32) as u8,
            alpha,
        ]);
    }
    let mut noisy_png = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut noisy_png), ImageFormat::Png)
        .expect("noisy RGBA PNG fixture encodes");
    let max_bytes = 1_500_000_usize;
    assert!(
        noisy_png.len() > max_bytes,
        "fixture PNG ({}) must exceed test max_bytes ({max_bytes})",
        noisy_png.len()
    );

    let out = crate::normalize_image_for_delivery(
        noisy_png.clone(),
        max_bytes,
        2_000,
        4_000_000,
        &|| false,
    )
    .expect("noisy RGBA PNG should fall back to JPEG Q=85");
    assert_eq!(out.mime_type.as_str(), "image/jpeg");
    assert_eq!((out.width, out.height), (w, h));
    assert!(out.bytes.len() <= max_bytes);

    let shrunk =
        crate::normalize_image_for_delivery(noisy_png.clone(), 700_000, 2_000, 4_000_000, &|| {
            false
        })
        .expect("tighter byte budget should step down via 3/4 after JPEG Q=85");
    assert_eq!(shrunk.mime_type.as_str(), "image/jpeg");
    assert!(shrunk.width < w && shrunk.height < h && shrunk.bytes.len() <= 700_000);

    let decoded = image::load_from_memory(&out.bytes)
        .expect("JPEG output should decode")
        .to_rgb8();
    let corner = decoded.get_pixel(4, 4);
    assert!(
        corner[0] >= 240 && corner[1] >= 240 && corner[2] >= 240,
        "transparent RGBA pixels should composite onto white, got {corner:?}"
    );

    let cancelled =
        crate::normalize_image_for_delivery(noisy_png, max_bytes, 2_000, 4_000_000, &|| true)
            .expect_err("cancelled call must error");
    assert!(cancelled.contains("cancelled"), "{cancelled}");
    assert!(
        crate::normalize_image_for_delivery(
            b"corrupt".to_vec(),
            max_bytes,
            2_000,
            4_000_000,
            &|| false
        )
        .is_err()
    );
}

#[test]
fn read_file_attaches_audio_and_video_media_and_rejects_corrupt_magic_bytes() {
    let temp = TempWorkspace::new("read-file-audio-video");
    temp.write_bytes("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    temp.write_bytes("clip.mp4", b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00");
    temp.write_bytes("bad.mp3", b"plain text pretending to be mp3");
    let tools = tools_for(temp.path());
    for (name, mime) in [("clip.wav", "audio/wav"), ("clip.mp4", "video/mp4")] {
        let out = read_outcome(&tools, name);
        assert_eq!(out.status(), ToolCallResultStatus::Succeeded);
        let item = &out.media()[0];
        assert_eq!(item.mime_type().as_str(), mime);
        assert!(matches!(
            item.source,
            merry_runtime::UserMediaSource::FilePath(_)
        ));
    }
    let bad = read_outcome(&tools, "bad.mp3");
    assert_failed_json(&bad, ERROR_INVALID_DOCUMENT, Some("bad.mp3"), temp.path());
}

#[cfg(not(feature = "pdf"))]
#[test]
fn read_file_rejects_pdf_cleanly_when_pdf_feature_disabled() {
    let temp = TempWorkspace::new("read-file-pdf-disabled");
    temp.write_bytes("doc.pdf", b"%PDF-1.4\nminimal");
    let tools = tools_for(temp.path());
    let raw = read_outcome(&tools, "doc.pdf");
    assert_eq!(raw.media()[0].mime_type().as_str(), "application/pdf");
    for (pages, format) in [
        (Some("1".into()), None),
        (None, Some(crate::read::PdfReadFormat::Text)),
    ] {
        let args = ReadFileInput {
            path: "doc.pdf".into(),
            start_line: None,
            max_lines: None,
            pages,
            format,
        };
        let out = read_file_blocking(&tools.state, args);
        assert_failed_json(&out, ERROR_INVALID_DOCUMENT, Some("doc.pdf"), temp.path());
        assert!(
            json_content(&out)["error"]["message"]
                .to_string()
                .contains("`pdf` feature")
        );
    }
}

#[test]
fn read_file_formats_jupyter_notebook_cells_outputs_and_embedded_images() {
    let temp = TempWorkspace::new("read-file-ipynb");
    let plot_png = encoded_image(ImageFormat::Png, 4, 3, Rgba([100, 150, 200, 255]));
    let notebook = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "cells": [
            {
                "cell_type": "markdown",
                "source": ["# Analysis\n", "Summary text"]
            },
            {
                "cell_type": "code",
                "execution_count": 2,
                "source": ["print('hello')\n", "plot()"],
                "outputs": [
                    {
                        "output_type": "stream",
                        "name": "stdout",
                        "text": ["hello\n"]
                    },
                    {
                        "output_type": "display_data",
                        "data": {
                            "text/plain": ["<Figure size 4x3>"],
                            "image/png": STANDARD.encode(&plot_png)
                        }
                    }
                ]
            }
        ]
    });
    temp.write_text("analysis.ipynb", &notebook.to_string());
    temp.write_text("broken.ipynb", "{not json");
    let tools = tools_for(temp.path());

    let outcome = read_outcome(&tools, "analysis.ipynb");
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    let content = json_content(&outcome)["content"]
        .as_str()
        .expect("notebook content")
        .to_owned();
    assert!(content.contains("--- Cell 1 [markdown] ---"), "{content}");
    assert!(content.contains("# Analysis"), "{content}");
    assert!(
        content.contains("--- Cell 2 [code, execution_count=2] ---"),
        "{content}"
    );
    assert!(content.contains("[output:stdout]\nhello"), "{content}");
    assert!(
        content.contains("analysis.ipynb#cell=2-img=1 (4x3)"),
        "{content}"
    );
    assert_eq!(outcome.media().len(), 1);
    assert_eq!(outcome.media()[0].label(), "analysis.ipynb#cell=2-img=1");
    assert_eq!(
        (outcome.media()[0].width, outcome.media()[0].height),
        (Some(4), Some(3))
    );

    assert_failed_json(
        &read_outcome(&tools, "broken.ipynb"),
        ERROR_INVALID_DOCUMENT,
        Some("broken.ipynb"),
        temp.path(),
    );
}

pub(super) fn read_text_range_outcome(
    tools: &WorkspaceTools,
    path: &str,
    start_line: usize,
    max_lines: usize,
) -> ToolExecutionOutcome {
    read_file_blocking(
        &tools.state,
        ReadFileInput {
            path: path.to_owned(),
            start_line: Some(start_line),
            max_lines: Some(max_lines),
            pages: None,
            format: None,
        },
    )
}

#[cfg(unix)]
mod symlinked_skills {
    use super::*;
    use crate::patch::{ApplyPatchInput, apply_patch_blocking};

    fn link(target: std::path::PathBuf, dst: std::path::PathBuf) {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        symlink(target, dst).unwrap();
    }

    fn assert_denied(tools: &WorkspaceTools, path: &str) {
        let outcome = read_outcome(tools, path);
        assert_eq!(outcome.status(), ToolCallResultStatus::Failed, "{path}");
        assert_eq!(
            outcome.diagnostic().expect("diagnostic").code(),
            ERROR_PATH_DENIED,
            "{path}: {outcome:?}"
        );
    }

    #[test]
    fn reads_symlinked_skills_across_relative_config_and_target_paths_preserving_logical_display() {
        let workspace = TempWorkspace::new("symlink-skills-ws");
        workspace.write_text("sub/local.txt", "local\n");
        let skills_root = TempWorkspace::new("symlink-skills-root");
        let external = TempWorkspace::new("symlink-skills-ext");
        let p = |path: std::path::PathBuf| path.to_str().expect("utf8").to_owned();

        external.write_text("agents/foo/SKILL.md", "# Foo\n");
        external.write_text("shared/guide.md", "linked guide\n");
        link(
            external.path().join("shared/guide.md"),
            external.path().join("agents/foo/references/guide.md"),
        );
        link(
            external.path().join("agents/foo"),
            skills_root.path().join("foo"),
        );

        external.write_text("store/h1-SKILL.md", "# Nix\n");
        link(
            external.path().join("store/h1-SKILL.md"),
            skills_root.path().join("nix-skill/SKILL.md"),
        );

        external.write_text("team/bar/SKILL.md", "# Bar\n");
        external.write_text("team/unrelated.txt", "not a skill\n");
        link(
            external.path().join("team"),
            skills_root.path().join("team"),
        );

        let tools = WorkspaceTools::new(
            WorkspaceToolsConfig::new(workspace.path())
                .with_default_working_dir(Some(std::path::PathBuf::from("sub")))
                .with_read_scope(Some(vec![std::path::PathBuf::from("sub")]))
                .with_readonly_resource_roots(vec![skills_root.path().to_path_buf()])
                .with_readonly_resource_symlink_targets(vec![
                    external.path().join("agents/foo"),
                    external.path().join("shared/guide.md"),
                    external.path().join("store/h1-SKILL.md"),
                    external.path().join("team/bar"),
                ]),
        )
        .expect("tools should build");

        let cfg_foo = p(skills_root.path().join("foo/SKILL.md"));
        let ext_guide = p(external.path().join("agents/foo/references/guide.md"));
        for (input, expected_content) in [
            ("foo/SKILL.md", "# Foo\n"),
            (cfg_foo.as_str(), "# Foo\n"),
            (ext_guide.as_str(), "linked guide\n"),
            ("team/bar/SKILL.md", "# Bar\n"),
            ("nix-skill/SKILL.md", "# Nix\n"),
        ] {
            let outcome = read_outcome(&tools, input);
            assert_eq!(
                outcome.status(),
                ToolCallResultStatus::Succeeded,
                "{input}: {outcome:?}"
            );
            let payload = json_content(&outcome);
            assert_eq!(payload["path"], input);
            assert_eq!(payload["content"], expected_content);
            assert!(!outcome.content().as_str().contains("h1-SKILL.md"));
        }
        assert_denied(&tools, "team/unrelated.txt");
    }

    #[test]
    fn blocks_runtime_injected_workspace_and_noncanonical_prefix_escape_symlinks() {
        let workspace = TempWorkspace::new("symlink-sec-ws");
        let skills_root = TempWorkspace::new("symlink-sec-skills");
        let base = TempWorkspace::new("symlink-sec-base");
        base.write_text("real/agents/foo/SKILL.md", "# Foo\n");
        base.write_text("outside/secret.txt", "private\n");
        link(base.path().join("real"), base.path().join("var"));
        link(
            base.path().join("outside/secret.txt"),
            workspace.path().join("evil.txt"),
        );
        // Unauthorized intermediate symlink inside an authorized skill target.
        link(
            base.path().join("outside"),
            base.path().join("real/agents/foo/evil_dir"),
        );

        let tools = WorkspaceTools::new(
            WorkspaceToolsConfig::new(workspace.path())
                .with_readonly_resource_roots(vec![skills_root.path().to_path_buf()])
                .with_readonly_resource_symlink_targets(vec![base.path().join("real/agents/foo")]),
        )
        .expect("tools should build");

        link(
            base.path().join("outside"),
            skills_root.path().join("late-leak"),
        );
        let abs_late = skills_root.path().join("late-leak/secret.txt");
        let abs_prefix_escape = base.path().join("var/agents/foo/evil_dir/secret.txt");
        let abs_prefix_oracle = base.path().join("var/agents/foo/evil_dir/nonexistent.txt");
        for denied in [
            "evil.txt",
            "late-leak/secret.txt",
            abs_late.to_str().unwrap(),
            abs_prefix_escape.to_str().unwrap(),
            abs_prefix_oracle.to_str().unwrap(),
        ] {
            assert_denied(&tools, denied);
        }
    }

    #[test]
    fn skills_repo_as_workspace_keeps_writes_allowed_and_enforces_child_read_scope() {
        let workspace = TempWorkspace::new("skills-repo-ws");
        workspace.write_text("allowed/ok.txt", "ok\n");
        workspace.write_text("foo/SKILL.md", "initial\n");
        workspace.write_text("forbidden/SKILL.md", "forbidden\n");
        let skills_root = TempWorkspace::new("skills-repo-config");
        link(workspace.path().join("foo"), skills_root.path().join("foo"));
        link(
            workspace.path().join("forbidden"),
            skills_root.path().join("alias-forbidden"),
        );

        let base_cfg = || {
            WorkspaceToolsConfig::new(workspace.path())
                .with_readonly_resource_roots(vec![skills_root.path().to_path_buf()])
                .with_readonly_resource_symlink_targets(vec![
                    workspace.path().join("foo"),
                    workspace.path().join("forbidden"),
                ])
        };

        let parent_tools = WorkspaceTools::new(base_cfg()).expect("parent tools");
        let patch_outcome = apply_patch_blocking(
            &parent_tools.state,
            ApplyPatchInput {
                patch: "*** Begin Patch\n*** Update File: foo/SKILL.md\n@@\n-initial\n+updated\n*** End Patch\n".to_owned(),
            },
        );
        assert_eq!(patch_outcome.status(), ToolCallResultStatus::Succeeded);

        let child_tools = WorkspaceTools::new(
            base_cfg()
                .with_read_scope(Some(vec![std::path::PathBuf::from("allowed")]))
                .with_forbidden_paths(vec![std::path::PathBuf::from("forbidden")]),
        )
        .expect("child tools");
        assert_eq!(
            read_outcome(&child_tools, "allowed/ok.txt").status(),
            ToolCallResultStatus::Succeeded
        );
        let abs_foo = skills_root.path().join("foo/SKILL.md");
        let abs_forb = skills_root.path().join("alias-forbidden/SKILL.md");
        for blocked in [
            "foo/SKILL.md",
            abs_foo.to_str().unwrap(),
            "alias-forbidden/SKILL.md",
            abs_forb.to_str().unwrap(),
        ] {
            assert_denied(&child_tools, blocked);
        }
    }
}
