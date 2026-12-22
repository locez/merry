import asyncio
import gc
import sys
import time
import warnings
from asyncio import wait_for
from pathlib import Path
from types import SimpleNamespace

import _session_store_helpers as helpers
from _support import CompactionRecorder

import merry
from merry import Agent, AgentRun, Event
from merry import FileSessionStore as FileStore
from merry import InMemorySessionStore as MemStore
from merry._errors import NativeMerryError, _decode_native_error
from merry.events import AssistantMessagePayload

PROV, Store = helpers.PROVIDER, helpers.SimulatedRedisStore
LockedErr, BackendErr = merry.MerrySessionLockedError, merry.SessionStoreBackendError
expect_err, open_fake, fake_builder = (
    helpers.expect_error,
    helpers.open_fake,
    helpers.fake_builder,
)


def _raise_subagent(_parent_session_id: str) -> None:
    raise RuntimeError("boom")


@helpers.pytest.fixture(autouse=True)
def _no_runtime_warnings() -> helpers.Generator[None]:
    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", RuntimeWarning)
        yield
        gc.collect()
    assert not [w for w in recorded if issubclass(w.category, RuntimeWarning)]


@helpers.async_test
async def test_distributed_lock_contention_concurrent_close_and_gc_drop() -> None:
    store = Store("release")
    agent = await Agent.open(session_id="dl-1", provider=PROV, session_store=store)
    other_lock = await store.acquire_lock("dl-2")
    dup = Agent.open(session_id="dl-1", provider=PROV, session_store=store)
    err = await expect_err(LockedErr, dup)
    assert err.code == "session_already_reserved" and err.domain == "runtime"
    assert err.retryability == "retryable"
    assert err.info.context == {"session_id": "dl-1"}
    await expect_err(LockedErr, store.delete_session("dl-1"))
    close_first = asyncio.create_task(agent.close())
    await wait_for(store.release_started.wait(), 2)
    close_second = asyncio.create_task(agent.close())
    await asyncio.sleep(0)
    await asyncio.sleep(0)
    assert not close_second.done()
    store.release_gate.set()
    await asyncio.gather(close_first, close_second)
    assert agent.closed and store.release_calls == 1
    assert not await store.is_locked("dl-1") and await store.is_locked("dl-2")
    await other_lock.release()
    await other_lock.release()
    assert not await store.is_locked("dl-2") and store.release_calls == 2
    store.journals["dl-1"], store.blobs["dl-1"] = b"j", {"a/b": b"x"}
    await store.delete_session("dl-1")
    assert "dl-1" not in store.journals and "dl-1" not in store.blobs
    dropped = Store()
    handle = await Agent.open(session_id="dl-d", provider=PROV, session_store=dropped)
    assert await dropped.is_locked("dl-d")
    del handle
    gc.collect()
    await wait_for(dropped.release_done.wait(), 2)
    await asyncio.sleep(0)
    assert not await dropped.is_locked("dl-d") and dropped.release_calls == 1


@helpers.async_test
async def test_backend_error_retryability_and_sanitization() -> None:
    for err, retry, forbidden, expected in (
        (BackendErr("red\x00\r\n\t", retryable=True), "retryable", "\x00\r\n", "red"),
        (BackendErr("schema mismatch", retryable=False), "not_retryable", "", ""),
        (RuntimeError("boom\x07\n"), "not_retryable", "\x07\n", ""),
    ):
        mock = Store(read_error=err)
        coro = Agent.resume("es", provider=PROV, session_store=mock, session_lock=False)
        raised = await expect_err(merry.MerryRuntimeError, coro, code="session_store")
        assert raised.retryability == retry and expected in raised.info.message
        assert all(ch not in raised.info.message for ch in forbidden)


def test_multi_loop_reuse_eager_task_factory_and_contextvar() -> None:
    async def step(tag: str, agent: Agent | None = None) -> Agent | None:
        helpers.TRACE.set(tag)
        if agent is None:
            agent, _ = await open_fake("ml-1", store, ["r1", "r2"])
            assert (await agent.run("a")).final_output == "r1"
            return agent
        if sys.version_info >= (3, 12):
            asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
        async with agent:
            assert (await agent.run("b")).final_output == "r2"
            await agent.save_session()

    store = Store()
    first = asyncio.run(wait_for(step("t1"), 10))
    asyncio.run(wait_for(step("t2", first), 10))
    assert not store.locks and len({lid for lid, _ in store.seen_contexts}) >= 2
    assert {"t1", "t2"} <= {tag for _, tag in store.seen_contexts}


def test_closed_loop_sync_stream_and_mid_run_fail_fast() -> None:
    async def start() -> tuple[Agent, Agent, CompactionRecorder, AgentRun]:
        closed_ag, _ = await open_fake("cl-1", store, ["ok"])
        mid_ag, rec = await open_fake("mid-1", mid_store, expected)
        await (run := mid_ag.start_session()).send("t1")
        await wait_for(mid_store.append_started.wait(), 2)
        assert len(rec.requests()) == 1
        await run.steer("t2")
        await run.queue("t3")
        return closed_ag, mid_ag, rec, run

    async def finish() -> None:
        replies: list[str] = []
        async with closed_ag, stream_run, mid_ag, run:
            events = [item async for item in stream_run]
            assert events and (await stream_run.result()).final_output == "ok"
            while len(replies) < 3:
                msg = await anext(run)
                if isinstance(msg, Event) and isinstance(msg.payload, MsgPayload):
                    replies.append(msg.payload.text)
            await run.save_session()
        assert replies == expected

    MsgPayload = AssistantMessagePayload
    store, mid_store, expected = Store(), Store("append"), ["m1", "m2", "m3"]
    with helpers.two_loops() as (loop1, loop2):
        closed_ag, mid_ag, rec, run = loop1.run_until_complete(wait_for(start(), 5))
        (pending_task,) = asyncio.all_tasks(loop1)
        pending_task.cancel()
        loop1.run_until_complete(expect_err(asyncio.CancelledError, pending_task))
        assert not asyncio.all_tasks(loop1) and len(rec.requests()) < 3
        loop1.close()
        stream_run = closed_ag.stream("after")
        deadline = time.monotonic() + 5.0
        while len(rec.requests()) < 3 and time.monotonic() < deadline:
            time.sleep(0.01)
        assert len(rec.requests()) == 3 and mid_store.append_calls == 0
        mid_store.append_gate.set()
        loop2.run_until_complete(wait_for(finish(), 5))
        for sid, target in (("cl-1", store), ("mid-1", mid_store)):
            assert sid in target.journals and not target.locks
            assert target.release_calls == 1
            assert id(loop2) in {lid for lid, _ in target.seen_contexts}
        assert mid_store.append_calls == 1


@helpers.async_test
async def test_cancellation_mid_acquire_lock_no_leak_or_warning() -> None:
    store = Store("acquire")
    pending = Agent.open(session_id="cl", provider=PROV, session_store=store)
    task = asyncio.create_task(pending.__aenter__())
    await wait_for(store.acquire_started.wait(), 5)
    task.cancel()
    await expect_err(asyncio.CancelledError, task)
    await wait_for(store.acquire_done.wait(), 5)
    del task
    assert store.release_calls == 0 and not await store.is_locked("cl")


@helpers.async_test
async def test_subagents_store_raw_wrappers_and_invalid_codec(tmp_path: Path) -> None:
    async def _ret(*_args: object, value: object = None) -> object:
        return value

    seen_parents: list[str] = []
    parent, custom = Store(), Store()
    file_sub = FileStore(tmp_path / "sub")
    for tag, child in (("f", file_sub), ("m", MemStore()), ("c", custom)):
        parent.subagents_hook = lambda pid, c=child: (seen_parents.append(pid), c)[1]
        assert await helpers.save_via_subagents(parent, f"p-{tag}", tag) is True
        assert await child.contains_session(tag)
        assert not await parent.contains_session(tag)
    assert seen_parents == ["p-f", "p-m", "p-c"] and custom.append_calls >= 1
    ops = "append_journal replace_journal delete_session put_blob get_blob delete_blob"
    bad = SimpleNamespace(**dict.fromkeys(ops.split(), _ret))
    bad.subagents_store = lambda _: 123
    bad.supports_blobs, bad.store_identity = lambda: False, lambda: None
    bad.read_journal = lambda *_: _ret(value="x")
    bad.acquire_lock = lambda *_: _ret(value=1)
    parent.subagents_hook = _raise_subagent
    for cand in (helpers.MinimalJournalStore(), parent, bad):
        assert await helpers.save_via_subagents(cand, "p-none", "c-none") is False
    for sid, store in (("rw-f", FileStore(tmp_path / "rw")), ("rw-m", MemStore())):
        raw = fake_builder(sid, store).build()
        await raw.save_session()
        assert await store.is_locked(sid) and await store.contains_session(sid)
        await raw.close()
        assert not await store.is_locked(sid)
    res_bad = fake_builder("br", bad, lock=False).resume()
    read_raw = await expect_err(NativeMerryError, res_bad)
    lock_raw = await expect_err(NativeMerryError, fake_builder("bl", bad).open())
    assert "bytes or None" in _decode_native_error(read_raw).info.message
    assert "SessionLock" in _decode_native_error(lock_raw).info.message
    policy = merry.CompactionPolicy(retained_model_turns=1)
    bad.read_journal, bad.supports_blobs = _ret, lambda: True
    bad.acquire_lock = lambda *_: _ret(value=SimpleNamespace(release=_ret))
    agent, _ = await open_fake("bb", bad, ["p"] * 3, ["s1", "s2"], mode="archive")
    async with agent:
        for _ in range(3):
            await agent.run("t")
        bad_blobs = (("a/x", True, "size_bytes"), ("../x", 10, "invalid blob key"))
        for key, size, msg in bad_blobs:
            entry = SimpleNamespace(key=key, size_bytes=size)
            bad.list_blobs = lambda *_, e=entry: _ret(value=[e])
            err = await expect_err(merry.MerryError, agent.compact(policy=policy))
            assert msg in err.info.message
