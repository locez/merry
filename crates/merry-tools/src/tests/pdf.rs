use super::*;
use crate::read::{PdfReadFormat, parse_page_range};

fn make_test_pdf(page_texts: &[&str]) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::new();

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    let page_count = page_texts.len();
    let kids: Vec<String> = (0..page_count)
        .map(|i| format!("{} 0 R", 3 + i * 3))
        .collect();
    offsets.push(pdf.len());
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
            kids.join(" "),
            page_count
        )
        .as_bytes(),
    );

    for (i, text) in page_texts.iter().enumerate() {
        let page_obj = 3 + i * 3;
        let content_obj = 4 + i * 3;
        let font_obj = 5 + i * 3;
        let stream_content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_obj} 0 R /Resources << /Font << /F1 {font_obj} 0 R >> >> >>\nendobj\n"
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{content_obj} 0 obj\n<< /Length {} >>\nstream\n{stream_content}\nendstream\nendobj\n",
                stream_content.len()
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n"
            )
            .as_bytes(),
        );
    }

    let xref_offset = pdf.len();
    let total_objects = 2 + page_count * 3 + 1;
    pdf.extend_from_slice(format!("xref\n0 {total_objects}\n").as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {total_objects} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn read_file_reads_pdf_as_rendered_page_images_and_text_with_page_ranges() {
    let temp = TempWorkspace::new("read-file-pdf");
    let doc_bytes = make_test_pdf(&["Page One Alpha", "Page Two Beta", "Page Three Gamma"]);
    temp.write_bytes("doc.pdf", &doc_bytes);
    let many_pages: Vec<&str> = (0..12).map(|_| "Page").collect();
    temp.write_bytes("long.pdf", &make_test_pdf(&many_pages));
    temp.write_bytes("broken.pdf", b"%PDF-1.4\nnot valid pdf");
    temp.write_bytes("fake.pdf", b"not a pdf");
    let tools = tools_for(temp.path());
    let read_pdf = |path: &str, pages: Option<&str>, format| {
        read_file_blocking(
            &tools.state,
            ReadFileInput {
                path: path.to_owned(),
                start_line: None,
                max_lines: None,
                pages: pages.map(str::to_owned),
                format,
            },
        )
    };

    // Default read without `pages` attaches raw application/pdf directly.
    let raw = read_outcome(&tools, "doc.pdf");
    assert_eq!(raw.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(raw.media()[0].mime_type().as_str(), "application/pdf");
    assert!(matches!(
        raw.media()[0].source,
        merry_runtime::UserMediaSource::FilePath(_)
    ));

    // Explicit `pages` renders requested pages as PNGs via hayro.
    let rendered = read_pdf("doc.pdf", Some("1,3"), None);
    assert_eq!(rendered.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(rendered.media().len(), 2);
    assert_eq!(rendered.media()[0].label(), "doc.pdf#page=1");
    assert_eq!(rendered.media()[1].label(), "doc.pdf#page=3");
    for img in rendered.media() {
        let bytes = img.inline_bytes().expect("png");
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(img.width.unwrap_or(0) > 0 && img.height.unwrap_or(0) > 0);
    }
    let payload = json_content(&rendered);
    assert_eq!(payload["kind"], "pdf_pages");
    assert_eq!(payload["total_pages"], 3);
    assert_eq!(payload["rendered_pages"], json!([1, 3]));

    // Explicit format="text" extracts text with page headers.
    let text_mode = read_pdf("doc.pdf", Some("2"), Some(PdfReadFormat::Text));
    assert_eq!(text_mode.status(), ToolCallResultStatus::Succeeded);
    assert!(text_mode.media().is_empty());
    let text_json = json_content(&text_mode);
    let text_content = text_json["content"].as_str().expect("pdf text");
    assert!(text_content.contains("--- Page 2 ---"), "{text_content}");
    assert!(text_content.contains("Page Two Beta"), "{text_content}");
    assert!(!text_content.contains("Page One Alpha"), "{text_content}");

    // Default >10 page PDF attaches raw; text mode reads all pages without an arbitrary 10-page cap.
    assert_eq!(
        read_outcome(&tools, "long.pdf").status(),
        ToolCallResultStatus::Succeeded
    );
    let long_txt = read_pdf("long.pdf", None, Some(PdfReadFormat::Text));
    assert_eq!(long_txt.status(), ToolCallResultStatus::Succeeded);
    let long_content = json_content(&long_txt)["content"]
        .as_str()
        .expect("long pdf text")
        .to_owned();
    assert!(long_content.contains("--- Page 1 ---"));
    assert!(long_content.contains("--- Page 12 ---"));
    let fake = read_outcome(&tools, "fake.pdf");
    assert_failed_json(&fake, ERROR_INVALID_DOCUMENT, Some("fake.pdf"), temp.path());
    let broken = read_pdf("broken.pdf", Some("1"), None);
    assert_failed_json(
        &broken,
        ERROR_INVALID_DOCUMENT,
        Some("broken.pdf"),
        temp.path(),
    );
    let (rendered_pages, total_pages) =
        crate::render_pdf_bytes_to_png_pages(&doc_bytes, 2, None).unwrap();
    assert_eq!((rendered_pages.len(), total_pages), (2, 3));
    assert_eq!(parse_page_range("1-2,4", 5).expect("range"), vec![0, 1, 3]);
    assert!(parse_page_range("5-2", 5).is_err());
    assert!(parse_page_range("1-25", 30).is_err());
}
