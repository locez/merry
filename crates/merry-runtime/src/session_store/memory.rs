//! In-memory [`SessionStore`] implementation for zero-disk testing and ephemeral hosts.

use super::{
    SessionBlobEntry as BlobEntry, SessionBlobKey as BlobKey, SessionBlobPrefix as Pref,
    SessionReservation as Res, SessionReservationGuard, SessionStore, SessionStoreError as SE,
    SessionStoreFuture, protocol::StoreFut,
};
use merry_core::SessionId;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicU64, atomic::Ordering},
};

type Key = (String, SessionId);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default)]
struct Entry {
    journal: Option<Vec<u8>>,
    blobs: BTreeMap<BlobKey, Vec<u8>>,
}
#[derive(Debug, Default)]
struct State {
    sessions: BTreeMap<Key, Entry>,
    locks: BTreeMap<Key, u64>,
    next_token: u64,
}
#[derive(Debug)]
struct Guard(Key, u64, Arc<Mutex<State>>);
impl Drop for Guard {
    fn drop(&mut self) {
        let mut s = lock_state(&self.2);
        if s.locks.get(&self.0) == Some(&self.1) {
            s.locks.remove(&self.0);
        }
    }
}
impl SessionReservationGuard for Guard {
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move { drop(self) })
    }
}

/// Thread-safe, cloneable in-memory [`SessionStore`].
#[derive(Debug, Clone)]
pub struct InMemorySessionStore(String, Arc<Mutex<State>>);

impl InMemorySessionStore {
    /// Creates a new isolated in-memory session store with a unique identity.
    #[must_use]
    pub fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self(format!("memory:{id}"), Arc::default())
    }
    fn with_key<'a, T: Send + 'a>(
        &'a self,
        id: &'a SessionId,
        f: impl FnOnce(&mut State, Key) -> Result<T, SE> + Send + 'a,
    ) -> StoreFut<'a, T> {
        Box::pin(async move { f(&mut lock_state(&self.1), (self.0.clone(), id.clone())) })
    }
    fn reserve_sync(&self, id: &SessionId) -> Result<Res, SE> {
        let mut s = lock_state(&self.1);
        let key = (self.0.clone(), id.clone());
        if s.locks.contains_key(&key) {
            return Err(busy(id));
        }
        s.next_token = s.next_token.wrapping_add(1);
        let tok = s.next_token;
        s.locks.insert(key.clone(), tok);
        Ok(Res::new(Guard(key, tok, Arc::clone(&self.1))))
    }
}
impl Default for InMemorySessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore for InMemorySessionStore {
    fn read_journal<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, Option<Vec<u8>>> {
        self.with_key(id, |s, k| {
            Ok(s.sessions.get(&k).and_then(|e| e.journal.clone()))
        })
    }
    fn append_journal<'a>(&'a self, id: &'a SessionId, h: &'a [u8], c: &'a [u8]) -> StoreFut<'a> {
        self.with_key(id, move |s, k| {
            if !c.is_empty() {
                match &mut s.sessions.entry(k).or_default().journal {
                    Some(cur) if !cur.is_empty() => cur.extend_from_slice(c),
                    slot => *slot = Some([h, c].concat()),
                }
            }
            Ok(())
        })
    }
    fn replace_journal<'a>(&'a self, id: &'a SessionId, d: &'a [u8]) -> StoreFut<'a> {
        self.with_key(id, move |s, k| {
            s.sessions.entry(k).or_default().journal = Some(d.to_vec());
            Ok(())
        })
    }
    fn delete_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a> {
        self.with_key(id, move |s, k| {
            if s.locks.contains_key(&k) {
                return Err(busy(id));
            }
            s.sessions.remove(&k);
            Ok(())
        })
    }
    fn supports_blobs(&self) -> bool {
        true
    }
    fn put_blob<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey, d: &'a [u8]) -> StoreFut<'a> {
        self.with_key(id, move |s, sk| {
            let e = s.sessions.entry(sk).or_default();
            e.blobs.insert(k.clone(), d.to_vec());
            Ok(())
        })
    }
    fn get_blob<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey) -> StoreFut<'a, Option<Vec<u8>>> {
        self.with_key(id, move |s, sk| {
            Ok(s.sessions.get(&sk).and_then(|e| e.blobs.get(k).cloned()))
        })
    }
    fn list_blobs<'a>(&'a self, id: &'a SessionId, p: &'a Pref) -> StoreFut<'a, Vec<BlobEntry>> {
        self.with_key(id, move |s, k| {
            let iter = s.sessions.get(&k).into_iter().flat_map(|e| e.blobs.iter());
            let entries = iter
                .filter(|(bk, _)| p.matches(bk))
                .map(|(bk, b)| BlobEntry {
                    key: bk.clone(),
                    size_bytes: b.len() as u64,
                });
            Ok(entries.collect())
        })
    }
    fn delete_blob<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey) -> StoreFut<'a> {
        self.with_key(id, move |s, sk| {
            if let Some(e) = s.sessions.get_mut(&sk) {
                e.blobs.remove(k);
            }
            Ok(())
        })
    }
    fn reserve_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, Res> {
        Box::pin(async move { self.reserve_sync(id) })
    }
    fn is_session_reserved<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, bool> {
        self.with_key(id, |s, k| Ok(s.locks.contains_key(&k)))
    }
    fn try_reserve_session_sync(&self, id: &SessionId) -> Option<Result<Res, SE>> {
        Some(self.reserve_sync(id))
    }
    fn store_identity(&self) -> Option<String> {
        Some(self.0.clone())
    }
    fn subagents_store(&self, parent_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        let identity = format!("{}:subagents:{}", self.0, parent_id.as_str());
        Some(Arc::new(Self(identity, Arc::clone(&self.1))))
    }
}

fn busy(id: &SessionId) -> SE {
    SE::SessionAlreadyReserved {
        session_id: id.clone(),
    }
}
fn lock_state(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}
