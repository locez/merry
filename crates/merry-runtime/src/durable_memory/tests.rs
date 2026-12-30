use std::{
    fs,
    path::Path,
    sync::Barrier,
    thread,
    time::{Duration, SystemTime},
};

use schemars::Schema;

use super::{
    DurableMemory, DurableMemoryError, MemoryLayout, MemoryWriteKind,
    capture::{self, CaptureOutcome, CaptureWrite, ObservationDraft, ObservationType},
    condense::{self, count_external_turns},
    dream::{self, dream_should_run},
    paths::{ARCHIVE_DIR, INBOX_DIR, MANIFEST_FILE},
    state,
};
use crate::session::{TranscriptItemSnapshot, UserInputOrigin};

fn workspace(temp: &tempfile::TempDir) -> std::path::PathBuf {
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).expect("workspace dir should be created");
    workspace
}

fn open_memory(temp: &tempfile::TempDir) -> std::sync::Arc<DurableMemory> {
    let workspace = workspace(temp);
    DurableMemory::open(
        MemoryLayout::at(&temp.path().join("memory"), &workspace)
            .expect("memory layout should resolve"),
    )
    .expect("memory store should open")
}

fn denied(error: DurableMemoryError) -> String {
    match error {
        DurableMemoryError::Denied { message } => message,
        other => panic!("expected a memory policy denial, got {other}"),
    }
}

#[test]
fn layout_id_is_stable_and_rejects_relative_roots() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let workspace = workspace(&temp);
    let memory_root = temp.path().join("memory");
    let first = MemoryLayout::at(&memory_root, &workspace).expect("layout should resolve");
    let second = MemoryLayout::at(&memory_root, &workspace).expect("layout should resolve again");

    assert_eq!(first.workspace_id(), second.workspace_id());
    assert_eq!(first.workspace_id().len(), 16);
    assert!(
        first
            .workspace_id()
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    );
    assert!(matches!(
        MemoryLayout::at(&memory_root, Path::new("relative")),
        Err(DurableMemoryError::RelativePath {
            role: "workspace root",
            ..
        })
    ));
    assert!(matches!(
        MemoryLayout::at(Path::new("relative-memory"), &workspace),
        Err(DurableMemoryError::RelativePath {
            role: "memory root",
            ..
        })
    ));
    let file = temp.path().join("not-a-directory");
    fs::write(&file, "x").expect("file should be written");
    assert!(matches!(
        MemoryLayout::at(&memory_root, &file),
        Err(DurableMemoryError::WorkspaceNotDirectory { .. })
    ));
}

#[test]
fn extraction_outcome_accepts_noop_and_rejects_malformed_objects() {
    assert_eq!(
        capture::parse_model_outcome(r#"{"outcome":"noop","observations":[]}"#)
            .expect("empty noop should parse"),
        CaptureOutcome::Noop
    );
    assert_eq!(
        capture::parse_model_outcome("```json\n{\"outcome\":\"noop\"}\n```")
            .expect("fenced noop should parse"),
        CaptureOutcome::Noop
    );

    let observations = capture::parse_model_outcome(
        r#"{"outcome":"observations","observations":[{"type":"user","topic_hint":"sandbox","statement":"The user wants XDG paths.","keywords":["xdg"],"aliases":[],"body":null}]}"#,
    )
    .expect("observation should parse");
    let CaptureOutcome::Observations(observations) = observations else {
        panic!("expected observations");
    };
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].observation_type, ObservationType::User);
    assert_eq!(observations[0].statement, "The user wants XDG paths.");

    let extra = capture::parse_model_outcome(r#"{"outcome":"noop","observations":[],"extra":1}"#);
    assert!(extra.is_err(), "unknown fields should be rejected");
    let oversized = "a".repeat(1025);
    let oversized = capture::parse_model_outcome(&format!(
        r#"{{"outcome":"observations","observations":[{{"type":"project","topic_hint":null,"statement":"{oversized}","keywords":[],"aliases":[],"body":null}}]}}"#
    ));
    assert!(
        oversized
            .expect_err("oversized statement should be rejected")
            .contains("statement exceeds byte limit")
    );
    let mixed = capture::parse_model_outcome(
        r#"{"outcome":"noop","observations":[{"type":"user","topic_hint":null,"statement":"kept","keywords":[],"aliases":[],"body":null}]}"#,
    );
    assert!(
        mixed
            .expect_err("noop with observations should be rejected")
            .contains("noop cannot contain observations")
    );
}

#[test]
fn observation_file_records_capture_front_matter() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let draft = ObservationDraft {
        observation_type: ObservationType::Project,
        topic_hint: Some("sandbox".to_owned()),
        statement: "Bubblewrap is the CI sandbox.".to_owned(),
        keywords: vec!["bubblewrap".to_owned()],
        aliases: Vec::new(),
        body: Some("Use it for nested tests.".to_owned()),
    };
    let name = capture::observation_file_name("ses/sion", 2, 4, 1);
    assert_eq!(name, "ses_sion__t2-4__n1.md");
    capture::write_observations(
        memory.layout().workspace_dir(),
        &CaptureWrite {
            session_id: "ses/sion",
            from_turn: 2,
            through_turn: 4,
            extraction_model: "summary-model",
            created_at: 1_700_000_000,
            job_id: "capture-ses-2-4",
            observations: &[draft],
        },
    )
    .expect("observation should be written");
    let text = fs::read_to_string(
        memory
            .layout()
            .workspace_dir()
            .join(INBOX_DIR)
            .join("ses_sion__t2-4__n1.md"),
    )
    .expect("observation file should exist");

    assert!(text.contains("schema_version: 2\n"));
    assert!(text.contains("type: project\n"));
    assert!(text.contains("prompt_version: \"memory-v2-capture-1\"\n"));
    assert!(text.contains("# Bubblewrap is the CI sandbox.\n"));
    assert!(text.contains("Use it for nested tests.\n"));
}

#[test]
fn memory_writes_require_a_fresh_topic_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let scope = memory.layout().workspace_dir();
    let topic = scope.join("topics/sandbox.md");
    fs::write(&topic, "# Sandbox\n\nOne fact.\n").expect("topic should be written");
    let observation = scope.join("observations/_inbox/note.md");
    let outside = temp.path().join("outside.md");
    let nested = scope.join("topics/nested/note.md");
    let manifest = scope.join(MANIFEST_FILE);

    assert!(
        memory
            .authorize_write(MemoryWriteKind::Create, &outside, 8)
            .is_ok()
    );
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &manifest, 8)
                .unwrap_err()
        )
        .contains("MEMORY.md")
    );
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Create, &nested, 8)
                .unwrap_err()
        )
        .contains("directly under")
    );
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &observation, 8)
                .unwrap_err()
        )
        .contains("observations are immutable")
    );
    memory
        .authorize_write(MemoryWriteKind::Create, &observation, 32)
        .expect("new observation should be allowed");
    assert!(
        memory
            .authorize_write(MemoryWriteKind::Create, &observation, 16 * 1024 + 1)
            .is_err()
    );

    let before_read = memory.authorize_write(MemoryWriteKind::Update, &topic, 32);
    assert!(denied(before_read.unwrap_err()).contains("read_file the memory file"));
    memory
        .note_read(&topic)
        .expect("topic read should snapshot");
    memory
        .authorize_write(MemoryWriteKind::Update, &topic, 32)
        .expect("update should match the snapshot");
    fs::write(&topic, "# Sandbox\n\nChanged.\n").expect("topic should change");
    memory
        .refresh_after_writes(std::slice::from_ref(&topic))
        .expect("index should refresh");
    let stale = memory.authorize_write(MemoryWriteKind::Delete, &topic, 0);
    assert!(denied(stale.unwrap_err()).contains("changed since it was read"));
    memory.note_read(&topic).expect("reread should snapshot");
    memory
        .authorize_write(MemoryWriteKind::Delete, &topic, 0)
        .expect("delete should match the new snapshot");
}

#[cfg(unix)]
#[test]
fn memory_policy_allows_symlinked_ancestor_root_but_blocks_symlinks_in_or_into_scope() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let real_parent = temp.path().join("real");
    let link_parent = temp.path().join("link");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&real_parent).expect("real parent");
    fs::create_dir_all(&workspace).expect("workspace");
    symlink(&real_parent, &link_parent).expect("ancestor symlink");

    // Reproduces macOS `/var -> /private/var` or a symlinked `$XDG_DATA_HOME`.
    let memory = DurableMemory::open(
        MemoryLayout::at(&link_parent.join("memory"), &workspace).expect("layout"),
    )
    .expect("memory store should open under symlinked ancestor");
    let scope = memory.layout().workspace_dir();
    let topic = scope.join("topics/note.md");
    fs::write(&topic, "# Note\n\nFact.\n").expect("topic");

    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &scope.join(MANIFEST_FILE), 8)
                .unwrap_err()
        )
        .contains("MEMORY.md")
    );
    memory
        .note_read(&topic)
        .expect("note_read under symlinked ancestor");
    memory
        .authorize_write(MemoryWriteKind::Update, &topic, 16)
        .expect("update topic under symlinked ancestor");

    let inner_link = scope.join("topics/alias.md");
    symlink(&topic, &inner_link).expect("inner symlink");
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &inner_link, 16)
                .unwrap_err()
        )
        .contains("symlink")
    );

    let external_link = temp.path().join("external-alias.md");
    symlink(&topic, &external_link).expect("external symlink into scope");
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &external_link, 16)
                .unwrap_err()
        )
        .contains("symlink")
    );

    let dir_link = scope.join("topics/dir_link");
    symlink(temp.path(), &dir_link).expect("symlink dir inside scope");
    let traversed = dir_link.join("../note.md");
    assert!(
        denied(
            memory
                .authorize_write(MemoryWriteKind::Update, &traversed, 16)
                .unwrap_err()
        )
        .contains("symlink")
    );

    // Replacing a scope root itself (e.g. `workspaces/<id>`) with a symlink must also be denied.
    let swapped_root = temp.path().join("swapped-memory");
    let swapped_layout = MemoryLayout::at(&swapped_root, &workspace).expect("swapped layout");
    let real_scope = temp.path().join("real-scope");
    fs::create_dir_all(real_scope.join("topics")).expect("real scope topics");
    fs::create_dir_all(swapped_layout.global_dir().join("topics")).expect("global topics");
    fs::create_dir_all(
        swapped_layout
            .workspace_dir()
            .parent()
            .expect("workspaces parent"),
    )
    .expect("workspaces dir");
    symlink(&real_scope, swapped_layout.workspace_dir()).expect("symlinked scope_dir");
    let swapped_memory = DurableMemory::open(swapped_layout).expect("open swapped memory");
    let swapped_topic = swapped_memory
        .layout()
        .workspace_dir()
        .join("topics/note.md");
    fs::write(&swapped_topic, "# Swapped\n").expect("seed swapped topic");
    assert!(
        denied(
            swapped_memory
                .authorize_write(MemoryWriteKind::Update, &swapped_topic, 16)
                .unwrap_err()
        )
        .contains("symlink")
    );
}

#[test]
fn manifest_ranks_read_topics_and_keeps_the_byte_cap() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let scope = memory.layout().workspace_dir();
    let alpha = scope.join("topics/alpha.md");
    let zeta = scope.join("topics/zeta.md");
    fs::write(&alpha, "# Alpha\n\nFirst.\n").expect("alpha should be written");
    fs::write(&zeta, "# Zeta\n\nSecond.\n").expect("zeta should be written");
    memory.note_read(&zeta).expect("zeta read should count");
    memory
        .refresh_after_writes(std::slice::from_ref(&zeta))
        .expect("index should refresh");
    let ranked = memory.render_context().expect("context should render");
    let zeta_at = ranked.find("Zeta").expect("zeta should be listed");
    let alpha_at = ranked.find("Alpha").expect("alpha should be listed");
    assert!(zeta_at < alpha_at);
    assert!(ranked.contains("## Global memory manifest"));
    assert!(ranked.contains("No topics have been recorded yet."));

    for index in 0..60 {
        let name = format!("topic-{index:03}-{}.md", "n".repeat(160));
        let path = scope.join("topics").join(name);
        fs::write(&path, format!("# {}\n", "T".repeat(7_000))).expect("topic should be written");
    }
    memory
        .refresh_after_writes(&[alpha])
        .expect("capped index should refresh");
    let capped = fs::read_to_string(scope.join(MANIFEST_FILE)).expect("index should exist");
    assert!(capped.len() <= 8 * 1024);
    assert!(capped.contains("more topics are not listed."));
}

#[test]
fn dream_creates_a_topic_and_archives_the_whole_claim() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let scope = memory.layout().workspace_dir().to_path_buf();
    let inbox = scope.join(INBOX_DIR);
    let cited = inbox.join("cited.md");
    let uncited = inbox.join("uncited.md");
    fs::write(&cited, "# Cited\n").expect("cited note should be written");
    fs::write(&uncited, "# Uncited\n").expect("uncited note should be written");
    let claimed = vec![
        dream::ClaimedNote {
            relative_path: format!("{INBOX_DIR}/cited.md"),
            absolute_path: cited.clone(),
            modified: SystemTime::now(),
        },
        dream::ClaimedNote {
            relative_path: format!("{INBOX_DIR}/uncited.md"),
            absolute_path: uncited.clone(),
            modified: SystemTime::now(),
        },
    ];
    let rejected = memory.apply_dream(&claimed, r#"{"operations":[]}"#);
    assert!(rejected.is_err());
    assert!(cited.is_file());
    assert!(uncited.is_file());

    memory
        .apply_dream(
            &claimed,
            r##"{"operations":[{"op":"create","path":"topics/sandbox.md","content":"# Sandbox\n\nOne fact.\n","evidence":["observations/_inbox/cited.md"]}]}"##,
        )
        .expect("dream plan should apply");

    let topic = fs::read_to_string(scope.join("topics/sandbox.md")).expect("topic should exist");
    assert!(topic.starts_with("# Sandbox\n"));
    assert!(!cited.exists());
    assert!(!uncited.exists());
    let archived = fs::read_dir(scope.join(ARCHIVE_DIR))
        .expect("archive should exist")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "md")
        })
        .count();
    assert_eq!(archived, 2);
}

#[test]
fn dream_runs_for_twenty_notes_or_one_day_old_note() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let inbox = memory.layout().workspace_dir().join(INBOX_DIR);
    let now = SystemTime::now();

    write_note(
        &inbox.join("old.md"),
        Some(Duration::from_secs(25 * 60 * 60)),
    );
    let old = memory.scan_inbox().expect("old inbox should scan");
    assert!(dream_should_run(&old, now));

    fs::remove_file(inbox.join("old.md")).expect("old note should be removed");
    for index in 0..19 {
        write_note(&inbox.join(format!("fresh-{index}.md")), None);
    }
    let nineteen = memory.scan_inbox().expect("nineteen notes should scan");
    assert!(!dream_should_run(&nineteen, SystemTime::now()));
    write_note(&inbox.join("fresh-19.md"), None);
    let twenty = memory.scan_inbox().expect("twenty notes should scan");
    assert!(dream_should_run(&twenty, SystemTime::now()));

    write_note(&inbox.join("huge.md"), None);
    let huge = inbox.join("huge.md");
    fs::write(&huge, vec![b'a'; 16 * 1024 + 1]).expect("oversized note should be written");
    let scan = memory.scan_inbox().expect("oversized inbox should scan");
    assert_eq!(scan.oversized, 1);
    assert!(
        scan.eligible
            .iter()
            .all(|note| note.relative_path != format!("{INBOX_DIR}/huge.md"))
    );
}

#[test]
fn capture_and_dream_schemas_are_json_objects() {
    Schema::try_from(capture::extraction_schema()).expect("capture schema should be accepted");
    Schema::try_from(dream::dream_plan_schema()).expect("dream schema should be accepted");
}

#[test]
fn instructions_name_the_file_tools_and_protect_the_index() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let text = open_memory(&temp).instructions();
    assert!(text.contains("`read_file`"));
    assert!(text.contains("`apply_patch`"));
    assert!(text.contains("never read or edit MEMORY.md"));
    assert!(text.contains("pending observations"));
    assert!(text.contains("topics/"));
    assert!(text.contains("observations/_inbox/"));
    assert!(text.contains("when the workspace itself is read-only"));
    assert!(text.contains("A single failed tool call"));
}

#[test]
fn injected_context_lists_pending_observations_without_rewriting_the_index() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let memory = open_memory(&temp);
    let inbox = memory.layout().workspace_dir().join(INBOX_DIR);
    fs::write(inbox.join("hello.md"), "# 你好\n\n你好\n").expect("note should be written");
    let context = memory.render_context().expect("context should render");
    assert!(context.contains("## Pending observations"));
    assert!(context.contains("你好"));
    assert!(context.contains("observations/_inbox/hello.md"));
    assert_eq!(context.matches("## Pending observations").count(), 1);
    let manifest = fs::read_to_string(memory.layout().workspace_dir().join(MANIFEST_FILE))
        .expect("manifest should exist");
    assert!(!manifest.contains("Pending observations"));
    assert!(!manifest.contains("你好"));
}

#[test]
fn condensed_transcript_marks_omitted_steps() {
    let text = "u".repeat(8 * 1024 + 1);
    let items = (0..8)
        .map(|_| TranscriptItemSnapshot::UserMessage {
            text: text.clone(),
            media: Vec::new(),
            origin: UserInputOrigin::ExternalUser,
        })
        .collect::<Vec<_>>();
    assert_eq!(count_external_turns(&items), 8);
    let condensed = condense::condense_turn_range(&items, 1, 8).expect("range should condense");
    let note = condensed.note.expect("condensation should be explained");
    assert!(note.contains(
        "The transcript was condensed to fit the extraction budget. Text between \"[...\" and \"...]\" markers was removed, not written by a participant."
    ));
    assert!(note.contains("User text was truncated."));
    assert!(note.contains("Model reasoning was omitted."));
    assert!(condensed.json.contains("[..."));
    assert!(condensed.json.len() <= 48 * 1024);
}

#[test]
fn unchanged_manifest_skips_rewrite_and_changed_topic_updates_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let memory = open_memory(&temp);
    let layout = memory.layout().clone();
    let global = layout.global_dir().join(MANIFEST_FILE);
    let ws = layout.workspace_dir().join(MANIFEST_FILE);
    let age = Duration::from_secs(60 * 60);
    set_file_age(&global, age);
    set_file_age(&ws, age);
    let (global_before, ws_before) = (manifest_stamp(&global), manifest_stamp(&ws));

    DurableMemory::open(layout.clone()).expect("reopen skips unchanged manifests");
    assert_eq!(manifest_stamp(&global), global_before);
    assert_eq!(manifest_stamp(&ws), ws_before);

    let topic = layout.workspace_dir().join("topics/alpha.md");
    fs::write(&topic, "# Alpha\n\nFact.\n").expect("topic");
    DurableMemory::open(layout).expect("reopen updates changed workspace manifest");
    assert_eq!(manifest_stamp(&global), global_before);
    let ws_after = manifest_stamp(&ws);
    assert!(ws_after.0 > ws_before.0);
    #[cfg(unix)]
    assert_ne!(ws_after.1, ws_before.1);
    let ws_text = fs::read_to_string(&ws).expect("ws manifest");
    assert!(ws_text.contains("Alpha"));

    set_file_age(&ws, age);
    let populated = manifest_stamp(&ws);
    memory
        .refresh_after_writes(std::slice::from_ref(&topic))
        .expect("refresh with identical topic skips rewrite");
    assert_eq!(manifest_stamp(&ws), populated);
}

#[test]
fn concurrent_open_and_atomic_write_preserve_intact_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("memory");
    let (ws0, ws1) = (workspace(&temp), temp.path().join("workspace-other"));
    fs::create_dir(&ws1).expect("other workspace");
    let primary = MemoryLayout::at(&root, &ws0).expect("primary layout");
    fs::create_dir_all(primary.global_dir().join("topics")).expect("global topics");
    fs::create_dir_all(primary.workspace_dir().join("topics")).expect("workspace topics");
    let topics = [
        primary.workspace_dir().join("topics/alpha.md"),
        primary.workspace_dir().join("topics/beta.md"),
        primary.global_dir().join("topics/shared.md"),
    ];
    fs::write(&topics[0], "# Alpha\n").expect("alpha");
    fs::write(&topics[1], "# Beta\n").expect("beta");
    fs::write(&topics[2], "# Shared Global\n").expect("global");

    let barrier = Barrier::new(8);
    thread::scope(|scope| {
        for worker in 0..8 {
            let ws = if worker < 5 { &ws0 } else { &ws1 };
            let (root, topics, barrier) = (&root, &topics, &barrier);
            scope.spawn(move || {
                let layout = MemoryLayout::at(root, ws).expect("layout");
                barrier.wait();
                for round in 0..12 {
                    let mem = DurableMemory::open(layout.clone()).expect("concurrent open");
                    let topic = &topics[if worker < 5 { (worker + round) % 2 } else { 2 }];
                    mem.note_read(topic).expect("note_read");
                    mem.refresh_after_writes(std::slice::from_ref(topic))
                        .expect("refresh");
                }
            });
        }
    });

    let global_md = fs::read_to_string(primary.global_dir().join(MANIFEST_FILE)).expect("global");
    let ws_md = fs::read_to_string(primary.workspace_dir().join(MANIFEST_FILE)).expect("ws");
    assert!(global_md.starts_with("# Global memory index\n"));
    assert!(global_md.contains("Shared Global"));
    assert!(ws_md.starts_with("# Workspace memory index\n"));
    assert!(ws_md.contains("Alpha") && ws_md.contains("Beta"));
    assert_no_temp_files(primary.global_dir());
    assert_no_temp_files(primary.workspace_dir());

    let atomic_dir = temp.path().join("atomic");
    fs::create_dir(&atomic_dir).expect("atomic dir");
    let target = atomic_dir.join("target.md");
    let payloads: Vec<_> = (0..8)
        .map(|w| format!("w-{w}:{}\n", "x".repeat(4096 + w * 257)))
        .collect();
    thread::scope(|scope| {
        for payload in &payloads {
            let (target, barrier) = (&target, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..16 {
                    state::atomic_write(target, payload.as_bytes()).expect("atomic_write");
                }
            });
        }
    });
    assert!(payloads.contains(&fs::read_to_string(&target).expect("target")));
    #[cfg(unix)]
    {
        let perms = fs::metadata(&target).expect("meta").permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&perms) & 0o777,
            0o600
        );
    }
    let dir_target = atomic_dir.join("dir");
    fs::create_dir(&dir_target).expect("dir target");
    assert!(state::atomic_write(&dir_target, b"fail").is_err());
    assert_no_temp_files(&atomic_dir);
}

fn write_note(path: &Path, age: Option<Duration>) {
    fs::write(path, "# Note\n").expect("note should be written");
    if let Some(age) = age {
        set_file_age(path, age);
    }
}

fn set_file_age(path: &Path, age: Duration) {
    let file = fs::File::options().write(true).open(path).expect("open");
    let modified = SystemTime::now().checked_sub(age).expect("clock age");
    file.set_modified(modified).expect("set mtime");
}

fn manifest_stamp(path: &Path) -> (SystemTime, u64) {
    let meta = fs::metadata(path).expect("manifest metadata");
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0;
    (meta.modified().expect("manifest mtime"), ino)
}

fn assert_no_temp_files(dir: &Path) {
    let has_tmp = fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().contains(".tmp"));
    assert!(!has_tmp, "leftover temp files in {}", dir.display());
}
