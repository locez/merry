use crate::{
    session::SessionState,
    session_store::{
        FileSessionStore, InMemorySessionStore, OsStr, SessionBlobEntry, SessionBlobKey,
        SessionBlobPrefix, SessionId, SessionStore, SessionStoreError, sessions_dir_from_env,
    },
};
use std::path::PathBuf;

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

#[tokio::test]
async fn injected_commit_failure_keeps_committed_journal_unchanged() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = SessionId::new("session-store-commit-failure").expect("valid session id");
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
async fn contains_session_reports_only_committed_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = SessionId::new("session-store-collision").expect("valid session id");

    assert!(
        !store
            .contains_session(&session_id)
            .await
            .expect("an empty store should be readable"),
        "an unused session id has no saved state"
    );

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
            .expect("a committed store should be readable"),
        "committed state must be reported so a new run cannot reuse the id"
    );
}

#[tokio::test]
async fn session_reservation_is_exclusive_and_releases_on_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = SessionId::new("session-reservation").expect("valid session id");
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
    let session_id = SessionId::new("session-reservation-race").expect("valid session id");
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
async fn release_empty_reservation_removes_untouched_dir_and_keeps_populated_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    let empty_id = SessionId::new("empty-reserved-session").expect("valid session id");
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

    let populated_id = SessionId::new("populated-reserved-session").expect("valid session id");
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
    let session_id = SessionId::new("session-journal-append").expect("valid session id");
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
    assert!(
        lines
            .iter()
            .filter(|line| line.contains("\"type\":\"header\""))
            .count()
            == 1
    );
    assert!(lines.contains(&"{\"type\":\"commit\",\"v\":1}"));
    assert!(lines.contains(&"{\"type\":\"commit\",\"v\":2}"));
}

#[tokio::test]
async fn load_truncates_incomplete_trailing_line_so_subsequent_append_stays_valid() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let session_id = SessionId::new("session-truncated-tail").expect("valid session id");
    let mut session = SessionState::new(session_id.clone());
    let turn1 = session.begin_model_turn().expect("turn 1 begins");
    session
        .record_user_message_body(turn1, "first message")
        .expect("turn 1 user message");
    session
        .close_model_response(turn1, false)
        .expect("turn 1 closes");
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
    let id = SessionId::new("deletable-session").unwrap();

    let mut session = crate::session::SessionState::new(id.clone());
    let turn = session.begin_model_turn().unwrap();
    session
        .record_user_message_body(turn, "searchable unique delete token")
        .unwrap();
    session.close_model_response(turn, false).unwrap();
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
    let id = SessionId::new("preview-session").unwrap();

    let mut session = crate::session::SessionState::new(id.clone());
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

    let missing_id = SessionId::new("missing-journal-session").unwrap();
    let missing_dir = store.session_dir(&missing_id);
    tokio::fs::create_dir_all(&missing_dir).await.unwrap();
    let missing = store.load_session_preview(&missing_id, 4).await.unwrap();
    assert!(!missing.compatible && missing.messages.is_empty());
}

#[test]
fn session_blob_key_and_prefix_invariants() {
    let key = |s: &str| SessionBlobKey::new(s).unwrap();
    let pref = |s: &str| SessionBlobPrefix::new(s).unwrap();
    for ok in "images/ab01.png|archive/seg_0001.jsonl|media/a/b/c-1.ogg".split('|') {
        assert_eq!(key(ok).as_str(), ok);
    }
    let bad_keys = concat!(
        "|root.png|a/b/c/d/e|/a/b|a/b/|a//b|./a|../a|a/..|a/.h|.a/b|a/b.|a./b|",
        "a/b c|a/b\\c|a/中文|subagents/x|Subagents/x|journal.jsonl/x|Journal.JSONL/x|",
        "meta.json/x|META.JSON/x"
    );
    let long_key = format!("images/{}.png", "a".repeat(250));
    for bad in bad_keys.split('|').chain([long_key.as_str()]) {
        assert!(SessionBlobKey::new(bad).is_err(), "key: {bad:?}");
    }
    for ok in "|images/|archive/|a/b/c/".split('|') {
        assert_eq!(pref(ok).as_str(), ok);
    }
    assert!(pref("archive/").matches(&key("archive/seg_0001.jsonl")));
    assert!(!pref("archive/").matches(&key("archive_v2/seg_0001.jsonl")));
    assert!(SessionBlobPrefix::all().matches(&key("images/a.png")));
    let bad_prefs = concat!(
        "archive|a/b|/|/a/|a//|a/b/c/d/|.a/|a./|../|",
        "subagents/|Subagents/|Journal.jsonl/|Meta.JSON/"
    );
    let long_pref = format!("{}/", "a".repeat(256));
    for bad in bad_prefs.split('|').chain([long_pref.as_str()]) {
        assert!(SessionBlobPrefix::new(bad).is_err(), "prefix: {bad:?}");
    }
}

#[tokio::test]
async fn file_store_blobs_crud_reserved_skip_and_symlink_rejection() {
    let temp = tempfile::tempdir().unwrap();
    let store = FileSessionStore::new(temp.path());
    let id = SessionId::new("blob-file").unwrap();
    let img = SessionBlobKey::new("images/a.png").unwrap();
    let seg = SessionBlobKey::new("archive/seg_0001.jsonl").unwrap();
    assert!(store.supports_blobs());
    assert!(
        store
            .list_blobs(&id, &SessionBlobPrefix::all())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.get_blob(&id, &img).await.unwrap(), None);

    store.put_blob(&id, &img, b"v1").await.unwrap();
    store.put_blob(&id, &img, b"v2-bytes").await.unwrap();
    store.put_blob(&id, &seg, b"{}\n").await.unwrap();
    let dir = store.session_dir(&id);
    tokio::fs::create_dir_all(dir.join("subagents/c"))
        .await
        .unwrap();
    for (p, b) in [
        ("journal.jsonl", &b"{}\n"[..]),
        ("meta.json", b"{}\n"),
        ("images/.tmp.x", b"t"),
        ("subagents/c/journal.jsonl", b"x"),
    ] {
        tokio::fs::write(dir.join(p), b).await.unwrap();
    }

    let got = store.get_blob(&id, &img).await.unwrap();
    assert_eq!(got.as_deref(), Some(b"v2-bytes".as_slice()));
    let e = |k: &SessionBlobKey, n| SessionBlobEntry {
        key: k.clone(),
        size_bytes: n,
    };
    let all = store
        .list_blobs(&id, &SessionBlobPrefix::all())
        .await
        .unwrap();
    assert_eq!(all, vec![e(&seg, 3), e(&img, 8)]);
    let pfx = SessionBlobPrefix::new("images/").unwrap();
    assert_eq!(store.list_blobs(&id, &pfx).await.unwrap(), vec![e(&img, 8)]);
    store.delete_blob(&id, &img).await.unwrap();
    store.delete_blob(&id, &img).await.unwrap();
    assert_eq!(store.get_blob(&id, &img).await.unwrap(), None);

    #[cfg(unix)]
    {
        let ext = tempfile::tempdir().unwrap();
        let ext_file = ext.path().join("secret");
        tokio::fs::write(&ext_file, b"no").await.unwrap();
        std::os::unix::fs::symlink(ext.path(), dir.join("linked")).unwrap();
        std::os::unix::fs::symlink(&ext_file, dir.join("images/sym.png")).unwrap();
        fn inv<T>(r: Result<T, SessionStoreError>) -> bool {
            matches!(r, Err(SessionStoreError::InvalidPath { .. }))
        }
        for raw in ["linked/x", "images/sym.png"] {
            let k = SessionBlobKey::new(raw).unwrap();
            assert!(inv(store.get_blob(&id, &k).await) && inv(store.delete_blob(&id, &k).await));
        }
        let lk = SessionBlobKey::new("linked/x").unwrap();
        assert!(inv(store.put_blob(&id, &lk, b"x").await));
    }
}

#[tokio::test]
async fn in_memory_store_protocol_isolation_and_lazy_futures() {
    let (a, b) = (InMemorySessionStore::new(), InMemorySessionStore::new());
    let a2 = a.clone();
    assert_eq!(a.store_identity(), a2.store_identity());
    assert_ne!(a.store_identity(), b.store_identity());
    let id = SessionId::new("mem-s").unwrap();

    let f1 = a.append_journal(&id, b"h\n", b"c\n");
    let f2 = a.reserve_session(&id);
    assert!(!a.contains_session(&id).await.unwrap() && !a.is_session_reserved(&id).await.unwrap());
    drop((f1, f2));
    let nf = SessionState::load_from(&a, &id).await;
    assert!(matches!(
        nf,
        Err(SessionStoreError::SessionNotFound { path: None, .. })
    ));

    async fn save_msg(store: &dyn SessionStore, id: &SessionId, msg: &str) {
        let mut s = SessionState::new(id.clone());
        let t = s.begin_model_turn().unwrap();
        s.record_user_message_body(t, msg).unwrap();
        s.close_model_response(t, false).unwrap();
        s.save_to(store).await.unwrap();
    }
    save_msg(&a, &id, "hi").await;
    assert!(a2.contains_session(&id).await.unwrap() && !b.contains_session(&id).await.unwrap());
    let loaded = SessionState::load_from(&a2, &id).await.unwrap();
    assert_eq!(loaded.transcript_items_for_tests(), vec!["user:hi"]);

    let child = a.subagents_store(&id).unwrap();
    let expected_cid = format!("{}:subagents:{}", a.store_identity().unwrap(), id.as_str());
    assert_eq!(
        child.store_identity().as_deref(),
        Some(expected_cid.as_str())
    );
    save_msg(child.as_ref(), &id, "child").await;
    let cloaded = SessionState::load_from(child.as_ref(), &id).await.unwrap();
    assert_eq!(cloaded.transcript_items_for_tests(), vec!["user:child"]);

    let g = a.try_reserve_session_sync(&id).unwrap().unwrap();
    fn is_busy<T>(r: Result<T, SessionStoreError>) -> bool {
        matches!(r, Err(SessionStoreError::SessionAlreadyReserved { .. }))
    }
    assert!(
        a2.is_session_reserved(&id).await.unwrap()
            && !child.is_session_reserved(&id).await.unwrap()
    );
    assert!(is_busy(a2.reserve_session(&id).await) && is_busy(a2.delete_session(&id).await));
    drop(g);
    a.reserve_session(&id).await.unwrap().release().await;
    a.delete_session(&id).await.unwrap();
    a.delete_session(&id).await.unwrap();
    assert!(!a.contains_session(&id).await.unwrap() && child.contains_session(&id).await.unwrap());
}
