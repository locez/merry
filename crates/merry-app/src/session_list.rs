use crate::cli_error::{CliError, unexpected};
use merry::events::SessionId;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

#[cfg(unix)]
use std::{fs::File, os::unix::fs::OpenOptionsExt};

const META_FILE: &str = "meta.json";
const SESSION_JOURNAL_FILE: &str = "journal.jsonl";
const METADATA_TEMP_PREFIX: &str = ".meta.json.tmp-";
static METADATA_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum TuiSessionListError {
    #[error("session metadata IO error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("session metadata JSON error at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Persisted picker metadata stored in each session's `meta.json`.
///
/// Unknown fields are intentionally ignored during deserialization so sessions
/// written by newer Merry versions remain readable across upgrades/downgrades.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiSessionMetadata {
    pub session_id: SessionId,
    pub workspace_root: PathBuf,
    pub created_at_unix_ms: u128,
    pub last_active_at_unix_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// True when the user explicitly renamed this session, preventing automatic
    /// background topic generation from overwriting the custom title.
    #[serde(default, skip_serializing_if = "is_false")]
    pub topic_custom: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub headless: bool,
    /// Source session ID when this session was created via `/handoff` or Plan Approve & Handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_off_from: Option<SessionId>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl TuiSessionMetadata {
    pub fn new(session_id: SessionId, workspace_root: PathBuf, now_unix_ms: u128) -> Self {
        Self {
            session_id,
            workspace_root,
            created_at_unix_ms: now_unix_ms,
            last_active_at_unix_ms: now_unix_ms,
            topic: None,
            topic_custom: false,
            model: None,
            reasoning_effort: None,
            headless: false,
            handed_off_from: None,
        }
    }

    pub fn mark_active(&mut self, now_unix_ms: u128) {
        self.last_active_at_unix_ms = now_unix_ms;
    }

    pub fn set_topic_if_empty(&mut self, topic: Option<String>) {
        if self.topic.is_some() || self.topic_custom {
            return;
        }
        if let Some(topic) = topic.filter(|topic| !topic.is_empty()) {
            self.topic = Some(topic);
        }
    }

    /// Sets or clears an explicit user-chosen session title.
    ///
    /// A non-empty title marks `topic_custom = true` so background auto-topic
    /// generation preserves it; passing `None` or whitespace clears the title
    /// and re-enables automatic naming.
    pub fn set_custom_topic(&mut self, topic: Option<String>) {
        let cleaned = topic
            .as_deref()
            .map(compact_session_text)
            .filter(|value| !value.is_empty());
        match cleaned {
            Some(value) => {
                self.topic = Some(value);
                self.topic_custom = true;
            }
            None => {
                self.topic = None;
                self.topic_custom = false;
            }
        }
    }

    /// Applies an automatically generated topic unless the user has set a
    /// custom title.
    pub fn apply_auto_topic(&mut self, topic: String) {
        if self.topic_custom {
            return;
        }
        let cleaned = compact_session_text(&topic);
        if !cleaned.is_empty() {
            self.topic = Some(cleaned);
        }
    }
}

pub fn compact_session_text(text: &str) -> String {
    const MAX_CHARS: usize = 60;
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= MAX_CHARS {
        return compact;
    }
    let mut bounded = compact.chars().take(MAX_CHARS - 3).collect::<String>();
    bounded.push_str("...");
    bounded
}

#[derive(Debug, Clone)]
pub struct TuiSessionStore {
    sessions_dir: PathBuf,
}

impl TuiSessionStore {
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self { sessions_dir }
    }

    pub fn session_state_store(&self) -> merry::FileSessionStore {
        merry::FileSessionStore::new(&self.sessions_dir)
    }

    pub fn session_dir(&self, session_id: &SessionId) -> PathBuf {
        self.sessions_dir.join(session_id.as_str())
    }

    pub fn metadata_path(&self, session_id: &SessionId) -> PathBuf {
        self.session_dir(session_id).join(META_FILE)
    }

    pub fn read_metadata(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<TuiSessionMetadata>, TuiSessionListError> {
        let path = self.metadata_path(session_id);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|source| json_error(&path, source)),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(io_error(path, source)),
        }
    }

    pub fn write_metadata(&self, metadata: &TuiSessionMetadata) -> Result<(), TuiSessionListError> {
        let path = self.metadata_path(&metadata.session_id);
        let dir = path
            .parent()
            .expect("metadata path should always have a parent")
            .to_path_buf();
        fs::create_dir_all(&dir).map_err(|source| io_error(dir.clone(), source))?;
        let mut bytes =
            serde_json::to_vec_pretty(metadata).map_err(|source| json_error(&path, source))?;
        bytes.push(b'\n');
        let temp_path = path.with_file_name(format!(
            "{METADATA_TEMP_PREFIX}{}-{}",
            std::process::id(),
            METADATA_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options
                .open(&temp_path)
                .map_err(|source| io_error(temp_path.clone(), source))?;
            file.write_all(&bytes)
                .map_err(|source| io_error(temp_path.clone(), source))?;
            file.sync_all()
                .map_err(|source| io_error(temp_path.clone(), source))?;
            drop(file);
            fs::rename(&temp_path, &path).map_err(|source| io_error(path.clone(), source))?;
            #[cfg(unix)]
            File::open(&dir)
                .and_then(|directory| directory.sync_all())
                .map_err(|source| io_error(dir.clone(), source))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp_path);
        }
        result
    }

    /// Atomically updates the custom topic in `meta.json` for an existing
    /// session and returns the persisted metadata.
    pub fn rename_session(
        &self,
        session_id: &SessionId,
        topic: Option<String>,
    ) -> Result<TuiSessionMetadata, TuiSessionListError> {
        let Some(mut metadata) = self.read_metadata(session_id)? else {
            return Err(io_error(
                self.metadata_path(session_id),
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("session metadata not found for {}", session_id.as_str()),
                ),
            ));
        };
        metadata.set_custom_topic(topic);
        self.write_metadata(&metadata)?;
        Ok(metadata)
    }

    /// Lists all persisted sessions across every workspace, ordered by most
    /// recently active first.
    pub fn all_sessions(&self) -> Result<Vec<TuiSessionMetadata>, TuiSessionListError> {
        let mut sessions = Vec::new();
        let entries = match fs::read_dir(&self.sessions_dir) {
            Ok(entries) => entries,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(sessions),
            Err(source) => return Err(io_error(self.sessions_dir.clone(), source)),
        };

        for entry in entries {
            let entry = entry.map_err(|source| io_error(self.sessions_dir.clone(), source))?;
            if !entry.path().join(SESSION_JOURNAL_FILE).is_file() {
                continue;
            }
            let meta_path = entry.path().join(META_FILE);
            let bytes = match fs::read(&meta_path) {
                Ok(bytes) => bytes,
                Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    tracing::warn!(
                        path = %meta_path.display(),
                        error = %source,
                        "skipping unreadable session metadata"
                    );
                    continue;
                }
            };
            let metadata = match serde_json::from_slice::<TuiSessionMetadata>(&bytes) {
                Ok(metadata) => metadata,
                Err(source) => {
                    tracing::warn!(
                        path = %meta_path.display(),
                        error = %source,
                        "skipping invalid session metadata"
                    );
                    continue;
                }
            };
            sessions.push(metadata);
        }

        sessions.sort_by(|left, right| {
            right
                .last_active_at_unix_ms
                .cmp(&left.last_active_at_unix_ms)
                .then_with(|| right.created_at_unix_ms.cmp(&left.created_at_unix_ms))
                .then_with(|| left.session_id.as_str().cmp(right.session_id.as_str()))
        });
        Ok(sessions)
    }

    pub fn sessions_for_workspace(
        &self,
        workspace_root: &Path,
    ) -> Result<Vec<TuiSessionMetadata>, TuiSessionListError> {
        Ok(self
            .all_sessions()?
            .into_iter()
            .filter(|metadata| metadata.workspace_root == workspace_root)
            .collect())
    }

    /// Reads `meta.json` for `session_id` on Tokio's blocking pool.
    pub async fn read_metadata_async(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<TuiSessionMetadata>, CliError> {
        let store = self.clone();
        let session_id = session_id.clone();
        tokio::task::spawn_blocking(move || store.read_metadata(&session_id))
            .await
            .map_err(unexpected)?
            .map_err(unexpected)
    }

    /// Atomically writes `meta.json` on Tokio's blocking pool and refreshes the
    /// session search index labels for its topic.
    pub async fn write_metadata_and_index_async(
        &self,
        metadata: &TuiSessionMetadata,
    ) -> Result<(), CliError> {
        let store = self.clone();
        let recorded = metadata.clone();
        let session_id = metadata.session_id.clone();
        let topic = metadata.topic.clone();
        tokio::task::spawn_blocking(move || store.write_metadata(&recorded))
            .await
            .map_err(unexpected)?
            .map_err(unexpected)?;
        self.session_state_store()
            .update_session_search_labels(&session_id, topic.as_deref())
            .await;
        Ok(())
    }
}

pub fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn io_error(path: PathBuf, source: io::Error) -> TuiSessionListError {
    TuiSessionListError::Io { path, source }
}

fn json_error(path: &Path, source: serde_json::Error) -> TuiSessionListError {
    TuiSessionListError::Json {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_id(value: &str) -> SessionId {
        SessionId::new(value).expect("valid session id")
    }

    fn write_state_placeholder(store: &TuiSessionStore, session_id: &SessionId) {
        let path = store
            .session_state_store()
            .sessions_dir()
            .join(session_id.as_str())
            .join(SESSION_JOURNAL_FILE);
        fs::create_dir_all(path.parent().expect("state parent")).expect("state parent exists");
        fs::write(path, "{}").expect("state placeholder writes");
    }

    #[test]
    fn session_store_lists_current_workspace_sessions_by_last_active_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let workspace = PathBuf::from("/repo");
        let other_workspace = PathBuf::from("/other");
        let old_session = session_id("old-session");
        write_state_placeholder(&store, &old_session);
        store
            .write_metadata(&TuiSessionMetadata::new(old_session, workspace.clone(), 10))
            .expect("old metadata writes");
        let other_session = session_id("other-workspace");
        write_state_placeholder(&store, &other_session);
        store
            .write_metadata(&TuiSessionMetadata::new(other_session, other_workspace, 50))
            .expect("other metadata writes");
        let recent_session = session_id("recent-session");
        write_state_placeholder(&store, &recent_session);
        let mut recent = TuiSessionMetadata::new(recent_session, workspace.clone(), 20);
        recent.mark_active(80);
        store
            .write_metadata(&recent)
            .expect("recent metadata writes");

        let sessions = store
            .sessions_for_workspace(&workspace)
            .expect("sessions list");

        assert_eq!(
            sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["recent-session", "old-session"]
        );
    }

    #[test]
    fn session_store_skips_metadata_without_any_durable_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let workspace = PathBuf::from("/repo");
        store
            .write_metadata(&TuiSessionMetadata::new(
                session_id("orphan-session"),
                workspace.clone(),
                10,
            ))
            .expect("orphan metadata writes");

        let sessions = store
            .sessions_for_workspace(&workspace)
            .expect("sessions list");

        assert!(sessions.is_empty());
    }

    #[test]
    fn session_store_lists_plan_only_savepoints() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let workspace = PathBuf::from("/repo");
        let session_id = session_id("plan-only-session");
        write_state_placeholder(&store, &session_id);
        store
            .write_metadata(&TuiSessionMetadata::new(
                session_id.clone(),
                workspace.clone(),
                10,
            ))
            .expect("plan-only metadata writes");

        let sessions = store
            .sessions_for_workspace(&workspace)
            .expect("sessions list");

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, session_id);
    }

    #[test]
    fn session_store_atomically_replaces_metadata_without_temp_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let session_id = session_id("replace-metadata");
        write_state_placeholder(&store, &session_id);
        let mut metadata = TuiSessionMetadata::new(session_id.clone(), "/repo".into(), 10);
        store
            .write_metadata(&metadata)
            .expect("initial metadata writes");
        metadata.topic = Some("updated topic".to_owned());
        metadata.mark_active(20);
        store
            .write_metadata(&metadata)
            .expect("metadata replacement writes");

        let path = store.metadata_path(&session_id);
        let loaded = serde_json::from_slice::<TuiSessionMetadata>(
            &fs::read(&path).expect("metadata reads after replacement"),
        )
        .expect("replacement remains valid JSON");
        assert_eq!(loaded, metadata);
        assert!(
            fs::read_dir(path.parent().expect("metadata parent"))
                .expect("metadata directory reads")
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(METADATA_TEMP_PREFIX))
        );
    }

    #[test]
    fn rename_session_persists_custom_topic_and_blocks_auto_topic_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let id = session_id("renamed-session");
        write_state_placeholder(&store, &id);
        store
            .write_metadata(&TuiSessionMetadata::new(id.clone(), "/repo".into(), 10))
            .unwrap();

        let renamed = store
            .rename_session(&id, Some("  My   Custom\nTitle ".into()))
            .unwrap();
        assert_eq!(
            (renamed.topic.as_deref(), renamed.topic_custom),
            (Some("My Custom Title"), true)
        );

        let mut loaded = store.read_metadata(&id).unwrap().unwrap();
        loaded.apply_auto_topic("Auto generated title".into());
        assert_eq!(loaded.topic.as_deref(), Some("My Custom Title"));

        let mut reset = store.rename_session(&id, Some("   ".into())).unwrap();
        assert_eq!((reset.topic.as_deref(), reset.topic_custom), (None, false));
        reset.apply_auto_topic("Auto generated title".into());
        assert_eq!(reset.topic.as_deref(), Some("Auto generated title"));
    }

    #[test]
    fn legacy_and_future_metadata_parse_and_all_sessions_skips_corrupt_entries() {
        let legacy: TuiSessionMetadata = serde_json::from_str(
            r#"{"session_id":"legacy-meta","workspace_root":"/repo-a","created_at_unix_ms":10,"last_active_at_unix_ms":20,"topic":"Old title","model":"gpt-test","reasoning_effort":"medium","headless":false}"#,
        )
        .unwrap();
        assert_eq!(
            (legacy.topic.as_deref(), legacy.topic_custom),
            (Some("Old title"), false)
        );

        let temp = tempfile::tempdir().unwrap();
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        for (raw, dir, ts) in [("ws-a", "/repo-a", 10), ("ws-b", "/repo-b", 50)] {
            let id = session_id(raw);
            write_state_placeholder(&store, &id);
            store
                .write_metadata(&TuiSessionMetadata::new(id, dir.into(), ts))
                .unwrap();
        }
        let future_id = session_id("future-meta");
        write_state_placeholder(&store, &future_id);
        fs::write(
            store.metadata_path(&future_id),
            r#"{"session_id":"future-meta","workspace_root":"/repo-future","created_at_unix_ms":100,"last_active_at_unix_ms":200,"topic":"Forward compatible","topic_custom":true,"model":"gpt-test","reasoning_effort":null,"headless":false,"future_flag":true,"future_object":{"nested":[1,2,3]}}"#,
        )
        .unwrap();
        let corrupt_id = session_id("corrupt-meta");
        write_state_placeholder(&store, &corrupt_id);
        fs::write(store.metadata_path(&corrupt_id), "{ not valid json").unwrap();

        let loaded = store.read_metadata(&future_id).unwrap().unwrap();
        assert_eq!(
            (loaded.topic.as_deref(), loaded.topic_custom),
            (Some("Forward compatible"), true)
        );
        let ids: Vec<_> = store
            .all_sessions()
            .unwrap()
            .into_iter()
            .map(|m| m.session_id.as_str().to_owned())
            .collect();
        assert_eq!(ids, vec!["future-meta", "ws-b", "ws-a"]);
    }

    #[test]
    fn handed_off_from_round_trips_omits_none_and_deserializes_legacy_json() {
        let legacy: TuiSessionMetadata = serde_json::from_str(
            r#"{"session_id":"legacy-handoff","workspace_root":"/repo","created_at_unix_ms":10,"last_active_at_unix_ms":20,"model":null,"reasoning_effort":null,"headless":false}"#,
        )
        .expect("legacy metadata without handed_off_from deserializes");
        assert_eq!(legacy.handed_off_from, None);
        let serialized_none = serde_json::to_value(&legacy).expect("none serializes");
        assert!(
            serialized_none.get("handed_off_from").is_none(),
            "handed_off_from: None must be omitted: {serialized_none}"
        );

        let mut handed = TuiSessionMetadata::new(session_id("child-ses"), "/repo".into(), 30);
        handed.handed_off_from = Some(session_id("parent-ses"));
        let serialized_some = serde_json::to_value(&handed).expect("some serializes");
        assert_eq!(serialized_some["handed_off_from"], "parent-ses");
        let decoded: TuiSessionMetadata =
            serde_json::from_value(serialized_some).expect("round-trips");
        assert_eq!(decoded.handed_off_from, Some(session_id("parent-ses")));
    }
}
