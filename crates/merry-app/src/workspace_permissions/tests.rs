use super::*;
use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
use merry::permissions::parse_permission_request;

fn path_request(path: &str, access: &str) -> PermissionRequest {
    let call = PendingToolCall::new(
        ToolCallId::new("call-ws-persist").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": {
                "paths": [{ "path": path, "access": access }]
            },
            "for_action": { "command": "cat file.txt", "cwd": null }
        }))
        .expect("valid args"),
    );
    parse_permission_request(&call).expect("parse request")
}

fn network_request() -> PermissionRequest {
    let call = PendingToolCall::new(
        ToolCallId::new("call-ws-net").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": { "network": true },
            "for_action": { "command": "curl https://example.invalid", "cwd": null }
        }))
        .expect("valid args"),
    );
    parse_permission_request(&call).expect("parse request")
}

#[test]
fn round_trip_indexes_git_root_sets_0600_and_never_writes_into_repo() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let subdir = repo.join("crates/demo");
    let external = temp.path().join("external-docs");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(repo.join(".git")).expect("git dir");
    fs::create_dir_all(&subdir).expect("subdir");
    fs::create_dir_all(&external).expect("external dir");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    let policy = HostPathPolicy::new();

    // Record from a subdirectory; must index by Git root.
    let req = path_request(&external.display().to_string(), "ro");
    let saved = store
        .record_approved_request(&subdir, &req, Some("allow reading external docs"), &policy)
        .expect("save workspace permission");
    assert_eq!(saved.extra_paths.len(), 1);
    assert_eq!(saved.extra_paths[0].access, WorkspacePathAccess::Ro);
    assert_eq!(saved.review_notes, vec!["allow reading external docs"]);

    // Upgrade same path to rw and add network.
    let rw_req = path_request(&external.display().to_string(), "rw");
    let updated = store
        .record_approved_request(&repo, &rw_req, None, &policy)
        .expect("upgrade path to rw");
    assert_eq!(updated.extra_paths.len(), 1);
    assert_eq!(updated.extra_paths[0].access, WorkspacePathAccess::Rw);

    let net_req = network_request();
    let with_net = store
        .record_approved_request(&subdir, &net_req, None, &policy)
        .expect("save network");
    assert_eq!(with_net.network, Some(CapabilityPolicy::Allow));

    // Load from repo root sees the exact same entry.
    let loaded = store.load_for_workspace(&repo).expect("load from root");
    assert_eq!(loaded, with_net);

    // Verify file permissions are 0o600 on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(store.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Verify zero files were written into the project repo.
    let repo_entries: Vec<_> = fs::read_dir(&repo)
        .expect("read repo")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(repo_entries.len(), 2, "only .git and crates should exist");
}

#[test]
fn corrupt_or_unknown_field_file_fails_closed_without_overwriting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&repo).expect("repo");
    fs::create_dir_all(&state_dir).expect("state");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    let corrupt_payload = br#"{"version": 1, "workspaces": {}, "rogue": true}"#;
    fs::write(store.path(), corrupt_payload).expect("write corrupt");

    let err = store
        .load_for_workspace(&repo)
        .expect_err("unknown field must fail closed");
    assert!(err.to_string().contains("workspace-permissions.json"));

    let mutate_err = store
        .mutate_for_workspace(&repo, |entry| {
            entry.network = Some(CapabilityPolicy::Allow);
            Ok(())
        })
        .expect_err("mutate must fail closed on corrupt file");
    assert!(
        mutate_err
            .to_string()
            .contains("workspace-permissions.json")
    );
    assert_eq!(
        fs::read(store.path()).expect("read back"),
        corrupt_payload,
        "corrupt file must never be overwritten"
    );
}

#[cfg(unix)]
#[test]
fn dangling_symlink_fails_closed_without_overwriting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&repo).expect("repo");
    fs::create_dir_all(&state_dir).expect("state");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    let missing_target = temp.path().join("does-not-exist.json");
    std::os::unix::fs::symlink(&missing_target, store.path()).expect("create dangling symlink");

    let load_err = store
        .load_for_workspace(&repo)
        .expect_err("dangling symlink must fail closed on load");
    assert!(load_err.to_string().contains("workspace-permissions.json"));

    let mutate_err = store
        .mutate_for_workspace(&repo, |entry| {
            entry.network = Some(CapabilityPolicy::Allow);
            Ok(())
        })
        .expect_err("dangling symlink must fail closed on mutate");
    assert!(
        mutate_err
            .to_string()
            .contains("workspace-permissions.json")
    );
    assert!(
        fs::symlink_metadata(store.path())
            .expect("symlink metadata")
            .file_type()
            .is_symlink(),
        "dangling symlink must not be silently replaced"
    );
}

#[test]
fn refuses_to_persist_git_metadata_or_protected_merry_paths_including_ancestors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let state_dir = temp.path().join("state");
    let data_merry = temp.path().join("data/merry");
    let providers_dir = data_merry.join("providers");
    let config_parent = temp.path().join("config");
    let config_dir = config_parent.join("merry");
    let skills_dir = config_dir.join("skills");
    fs::create_dir_all(repo.join(".git")).expect("git");
    fs::create_dir_all(&providers_dir).expect("providers");
    fs::create_dir_all(&skills_dir).expect("skills");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    let policy = HostPathPolicy::from_merry_dirs(state_dir.clone(), providers_dir.clone())
        .extend_product_readonly([config_dir.clone()])
        .with_product_writable_config([skills_dir.clone()]);

    let git_req = path_request(&repo.join(".git/config").display().to_string(), "rw");
    assert!(
        store
            .record_approved_request(&repo, &git_req, None, &policy)
            .is_err(),
        ".git metadata must never persist"
    );

    let providers_req = path_request(
        &providers_dir.join("providers.toml").display().to_string(),
        "ro",
    );
    assert!(
        store
            .record_approved_request(&repo, &providers_req, None, &policy)
            .is_err(),
        "providers/ must never persist"
    );

    // Ancestor directory covering providers/ must also be rejected.
    let providers_ancestor_req = path_request(&data_merry.display().to_string(), "ro");
    assert!(
        store
            .record_approved_request(&repo, &providers_ancestor_req, None, &policy)
            .is_err(),
        "ancestor covering providers/ must never persist"
    );

    let config_write_req =
        path_request(&config_dir.join("config.toml").display().to_string(), "rw");
    assert!(
        store
            .record_approved_request(&repo, &config_write_req, None, &policy)
            .is_err(),
        "writing config.toml must never persist"
    );

    // Ancestor directory covering config/merry for rw must also be rejected.
    let config_ancestor_rw_req = path_request(&config_parent.display().to_string(), "rw");
    assert!(
        store
            .record_approved_request(&repo, &config_ancestor_rw_req, None, &policy)
            .is_err(),
        "ancestor covering config/merry for rw must never persist"
    );

    assert!(
        !store.path().exists(),
        "rejected redline saves must not create workspace-permissions.json"
    );

    // Explicitly writable product config (skills/) remains eligible.
    let skills_req = path_request(&skills_dir.display().to_string(), "rw");
    let saved = store
        .record_approved_request(&repo, &skills_req, None, &policy)
        .expect("writable skills dir remains persistable");
    assert_eq!(saved.extra_paths.len(), 1);
}

#[test]
fn effective_network_policy_respects_global_hard_deny_ceiling() {
    let perms = WorkspacePermissions {
        network: Some(CapabilityPolicy::Allow),
        ..WorkspacePermissions::default()
    };
    assert_eq!(
        perms.effective_network_policy(CapabilityPolicy::Deny),
        CapabilityPolicy::Deny
    );
    assert_eq!(
        perms.effective_network_policy(CapabilityPolicy::Ask),
        CapabilityPolicy::Allow
    );
}

#[test]
fn removing_all_entries_prunes_workspace_record_and_coexists_with_workspace_trust() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let external = temp.path().join("ext");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&repo).expect("repo");
    fs::create_dir_all(&external).expect("ext");
    fs::create_dir_all(&state_dir).expect("state");

    // Pre-populate workspace-trust.json to ensure zero interference.
    let trust_path = state_dir.join("workspace-trust.json");
    let trust_contents = br#"{"directories":[]}"#;
    fs::write(&trust_path, trust_contents).expect("write trust");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    store
        .mutate_for_workspace(&repo, |entry| {
            entry.upsert_extra_path(external.clone(), WorkspacePathAccess::Ro);
            entry.network = Some(CapabilityPolicy::Allow);
            entry.allowed_domains.push("docs.rs".to_owned());
            entry.add_review_note("allow cargo test")?;
            Ok(())
        })
        .expect("seed entries");

    store
        .remove_extra_path(&repo, &external)
        .expect("remove path");
    store.clear_network(&repo).expect("clear network");
    store
        .remove_allowed_domain(&repo, "docs.rs")
        .expect("remove domain");
    let final_entry = store
        .remove_review_note(&repo, "allow cargo test")
        .expect("remove note");
    assert!(final_entry.is_empty());

    let loaded = store.load_for_workspace(&repo).expect("reload");
    assert!(loaded.is_empty());
    assert_eq!(
        fs::read(&trust_path).expect("trust untouched"),
        trust_contents
    );
}

#[test]
fn concurrent_mutations_across_workspaces_do_not_lose_updates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state");
    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);

    let repos: Vec<PathBuf> = (0..6)
        .map(|idx| {
            let repo = temp.path().join(format!("repo-{idx}"));
            fs::create_dir_all(&repo).expect("repo dir");
            repo
        })
        .collect();

    std::thread::scope(|scope| {
        for (idx, repo) in repos.iter().enumerate() {
            let store = store.clone();
            let repo = repo.clone();
            scope.spawn(move || {
                store
                    .mutate_for_workspace(&repo, |entry| {
                        entry.network = Some(CapabilityPolicy::Allow);
                        entry.add_review_note(&format!("note-{idx}"))?;
                        Ok(())
                    })
                    .expect("concurrent mutation should succeed");
            });
        }
    });

    for (idx, repo) in repos.iter().enumerate() {
        let loaded = store.load_for_workspace(repo).expect("load repo");
        assert_eq!(loaded.network, Some(CapabilityPolicy::Allow));
        assert_eq!(loaded.review_notes, vec![format!("note-{idx}")]);
    }
}

#[test]
fn records_normalizes_and_validates_allowed_domains_for_workspace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&repo).expect("repo");
    fs::create_dir_all(&state_dir).expect("state");

    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);
    let policy = HostPathPolicy::new();

    let call = PendingToolCall::new(
        ToolCallId::new("call-ws-domain").expect("call id"),
        ToolName::new("web_fetch").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({ "url": "https://Docs.RS/serde" }))
            .expect("valid args"),
    );
    let domain_req = PermissionRequest::for_network_url(
        &call,
        "web_fetch",
        "https://Docs.RS/serde",
        "Docs.RS",
        Some("Read Rust crate docs".to_owned()),
    )
    .expect("valid domain request");

    let saved = store
        .record_approved_request(&repo, &domain_req, None, &policy)
        .expect("domain should persist");
    assert_eq!(saved.allowed_domains, vec!["docs.rs"]);

    // Duplicate record with trailing dot/case is deduplicated cleanly.
    let dup_req = PermissionRequest::for_network_url(
        &call,
        "browser_tab",
        "https://docs.rs./tokio",
        "docs.rs.",
        None,
    )
    .expect("valid duplicate domain request");
    let deduped = store
        .record_approved_request(&repo, &dup_req, None, &policy)
        .expect("duplicate domain should succeed");
    assert_eq!(deduped.allowed_domains, vec!["docs.rs"]);

    // Localhost must not be offered or persisted into workspace allowed_domains.
    let local_req = PermissionRequest::for_network_url(
        &call,
        "browser_tab",
        "http://localhost:3000/",
        "localhost",
        None,
    )
    .expect("local request");
    assert!(
        !local_req.allows_workspace_persistence(),
        "localhost must not be eligible for workspace persistence"
    );
    assert!(
        store
            .record_approved_request(&repo, &local_req, None, &policy)
            .is_err(),
        "localhost must not persist"
    );
    let mut direct_entry = WorkspacePermissions::default();
    let direct_err = direct_entry
        .upsert_allowed_domain("localhost")
        .expect_err("direct upsert of localhost must also fail");
    assert!(direct_err.to_string().contains("localhost"), "{direct_err}");

    // Removing the domain clears the workspace record.
    let cleared = store
        .remove_allowed_domain(&repo, "DOCS.RS")
        .expect("remove domain");
    assert!(cleared.is_empty());
}
