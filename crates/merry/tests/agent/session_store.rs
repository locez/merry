use super::*;
use merry::binding::diagnostics::{classify_agent_build_error as b, classify_agent_error as a};
use merry::binding::{BindingAgentRun, MerryErrorDomain as D, MerryRetryability as R};
use merry::{AgentBuildError as B, AgentError as A, AgentProfileError as Ap, SessionStore};
use merry::{InMemorySessionStore, SessionStoreError as E, binding::BindingRunError::Config as Cf};
use merry_runtime::{AgentError as Re, RuntimeError};

#[tokio::test]
async fn open_in_memory_store_binding_save_and_diagnostics() {
    let (store, id) = (InMemorySessionStore::new(), session_id("mem"));
    let err = AgentBuilder::new(id.clone()).open().await.err();
    assert!(matches!(err, Some(B::MissingPrimaryProvider)));
    let mk = |t| AgentBuilder::new(id.clone()).model_provider(text_provider(t), model_name());
    let agent = mk("ok").session_store(store.clone()).open().await.unwrap();
    let mem = || Arc::new(InMemorySessionStore::new()) as Arc<dyn SessionStore>;
    let (copy, cfg) = (mem(), mem());
    agent.run("hi").await.unwrap();
    let r1 = BindingAgentRun::new(agent.start_session_owned().unwrap(), None);
    let bl = r1.save_session(Some(" ".into())).await;
    assert!(matches!(r1.save_session_to(None).await, Err(Cf(_))) && matches!(bl, Err(Cf(_))));
    assert!(r1.save_session_to(Some(copy.clone())).await.is_ok() && r1.close().await.is_ok());
    let r2 = BindingAgentRun::new(agent.start_session_owned().unwrap(), Some(cfg.clone()));
    assert!(r2.save_session_to(None).await.is_ok() && r2.close().await.is_ok());
    assert!(copy.contains_session(&id).await.unwrap() && cfg.contains_session(&id).await.unwrap());
    agent.close().await.unwrap();
    let res = mk("ok2").resume_from_store(store).await.unwrap();
    assert!(res.run("next").await.is_ok() && res.close().await.is_ok());
    use D::{Config as C, Runtime as Rt};
    use E::LockUnsupported as Lu;
    use R::{NotRetryable as Nr, Retryable as Ry, Unknown as Uk, UserActionRequired as U};
    let chk2 = |mk: &dyn Fn() -> E, bd: D, rd: D, code: &str, retry: R, sid: Option<&str>| {
        let x = || RuntimeError::SessionStore { source: mk() };
        let (p, r) = (Ap::Runtime { source: x() }, Re::Runtime { source: x() });
        let (b1, b2) = (b(&B::Runtime { source: x() }), b(&B::Profile { source: p }));
        let (a1, a2) = (a(&A::Runtime { source: x() }), a(&A::Run { source: r }));
        for (i, d) in [(b1, &bd), (b2, &bd), (a1, &rd), (a2, &rd)] {
            assert_eq!((i.domain(), i.code(), i.retryability()), (d, code, &retry));
            assert_eq!(i.context().get("session_id").map(String::as_str), sid);
        }
    };
    let chk = |mk: &dyn Fn() -> E, d: D, c, r, s| chk2(mk, d.clone(), d, c, r, s);
    let s = || id.clone();
    let nf = || E::SessionNotFound {
        session_id: s(),
        path: None,
    };
    let rs = || E::SessionAlreadyReserved { session_id: s() };
    let al = || E::AsyncLockRequired { session_id: s() };
    let un = || E::Unsupported { operation: "x" };
    let sy = || E::CommittedButNotSynced {
        path: "j".into(),
        source: std::io::Error::other("e"),
    };
    let vr = || E::UnsupportedFormatVersion {
        path: None,
        actual: 9,
        expected: 7,
    };
    chk(&nf, Rt, "session_not_found", U, Some("mem"));
    chk(&rs, Rt, "session_already_reserved", Ry, Some("mem"));
    chk(&|| Lu, C, "session_lock_unsupported", U, None);
    chk(&al, C, "session_async_lock_required", U, Some("mem"));
    chk2(&un, C, Rt, "session_store_unsupported", U, None);
    chk(&|| E::backend_retryable("t"), Rt, "session_store", Ry, None);
    chk(&|| E::backend("p"), Rt, "session_store", Nr, None);
    chk(&sy, Rt, "session_store", Uk, None);
    chk(&vr, Rt, "session_store", U, None);
}
