import json
from pathlib import Path

import _session_store_helpers as helpers

import merry
from merry import Agent, FileSessionStore, InMemorySessionStore
from merry import SessionBlobEntry as BlobEntry

PROV, open_fake = helpers.PROVIDER, helpers.open_fake
ConfigErr, LockedErr = merry.MerryConfigError, merry.MerrySessionLockedError
BackendErr, expect_err = merry.SessionStoreBackendError, helpers.expect_error


@helpers.async_test
async def test_native_stores_and_value_validation(tmp_path: Path) -> None:
    bytes_path = type("_BytesPath", (), {"__fspath__": lambda _: b"/"})()
    bad_paths = (b"/", 1, True, None, bytes_path, object())
    root = tmp_path / "fs"
    file_store, mem_store = FileSessionStore(root), InMemorySessionStore()
    assert file_store.path == root and BlobEntry("archive/a.jsonl", 0).size_bytes == 0
    await expect_err(ConfigErr, FileSessionStore, "", "   ", "a\x00b")
    await expect_err(TypeError, FileSessionStore, *bad_paths)
    await expect_err(TypeError, Agent.builder("b").session_store, *bad_paths)
    await expect_err(TypeError, BlobEntry, (123, 1), ("a", True))
    await expect_err(ValueError, BlobEntry, ("   ", 1), ("a\nb", 1), ("a", -1))
    await expect_err(TypeError, BackendErr, 123)
    await expect_err(TypeError, BackendErr, "x", retryable=1)
    await expect_err(ValueError, LockedErr.for_session, "   ")
    await expect_err(TypeError, LockedErr.for_session, 42)
    backend_err = BackendErr("timeout", retryable=True)
    locked_err = LockedErr.for_session("s-42")
    assert (backend_err.message, backend_err.retryable) == ("timeout", True)
    assert locked_err.code == "session_already_reserved"
    assert locked_err.domain == "runtime" and locked_err.retryability == "retryable"
    assert locked_err.info.context == {"session_id": "s-42"}
    for sid, store, arg in (("f1", file_store, root), ("m1", mem_store, mem_store)):
        await expect_err(TypeError, store.contains_session, 123)
        async with Agent(session_id=sid, provider=PROV, session_store=arg) as agent:
            await agent.save_session()
            assert await store.is_locked(sid) and await store.contains_session(sid)
            await expect_err(LockedErr, store.delete_session(sid), code=locked_err.code)
            await expect_err(
                LockedErr, Agent, session_id=sid, provider=PROV, session_store=store
            )
        assert not await store.is_locked(sid) and await store.contains_session(sid)
        async with Agent.resume(sid, provider=PROV, session_store=store) as resumed:
            assert resumed.session_id == sid and await store.is_locked(sid)
        await store.delete_session(sid)
        await store.delete_session(sid)
        assert not await store.contains_session(sid)
    assert list(tmp_path.iterdir()) == [root]


@helpers.async_test
async def test_minimal_store_open_resume_cursor_and_export(tmp_path: Path) -> None:
    class _BlobProxy(helpers.SimulatedRedisStore):
        def __init__(self, inner: merry.SessionStore) -> None:
            self._inner = inner

        def supports_blobs(self) -> bool:
            return self._inner.supports_blobs()

    store, minimal = helpers.SimulatedRedisStore(), helpers.MinimalJournalStore()
    proxy = _BlobProxy(minimal)
    stores = (minimal, proxy, store, _BlobProxy(store))
    assert [x.supports_blobs() for x in stores] == [False, False, True, True]
    code = "session_async_lock_required"
    await expect_err(ConfigErr, Agent, provider=PROV, session_store=minimal, code=code)
    await Agent(provider=PROV, session_store=minimal, session_lock=False).close()
    open_min = Agent.open(provider=PROV, session_store=minimal)
    await expect_err(ConfigErr, open_min, code="session_lock_unsupported")
    archive = merry.HistoryRetention.archive()
    for cand in (minimal, proxy):
        builder = Agent.builder("ar").provider(PROV).session_store(cand)
        coro = builder.session_lock(False).history_retention(archive).open()
        await expect_err(ConfigErr, coro, code="session_store_unsupported")
    pending = Agent.open(session_id="r1", provider=PROV, session_store=store)
    async with pending as agent:
        assert agent.session_id == "r1" and await store.is_locked("r1")
        await agent.save_session()
    rt_err = merry.MerryRuntimeError
    reused = await expect_err(rt_err, pending, code="pending_agent_consumed")
    assert not await store.is_locked("r1")
    assert (h := reused.info.hint) and "Agent.open" in h and "Agent.resume" in h
    await (await Agent.builder("r2").provider(PROV).session_store(store).open()).close()
    async with await Agent.resume("r1", provider=PROV, session_store=store) as resumed:
        assert resumed.session_id == "r1"
    file_exp, mem_exp = FileSessionStore(tmp_path / "exp"), InMemorySessionStore()
    agent, _ = await open_fake("exp-1", store, ["t1"])
    async with agent:
        assert (await agent.run("a")).final_output == "t1"
        appends = store.append_calls
        await agent.save_session(store)
        assert store.append_calls == appends > 0
        await agent.save_session(file_exp)
        async with agent.start_session() as run:
            await run.save_session(mem_exp)
    assert await file_exp.contains_session("exp-1")
    assert await mem_exp.contains_session("exp-1")
    async with Agent.builder("exp-1").provider(PROV).resume(file_exp) as res_f:
        assert res_f.session_id == "exp-1"
    async with Agent.resume("exp-1", provider=PROV, session_store=mem_exp) as res_m:
        assert res_m.session_id == "exp-1"
    await expect_err(TypeError, Agent.builder("bad").provider(PROV).resume, 123)


@helpers.async_test
async def test_archive_compaction_image_gc_and_minimal_retention() -> None:
    store = helpers.SimulatedRedisStore()
    policy = merry.CompactionPolicy(retained_model_turns=1)
    agent, _ = await open_fake("arch", store, ["r"] * 5, ["s1", "s2"], mode="archive")
    async with agent:
        for cycle, turns in ((1, 3), (2, 2)):
            for _ in range(turns):
                await agent.run("t")
            assert await agent.compact(policy=policy) is not None
            assert store.replace_calls == cycle
    blobs = {"archive/seg_0002.jsonl", "archive/seg_0002.md", "archive/INDEX.md"}
    ops = store.blob_ops
    assert set(store.blobs["arch"]) == blobs
    assert {"put", "get", "list", "del"} == {op for op, _ in ops}
    assert {("get", "archive/INDEX.md"), ("del", "archive/seg_0001.jsonl")} <= ops
    lines = [ln for ln in store.journals["arch"].decode().splitlines() if ln]
    assert [json.loads(ln) for ln in lines]
    await helpers.seed_image_session("img-1", store, helpers.MINIMAL_PNG)
    await store.put_blob("img-1", "media/orphan.png", b"stale")
    img_keys = [
        k
        for k in store.blobs["img-1"]
        if k.startswith("media/") and k != "media/orphan.png"
    ]
    assert len(img_keys) == 1 and img_keys[0].endswith(".png")
    assert store.blobs["img-1"][img_keys[0]] == helpers.MINIMAL_PNG
    detached_pdf = b"%PDF-1.4\n%%EOF\n"
    img_agent, rec = await open_fake(
        "img-1", store, ["after"], ["sum"], mode="context_only", resume=True
    )
    async with img_agent:
        detached = await img_agent.media.ingest(
            merry.MediaInput.from_bytes(detached_pdf, media_type="application/pdf")
        )
        assert detached.artifact_id is not None
        await img_agent.run("follow-up")
        assert rec.requests()[0]["image_count"] == 1
        assert await img_agent.compact(policy=policy) is not None
        assert await img_agent.media.read_bytes(detached.artifact_id) == detached_pdf
    detached_key = f"media/{detached.sha256}.pdf"
    assert ("del", "media/orphan.png") in ops
    assert ("del", img_keys[0]) in ops
    assert "media/orphan.png" not in store.blobs.get("img-1", {})
    assert img_keys[0] not in store.blobs.get("img-1", {})
    assert store.blobs.get("img-1", {}).get(detached_key) == detached_pdf
    minimal = helpers.MinimalJournalStore()
    for sid, mode, want_rep in (("min-def", None, 0), ("min-ctx", "context_only", 1)):
        agent, _ = await open_fake(
            sid, minimal, ["r1", "r2"], ["s"], lock=False, mode=mode
        )
        async with agent:
            await agent.run("t1")
            await agent.run("t2")
            assert await agent.compact(policy=policy) is not None
        assert minimal.replace_calls == want_rep and minimal.append_calls >= 2
