//! Rebuildable full-text index beside session directories.
//!
//! The index is not resume state. A corrupt or outdated database is deleted
//! and rebuilt from `journal.jsonl` plus optional `meta.json` labels. Transient
//! lock contention (`SQLITE_BUSY` / `SQLITE_LOCKED`) never deletes the database.

use super::{FileSessionStore, JOURNAL_FILE_NAME};
use merry_core::SessionId;
use rusqlite::{
    Connection, Error as SqliteError, ErrorCode as Ec, OpenFlags, TransactionBehavior, params,
};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use thiserror::Error;

const INDEX_FILE_NAME: &str = "session_search.sqlite";
const SCHEMA_VERSION: i64 = 3;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
static TEMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(0);
const SCHEMA: &str = "
CREATE TABLE session_search (
    session_id TEXT PRIMARY KEY,
    topic TEXT NOT NULL DEFAULT '',
    user_text TEXT NOT NULL DEFAULT ''
);
CREATE VIRTUAL TABLE session_fts USING fts5(
    topic,
    user_text,
    content='session_search',
    content_rowid='rowid'
);
CREATE TRIGGER session_search_ai AFTER INSERT ON session_search BEGIN
    INSERT INTO session_fts(rowid, topic, user_text)
    VALUES (new.rowid, new.topic, new.user_text);
END;
CREATE TRIGGER session_search_ad AFTER DELETE ON session_search BEGIN
    INSERT INTO session_fts(session_fts, rowid, topic, user_text)
    VALUES ('delete', old.rowid, old.topic, old.user_text);
END;
CREATE TRIGGER session_search_au AFTER UPDATE ON session_search BEGIN
    INSERT INTO session_fts(session_fts, rowid, topic, user_text)
    VALUES ('delete', old.rowid, old.topic, old.user_text);
    INSERT INTO session_fts(rowid, topic, user_text)
    VALUES (new.rowid, new.topic, new.user_text);
END;
";

#[derive(Debug, Error)]
enum SearchIndexError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("blocking task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl SearchIndexError {
    fn is_corruption(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(SqliteError::SqliteFailure(e, _))
                if matches!(e.code, Ec::DatabaseCorrupt | Ec::NotADatabase)
        )
    }

    fn is_stale_open_race(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(SqliteError::SqliteFailure(e, _))
                if matches!(e.code, Ec::CannotOpen | Ec::ReadOnly | Ec::SystemIoFailure)
        )
    }
}

#[derive(Debug, Clone)]
pub(super) struct SessionSearchUpdate {
    pub(super) sessions_dir: PathBuf,
    pub(super) session_id: SessionId,
    pub(super) user_text: String,
}

#[derive(Debug, Deserialize)]
struct MetaLabels {
    #[serde(default)]
    topic: Option<String>,
}

impl FileSessionStore {
    fn search_index_path(&self) -> PathBuf {
        self.sessions_dir.join(INDEX_FILE_NAME)
    }

    /// Returns session ids whose topic or user text matches `query`.
    ///
    /// An empty or unusable query returns no rows. Index failures are logged
    /// and also return no rows; they do not affect resume.
    pub async fn search_session_ids(&self, query: &str) -> Vec<SessionId> {
        if !self.search_index_enabled {
            return Vec::new();
        }
        let Some(fts_query) = fts_query(query) else {
            return Vec::new();
        };
        let path = self.search_index_path();
        let sessions_dir = self.sessions_dir.clone();
        let result = tokio::task::spawn_blocking(move || {
            with_recoverable_index(&path, &sessions_dir, |connection| {
                search_ids(connection, &fts_query)
            })
        })
        .await;
        match flatten_join(result) {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(error = %error, "session search failed");
                Vec::new()
            }
        }
    }

    /// Updates list labels without replacing indexed user text.
    pub async fn update_session_search_labels(&self, session_id: &SessionId, topic: Option<&str>) {
        if !self.search_index_enabled {
            return;
        }
        let path = self.search_index_path();
        let sessions_dir = self.sessions_dir.clone();
        let session_id = session_id.as_str().to_owned();
        let topic = indexable_text(topic.unwrap_or(""));
        let result = tokio::task::spawn_blocking(move || {
            with_recoverable_index(&path, &sessions_dir, |connection| {
                connection.execute(
                    "INSERT INTO session_search (session_id, topic, user_text)
                     VALUES (?1, ?2, '')
                     ON CONFLICT(session_id) DO UPDATE SET
                        topic = excluded.topic",
                    params![session_id, topic],
                )?;
                Ok(())
            })
        })
        .await;
        if let Err(error) = flatten_join(result) {
            tracing::warn!(error = %error, "session search label update failed");
        }
    }

    /// Removes a deleted session from the search index when the index exists.
    pub async fn delete_session_search_entry(&self, session_id: &SessionId) {
        if !self.search_index_enabled {
            return;
        }
        let path = self.search_index_path();
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return;
        }
        let sessions_dir = self.sessions_dir.clone();
        let session_id = session_id.as_str().to_owned();
        let result = tokio::task::spawn_blocking(move || {
            with_recoverable_index(&path, &sessions_dir, |connection| {
                connection.execute(
                    "DELETE FROM session_search WHERE session_id = ?1",
                    params![session_id],
                )?;
                Ok(())
            })
        })
        .await;
        if let Err(error) = flatten_join(result) {
            tracing::warn!(error = %error, "session search entry deletion failed");
        }
    }
}

pub(super) async fn upsert_user_text(update: SessionSearchUpdate) {
    let path = update.sessions_dir.join(INDEX_FILE_NAME);
    let user_text = indexable_text(&update.user_text);
    let result = tokio::task::spawn_blocking(move || {
        with_recoverable_index(&path, &update.sessions_dir, |connection| {
            connection.execute(
                "INSERT INTO session_search (session_id, topic, user_text)
                 VALUES (?1, '', ?2)
                 ON CONFLICT(session_id) DO UPDATE SET user_text = excluded.user_text",
                params![update.session_id.as_str(), user_text],
            )?;
            Ok(())
        })
    })
    .await;
    if let Err(error) = flatten_join(result) {
        tracing::warn!(error = %error, "session search index update failed");
    }
}

fn flatten_join<T>(
    result: Result<Result<T, SearchIndexError>, tokio::task::JoinError>,
) -> Result<T, SearchIndexError> {
    match result {
        Ok(inner) => inner,
        Err(error) => Err(SearchIndexError::Join(error)),
    }
}

/// Runs `op` against the search index, rebuilding once if SQLite reports
/// genuine database corruption. Transient errors (such as `SQLITE_BUSY`) are
/// returned directly without deleting the database.
fn with_recoverable_index<T>(
    path: &Path,
    sessions_dir: &Path,
    mut op: impl FnMut(&mut Connection) -> Result<T, SearchIndexError>,
) -> Result<T, SearchIndexError> {
    let (err, from_op) = match open_or_create_index(path, sessions_dir) {
        Ok(mut conn) => match op(&mut conn) {
            Ok(val) => return Ok(val),
            Err(err) => (err, true),
        },
        Err(err) => (err, false),
    };
    let corrupt = err.is_corruption();
    if !corrupt && !(from_op && err.is_stale_open_race()) {
        return Err(err);
    }
    if corrupt {
        tracing::warn!(path = %path.display(), error = %err, "recovering corrupt session search index");
    }
    op(&mut reset_and_rebuild_index(path, sessions_dir, corrupt)?)
}

fn search_ids(
    connection: &mut Connection,
    fts_query: &str,
) -> Result<Vec<SessionId>, SearchIndexError> {
    let mut statement = connection.prepare(
        "SELECT session_search.session_id
         FROM session_fts
         JOIN session_search ON session_search.rowid = session_fts.rowid
         WHERE session_fts MATCH ?1
         ORDER BY rank",
    )?;
    let rows = statement.query_map(params![fts_query], |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        let session_id = row?;
        if let Ok(session_id) = SessionId::new(&session_id) {
            ids.push(session_id);
        }
    }
    Ok(ids)
}

struct IndexRebuildLock(std::fs::File);

impl IndexRebuildLock {
    fn acquire(index_path: &Path) -> Result<Self, SearchIndexError> {
        if let Some(p) = index_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(p)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(append_suffix(index_path, ".lock"))?;
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for IndexRebuildLock {
    fn drop(&mut self) {
        if let Err(err) = self.0.unlock() {
            tracing::warn!(error = %err, "failed to unlock session search index");
        }
    }
}

fn open_existing(path: &Path) -> Result<Option<Connection>, SearchIndexError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        Err(SqliteError::SqliteFailure(e, _)) if e.code == Ec::CannotOpen => return Ok(None),
        Err(err) => return Err(SearchIndexError::Sqlite(err)),
    };
    configure(&conn, false)?;
    Ok(Some(conn))
}

fn open_or_create_index(path: &Path, sessions_dir: &Path) -> Result<Connection, SearchIndexError> {
    match open_existing(path).and_then(|opt| match opt {
        Some(c) if schema_version(&c)? == SCHEMA_VERSION => {
            c.pragma_update(None, "journal_mode", "WAL")?;
            Ok(Some(c))
        }
        _ => Ok(None),
    }) {
        Ok(Some(conn)) => Ok(conn),
        Ok(None) => reset_and_rebuild_index(path, sessions_dir, false),
        Err(err) if err.is_stale_open_race() => reset_and_rebuild_index(path, sessions_dir, false),
        Err(err) => Err(err),
    }
}

fn is_index_healthy(conn: &Connection) -> Result<bool, SearchIndexError> {
    let check: Result<bool, SqliteError> = (|| {
        if conn.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))? != "ok" {
            return Ok(false);
        }
        let fts = "INSERT INTO session_fts(session_fts) VALUES('integrity-check')";
        conn.execute(fts, [])?;
        Ok(true)
    })();
    match check {
        Ok(ok) => Ok(ok),
        Err(SqliteError::SqliteFailure(e, _) | SqliteError::SqlInputError { error: e, .. })
            if matches!(e.code, Ec::DatabaseCorrupt | Ec::NotADatabase | Ec::Unknown) =>
        {
            Ok(false)
        }
        Err(err) => Err(SearchIndexError::Sqlite(err)),
    }
}

fn reset_and_rebuild_index(
    path: &Path,
    sessions_dir: &Path,
    corrupt: bool,
) -> Result<Connection, SearchIndexError> {
    let _lock = IndexRebuildLock::acquire(path)?;
    if let Some(mut conn) = open_existing(path)? {
        let reused = (|| -> Result<bool, SearchIndexError> {
            let v = schema_version(&conn)?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            if v == SCHEMA_VERSION && (!corrupt || is_index_healthy(&conn)?) {
                return Ok(true);
            }
            rebuild(&mut conn, sessions_dir, true)?;
            Ok(!corrupt || is_index_healthy(&conn)?)
        })();
        match reused {
            Ok(true) => return Ok(conn),
            Ok(false) => {}
            Err(err) if err.is_corruption() => {}
            Err(err) => return Err(err),
        }
        let _ = conn.pragma_update(None, "journal_mode", "DELETE");
        drop(conn);
    }
    let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = append_suffix(path, &format!(".tmp-{}-{seq}", std::process::id()));
    let res = (|| {
        let mut conn = Connection::open(&temp)?;
        configure(&conn, false)?;
        rebuild(&mut conn, sessions_dir, false)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        drop(conn);
        remove_index_files(path)?;
        retry_win(|| std::fs::rename(&temp, path))?;
        let conn = Connection::open(path)?;
        configure(&conn, true).map(|()| conn)
    })();
    if res.is_err() {
        let _ = remove_index_files(&temp);
    }
    res
}

fn schema_version(connection: &Connection) -> Result<i64, SearchIndexError> {
    Ok(connection.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn configure(connection: &Connection, enable_wal: bool) -> Result<(), SearchIndexError> {
    // Use `PRAGMA busy_timeout` instead of `Connection::busy_timeout`:
    // rusqlite 0.43+ calls `sqlite3_set_clientdata` (SQLite 3.44+) inside
    // `busy_timeout`, which is missing from Apple's system `libsqlite3` on
    // macOS and iOS when `bundled-sqlite` is disabled.
    let timeout_ms = i64::try_from(BUSY_TIMEOUT.as_millis()).unwrap_or(i64::MAX);
    connection.pragma_update(None, "busy_timeout", timeout_ms)?;
    if enable_wal {
        connection.pragma_update(None, "journal_mode", "WAL")?;
    }
    Ok(())
}

fn rebuild(
    conn: &mut Connection,
    sessions_dir: &Path,
    drop_existing: bool,
) -> Result<(), SearchIndexError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if drop_existing {
        tx.execute_batch("DROP TABLE IF EXISTS session_fts; DROP TABLE IF EXISTS session_search;")?;
    }
    tx.execute_batch(SCHEMA)?;
    let entries = match std::fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            return Ok(());
        }
        Err(error) => return Err(SearchIndexError::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(session_id) = SessionId::new(&name) else {
            continue;
        };
        let directory = entry.path();
        let journal_path = directory.join(JOURNAL_FILE_NAME);
        if !journal_path.is_file() {
            continue;
        }
        let bytes = match std::fs::read(&journal_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(
                    path = %journal_path.display(),
                    error = %error,
                    "session search skipped a journal"
                );
                continue;
            }
        };
        let snapshot = match crate::session::extract_search_snapshot(&bytes) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    path = %journal_path.display(),
                    error = %error,
                    "session search skipped a journal"
                );
                continue;
            }
        };
        let topic = meta_topic(&directory.join("meta.json"))
            .or(snapshot.topic)
            .unwrap_or_default();
        tx.execute(
            "INSERT INTO session_search (session_id, topic, user_text)
             VALUES (?1, ?2, ?3)",
            params![
                session_id.as_str(),
                indexable_text(&topic),
                indexable_text(&snapshot.user_text)
            ],
        )?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn meta_topic(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<MetaLabels>(&bytes)
        .ok()
        .and_then(|labels| labels.topic)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn retry_win<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    if cfg!(windows) {
        for _ in 0..24 {
            match op() {
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                res => return res,
            }
        }
    }
    op()
}

fn remove_index_files(path: &Path) -> Result<(), std::io::Error> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        if let Err(e) = retry_win(|| std::fs::remove_file(append_suffix(path, suffix)))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    Ok(())
}

/// Inserts spaces around CJK characters so FTS5's `unicode61` tokenizer indexes
/// each ideograph at its position while keeping Latin/ASCII runs intact.
fn indexable_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_cjk = false;
    for ch in raw.chars() {
        let cjk = is_cjk(ch);
        if (cjk || prev_cjk) && !out.is_empty() && !out.ends_with(' ') && !ch.is_whitespace() {
            out.push(' ');
        }
        out.push(ch);
        prev_cjk = cjk;
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF // Hiragana & Katakana
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF // CJK Extension B
    )
}

/// Builds an FTS5 query matching all non-punctuation runs in `raw`.
///
/// Adjacent CJK runs become exact FTS5 phrase matches (e.g. `落盘` -> `"落 盘"`),
/// while Latin/numeric tokens stay single-token matches.
fn fts_query(raw: &str) -> Option<String> {
    let mut clauses = Vec::new();
    for segment in raw.split(|ch: char| !ch.is_alphanumeric()) {
        if segment.is_empty() {
            continue;
        }
        let mut current_ascii = String::new();
        let mut current_cjk = Vec::new();
        for ch in segment.chars() {
            if is_cjk(ch) {
                if !current_ascii.is_empty() {
                    clauses.push(format!("\"{}\"", current_ascii.replace('"', "")));
                    current_ascii.clear();
                }
                current_cjk.push(ch.to_string());
            } else {
                if !current_cjk.is_empty() {
                    clauses.push(format!("\"{}\"", current_cjk.join(" ")));
                    current_cjk.clear();
                }
                if ch != '"' {
                    current_ascii.push(ch);
                }
            }
        }
        if !current_ascii.is_empty() {
            clauses.push(format!("\"{current_ascii}\""));
        }
        if !current_cjk.is_empty() {
            clauses.push(format!("\"{}\"", current_cjk.join(" ")));
        }
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" AND "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionState;
    use std::sync::Barrier;

    async fn save_user_turn(store: &FileSessionStore, id: &SessionId, text: &str) {
        let mut s = SessionState::new(id.clone());
        let t = s.begin_model_turn().unwrap();
        s.record_user_message_body(t, text).unwrap();
        s.close_model_response(t, false).unwrap();
        s.save_to(store).await.unwrap();
    }

    async fn seed_store(tok: &str) -> (tempfile::TempDir, FileSessionStore, Vec<SessionId>) {
        let temp = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(temp.path());
        let mut ids = Vec::new();
        for name in ["s-a", "s-b", "s-c"] {
            let id = SessionId::new(name).unwrap();
            save_user_turn(&store, &id, &format!("{tok} {name} 落盘")).await;
            ids.push(id);
        }
        (temp, store, ids)
    }

    fn assert_concurrent_searches(store: &FileSessionStore, query: &str, expected: &[SessionId]) {
        let (path, dir) = (store.search_index_path(), store.sessions_dir());
        let (fts, barrier) = (fts_query(query).unwrap(), Barrier::new(8));
        std::thread::scope(|s| {
            let jobs: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        let mut ids =
                            with_recoverable_index(&path, dir, |c| search_ids(c, &fts)).unwrap();
                        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                        ids
                    })
                })
                .collect();
            jobs.into_iter()
                .for_each(|j| assert_eq!(j.join().unwrap(), expected));
        });
        assert!(append_suffix(&path, ".lock").is_file());
        for e in std::fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name();
            assert!(!name.to_string_lossy().contains(".tmp-"));
        }
    }

    async fn assert_skips_rebuild(store: &FileSessionStore, id: &SessionId, corrupt: bool) {
        store.update_session_search_labels(id, Some("marker")).await;
        let path = store.search_index_path();
        let conn = reset_and_rebuild_index(&path, store.sessions_dir(), corrupt).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
        drop(conn);
        assert_eq!(store.search_session_ids("marker").await, vec![id.clone()]);
    }

    #[tokio::test]
    async fn search_index_finds_english_and_cjk_and_rebuilds_topic_from_journal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = FileSessionStore::new(temp.path());
        let session_id = SessionId::new("search-session").expect("valid session id");
        let mut session = SessionState::new(session_id.clone());
        let turn_id = session.begin_model_turn().expect("turn begins");
        session
            .record_user_message_body(turn_id, "alpha unique-token 优化落盘策略")
            .expect("user message records");
        session
            .close_model_response(turn_id, false)
            .expect("turn closes");
        session.set_generated_topic("topic-token 日志优化".to_owned());
        session.save_to(&store).await.expect("session saves");
        store
            .update_session_search_labels(&session_id, Some("topic-token 日志优化"))
            .await;

        assert_eq!(
            store.search_session_ids("unique-token").await,
            vec![session_id.clone()]
        );
        assert_eq!(
            store.search_session_ids("落盘").await,
            vec![session_id.clone()]
        );
        assert_eq!(
            store.search_session_ids("topic-token").await,
            vec![session_id.clone()]
        );
        assert_eq!(
            store.search_session_ids("日志优化").await,
            vec![session_id.clone()]
        );
        assert!(store.search_session_ids("策略优化").await.is_empty());
        assert!(store.search_session_ids("missing-token").await.is_empty());

        remove_index_files(&temp.path().join(INDEX_FILE_NAME)).expect("index files remove");

        // Rebuilding without meta.json still recovers both user text and journal topic.
        assert_eq!(
            store.search_session_ids("unique-token").await,
            vec![session_id.clone()]
        );
        assert_eq!(
            store.search_session_ids("落盘").await,
            vec![session_id.clone()]
        );
        assert_eq!(
            store.search_session_ids("topic-token").await,
            vec![session_id]
        );
    }

    #[tokio::test]
    async fn search_index_recovers_from_corrupt_sqlite_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = FileSessionStore::new(temp.path());
        let session_id = SessionId::new("corrupt-search-session").expect("valid session id");
        save_user_turn(&store, &session_id, "recover-me").await;

        std::fs::write(temp.path().join(INDEX_FILE_NAME), b"not a sqlite database")
            .expect("corrupt index writes");

        assert_eq!(
            store.search_session_ids("recover-me").await,
            vec![session_id]
        );
    }

    #[tokio::test]
    async fn concurrent_cold_start_builds_index_without_race() {
        let (_temp, store, expected) = seed_store("cold-shared").await;
        let index_path = store.search_index_path();
        let _ = std::fs::remove_file(append_suffix(&index_path, ".lock"));
        for _ in 0..3 {
            remove_index_files(&index_path).unwrap();
            assert_concurrent_searches(&store, "cold-shared", &expected);
        }
        let c = Connection::open(&index_path).unwrap();
        c.pragma_update(None, "user_version", 0).unwrap();
        drop(c);
        assert_concurrent_searches(&store, "cold-shared", &expected);
        assert_skips_rebuild(&store, &expected[0], false).await;
    }

    #[tokio::test]
    async fn concurrent_corruption_rebuild_recovers_and_skips_redundant_rebuilds() {
        let (_temp, store, expected) = seed_store("corrupt-shared").await;
        let index_path = store.search_index_path();
        for _ in 0..3 {
            std::fs::write(&index_path, b"not a sqlite database").unwrap();
            assert_concurrent_searches(&store, "corrupt-shared", &expected);
        }
        {
            let mut conn = Connection::open(&index_path).unwrap();
            let sql = "UPDATE session_fts_data SET block = X'ffffffffffffffff' WHERE id = 10";
            assert_eq!(conn.execute(sql, []).unwrap(), 1);
            assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
            assert!(!is_index_healthy(&conn).unwrap());
            let q = fts_query("corrupt-shared").unwrap();
            assert!(search_ids(&mut conn, &q).unwrap_err().is_corruption());
        }
        assert_concurrent_searches(&store, "corrupt-shared", &expected);
        assert_skips_rebuild(&store, &expected[0], true).await;
    }

    #[tokio::test]
    async fn subagents_store_disables_fts_index_while_root_store_indexes_normally() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root_store = FileSessionStore::new(temp.path());
        let parent_id = SessionId::new("root-session").expect("valid parent id");
        let child_id = SessionId::new("agent-1").expect("valid child id");
        let grandchild_id = SessionId::new("agent-1.1").expect("valid grandchild id");

        save_user_turn(&root_store, &parent_id, "root-indexed-token").await;
        assert!(temp.path().join(INDEX_FILE_NAME).is_file());
        assert_eq!(
            root_store.search_session_ids("root-indexed-token").await,
            vec![parent_id.clone()]
        );

        let child_store = root_store.subagents_store(&parent_id);
        save_user_turn(&child_store, &child_id, "child-unindexed-token").await;
        child_store
            .update_session_search_labels(&child_id, Some("child-topic"))
            .await;
        assert!(
            child_store
                .search_session_ids("child-unindexed-token")
                .await
                .is_empty()
        );
        assert!(!child_store.sessions_dir().join(INDEX_FILE_NAME).exists());

        let grandchild_store = child_store.subagents_store(&child_id);
        save_user_turn(
            &grandchild_store,
            &grandchild_id,
            "grandchild-unindexed-token",
        )
        .await;
        assert!(
            !grandchild_store
                .sessions_dir()
                .join(INDEX_FILE_NAME)
                .exists()
        );

        let reloaded_child = SessionState::load_from(&child_store, &child_id)
            .await
            .expect("child journal remains loadable");
        assert_eq!(
            reloaded_child.transcript_items_for_tests(),
            vec!["user:child-unindexed-token"]
        );

        child_store
            .delete_session(&child_id)
            .await
            .expect("child session deletes cleanly");
        assert!(!child_store.sessions_dir().join(INDEX_FILE_NAME).exists());
        assert_eq!(
            root_store.search_session_ids("root-indexed-token").await,
            vec![parent_id]
        );
    }

    #[test]
    fn fts_query_quotes_latin_and_cjk_phrases() {
        assert_eq!(
            fts_query("  plans: alpha, beta! ").as_deref(),
            Some("\"plans\" AND \"alpha\" AND \"beta\"")
        );
        assert_eq!(
            fts_query("优化Rust落盘").as_deref(),
            Some("\"优 化\" AND \"Rust\" AND \"落 盘\"")
        );
        assert_eq!(fts_query("..."), None);
    }
}
