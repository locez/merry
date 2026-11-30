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
    temp.write_bytes(
        "doc.pdf",
        &make_test_pdf(&["Page One Alpha", "Page Two Beta", "Page Three Gamma"]),
    );
    let many_pages: Vec<&str> = (0..12).map(|_| "Page").collect();
    temp.write_bytes("long.pdf", &make_test_pdf(&many_pages));
    temp.write_bytes("broken.pdf", b"%PDF-1.4\nnot valid pdf");
    let tools = tools_for(temp.path());

    // Default format is rendered page images.
    let rendered = read_file_blocking(
        &tools.state,
        ReadFileInput {
            path: "doc.pdf".to_owned(),
            start_line: None,
            max_lines: None,
            pages: Some("1,3".to_owned()),
            format: None,
        },
    );
    assert_eq!(rendered.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(rendered.images().len(), 2);
    assert_eq!(rendered.images()[0].label(), "doc.pdf#page=1");
    assert_eq!(rendered.images()[1].label(), "doc.pdf#page=3");
    for img in rendered.images() {
        assert!(img.png_bytes().starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(img.width() > 0 && img.height() > 0);
    }
    let payload = json_content(&rendered);
    assert_eq!(payload["kind"], "pdf_pages");
    assert_eq!(payload["total_pages"], 3);
    assert_eq!(payload["rendered_pages"], json!([1, 3]));

    // Explicit format="text" extracts text with page headers.
    let text_mode = read_file_blocking(
        &tools.state,
        ReadFileInput {
            path: "doc.pdf".to_owned(),
            start_line: None,
            max_lines: None,
            pages: Some("2".to_owned()),
            format: Some(PdfReadFormat::Text),
        },
    );
    assert_eq!(text_mode.status(), ToolCallResultStatus::Succeeded);
    assert!(text_mode.images().is_empty());
    let text_content = json_content(&text_mode)["content"]
        .as_str()
        .expect("pdf text content")
        .to_owned();
    assert!(text_content.contains("--- Page 2 ---"), "{text_content}");
    assert!(text_content.contains("Page Two Beta"), "{text_content}");
    assert!(!text_content.contains("Page One Alpha"), "{text_content}");

    // PDFs over 10 pages require explicit `pages`.
    assert_failed_json(
        &read_outcome(&tools, "long.pdf"),
        ERROR_INVALID_ARGUMENTS,
        Some("long.pdf"),
        temp.path(),
    );
    assert_failed_json(
        &read_outcome(&tools, "broken.pdf"),
        ERROR_INVALID_DOCUMENT,
        Some("broken.pdf"),
        temp.path(),
    );
    assert_eq!(parse_page_range("1-2,4", 5).expect("range"), vec![0, 1, 3]);
    assert!(parse_page_range("5-2", 5).is_err());
    assert!(parse_page_range("1-25", 30).is_err());
}
