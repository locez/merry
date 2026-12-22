"""Async bridge, lock concurrency, cancellation, and error round-trip tests for SessionStore."""

from __future__ import annotations

import asyncio
import gc
import sys
import time
import warnings
from collections.abc import Generator, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from pathlib import Path

import pytest
from _session_store_helpers import (
    CompactionRecorder,
    MinimalJournalStore,
    SimulatedRedisStore,
    SubagentStore,
    dummy_provider,
    save_via_subagents_store,
    two_loops,
)
from _support import open_compaction_agent, open_scripted_turns_agent
from pydantic import BaseModel

import merry
from merry import _merry
from merry._errors import NativeMerryError, _decode_native_error

_REQUEST_TRACE_ID: ContextVar[str | None] = ContextVar(
    "merry_store_trace_id", default=None
)


@contextmanager
def _assert_no_runtime_warnings() -> Generator[None]:
    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", RuntimeWarning)
        yield
        gc.collect()
    assert [w for w in recorded if issubclass(w.category, RuntimeWarning)] == []


def _raise_subagent(_parent_session_id: str) -> None:
    raise RuntimeError("subagent factory failed")


def _native_builder(
    session_id: str, store: object, *, session_lock: bool = True
) -> _merry.AgentBuilder:
    builder = _merry.AgentBuilder(session_id)
    builder.with_openai_compatible("sk-test", "gpt-test", "https://api.example.test/v1")
    builder.with_session_store(store)
    if not session_lock:
        builder.with_session_lock(False)
    return builder


class _ErrorInjectingStore(SimulatedRedisStore):
    def __init__(self, error: BaseException) -> None:
        super().__init__()
        self._error = error

    async def read_journal(self, session_id: str) -> bytes | None:
        raise self._error


@dataclass(frozen=True, slots=True)
class _BoolSizeBlobEntry(merry.SessionBlobEntry):
    """Test subclass bypassing Python `__post_init__` so bool `size_bytes` reaches Rust."""

    def __post_init__(self) -> None:
        pass


class _MalformedBlobStore(SimulatedRedisStore):
    def __init__(self, entries: Sequence[merry.SessionBlobEntry]) -> None:
        super().__init__()
        self._entries = entries

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[merry.SessionBlobEntry]:
        return self._entries


class _BadNativeReadStore:
    """Duck-typed store returning invalid values to test Rust codec & subagent validation."""

    def supports_blobs(self) -> bool:
        return False

    def store_identity(self) -> str | None:
        return None

    async def read_journal(self, session_id: str) -> str:
        return "not-bytes"

    async def append_journal(self, _sid: str, _hdr: bytes, _commit: bytes) -> None:
        return None

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        return None

    async def delete_session(self, session_id: str) -> None:
        return None

    async def acquire_lock(self, session_id: str) -> object:
        return object()

    def subagents_store(self, parent_session_id: str) -> int:
        return 123


class _BlockingLoopAppendStore(SimulatedRedisStore):
    def __init__(self, blocked_loop_id: int) -> None:
        super().__init__()
        self._blocked_loop_id = blocked_loop_id
        self.append_started = asyncio.Event()

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        if id(asyncio.get_running_loop()) == self._blocked_loop_id:
            self.append_started.set()
            await asyncio.Event().wait()
        await super().append_journal(session_id, header, commit)


def test_distributed_lock_contention_concurrent_close_and_gc_drop_release() -> None:
    async def scenario() -> None:
        # 1. Contention round-trips as MerrySessionLockedError and releases deterministically on close.
        started, gate = asyncio.Event(), asyncio.Event()
        store = SimulatedRedisStore(release_started=started, release_gate=gate)
        agent = await merry.Agent.open(
            session_id="dist-lock-1", provider=dummy_provider(), session_store=store
        )
        assert await store.is_locked("dist-lock-1")

        with pytest.raises(merry.MerrySessionLockedError) as lock_err:
            await merry.Agent.open(
                session_id="dist-lock-1", provider=dummy_provider(), session_store=store
            )
        assert lock_err.value.code == "session_already_reserved"
        assert lock_err.value.domain == "runtime"
        assert lock_err.value.retryability == "retryable"
        assert lock_err.value.info.context == {"session_id": "dist-lock-1"}

        with pytest.raises(merry.MerrySessionLockedError) as delete_err:
            await store.delete_session("dist-lock-1")
        assert delete_err.value.code == "session_already_reserved"

        # 2. Concurrent agent.close() deterministically serializes on close_lock while release() is in flight.
        close_1 = asyncio.create_task(agent.close())
        await asyncio.wait_for(started.wait(), timeout=2.0)
        close_2 = asyncio.create_task(agent.close())
        await asyncio.sleep(0)
        await asyncio.sleep(0)
        assert not close_2.done()
        gate.set()
        await asyncio.gather(close_1, close_2)
        assert agent.closed and store.release_calls == 1
        assert not await store.is_locked("dist-lock-1")

        # 3. GC Drop fallback releases lock without RuntimeWarning when close() is omitted.
        with _assert_no_runtime_warnings():
            completed = asyncio.Event()
            drop_store = SimulatedRedisStore(release_completed=completed)

            async def leak_handle() -> None:
                leaked = await merry.Agent.open(
                    session_id="dist-drop",
                    provider=dummy_provider(),
                    session_store=drop_store,
                )
                assert await drop_store.is_locked("dist-drop")
                del leaked

            await leak_handle()
            gc.collect()
            await asyncio.wait_for(completed.wait(), timeout=2.0)
            await asyncio.sleep(0)
            assert not await drop_store.is_locked("dist-drop")
            assert drop_store.release_calls == 1

    asyncio.run(asyncio.wait_for(scenario(), timeout=15.0))


def test_backend_error_retryability_and_control_char_sanitization() -> None:
    backend = merry.SessionStoreBackendError
    cases: tuple[tuple[str, BaseException, str, tuple[str, ...], str | None], ...] = (
        (
            "err-retryable",
            backend("redis\x00 connection\r\nreset\tby peer", retryable=True),
            "retryable",
            ("\x00", "\r", "\n"),
            "redis",
        ),
        (
            "err-fatal",
            backend("permanent schema mismatch", retryable=False),
            "not_retryable",
            (),
            None,
        ),
        (
            "err-plain",
            RuntimeError("boom\x07line2\n"),
            "not_retryable",
            ("\x07", "\n"),
            None,
        ),
    )

    async def scenario() -> None:
        for sid, injected, expected_retry, forbidden_chars, expected_sub in cases:
            with pytest.raises(merry.MerryRuntimeError) as err:
                await merry.Agent.resume(
                    sid,
                    provider=dummy_provider(),
                    session_store=_ErrorInjectingStore(injected),
                    session_lock=False,
                )
            assert err.value.code == "session_store"
            assert err.value.retryability == expected_retry
            for ch in forbidden_chars:
                assert ch not in err.value.info.message
            if expected_sub is not None:
                assert expected_sub in err.value.info.message

    asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))


def test_multi_loop_reuse_eager_task_factory_and_contextvar_preservation() -> None:
    store = SimulatedRedisStore(context_var=_REQUEST_TRACE_ID)

    async def loop_one() -> merry.Agent:
        token = _REQUEST_TRACE_ID.set("trace-loop-1")
        try:
            agent = await open_scripted_turns_agent(
                [
                    {"kind": "text", "text": "loop1 reply"},
                    {"kind": "text", "text": "loop2 reply"},
                ],
                session_store=store,
                session_id="multi-loop-ctx",
            )
            assert (await agent.run("first")).final_output == "loop1 reply"
            return agent
        finally:
            _REQUEST_TRACE_ID.reset(token)

    agent = asyncio.run(asyncio.wait_for(loop_one(), timeout=10.0))
    assert "trace-loop-1" in store.observed_context_values

    async def loop_two() -> None:
        if sys.version_info >= (3, 12):
            asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
        token = _REQUEST_TRACE_ID.set("trace-loop-2")
        try:
            assert (await agent.run("second")).final_output == "loop2 reply"
            await agent.save_session()
            await agent.close()
        finally:
            _REQUEST_TRACE_ID.reset(token)

    asyncio.run(asyncio.wait_for(loop_two(), timeout=10.0))
    assert len(set(store.observed_loop_ids)) >= 2
    assert "trace-loop-2" in store.observed_context_values and not store.locks


def test_closed_loop_stream_sync_clearing_and_mid_run_fail_fast() -> None:
    with _assert_no_runtime_warnings():
        # 1. Post-close-loop sync stream() clears closed cached loop and succeeds on loop2.
        store_sync = SimulatedRedisStore()
        with two_loops() as (loop1, loop2):
            open_coro = open_scripted_turns_agent(
                [{"kind": "text", "text": "after loop1 reply"}],
                session_store=store_sync,
                session_lock=True,
                session_id="closed-loop-stream",
            )
            agent = loop1.run_until_complete(asyncio.wait_for(open_coro, timeout=5.0))
            loop1.close()

            # Called synchronously outside any running event loop after loop1 closed.
            run = agent.stream("after loop1 closed")

            async def drive_on_loop2() -> str | None:
                async with run:
                    async for _ in run:
                        pass
                    res = await run.result()
                await agent.close()
                return res.final_output

            out = loop2.run_until_complete(
                asyncio.wait_for(drive_on_loop2(), timeout=5.0)
            )
            assert out == "after loop1 reply"
            assert "closed-loop-stream" in store_sync.journals
            assert store_sync.append_calls >= 1 and store_sync.release_calls == 1
            assert id(loop2) in store_sync.observed_loop_ids and not store_sync.locks

        # 2. Mid-run closed-loop fail-fast (v4 Spec §8): Tokio fails fast on closed loop_a
        #    before loop_b ever refreshes locals_tx, then recovers on loop_b without warning.
        expected = ["mid-run-1", "mid-run-2", "mid-run-3"]
        with two_loops() as (loop_a, loop_b):
            store_mid = _BlockingLoopAppendStore(id(loop_a))

            async def start_on_loop_a() -> tuple[
                merry.Agent, merry.AgentRun[BaseModel], CompactionRecorder
            ]:
                agent_a, recorder = await open_compaction_agent(
                    "mid-run-closed-loop",
                    primary_responses=expected,
                    session_store=store_mid,
                    session_lock=True,
                )
                run_a = agent_a.start_session()
                await run_a.send("turn-1")
                await asyncio.wait_for(store_mid.append_started.wait(), timeout=2.0)
                assert len(recorder.requests()) == 1
                await run_a.steer("turn-2")
                await run_a.queue("turn-3")
                return agent_a, run_a, recorder

            agent_a, run_a, recorder = loop_a.run_until_complete(start_on_loop_a())
            tasks = list(asyncio.all_tasks(loop_a))
            assert len(tasks) == 1
            tasks[0].add_done_callback(lambda _done: loop_a.stop())
            tasks[0].cancel()
            loop_a.run_forever()
            assert not asyncio.all_tasks(loop_a) and len(recorder.requests()) < 3
            loop_a.close()

            deadline = time.monotonic() + 5.0
            while len(recorder.requests()) < 3 and time.monotonic() < deadline:
                time.sleep(0.01)
            assert len(recorder.requests()) == 3 and store_mid.append_calls == 0

            async def recover_on_loop_b() -> list[str]:
                replies: list[str] = []
                async for msg in run_a:
                    if isinstance(msg, merry.Event) and isinstance(
                        msg.payload, merry.events.AssistantMessagePayload
                    ):
                        replies.append(msg.payload.text)
                        if len(replies) == 3:
                            break
                await run_a.close()
                await agent_a.save_session()
                await agent_a.close()
                return replies

            replies = loop_b.run_until_complete(
                asyncio.wait_for(recover_on_loop_b(), timeout=5.0)
            )
            assert replies == expected and store_mid.append_calls == 1
            assert "mid-run-closed-loop" in store_mid.journals
            assert id(loop_b) in store_mid.observed_loop_ids
            assert not store_mid.locks and store_mid.release_calls == 1


def test_cancellation_mid_acquire_lock_leaves_no_leaked_lock_or_warning() -> None:
    async def scenario() -> None:
        store = SimulatedRedisStore()
        store.acquire_started = asyncio.Event()
        store.acquire_gate = asyncio.Event()
        store.acquire_cancelled_event = asyncio.Event()

        async def open_locked() -> merry.Agent:
            return await merry.Agent.open(
                session_id="cancel-lock",
                provider=dummy_provider(),
                session_store=store,
            )

        task = asyncio.create_task(open_locked())
        await asyncio.wait_for(store.acquire_started.wait(), timeout=5.0)

        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

        # Rust drop propagates cancellation directly to the awaiting Python coroutine.
        await asyncio.wait_for(store.acquire_cancelled_event.wait(), timeout=5.0)
        assert store.acquire_cancelled is True and store.release_calls == 0
        assert not await store.is_locked("cancel-lock")

    with _assert_no_runtime_warnings():
        asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))


def test_subagents_store_and_native_wrapper_extraction_across_rust(
    tmp_path: Path,
) -> None:
    file_root = tmp_path / "subagents"
    file_child = merry.FileSessionStore(file_root)
    mem_child = merry.InMemorySessionStore()
    custom_child = SimulatedRedisStore(identity="sim:subagent")

    async def scenario() -> None:
        # 1. Rust PySessionStoreAdapter::subagents_store unwraps Python FileSessionStore /
        #    InMemorySessionStore wrappers and wraps custom stores sharing locals_tx.
        observed_parents: list[str] = []
        sub_cases: tuple[tuple[str, SubagentStore], ...] = (
            ("file", file_child),
            ("mem", mem_child),
            ("custom", custom_child),
        )
        for tag, child in sub_cases:

            def _record_subagent(
                parent_session_id: str, target: SubagentStore = child
            ) -> SubagentStore:
                observed_parents.append(parent_session_id)
                return target

            parent = SimulatedRedisStore(subagent_factory=_record_subagent)
            assert (
                await save_via_subagents_store(parent, f"p-{tag}", f"c-{tag}") is True
            )
            assert await child.contains_session(f"c-{tag}")
            assert not await parent.contains_session(f"c-{tag}")
        assert observed_parents == ["p-file", "p-mem", "p-custom"]
        assert any(file_root.iterdir()) and custom_child.append_calls >= 1

        # 2. None, RuntimeError, and invalid return object (123) degrade gracefully to False.
        parent_error = SimulatedRedisStore(subagent_factory=_raise_subagent)
        for parent in (MinimalJournalStore(), parent_error, _BadNativeReadStore()):
            assert await save_via_subagents_store(parent, "p-none", "c-none") is False

        # 3. Direct raw Python wrapper objects passed to _merry.AgentBuilder.with_session_store
        #    exercise try_extract_native_store_object's Python-wrapper unwrapping path.
        for sid, wrapped in (
            ("raw-wrap-file", merry.FileSessionStore(tmp_path / "raw-wrap")),
            ("raw-wrap-mem", merry.InMemorySessionStore()),
        ):
            raw_agent = _native_builder(sid, wrapped).build()
            try:
                assert await wrapped.is_locked(sid)
                await raw_agent.save_session()
                assert await wrapped.contains_session(sid)
            finally:
                await raw_agent.close()
            assert not await wrapped.is_locked(sid)

    asyncio.run(asyncio.wait_for(scenario(), timeout=15.0))


def test_invalid_custom_store_return_values_fail_cleanly_without_panic() -> None:
    async def scenario() -> None:
        bad_store = _BadNativeReadStore()
        # 1-2. Non-bytes from read_journal and invalid lock from acquire_lock fail cleanly.
        for run_op, expected in (
            (
                lambda: _native_builder(
                    "bad-read", bad_store, session_lock=False
                ).resume(),
                "read_journal() must return bytes or None",
            ),
            (lambda: _native_builder("bad-lock", bad_store).open(), "SessionLock"),
        ):
            with pytest.raises(NativeMerryError) as raw_err:
                await run_op()
            decoded = _decode_native_error(raw_err.value)
            assert isinstance(decoded, merry.MerryRuntimeError)
            assert expected in decoded.info.message

        # 3. Bool size_bytes and invalid blob key in list_blobs rejected during compaction archive.
        bad_blob_cases = (
            ([_BoolSizeBlobEntry("archive/seg_0001.jsonl", True)], "size_bytes"),
            ([merry.SessionBlobEntry("../escape.jsonl", 10)], "invalid blob key"),
        )
        for bad_entries, expected_text in bad_blob_cases:
            agent, _ = await open_compaction_agent(
                "bad-blobs",
                primary_responses=["p1", "p2", "p3"],
                compaction_responses=["summary"],
                compaction=merry.CompactionConfig.disabled(retained_model_turns=1),
                session_store=_MalformedBlobStore(bad_entries),
                history_retention=merry.HistoryRetention.archive(),
            )
            async with agent:
                for prompt in ("t1", "t2", "t3"):
                    await agent.run(prompt)
                with pytest.raises(merry.MerryError) as blob_err:
                    await agent.compact(
                        policy=merry.CompactionPolicy(retained_model_turns=1)
                    )
                assert expected_text in blob_err.value.info.message

    asyncio.run(asyncio.wait_for(scenario(), timeout=15.0))
