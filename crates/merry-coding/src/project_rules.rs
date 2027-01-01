use merry_core::{
    SessionId, ToolCallResultStatus, ToolName, ToolOutput, host_paths::canonicalize_clean,
};
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, AfterToolCallContext, AfterToolDecision,
    BeforeModelDecision, BeforeModelStepContext, BeforeToolCallContext, BeforeToolDecision,
    ContextError, HookError, HookFuture, HookSubscriptions, ProjectRules, PromptBlock,
    RuntimeHookHandler, ToolHookFilter,
};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs,
    io::{self, ErrorKind, Read},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Root project-rule file loaded by the coding composition.
pub const ROOT_PROJECT_RULES_FILE: &str = "AGENTS.md";
/// Maximum accepted root project-rule file size.
pub const MAX_ROOT_PROJECT_RULES_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_SUBTREE_PROJECT_RULES_BYTES: usize = 64 * 1024;
pub(crate) const MAX_SESSION_SUBTREE_BYTES: usize = 256 * 1024;
const TAG: &str = "merry_subtree_project_rules";

/// Loads the root `AGENTS.md` file without following a file symlink.
pub fn load_root_project_rules(root: &Path) -> Result<Option<ProjectRules>, ProjectRulesLoadError> {
    use ProjectRulesLoadError as E;
    let path = canonicalize_clean(root)
        .map_err(|source| E::ProjectRulesRead {
            path: root.to_path_buf(),
            source,
        })?
        .join(ROOT_PROJECT_RULES_FILE);
    let Some(text) = load_project_rules_file(&path, MAX_ROOT_PROJECT_RULES_BYTES)? else {
        return Ok(None);
    };
    ProjectRules::new(ROOT_PROJECT_RULES_FILE, text)
        .map(Some)
        .map_err(|source| E::ProjectRulesInvalid {
            path,
            source: Box::new(source),
        })
}

fn load_project_rules_file(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<String>, ProjectRulesLoadError> {
    use ProjectRulesLoadError as E;
    let p = || path.to_path_buf();
    let read_err = |source| E::ProjectRulesRead { path: p(), source };
    let denied = || E::ProjectRulesPathDenied {
        path: p(),
        reason: "symbolic links are not allowed",
    };
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => return Err(denied()),
        Ok(m) if !m.is_file() => return Err(E::ProjectRulesNotRegularFile { path: p() }),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(read_err(e)),
    }
    let file = match open_project_rules_file(path) {
        Ok(f) => f,
        Err(e) if is_symlink_open_error(&e) => return Err(denied()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(read_err(e)),
    };
    let meta = file.metadata().map_err(read_err)?;
    if !meta.is_file() {
        return Err(E::ProjectRulesNotRegularFile { path: p() });
    }
    let mut bytes = Vec::new();
    if meta.len() <= max_bytes as u64 {
        file.take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(read_err)?;
    }
    if meta.len() > max_bytes as u64 || bytes.len() > max_bytes {
        return Err(E::ProjectRulesTooLarge {
            path: p(),
            max_bytes,
        });
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| read_err(io::Error::new(ErrorKind::InvalidData, e)))
}

/// Walks strictly between `canonical_root` (exclusive) and `rel_path.parent()` (inclusive)
/// top-down, returning newly discovered `(rel_agents_path, text)` entries.
pub(crate) fn discover_ancestor_project_rules(
    canonical_root: &Path,
    rel_path: &Path,
    loaded_dirs: &mut HashSet<PathBuf>,
) -> Vec<(String, String)> {
    if !rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Vec::new();
    }
    let (mut found, mut rel, mut abs) = (Vec::new(), PathBuf::new(), canonical_root.to_path_buf());
    for comp in rel_path.parent().into_iter().flat_map(Path::components) {
        if let Component::Normal(part) = comp {
            rel.push(part);
            abs.push(part);
            if !fs::symlink_metadata(&abs).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                || !canonicalize_clean(&abs).is_ok_and(|c| c.starts_with(canonical_root))
            {
                break;
            }
            let agents = abs.join(ROOT_PROJECT_RULES_FILE);
            if !loaded_dirs.contains(&rel)
                && let Ok(Some(raw)) =
                    load_project_rules_file(&agents, MAX_SUBTREE_PROJECT_RULES_BYTES)
            {
                let key = format!(
                    "{}/{ROOT_PROJECT_RULES_FILE}",
                    rel.to_string_lossy().replace('\\', "/")
                );
                if let Ok(rules) = ProjectRules::new(&key, raw) {
                    loaded_dirs.insert(rel.clone());
                    found.push((key, rules.text().to_owned()));
                }
            }
        }
    }
    found
}

#[derive(Default)]
struct SubtreeRulesSessionState {
    loaded_dirs: HashSet<PathBuf>,
    rendered: String,
    bytes: usize,
}

/// Cache-safe hook discovering nested subtree `AGENTS.md` files on successful
/// `read_file`/`apply_patch` calls and injecting them into `ephemeral_blocks` per `SessionId`.
pub(crate) struct SubtreeProjectRulesHook {
    root: PathBuf,
    inner: Option<Arc<dyn RuntimeHookHandler>>,
    sessions: Mutex<HashMap<SessionId, SubtreeRulesSessionState>>,
}

impl SubtreeProjectRulesHook {
    pub(crate) fn new(root: PathBuf, inner: Option<Arc<dyn RuntimeHookHandler>>) -> Self {
        Self {
            root,
            inner,
            sessions: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, SubtreeRulesSessionState>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RuntimeHookHandler for SubtreeProjectRulesHook {
    fn subscriptions(&self) -> HookSubscriptions {
        let tools = ["read_file", "apply_patch"]
            .into_iter()
            .filter_map(|n| ToolName::new(n).ok())
            .collect();
        let mut subs = HookSubscriptions::none()
            .with_before_model_step(true)
            .with_after_tool_call(ToolHookFilter::Only(tools));
        if let Some(i) = &self.inner {
            subs.merge_with(&i.subscriptions());
        }
        subs
    }

    fn before_model_step<'a>(
        &'a self,
        ctx: BeforeModelStepContext,
        tok: CancellationToken,
    ) -> HookFuture<'a, BeforeModelDecision> {
        Box::pin(async move {
            let sid = ctx.session_id.clone();
            let mut dec = match &self.inner {
                Some(i) if i.subscriptions().matches_before_model_step() => {
                    i.before_model_step(ctx, tok).await?
                }
                _ => BeforeModelDecision::continue_normally(),
            };
            if let BeforeModelDecision::Continue {
                ephemeral_blocks: b,
                ..
            } = &mut dec
                && !b.iter().any(|x| x.tag() == TAG)
                && let Some(blk) = self
                    .lock()
                    .get(&sid)
                    .and_then(|s| PromptBlock::new(TAG, &s.rendered).ok())
            {
                b.push(blk);
            }
            Ok(dec)
        })
    }

    fn after_model_step<'a>(
        &'a self,
        ctx: AfterModelStepContext,
        tok: CancellationToken,
    ) -> HookFuture<'a, AfterModelDecision> {
        match &self.inner {
            Some(i) if i.subscriptions().matches_after_model_step() => i.after_model_step(ctx, tok),
            _ => Box::pin(async { Ok(AfterModelDecision::accept()) }),
        }
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallContext,
        tok: CancellationToken,
    ) -> HookFuture<'a, BeforeToolDecision> {
        match &self.inner {
            Some(i) if i.subscriptions().matches_before_tool_call(&ctx.tool_name) => {
                i.before_tool_call(ctx, tok)
            }
            _ => Box::pin(async { Ok(BeforeToolDecision::allow()) }),
        }
    }

    fn after_tool_call<'a>(
        &'a self,
        ctx: AfterToolCallContext,
        tok: CancellationToken,
    ) -> HookFuture<'a, AfterToolDecision> {
        Box::pin(async move {
            if tok.is_cancelled() {
                return Err(HookError::Cancelled);
            }
            let paths = extract_touched_paths(&ctx);
            let seen = (!paths.is_empty())
                .then(|| {
                    self.lock().get(&ctx.session_id).map_or_else(
                        || Some(HashSet::new()),
                        |s| (s.bytes < MAX_SESSION_SUBTREE_BYTES).then(|| s.loaded_dirs.clone()),
                    )
                })
                .flatten();
            if let Some(mut seen) = seen {
                let (root, cancel) = (self.root.clone(), tok.clone());
                let found = tokio::task::spawn_blocking(move || {
                    let Ok(croot) = canonicalize_clean(&root) else {
                        return Vec::new();
                    };
                    paths
                        .iter()
                        .take_while(|_| !cancel.is_cancelled())
                        .flat_map(|p| {
                            discover_ancestor_project_rules(&croot, Path::new(p), &mut seen)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                if tok.is_cancelled() {
                    return Err(HookError::Cancelled);
                }
                if !found.is_empty() {
                    let mut guard = self.lock();
                    let st = guard.entry(ctx.session_id.clone()).or_default();
                    for (key, text) in found {
                        let dir = Path::new(&key)
                            .parent()
                            .unwrap_or(Path::new(""))
                            .to_path_buf();
                        if st.bytes.saturating_add(text.len()) <= MAX_SESSION_SUBTREE_BYTES
                            && st.loaded_dirs.insert(dir)
                        {
                            st.bytes += text.len();
                            let body = text.trim_end_matches('\n');
                            let _ = writeln!(st.rendered, "project-rules-source:{key}\n{body}\n");
                        }
                    }
                }
            }
            match &self.inner {
                Some(i) if i.subscriptions().matches_after_tool_call(&ctx.tool_name) => {
                    i.after_tool_call(ctx, tok).await
                }
                _ => Ok(AfterToolDecision::continue_normally()),
            }
        })
    }
}

fn extract_touched_paths(ctx: &AfterToolCallContext) -> Vec<String> {
    let tool = ctx.tool_name.as_str();
    if ctx.status == ToolCallResultStatus::Succeeded
        && matches!(tool, "read_file" | "apply_patch")
        && let ToolOutput::Json { json } = &ctx.output
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(json)
    {
        return if tool == "read_file" {
            v["path"].as_str().map(str::to_owned).into_iter().collect()
        } else {
            v["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|c| [c["path"].as_str(), c["moved_to"].as_str()])
                .flatten()
                .map(str::to_owned)
                .collect()
        };
    }
    Vec::new()
}

/// Errors raised while loading the root project rules.
#[derive(Debug, Error)]
pub enum ProjectRulesLoadError {
    /// The root path or rules file could not be read.
    #[error("failed to read project rules at {path}: {source}")]
    ProjectRulesRead {
        /// Path involved in the failed read.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// The rules path was intentionally rejected as unsafe.
    #[error("project rules path is denied at {path}: {reason}")]
    ProjectRulesPathDenied {
        /// Path rejected by the loader.
        path: PathBuf,
        /// Stable rejection reason.
        reason: &'static str,
    },
    /// The rules path exists but is not a regular file.
    #[error("project rules path is not a regular file: {path}")]
    ProjectRulesNotRegularFile {
        /// Path that was not a regular file.
        path: PathBuf,
    },
    /// The rules file exceeds the bounded loader limit.
    #[error("project rules at {path} exceed the {max_bytes}-byte limit")]
    ProjectRulesTooLarge {
        /// Oversized rules path.
        path: PathBuf,
        /// Maximum accepted size.
        max_bytes: usize,
    },
    /// The rules content failed typed runtime validation.
    #[error("invalid project rules at {path}: {source}")]
    ProjectRulesInvalid {
        /// Invalid rules path.
        path: PathBuf,
        /// Runtime validation error.
        #[source]
        source: Box<ContextError>,
    },
}

#[cfg(unix)]
fn open_project_rules_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options.open(path)
}

#[cfg(not(unix))]
fn open_project_rules_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().read(true).open(path)
}

#[cfg(unix)]
fn is_symlink_open_error(source: &io::Error) -> bool {
    source.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_open_error(_: &io::Error) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_root_agents_as_project_rules() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("AGENTS.md"), "Use fixture rule.\n").expect("write rules");

        let rules = load_root_project_rules(temp.path())
            .expect("rules load")
            .expect("rules exist");

        assert_eq!(rules.source_path(), "AGENTS.md");
        assert_eq!(rules.text(), "Use fixture rule.\n");
    }

    #[test]
    fn loads_crlf_root_agents_as_normalized_project_rules() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("AGENTS.md"),
            "Use CRLF rule.\r\nSecond line.\r\n",
        )
        .expect("write CRLF rules");

        let rules = load_root_project_rules(temp.path())
            .expect("CRLF rules load")
            .expect("rules exist");

        assert_eq!(rules.text(), "Use CRLF rule.\nSecond line.\n");
    }

    fn expected_rules_path(root: &Path) -> PathBuf {
        merry_core::host_paths::canonicalize_clean(root)
            .expect("canonical root")
            .join("AGENTS.md")
    }

    #[test]
    fn bare_carriage_return_and_controls_are_sanitized_and_control_only_rejects() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = expected_rules_path(temp.path());
        std::fs::write(&path, "Use rule.\rSecond line.\x07\0").expect("write dirty rules");

        let rules = load_root_project_rules(temp.path())
            .expect("dirty rules sanitize")
            .expect("rules exist");
        assert_eq!(rules.text(), "Use rule.\nSecond line.");

        std::fs::write(&path, "\x07\0").expect("write control-only rules");
        let error = load_root_project_rules(temp.path()).expect_err("control-only rules reject");
        assert!(matches!(
            error,
            ProjectRulesLoadError::ProjectRulesInvalid { path: actual, .. } if actual == path
        ));
    }

    #[test]
    fn missing_root_agents_adds_no_project_rules() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            load_root_project_rules(temp.path()).expect("missing rules are allowed"),
            None
        );
    }

    #[test]
    fn blank_root_agents_is_a_path_aware_validation_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = expected_rules_path(temp.path());
        std::fs::write(&path, " \n\t").expect("write blank rules");

        let error = load_root_project_rules(temp.path()).expect_err("blank rules reject");

        assert!(matches!(
            error,
            ProjectRulesLoadError::ProjectRulesInvalid { path: actual, .. } if actual == path
        ));
    }

    #[test]
    fn directory_root_agents_is_not_a_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = expected_rules_path(temp.path());
        std::fs::create_dir(&path).expect("create directory at rules path");

        let error =
            load_root_project_rules(temp.path()).expect_err("directory cannot be read as rules");

        assert!(matches!(
            error,
            ProjectRulesLoadError::ProjectRulesNotRegularFile { path: actual } if actual == path
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_agents_is_path_denied() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).expect("create workspace");
        let secret_path = temp.path().join("secret.txt");
        std::fs::write(&secret_path, "outside workspace secret\n").expect("write secret");
        let path = workspace.join("AGENTS.md");
        std::os::unix::fs::symlink(&secret_path, &path).expect("symlink rules to secret");

        let error = load_root_project_rules(&workspace).expect_err("symlink must be denied");

        assert!(matches!(
            error,
            ProjectRulesLoadError::ProjectRulesPathDenied { path: actual, .. } if actual == path
        ));
    }

    #[test]
    fn oversized_root_agents_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = expected_rules_path(temp.path());
        std::fs::write(&path, vec![b'a'; MAX_ROOT_PROJECT_RULES_BYTES + 1])
            .expect("write oversized rules");

        let error = load_root_project_rules(temp.path()).expect_err("oversized rules reject");

        assert!(matches!(
            error,
            ProjectRulesLoadError::ProjectRulesTooLarge {
                path: actual,
                max_bytes: MAX_ROOT_PROJECT_RULES_BYTES,
            } if actual == path
        ));
    }

    #[test]
    fn exact_max_size_root_agents_loads() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("AGENTS.md");
        let expected = "a".repeat(MAX_ROOT_PROJECT_RULES_BYTES);
        std::fs::write(&path, &expected).expect("write max-sized rules");

        let rules = load_root_project_rules(temp.path())
            .expect("max-sized rules load")
            .expect("rules exist");

        assert_eq!(rules.text(), expected);
    }

    #[test]
    fn invalid_utf8_root_agents_preserves_invalid_data_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = expected_rules_path(temp.path());
        std::fs::write(&path, [0xff]).expect("write invalid UTF-8 rules");

        let error = load_root_project_rules(temp.path()).expect_err("invalid UTF-8 rejects");

        match error {
            ProjectRulesLoadError::ProjectRulesRead {
                path: actual,
                source,
            } => {
                assert_eq!(actual, path);
                assert_eq!(source.kind(), ErrorKind::InvalidData);
            }
            other => panic!("expected path-aware read error, got {other:?}"),
        }
    }

    #[test]
    fn discover_ancestor_project_rules_walks_top_down_and_skips_root_and_loaded_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = canonicalize_clean(temp.path()).expect("canonical root");
        fs::write(root.join("AGENTS.md"), "Root rule.\n").expect("root rules");
        fs::create_dir_all(root.join("web/src/components")).expect("dirs");
        fs::write(root.join("web/AGENTS.md"), "Web rule.\n").expect("web rules");
        fs::write(root.join("web/src/AGENTS.md"), "Src rule.\r\n").expect("src rules");

        let mut loaded = HashSet::new();
        assert!(
            discover_ancestor_project_rules(&root, Path::new("README.md"), &mut loaded).is_empty()
        );
        assert!(
            discover_ancestor_project_rules(&root, Path::new("AGENTS.md"), &mut loaded).is_empty()
        );

        let found = discover_ancestor_project_rules(
            &root,
            Path::new("web/src/components/button.ts"),
            &mut loaded,
        );
        assert_eq!(
            found,
            vec![
                ("web/AGENTS.md".to_owned(), "Web rule.\n".to_owned()),
                ("web/src/AGENTS.md".to_owned(), "Src rule.\n".to_owned()),
            ]
        );
        assert!(
            discover_ancestor_project_rules(&root, Path::new("web/src/other.ts"), &mut loaded)
                .is_empty()
        );
    }

    #[test]
    fn discover_ancestor_project_rules_rejects_traversal_absolute_oversized_and_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        fs::create_dir_all(workspace.join("big")).expect("big dir");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(
            workspace.join("big/AGENTS.md"),
            vec![b'a'; MAX_SUBTREE_PROJECT_RULES_BYTES + 1],
        )
        .expect("oversized rules");
        fs::write(outside.join("AGENTS.md"), "Outside secret.\n").expect("outside rules");
        let root = canonicalize_clean(&workspace).expect("canonical workspace");

        let mut loaded = HashSet::new();
        for bad in [
            "../outside/file.ts",
            "big/../../outside/file.ts",
            "/etc/passwd",
            "big/file.ts",
        ] {
            assert!(
                discover_ancestor_project_rules(&root, Path::new(bad), &mut loaded).is_empty(),
                "expected {bad} to discover nothing"
            );
        }

        #[cfg(unix)]
        {
            fs::create_dir_all(workspace.join("symfile")).expect("symfile dir");
            std::os::unix::fs::symlink(
                outside.join("AGENTS.md"),
                workspace.join("symfile/AGENTS.md"),
            )
            .expect("symlink file");
            std::os::unix::fs::symlink(&outside, workspace.join("symdir")).expect("symlink dir");
            assert!(
                discover_ancestor_project_rules(&root, Path::new("symfile/a.ts"), &mut loaded)
                    .is_empty()
            );
            assert!(
                discover_ancestor_project_rules(&root, Path::new("symdir/a.ts"), &mut loaded)
                    .is_empty()
            );
        }
    }

    fn make_after_ctx(
        sid: &SessionId,
        tool: &str,
        status: ToolCallResultStatus,
        output: ToolOutput,
    ) -> AfterToolCallContext {
        AfterToolCallContext {
            session_id: sid.clone(),
            model_turn: 1,
            call_id: merry_core::ToolCallId::new("c1").expect("cid"),
            tool_name: ToolName::new(tool).expect("tool"),
            arguments: merry_core::ToolCallArguments::new(serde_json::Map::new()),
            status,
            output,
            diagnostic: None,
            is_bridge_tool: false,
        }
    }

    #[test]
    fn extract_touched_paths_reads_read_file_and_apply_patch_envelopes() {
        let sid = SessionId::new("s1").expect("sid");
        let read_ok = make_after_ctx(
            &sid,
            "read_file",
            ToolCallResultStatus::Succeeded,
            ToolOutput::json(r#"{"ok":true,"tool":"read_file","path":"web/src/app.ts"}"#),
        );
        assert_eq!(extract_touched_paths(&read_ok), vec!["web/src/app.ts"]);

        let patch_ok = make_after_ctx(
            &sid,
            "apply_patch",
            ToolCallResultStatus::Succeeded,
            ToolOutput::json(
                r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"old/a.rs","moved_to":"moved/b.rs"},{"path":"web/c.ts"}]}"#,
            ),
        );
        assert_eq!(
            extract_touched_paths(&patch_ok),
            vec!["old/a.rs", "moved/b.rs", "web/c.ts"]
        );

        let failed = make_after_ctx(
            &sid,
            "read_file",
            ToolCallResultStatus::Failed,
            ToolOutput::json(r#"{"ok":false,"path":"web/src/app.ts"}"#),
        );
        assert!(extract_touched_paths(&failed).is_empty());

        let proc_ok = make_after_ctx(
            &sid,
            "run_process",
            ToolCallResultStatus::Succeeded,
            ToolOutput::json(r#"{"path":"web/src/app.ts"}"#),
        );
        assert!(extract_touched_paths(&proc_ok).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hook_enforces_session_byte_cap_and_cancellation() {
        let temp = tempfile::tempdir().expect("tempdir");
        for idx in 0..5 {
            let dir = temp.path().join(format!("d{idx}"));
            fs::create_dir_all(&dir).expect("dir");
            fs::write(dir.join("AGENTS.md"), "x".repeat(60 * 1024)).expect("rules");
        }
        let hook = SubtreeProjectRulesHook::new(temp.path().to_path_buf(), None);
        let sid = SessionId::new("cap-session").expect("sid");
        let make_after = |path: &str| {
            make_after_ctx(
                &sid,
                "read_file",
                ToolCallResultStatus::Succeeded,
                ToolOutput::json(format!(r#"{{"ok":true,"path":"{path}"}}"#)),
            )
        };
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            hook.after_tool_call(make_after("d0/a.rs"), cancelled).await,
            Err(HookError::Cancelled)
        );
        for idx in 0..5 {
            hook.after_tool_call(
                make_after(&format!("d{idx}/a.rs")),
                CancellationToken::new(),
            )
            .await
            .expect("after_tool_call succeeds");
        }
        let decision = hook
            .before_model_step(
                BeforeModelStepContext {
                    session_id: sid,
                    model_turn: 2,
                    max_model_turns: 8,
                    session_usage: None,
                    generation_config: merry_llm::GenerationConfig::default(),
                },
                CancellationToken::new(),
            )
            .await
            .expect("before_model_step succeeds");
        let BeforeModelDecision::Continue {
            ephemeral_blocks, ..
        } = decision
        else {
            panic!("expected Continue");
        };
        assert_eq!(ephemeral_blocks.len(), 1);
        let body = ephemeral_blocks[0].text();
        for idx in 0..4 {
            assert!(body.contains(&format!("d{idx}/AGENTS.md")));
        }
        assert!(!body.contains("d4/AGENTS.md"));
    }
}
