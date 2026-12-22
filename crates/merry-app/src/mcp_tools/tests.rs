use super::*;
use merry::FileSessionStore;
use merry::events::{SessionId, ToolSourceId};
use merry::mcp::{McpDiscoveryStage, McpFailureKind, McpServerIssue};
use merry::runtime::{LoadedSession, Runtime, RuntimeError};

#[tokio::test]
async fn a_new_session_without_mcp_has_no_warnings_or_tools() {
    let result = discover_configured_mcp_tools(None).await.unwrap();
    assert!(result.is_empty());
    assert!(result.warnings().is_empty());
}

#[tokio::test]
async fn unsupported_session_format_fails_without_discovery_or_migration() {
    let temp = tempfile::tempdir().unwrap();
    let store = FileSessionStore::new(temp.path());
    let id = SessionId::new("unsupported-format").unwrap();
    Runtime::builder(id.clone())
        .build()
        .unwrap()
        .save_session_to(store.clone())
        .await
        .unwrap();
    let path = temp.path().join(id.as_str()).join("journal.jsonl");
    let original = tokio::fs::read_to_string(&path).await.unwrap();
    let mut lines = original
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut header: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    header["format_version"] = serde_json::json!(3);
    lines[0] = serde_json::to_string(&header).unwrap();
    let bytes = format!("{}\n", lines.join("\n"));
    tokio::fs::write(&path, &bytes).await.unwrap();
    let error = LoadedSession::load(&store, &id)
        .await
        .err()
        .expect("unsupported formats must fail");
    let rendered = error.to_string();
    assert!(
        matches!(
            &error,
            RuntimeError::SessionStore {
                source: merry::runtime::SessionStoreError::UnsupportedFormatVersion {
                    path: Some(error_path),
                    actual: 3,
                    ..
                }
            } if error_path == &path
        ) && rendered.contains(&path.display().to_string()),
        "expected journal path and version 3 in error: {rendered}"
    );
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes.as_bytes());
}

#[tokio::test]
async fn corrupt_resume_state_does_not_fall_back_to_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let store = FileSessionStore::new(temp.path());
    let id = SessionId::new("corrupt").unwrap();
    tokio::fs::create_dir(temp.path().join(id.as_str()))
        .await
        .unwrap();
    tokio::fs::write(
        temp.path().join(id.as_str()).join("journal.jsonl"),
        b"broken\n",
    )
    .await
    .unwrap();
    let error = LoadedSession::load(&store, &id)
        .await
        .err()
        .expect("corrupt state must fail");
    assert!(matches!(error, RuntimeError::SessionStore { .. }));
}

#[tokio::test]
async fn warning_writer_reports_the_server_and_observes_io_errors() {
    let warnings = vec![McpServerDiagnostic::new(
        ToolSourceId::new("offline").unwrap(),
        McpServerIssue::Unavailable {
            stage: McpDiscoveryStage::Initialize,
            failure: McpFailureKind::Timeout,
        },
    )];
    let mut bytes = Vec::new();
    write_startup_warnings(&mut bytes, &warnings).await.unwrap();
    let rendered = String::from_utf8(bytes).unwrap();
    assert!(rendered.starts_with("Warning: MCP offline:"));
    assert!(rendered.contains("mcp_search"));
    assert!(rendered.contains("Merry continues"));
    let (mut writer, reader) = tokio::io::duplex(16);
    drop(reader);
    assert!(
        write_startup_warnings(&mut writer, &warnings)
            .await
            .is_err()
    );
}
