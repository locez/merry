use crate::{
    session::SessionState,
    session_store::{
        FileSessionStore, InMemorySessionStore, SessionBlobEntry, SessionBlobKey,
        SessionBlobPrefix, SessionStore, SessionStoreError, sessions_dir_from_env,
    },
};
use merry_core::SessionId;
use std::{ffi::OsStr, path::PathBuf};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).expect("valid session id")
}

fn key(raw: &str) -> SessionBlobKey {
    SessionBlobKey::new(raw).expect("valid blob key")
}

fn prefix(raw: &str) -> SessionBlobPrefix {
    SessionBlobPrefix::new(raw).expect("valid blob prefix")
}

fn make_text_session(session_id: &SessionId, messages: &[&str]) -> SessionState {
    let mut session = SessionState::new(session_id.clone());
    for text in messages {
        let turn = session.begin_model_turn().expect("turn begins");
        session
            .record_user_message_body(turn, text)
            .expect("user message records");
        session
            .close_model_response(turn, false)
            .expect("turn closes");
    }
    session
}

#[test]
fn session_store_default_sessions_dir_uses_xdg_data_home_when_present() {
    let (xdg_data, home) = if cfg!(windows) {
        (r"D:\merry-data", r"C:\Users\test")
    } else {
        ("/tmp/merry-data", "/home/test")
    };
    let root = sessions_dir_from_env(Some(OsStr::new(xdg_data)), Some(OsStr::new(home)))
        .expect("xdg data root resolves");

    assert_eq!(root, PathBuf::from(xdg_data).join("merry").join("sessions"));
}

#[test]
fn session_store_default_sessions_dir_falls_back_to_platform_data_home() {
    let (home, expected) = if cfg!(windows) {
        (
            r"C:\Users\test",
            PathBuf::from(r"C:\Users\test")
                .join("AppData")
                .join("Local")
                .join("merry")
                .join("sessions"),
        )
    } else {
        (
            "/home/test",
            PathBuf::from("/home/test").join(".local/share/merry/sessions"),
        )
    };
    assert_eq!(
        sessions_dir_from_env(None, Some(OsStr::new(home))).expect("home fallback"),
        expected
    );
    assert_eq!(
        sessions_dir_from_env(Some(OsStr::new("relative/data")), Some(OsStr::new(home)))
            .expect("relative xdg falls back to home"),
        expected
    );
}

#[test]
fn session_blob_key_and_prefix_enforce_cross_platform_invariants() {
    for valid in [
        "images/0123456789abcdef.png",
        "archive/seg_0001.jsonl",
        "archive/INDEX.md",
        "media/audio/2026/clip-1.ogg",
    ] {
        assert_eq!(key(valid).as_str(), valid);
    }

    let too_long = format!("images/{}.png", "a".repeat(250));
    for invalid in [
        "",
        "single-segment.png",
        "a/b/c/d/e",
        "/images/a.png",
        "images/a.png/",
        "images//a.png",
        "./a.png",
        "../a.png",
        "images/..",
        "images/.hidden.png",
        ".images/a.png",
        "images/trailing.",
        "images./a.png",
        "images/has space.png",
        "images/back\\slash.png",
        "images/中文.png",
        "subagents/child.jsonl",
        "Subagents/child.jsonl",
        "SUBAGENTS/a/b.jsonl",
        "journal.jsonl/extra",
        "Journal.JSONL/extra",
        "meta.json/extra",
        "META.JSON/extra",
        too_long.as_str(),
    ] {
        assert!(
            SessionBlobKey::new(invalid).is_err(),
            "expected invalid blob key: {invalid:?}"
        );
    }

    for valid_prefix in ["", "images/", "archive/", "a/b/c/"] {
        assert_eq!(prefix(valid_prefix).as_str(), valid_prefix);
    }
    assert!(prefix("archive/").matches(&key("archive/seg_0001.jsonl")));
    assert!(!prefix("archive/").matches(&key("archive_v2/seg_0001.jsonl")));
    assert!(SessionBlobPrefix::all().matches(&key("images/a.png")));

    let long_prefix = format!("{}/", "a".repeat(256));
    for invalid_prefix in [
        "archive",
        "a/b",
        "/",
        "/archive/",
        "archive//",
        "a/b/c/d/",
        ".archive/",
        "archive./",
        "../",
        "subagents/",
        "Subagents/",
        "Journal.jsonl/",
        "Meta.JSON/",
        long_prefix.as_str(),
    ] {
        assert!(
            SessionBlobPrefix::new(invalid_prefix).is_err(),
            "expected invalid blob prefix: {invalid_prefix:?}"
        );
    }
}

#[tokio::test]
async fn file_store_blobs_round_trip_skip_reserved_entries_and_reject_symlinks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let id = sid("blob-file-store");

    assert!(store.supports_blobs());
    assert!(
        store
            .list_blobs(&id, &SessionBlobPrefix::all())
            .await
            .expect("missing dir lists empty")
            .is_empty()
    );
    assert_eq!(
        store
            .get_blob(&id, &key("images/missing.png"))
            .await
            .expect("missing blob returns None"),
        None
    );

    let img_key = key("images/a.png");
    let seg_key = key("archive/seg_0001.jsonl");
    store
        .put_blob(&id, &img_key, b"first-bytes")
        .await
        .expect("initial put");
    store
        .put_blob(&id, &img_key, b"overwritten-bytes")
        .await
        .expect("idempotent overwrite");
    store
        .put_blob(&id, &seg_key, b"{\"type\":\"header\"}\n")
        .await
        .expect("archive put");

    // Non-blob files in the session dir (dotfiles, root files, subagents/) must be ignored.
    let session_dir = store.session_dir(&id);
    tokio::fs::write(session_dir.join("journal.jsonl"), b"{}\n")
        .await
        .expect("root journal writes");
    tokio::fs::write(session_dir.join("meta.json"), b"{}\n")
        .await
        .expect("root meta writes");
    tokio::fs::write(session_dir.join("images").join(".tmp.partial"), b"tmp")
        .await
        .expect("dotfile writes");
    tokio::fs::create_dir_all(session_dir.join("subagents").join("agent-1"))
        .await
        .expect("subagents dir creates");
    tokio::fs::write(
        session_dir
            .join("subagents")
            .join("agent-1")
            .join("journal.jsonl"),
        b"child",
    )
    .await
    .expect("subagent journal writes");

    assert_eq!(
        store.get_blob(&id, &img_key).await.expect("get blob"),
        Some(b"overwritten-bytes".to_vec())
    );
    assert_eq!(
        store
            .list_blobs(&id, &SessionBlobPrefix::all())
            .await
            .expect("list all"),
        vec![
            SessionBlobEntry {
                key: seg_key.clone(),
                size_bytes: b"{\"type\":\"header\"}\n".len() as u64,
            },
            SessionBlobEntry {
                key: img_key.clone(),
                size_bytes: b"overwritten-bytes".len() as u64,
            },
        ]
    );
    assert_eq!(
        store
            .list_blobs(&id, &prefix("archive/"))
            .await
            .expect("list archive prefix"),
        vec![SessionBlobEntry {
            key: seg_key.clone(),
            size_bytes: b"{\"type\":\"header\"}\n".len() as u64,
        }]
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let blob_mode = tokio::fs::symlink_metadata(session_dir.join("images").join("a.png"))
            .await
            .expect("blob metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(blob_mode, 0o600, "blob files must be created with 0o600");

        let outside = temp.path().join("outside-secret.txt");
        tokio::fs::write(&outside, b"secret-content")
            .await
            .expect("outside file writes");
        std::os::unix::fs::symlink(&outside, session_dir.join("images").join("link.png"))
            .expect("file symlink creates");

        let listed = store
            .list_blobs(&id, &prefix("images/"))
            .await
            .expect("list excludes symlink files");
        assert_eq!(
            listed,
            vec![SessionBlobEntry {
                key: img_key.clone(),
                size_bytes: b"overwritten-bytes".len() as u64,
            }]
        );
        assert!(matches!(
            store.get_blob(&id, &key("images/link.png")).await,
            Err(SessionStoreError::InvalidPath { .. })
        ));
        assert!(matches!(
            store.delete_blob(&id, &key("images/link.png")).await,
            Err(SessionStoreError::InvalidPath { .. })
        ));

        let outside_dir = temp.path().join("outside-dir");
        tokio::fs::create_dir_all(&outside_dir)
            .await
            .expect("outside dir creates");
        std::os::unix::fs::symlink(&outside_dir, session_dir.join("escape"))
            .expect("dir symlink creates");
        assert!(matches!(
            store.put_blob(&id, &key("escape/a.bin"), b"x").await,
            Err(SessionStoreError::InvalidPath { .. })
        ));
        assert!(matches!(
            store.list_blobs(&id, &prefix("escape/")).await,
            Err(SessionStoreError::InvalidPath { .. })
        ));

        // A symlinked `<sessions_dir>/<session_id>` root must also be rejected on put_blob.
        let symlink_sid = sid("symlinked-session-root");
        let external_target = temp.path().join("external-session-target");
        tokio::fs::create_dir_all(&external_target)
            .await
            .expect("external target dir creates");
        std::os::unix::fs::symlink(&external_target, store.session_dir(&symlink_sid))
            .expect("session root symlink creates");
        assert!(matches!(
            store
                .put_blob(&symlink_sid, &key("images/escape.png"), b"nope")
                .await,
            Err(SessionStoreError::InvalidPath { .. })
        ));
        assert!(!external_target.join("images").exists());
    }

    store
        .delete_blob(&id, &img_key)
        .await
        .expect("delete existing blob");
    store
        .delete_blob(&id, &img_key)
        .await
        .expect("delete missing blob is idempotent");
    assert_eq!(store.get_blob(&id, &img_key).await.expect("deleted"), None);
}

#[tokio::test]
async fn injected_commit_failure_keeps_committed_journal_unchanged() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = sid("session-store-commit-failure");
    let header = b"{\"type\":\"header\"}\n";
    let old_commit = b"{\"type\":\"commit\",\"v\":1}\n";
    store
        .append_journal(&session_id, header, old_commit)
        .await
        .expect("initial append commits");

    let failing_store = store.clone().with_commit_failure_for_tests();
    failing_store
        .append_journal(&session_id, header, b"{\"type\":\"commit\",\"v\":2}\n")
        .await
        .expect_err("injected commit failure must fail before appending");

    assert_eq!(
        store
            .read_journal_bytes(&session_id)
            .await
            .expect("committed journal reads"),
        [header.as_slice(), old_commit.as_slice()].concat()
    );
}

#[tokio::test]
async fn contains_session_and_load_not_found_report_clean_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = sid("session-store-collision");

    assert!(
        !store
            .contains_session(&session_id)
            .await
            .expect("an empty store should be readable")
    );
    assert!(matches!(
        SessionState::load_from(&store, &session_id).await,
        Err(SessionStoreError::SessionNotFound {
            session_id: ref err_id,
            path: Some(_),
        }) if err_id == &session_id
    ));

    store
        .append_journal(
            &session_id,
            b"{\"type\":\"header\"}\n",
            b"{\"type\":\"commit\"}\n",
        )
        .await
        .expect("append commits");
    assert!(
        store
            .contains_session(&session_id)
            .await
            .expect("committed store is readable")
    );
}

#[tokio::test]
async fn session_reservation_is_exclusive_and_releases_on_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = sid("session-reservation");
    let first = store
        .reserve_session(&session_id)
        .await
        .expect("first reservation succeeds");
    assert!(matches!(
        store.reserve_session(&session_id).await,
        Err(SessionStoreError::SessionAlreadyReserved { .. })
    ));
    drop(first);
    store
        .reserve_session(&session_id)
        .await
        .expect("dropping the reservation releases it");
}

#[tokio::test]
async fn concurrent_session_reservations_have_one_winner() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = sid("session-reservation-race");
    let (left, right) = tokio::join!(
        store.reserve_session(&session_id),
        store.reserve_session(&session_id)
    );

    assert_ne!(left.is_ok(), right.is_ok());
    assert!(matches!(
        left.as_ref().err().or_else(|| right.as_ref().err()),
        Some(SessionStoreError::SessionAlreadyReserved { .. })
    ));
}

#[tokio::test]
async fn release_reservation_removes_untouched_dir_and_keeps_populated_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    let empty_id = sid("empty-reserved-session");
    let empty_reservation = store
        .reserve_session(&empty_id)
        .await
        .expect("empty session reserves");
    let empty_dir = store.session_dir(&empty_id);
    assert!(empty_dir.join(super::SESSION_LOCK_FILE_NAME).exists());

    empty_reservation.release().await;
    assert!(
        !empty_dir.exists(),
        "untouched empty session directory should be removed"
    );

    let populated_id = sid("populated-reserved-session");
    let populated_reservation = store
        .reserve_session(&populated_id)
        .await
        .expect("populated session reserves");
    let populated_dir = store.session_dir(&populated_id);
    tokio::fs::write(populated_dir.join("meta.json"), b"{}\n")
        .await
        .expect("meta placeholder writes");

    populated_reservation.release().await;
    assert!(
        populated_dir.join("meta.json").exists(),
        "session directory with persisted files must be preserved"
    );
}

#[tokio::test]
async fn journal_appends_write_header_once_and_serialize_concurrent_commits() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_a = FileSessionStore::new(temp.path());
    let store_b = store_a.clone();
    let session_id = sid("session-journal-append");
    let header =
        b"{\"type\":\"header\",\"format_version\":1,\"session_id\":\"session-journal-append\"}\n";
    let first = b"{\"type\":\"commit\",\"v\":1}\n";
    let second = b"{\"type\":\"commit\",\"v\":2}\n";

    let (res_a, res_b) = tokio::join!(
        store_a.append_journal(&session_id, header, first),
        store_b.append_journal(&session_id, header, second),
    );
    res_a.expect("first commit succeeds");
    res_b.expect("second commit succeeds");

    let text = String::from_utf8(
        store_a
            .read_journal_bytes(&session_id)
            .await
            .expect("journal reads"),
    )
    .expect("journal is UTF-8");
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(
        lines.len(),
        3,
        "expected exactly 1 header + 2 commits: {text}"
    );
    assert_eq!(
        lines[0],
        std::str::from_utf8(header).expect("utf8").trim_end()
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("\"type\":\"header\""))
            .count(),
        1
    );
    assert!(lines.contains(&"{\"type\":\"commit\",\"v\":1}"));
    assert!(lines.contains(&"{\"type\":\"commit\",\"v\":2}"));
}

#[tokio::test]
async fn load_truncates_incomplete_trailing_line_so_subsequent_append_stays_valid() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = sid("session-truncated-tail");
    let mut session = make_text_session(&session_id, &["first message"]);
    session.save_to(&store).await.expect("initial save");

    // Simulate a crash mid-append: half a JSON object with no trailing newline.
    let mut corrupted = store
        .read_journal_bytes(&session_id)
        .await
        .expect("journal reads");
    corrupted.extend_from_slice(b"{\"type\":\"commit\",\"items\":[{\"type\":\"user_mes");
    store
        .overwrite_journal_bytes(&session_id, &corrupted)
        .await
        .expect("corrupted tail writes");

    let mut resumed = SessionState::load_from(&store, &session_id)
        .await
        .expect("load ignores incomplete trailing line and truncates it");
    let turn2 = resumed.begin_model_turn().expect("turn 2 begins");
    resumed
        .record_user_message_body(turn2, "second message after recovery")
        .expect("turn 2 user message");
    resumed
        .close_model_response(turn2, false)
        .expect("turn 2 closes");
    resumed
        .save_to(&store)
        .await
        .expect("append after recovery succeeds");

    let reloaded = SessionState::load_from(&store, &session_id)
        .await
        .expect("reloaded journal after recovery append must remain valid");
    assert_eq!(
        reloaded.transcript_items_for_tests(),
        vec![
            "user:first message".to_owned(),
            "user:second message after recovery".to_owned()
        ]
    );
}

#[tokio::test]
async fn session_lock_probe_and_delete_refuse_active_reservation_and_clean_search_index() {
    let temp = tempfile::tempdir().unwrap();
    let store = FileSessionStore::new(temp.path());
    let id = sid("deletable-session");

    let mut session = make_text_session(&id, &["searchable unique delete token"]);
    session.save_to(&store).await.unwrap();

    assert!(!store.is_session_reserved(&id).await.unwrap());
    assert_eq!(
        store.search_session_ids("searchable").await,
        vec![id.clone()]
    );

    let reservation = store.reserve_session(&id).await.unwrap();
    assert!(store.is_session_reserved(&id).await.unwrap());
    assert!(matches!(
        store.delete_session(&id).await,
        Err(SessionStoreError::SessionAlreadyReserved { .. })
    ));
    assert!(store.session_dir(&id).exists());

    drop(reservation);
    store.delete_session(&id).await.unwrap();
    assert!(!store.session_dir(&id).exists());
    assert!(store.search_session_ids("searchable").await.is_empty());
}

#[tokio::test]
async fn load_session_preview_extracts_turns_and_marks_incompatible_journals() {
    let temp = tempfile::tempdir().unwrap();
    let store = FileSessionStore::new(temp.path());
    let id = sid("preview-session");

    let mut session = SessionState::new(id.clone());
    for (u, a_mid, a_final) in [
        (
            "first question\nwith newline",
            Some("checking files..."),
            "first answer",
        ),
        ("second question", None, "second answer"),
    ] {
        let t = session.begin_model_turn().unwrap();
        session.record_user_message_body(t, u).unwrap();
        if let Some(mid) = a_mid {
            session
                .record_assistant_text_output(t, mid.into(), None)
                .unwrap();
        }
        session
            .record_assistant_text_output(t, a_final.into(), None)
            .unwrap();
        session.close_model_response(t, false).unwrap();
    }
    session.save_to(&store).await.unwrap();

    let msg = |role, excerpt: &str| crate::SessionPreviewMessage {
        role,
        excerpt: excerpt.into(),
    };
    let tail_turn = store.load_session_preview(&id, 3).await.unwrap();
    assert!((tail_turn.compatible, tail_turn.turn_count) == (true, 2));
    assert_eq!(
        tail_turn.messages,
        vec![
            msg(crate::SessionPreviewRole::User, "second question"),
            msg(crate::SessionPreviewRole::Assistant, "second answer"),
        ]
    );
    let two_turns = store.load_session_preview(&id, 4).await.unwrap();
    assert_eq!(
        two_turns.messages,
        vec![
            msg(
                crate::SessionPreviewRole::User,
                "first question with newline"
            ),
            msg(crate::SessionPreviewRole::Assistant, "first answer"),
            msg(crate::SessionPreviewRole::User, "second question"),
            msg(crate::SessionPreviewRole::Assistant, "second answer"),
        ]
    );

    let missing_id = sid("missing-journal-session");
    let missing_dir = store.session_dir(&missing_id);
    tokio::fs::create_dir_all(&missing_dir).await.unwrap();
    let missing = store.load_session_preview(&missing_id, 4).await.unwrap();
    assert!(!missing.compatible && missing.messages.is_empty());
}

#[tokio::test]
async fn in_memory_store_clones_share_state_while_distinct_instances_and_subagents_isolate() {
    let store_a = InMemorySessionStore::new();
    let store_a_clone = store_a.clone();
    let store_b = InMemorySessionStore::new();

    assert_eq!(store_a.store_identity(), store_a_clone.store_identity());
    assert_ne!(store_a.store_identity(), store_b.store_identity());
    assert!(store_a.supports_blobs());

    let id = sid("mem-session");
    // Unpolled futures must stay lazy and never mutate or lock before `.await`.
    let _unpolled_append = store_a.append_journal(&id, b"h\n", b"c\n");
    let _unpolled_lock = store_a.reserve_session(&id);
    assert!(!store_a.contains_session(&id).await.unwrap());
    assert!(!store_a.is_session_reserved(&id).await.unwrap());
    drop((_unpolled_append, _unpolled_lock));

    assert!(matches!(
        SessionState::load_from(&store_a, &id).await,
        Err(SessionStoreError::SessionNotFound { path: None, .. })
    ));

    let mut session = make_text_session(&id, &["hello memory"]);
    session.save_to(&store_a).await.expect("saves to store_a");
    assert!(store_a_clone.contains_session(&id).await.unwrap());
    assert!(!store_b.contains_session(&id).await.unwrap());

    let reloaded = SessionState::load_from(&store_a_clone, &id)
        .await
        .expect("loads via clone");
    assert_eq!(
        reloaded.transcript_items_for_tests(),
        vec!["user:hello memory"]
    );

    // Subagent store shares backing state while isolating identity and namespace.
    let child_store = store_a
        .subagents_store(&id)
        .expect("subagents store exists");
    let parent_identity = store_a.store_identity().expect("parent identity");
    assert_eq!(
        child_store.store_identity().as_deref(),
        Some(format!("{parent_identity}:subagents:{}", id.as_str()).as_str())
    );
    assert!(!child_store.contains_session(&id).await.unwrap());
    let mut child_session = make_text_session(&id, &["child turn"]);
    child_session
        .save_to(child_store.as_ref())
        .await
        .expect("child saves cleanly even with matching session id");
    assert_eq!(
        SessionState::load_from(&store_a, &id)
            .await
            .unwrap()
            .transcript_items_for_tests(),
        vec!["user:hello memory"]
    );
    assert_eq!(
        SessionState::load_from(child_store.as_ref(), &id)
            .await
            .unwrap()
            .transcript_items_for_tests(),
        vec!["user:child turn"]
    );

    // Locking: sync fast-path, contention, fail-closed delete, drop & async release.
    let guard = store_a
        .try_reserve_session_sync(&id)
        .expect("sync lock supported")
        .expect("lock acquired");
    assert!(store_a_clone.is_session_reserved(&id).await.unwrap());
    assert!(!child_store.is_session_reserved(&id).await.unwrap());
    assert!(matches!(
        store_a_clone.reserve_session(&id).await,
        Err(SessionStoreError::SessionAlreadyReserved { .. })
    ));
    assert!(matches!(
        store_a_clone.delete_session(&id).await,
        Err(SessionStoreError::SessionAlreadyReserved { .. })
    ));
    drop(guard);
    assert!(!store_a_clone.is_session_reserved(&id).await.unwrap());

    let guard2 = store_a
        .reserve_session(&id)
        .await
        .expect("re-locks after drop");
    guard2.release().await;
    assert!(!store_a.is_session_reserved(&id).await.unwrap());

    store_a
        .delete_session(&id)
        .await
        .expect("deletes when unlocked");
    assert!(!store_a.contains_session(&id).await.unwrap());
    // Child session lives in its own namespace and remains intact until deleted there.
    assert!(child_store.contains_session(&id).await.unwrap());
    store_a
        .delete_session(&id)
        .await
        .expect("delete is idempotent");
}
