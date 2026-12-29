use super::history_retention::*;
use crate::runtime::tests::support::common::{model_name, named_model, session_id};
use crate::runtime::tests::support::tool_executors::SuccessfulToolExecutor;
use crate::runtime::tests::support::tool_helpers::policy_tool_spec;
use crate::session_store::SessionStoreStagePause;
use crate::subagent::{ChildAgentFactory, ChildAgentInput, PersistedSubagentRecord};
use crate::{InMemorySessionStore as Mem, SessionStoreError as SE, tool::RegisteredTool, *};
use merry_core::{SessionId, ToolCallId};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

type Fut<'a, T = ()> = SessionStoreFuture<'a, Result<T, SE>>;
type Cnt = Arc<[AtomicUsize; 5]>;
const APP: usize = 0;
const REP: usize = 1;
const PUT: usize = 2;
const GET: usize = 3;
const REL: usize = 4;

#[derive(Debug, Clone, Default)]
struct TestStore {
    inner: Mem,
    blobs: bool,
    locks: bool,
    fail_md: bool,
    fail_del: bool,
    counts: Cnt,
}
impl TestStore {
    fn new(blobs: bool, locks: bool) -> Self {
        let mut s = Self::default();
        (s.blobs, s.locks) = (blobs, locks);
        s
    }
    fn fail(fail_md: bool, fail_del: bool) -> Self {
        let mut s = Self::new(true, false);
        (s.fail_md, s.fail_del) = (fail_md, fail_del);
        s
    }
    fn inc(&self, i: usize) {
        self.counts[i].fetch_add(1, Ordering::Relaxed);
    }
    fn n(&self, i: usize) -> usize {
        self.counts[i].load(Ordering::Acquire)
    }
}
#[derive(Debug)]
struct Guard(SessionReservation, Cnt);
impl SessionReservationGuard for Guard {
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move {
            self.0.release().await;
            self.1[REL].fetch_add(1, Ordering::AcqRel);
        })
    }
}
macro_rules! store_fn {
    ($m:ident($($a:ident: $t:ty),*) -> $r:ty; |$s:ident, $id:ident| $body:expr) => {
        fn $m<'a>(&'a self, $id: &'a SessionId $(, $a: $t)*) -> Fut<'a, $r> { let $s = self; $body }
    };
    (blob $m:ident($($a:ident: $t:ty),*) -> $r:ty; $op:literal, $pre:expr) => {
        fn $m<'a>(&'a self, id: &'a SessionId $(, $a: $t)*) -> Fut<'a, $r> {
            if !self.blobs { return Box::pin(std::future::ready(Err(SE::Unsupported { operation: $op }))); }
            if let Err(e) = ($pre)(self) { return Box::pin(std::future::ready(Err(e))); }
            self.inner.$m(id $(, $a)*)
        }
    };
}
impl SessionStore for TestStore {
    store_fn!(read_journal() -> Option<Vec<u8>>; |s, id| s.inner.read_journal(id));
    store_fn!(delete_session() -> (); |s, id| s.inner.delete_session(id));
    store_fn!(append_journal(h: &'a [u8], c: &'a [u8]) -> (); |s, id| { s.inc(APP); s.inner.append_journal(id, h, c) });
    store_fn!(replace_journal(d: &'a [u8]) -> (); |s, id| { s.inc(REP); s.inner.replace_journal(id, d) });
    store_fn!(blob put_blob(k: &'a SessionBlobKey, d: &'a [u8]) -> (); "put_blob", |s: &Self| if s.fail_md && k.as_str().ends_with(".md") { Err(SE::backend("md fail")) } else { s.inc(PUT); Ok(()) });
    store_fn!(blob get_blob(k: &'a SessionBlobKey) -> Option<Vec<u8>>; "get_blob", |s: &Self| { s.inc(GET); Ok(()) });
    store_fn!(blob list_blobs(p: &'a SessionBlobPrefix) -> Vec<SessionBlobEntry>; "list_blobs", |_| Ok(()));
    store_fn!(blob delete_blob(k: &'a SessionBlobKey) -> (); "delete_blob", |s: &Self| if s.fail_del { Err(SE::backend("del fail")) } else { Ok(()) });
    store_fn!(is_session_reserved() -> bool; |s, id| if s.locks { s.inner.is_session_reserved(id) } else { Box::pin(std::future::ready(Err(SE::LockUnsupported))) });
    store_fn!(reserve_session() -> SessionReservation; |s, id| {
        if !s.locks { return Box::pin(std::future::ready(Err(SE::LockUnsupported))); }
        let c = Arc::clone(&s.counts);
        Box::pin(async move { Ok(SessionReservation::new(Guard(s.inner.reserve_session(id).await?, c))) })
    });
    fn supports_blobs(&self) -> bool {
        self.blobs
    }
    fn store_identity(&self) -> Option<String> {
        self.blobs.then(|| self.inner.store_identity()).flatten()
    }
}
struct UnusedChildFactory;
impl ChildAgentFactory for UnusedChildFactory {
    fn build_child(&self, _: ChildAgentInput) -> Result<Agent, RuntimeError> {
        unreachable!()
    }
}
fn subagent(id: &str, bad: bool) -> PersistedSubagentRecord {
    let c = bad.then(|| serde_json::json!({"schema":{"type":"string"},"config":{"mode":"auto"}}));
    serde_json::from_value(serde_json::json!({"agent_id": id, "task_id": "t1", "task": "T", "status": "completed", "summary": "Done", "conclusion": "Done", "turns_used": 1, "tool_calls": 0, "elapsed_ms": 1, "final_output_contract": c})).unwrap()
}
fn compacting(id: &SessionId, s: &TestStore, summary: &str, ctx: bool) -> RuntimeBuilder {
    let comp = Arc::new(compactor_provider(vec![summary]));
    let mut b = Runtime::builder(id.clone()).session_store(s.clone());
    b = b.model_provider(Arc::new(primary_provider()), model_name());
    b = b.model_provider_for_role(RuntimeModelRole::ContextCompaction, comp, named_model("c"));
    if ctx {
        b = b.history_retention(HistoryRetention::context_only());
    }
    b
}
fn chk<T>(r: Result<T, RuntimeError>, want: &str) {
    assert_eq!(r.err().unwrap().diagnostic_code(), want);
}
fn locked(id: &SessionId, s: &TestStore) -> RuntimeBuilder {
    let b = Runtime::builder(id.clone()).session_store(s.clone());
    b.session_lock(true)
}
fn msg(t: &str, img: Option<crate::UserMediaInput>) -> UserMessageInput {
    UserMessageInput::new(t, img.into_iter().collect()).unwrap()
}
async fn resume(id: SessionId, s: impl IntoSessionStore, ctx: bool) -> Runtime {
    let mut b = Runtime::builder(id);
    if ctx {
        b = b.history_retention(HistoryRetention::context_only());
    }
    b.resume_from_store(s).await.unwrap()
}
async fn push(rt: &Runtime, msgs: &[UserMessageInput], save: bool) {
    let mut s = rt.inner.session.lock().await;
    for m in msgs {
        let t = s.begin_model_turn().unwrap();
        s.record_user_message(t, m).unwrap();
        s.close_model_response(t, false).unwrap();
    }
    drop(s);
    if save {
        rt.save_session().await.unwrap();
    }
}
async fn compact(rt: &Runtime) -> Result<Option<CompactionOutcome>, RuntimeError> {
    rt.compact_context_once(compaction_policy(), Default::default())
        .await
}

#[tokio::test]
async fn four_method_matrix_retention_queries_and_locks() {
    let (s, id) = (TestStore::new(false, false), session_id("min-default"));
    let rt = compacting(&id, &s, "Inline.", false).build().unwrap();
    push(&rt, &[msg("t1", None), msg("t2", None)], true).await;
    compact(&rt).await.unwrap().unwrap();
    assert_eq!(s.n(REP), 0);
    assert!(s.n(APP) >= 2 && rt.session_transcript().await.unwrap().len() == 2);
    let snap = rt.context_snapshot().await;
    let ckpt = snap.compacted_checkpoint_for_tests().unwrap();
    assert!(!ckpt.text().contains("INDEX.md"));
    let c = ToolCallId::new("c0").unwrap();
    assert!(rt.archived_segment_numbers().await.unwrap().is_empty());
    let seg = rt.read_archived_segment_transcript(1).await.unwrap();
    assert!(seg.is_empty() && rt.read_tool_output(&c).await.unwrap().is_none());
    assert!(rt.read_tool_output_preview(&c, 64).await.unwrap().is_none());
    let u = "session_store_unsupported";
    for md in [true, false] {
        let ret = HistoryRetention::archive_with(ArchiveConfig::new().with_export_markdown(md));
        let b = || Runtime::builder(id.clone()).history_retention(ret);
        chk(b().session_store(s.clone()).build(), u);
        chk(b().session_store(s.clone()).open().await, u);
        chk(b().resume_from_store(s.clone()).await, u);
    }
    let cid = session_id("min-ctx");
    let crt = compacting(&cid, &s, "Ctx.", true).build().unwrap();
    push(&crt, &[msg("evict", None), msg("keep", None)], true).await;
    compact(&crt).await.unwrap().unwrap();
    assert_eq!(s.n(REP), 1);
    let res = resume(cid, s.clone(), true).await;
    let keep = SessionTranscriptItem::UserMessage {
        text: "keep".into(),
        images: vec![],
    };
    assert_eq!(res.session_transcript().await.unwrap(), vec![keep]);
    let lk = |n| locked(&session_id(n), &s);
    chk(lk("l1").build(), "session_async_lock_required");
    chk(lk("l2").open().await, "session_lock_unsupported");
}

#[tokio::test]
async fn async_open_resume_locks_and_failure_rollbacks() {
    let (s, id) = (TestStore::new(false, true), session_id("async-lock"));
    chk(locked(&id, &s).build(), "session_async_lock_required");
    let rt = locked(&id, &s).open().await.unwrap();
    assert!(s.is_session_reserved(&id).await.unwrap());
    chk(locked(&id, &s).open().await, "session_already_reserved");
    let mut st = rt.inner.session.lock().await;
    st.upsert_persisted_subagent(subagent("bad-sub", true));
    drop(st);
    rt.save_session().await.unwrap();
    rt.close().await.unwrap();
    assert!(!s.is_session_reserved(&id).await.unwrap() && s.n(REL) == 1);
    let dup = || {
        let ex = Arc::new(SuccessfulToolExecutor::new());
        RegisteredTool::read_only(policy_tool_spec("dup"), ex)
    };
    let b = locked(&id, &s).register_tool(dup()).register_tool(dup());
    chk(b.open().await, "duplicate_tool_registration");
    assert!(!s.is_session_reserved(&id).await.unwrap() && s.n(REL) == 2);
    let mgr = SubagentManager::new(id.clone(), Default::default(), Arc::new(UnusedChildFactory));
    let b = Runtime::builder(id.clone()).subagent_manager(mgr);
    let r = b.session_lock(true).resume_from_store(s.clone()).await;
    chk(r, "child_runtime_build");
    assert!(!s.is_session_reserved(&id).await.unwrap() && s.n(REL) == 3);
}

#[tokio::test]
async fn cursor_reset_sync_error_and_image_lifecycle() {
    use RuntimeError::SessionStore as Rse;
    let (sa, sb) = (TestStore::new(true, false), TestStore::new(true, false));
    let (id, img) = (session_id("cursor-img"), test_png(0x42));
    let rt1 = compacting(&id, &sa, "Img.", true).build().unwrap();
    for t in ["t1 [Image #1]", "t2 [Image #1]"] {
        push(&rt1, &[msg(t, Some(img.clone()))], true).await;
        assert_eq!(sa.n(PUT), 1);
    }
    rt1.save_session_to(sb.clone()).await.unwrap();
    assert_eq!(sb.n(PUT), 1);
    let loaded = LoadedSession::load(&sa, &id).await.unwrap();
    assert_eq!(
        sa.n(GET),
        0,
        "lazy resume must not eagerly load media blobs"
    );
    let sc = Mem::new();
    let b = Runtime::builder(id.clone()).with_loaded_session(loaded);
    let rtc = b.session_store(sc.clone()).build().unwrap();
    push(&rtc, &[msg("t3", None)], true).await;
    let rc = resume(id.clone(), sc, false).await;
    assert_eq!(rc.session_transcript().await.unwrap().len(), 3);
    let img_pref = SessionBlobPrefix::new("media/").unwrap();
    let blobs = sb.list_blobs(&id, &img_pref).await.unwrap();
    assert_eq!(blobs.len(), 1);
    sb.delete_blob(&id, &blobs[0].key).await.unwrap();
    assert!(LoadedSession::load(&sb, &id).await.is_ok());
    push(&rt1, &[msg("t3", None)], true).await;
    compact(&rt1).await.unwrap().unwrap();
    assert!(sa.list_blobs(&id, &img_pref).await.unwrap().is_empty());
    push(&rt1, &[msg("t4 [Image #1]", Some(img))], true).await;
    assert_eq!(sa.n(PUT), 2);
    assert!(LoadedSession::load(&sa, &id).await.is_ok());
    let tmp = tempfile::tempdir().unwrap();
    let (healthy, s2) = (FileSessionStore::new(tmp.path()), session_id("sync-err"));
    let fail_s = healthy.clone().with_directory_sync_failure_for_tests();
    let b = Runtime::builder(s2.clone()).session_store(fail_s);
    let rts = b.build().unwrap();
    push(&rts, &[msg("durable", None)], false).await;
    let r = rts.save_session().await;
    let Err(Rse { source }) = r else { panic!() };
    assert!(matches!(source, SE::CommittedButNotSynced { .. }));
    let before = healthy.read_journal_bytes(&s2).await.unwrap();
    rts.save_session_to(healthy.clone()).await.unwrap();
    assert_eq!(healthy.read_journal_bytes(&s2).await.unwrap(), before);
}

#[tokio::test]
async fn compaction_reencode_preserves_side_state_rolls_back_md_and_tolerates_gc_error() {
    let (md_s, md_id) = (TestStore::fail(true, false), session_id("md-rb"));
    let md_rt = compacting(&md_id, &md_s, "S", false).build().unwrap();
    push(&md_rt, &[msg("a", None), msg("b", None)], true).await;
    chk(compact(&md_rt).await, "session_store");
    let apref = SessionBlobPrefix::new("archive/").unwrap();
    assert!(md_s.list_blobs(&md_id, &apref).await.unwrap().is_empty());
    let (s, pause) = (TestStore::fail(false, true), SessionStoreStagePause::new());
    let id = session_id("reencode");
    let b = compacting(&id, &s, "C.", true).with_compaction_stage_pause_for_tests(pause.clone());
    let rt = b.build().unwrap();
    let m = [msg("a [Image #1]", Some(test_png(0x99))), msg("b", None)];
    push(&rt, &m, true).await;
    let comp = compact(&rt);
    tokio::pin!(comp);
    tokio::select! { () = pause.wait_until_staged() => {}, r = &mut comp => panic!("early: {r:?}") }
    {
        let mut st = rt.inner.session.lock().await;
        st.set_generated_topic("Concurrent Topic".into());
        st.upsert_persisted_subagent(subagent("a9", false));
    }
    pause.resume();
    comp.await.unwrap().unwrap();
    let res = resume(id, s, true).await;
    let topic = res.cached_session_topic().await;
    assert_eq!(topic.as_deref(), Some("Concurrent Topic"));
    let sub_n = res.inner.session.lock().await.persisted_subagents().len();
    assert_eq!(sub_n, 1);
}
