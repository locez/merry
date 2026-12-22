"""Deterministic tests for native and custom SessionStore implementations."""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable
from pathlib import Path

import pytest
from _session_store_helpers import (
    MINIMAL_PNG,
    MinimalJournalStore,
    ProxySessionStore,
    SimulatedRedisStore,
    dummy_provider,
)
from _support import (
    open_compaction_agent,
    open_scripted_turns_agent,
    scripted_turns_agent,
    seed_image_session,
)

import merry


def _call_unchecked(
    fn: Callable[..., object], *args: object, **kwargs: object
) -> object:
    return fn(*args, **kwargs)


async def _await_unchecked(
    fn: Callable[..., Awaitable[object]], *args: object, **kwargs: object
) -> object:
    return await fn(*args, **kwargs)


class _BytesPath:
    def __fspath__(self) -> bytes:
        return b"/tmp/invalid-bytes-path"


def test_file_session_store_lifecycle_shorthand_and_validation(tmp_path: Path) -> None:
    root = tmp_path / "file-store"
    store = merry.FileSessionStore(root)
    assert store.path == root

    # Blank / NUL paths raise MerryConfigError; non-str / bytes / PathLike[bytes] raise TypeError.
    for bad_path in ("", "   ", "bad\x00path"):
        with pytest.raises(merry.MerryConfigError):
            merry.FileSessionStore(bad_path)
    for invalid_type in (b"/tmp/bytes", 123, True, None, _BytesPath(), object()):
        with pytest.raises(TypeError):
            _call_unchecked(merry.FileSessionStore, invalid_type)
        with pytest.raises(TypeError):
            _call_unchecked(merry.AgentBuilder("bad-store").session_store, invalid_type)

    async def scenario() -> None:
        assert not await store.contains_session("file-1")
        assert not await store.is_locked("file-1")

        for op in (store.contains_session, store.delete_session, store.is_locked):
            with pytest.raises(TypeError, match="session_id"):
                await _await_unchecked(op, 123)

        # PathInput shorthand and explicit FileSessionStore interoperate seamlessly.
        async with merry.Agent(
            session_id="file-1",
            provider=dummy_provider(),
            session_store=root,
        ) as agent:
            assert await store.is_locked("file-1")
            await agent.save_session()
            assert await store.contains_session("file-1")

            with pytest.raises(merry.MerrySessionLockedError) as locked_err:
                await store.delete_session("file-1")
            assert locked_err.value.code == "session_already_reserved"

            with pytest.raises(merry.MerrySessionLockedError):
                merry.Agent(
                    session_id="file-1",
                    provider=dummy_provider(),
                    session_store=store,
                )

        assert not await store.is_locked("file-1")
        assert await store.contains_session("file-1")
        async with merry.Agent.resume(
            "file-1",
            provider=dummy_provider(),
            session_store=store,
        ) as resumed:
            assert resumed.session_id == "file-1"
            assert await store.is_locked("file-1")

        await store.delete_session("file-1")
        assert not await store.contains_session("file-1")
        # Idempotent delete when already absent.
        await store.delete_session("file-1")

    asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))


def test_in_memory_session_store_zero_disk_lifecycle(tmp_path: Path) -> None:
    store = merry.InMemorySessionStore()

    async def scenario() -> None:
        assert not await store.contains_session("mem-1")
        assert not await store.is_locked("mem-1")

        with pytest.raises(TypeError, match="session_id"):
            await _await_unchecked(store.contains_session, None)

        agent = scripted_turns_agent(
            turns=[{"kind": "text", "text": "in-memory reply"}],
            session_store=store,
            session_id="mem-1",
        )
        async with agent:
            assert await store.is_locked("mem-1")
            result = await agent.run("hello memory")
            assert result.final_output == "in-memory reply"
            assert await store.contains_session("mem-1")
            with pytest.raises(merry.MerrySessionLockedError):
                await store.delete_session("mem-1")

        assert not await store.is_locked("mem-1")
        assert list(tmp_path.iterdir()) == []

        resumed = await open_scripted_turns_agent(
            turns=[{"kind": "text", "text": "resumed reply"}],
            session_store=store,
            resume=True,
            session_id="mem-1",
        )
        async with resumed:
            result = await resumed.run("continue")
            assert result.final_output == "resumed reply"

        await store.delete_session("mem-1")
        assert not await store.contains_session("mem-1")

    asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))


def test_session_store_value_and_error_types_validate_inputs() -> None:
    entry = merry.SessionBlobEntry(key="archive/seg_0001.jsonl", size_bytes=0)
    assert entry.key == "archive/seg_0001.jsonl"
    assert entry.size_bytes == 0

    with pytest.raises(TypeError):
        _call_unchecked(merry.SessionBlobEntry, 123, 10)
    with pytest.raises(ValueError, match="blank"):
        merry.SessionBlobEntry(key="   ", size_bytes=1)
    with pytest.raises(ValueError, match="control"):
        merry.SessionBlobEntry(key="archive/bad\nkey", size_bytes=1)
    with pytest.raises(TypeError):
        merry.SessionBlobEntry(key="archive/seg_0001.jsonl", size_bytes=True)
    with pytest.raises(ValueError, match="non-negative"):
        merry.SessionBlobEntry(key="archive/seg_0001.jsonl", size_bytes=-1)

    err = merry.SessionStoreBackendError("redis timeout", retryable=True)
    assert err.message == "redis timeout"
    assert err.retryable is True
    with pytest.raises(TypeError):
        _call_unchecked(merry.SessionStoreBackendError, 123)
    with pytest.raises(TypeError):
        _call_unchecked(merry.SessionStoreBackendError, "oops", retryable=1)

    locked = merry.MerrySessionLockedError.for_session("sess-42")
    assert locked.code == "session_already_reserved"
    assert locked.domain == "runtime"
    assert locked.retryability == "retryable"
    assert locked.info.context == {"session_id": "sess-42"}
    with pytest.raises(ValueError, match="blank"):
        merry.MerrySessionLockedError.for_session("   ")
    with pytest.raises(TypeError):
        _call_unchecked(merry.MerrySessionLockedError.for_session, 42)


def test_minimal_four_method_store_capabilities_and_fail_closed_matrix() -> None:
    minimal = MinimalJournalStore()
    assert minimal.supports_blobs() is False

    proxy_no_blobs = ProxySessionStore(minimal)
    assert proxy_no_blobs.supports_blobs() is False

    full = SimulatedRedisStore()
    assert full.supports_blobs() is True
    assert ProxySessionStore(full).supports_blobs() is True

    # Sync Agent(...) with custom async store fails closed when session_lock=True.
    with pytest.raises(merry.MerryConfigError) as sync_lock_err:
        merry.Agent(
            session_id="min-sync-locked",
            provider=dummy_provider(),
            session_store=minimal,
            session_lock=True,
        )
    assert sync_lock_err.value.code == "session_async_lock_required"

    # Sync Agent(...) with session_lock=False succeeds without network I/O.
    sync_unlocked = merry.Agent(
        session_id="min-sync-unlocked",
        provider=dummy_provider(),
        session_store=minimal,
        session_lock=False,
    )
    assert sync_unlocked.session_id == "min-sync-unlocked"

    async def scenario() -> None:
        await sync_unlocked.close()

        # Async open with session_lock=True without acquire_lock fails closed.
        with pytest.raises(merry.MerryConfigError) as lock_unsupported:
            async with merry.Agent.open(
                session_id="min-no-lock",
                provider=dummy_provider(),
                session_store=minimal,
                session_lock=True,
            ):
                pass
        assert lock_unsupported.value.code == "session_lock_unsupported"

        # Explicit HistoryRetention.archive() fails closed on non-blob and proxy-non-blob stores.
        for sid, non_blob_store in (
            ("min-explicit-archive", minimal),
            ("proxy-explicit-archive", proxy_no_blobs),
        ):
            with pytest.raises(merry.MerryConfigError) as archive_unsupported:
                async with merry.Agent.open(
                    session_id=sid,
                    provider=dummy_provider(),
                    session_store=non_blob_store,
                    session_lock=False,
                    history_retention=merry.HistoryRetention.archive(),
                ):
                    pass
            assert archive_unsupported.value.code == "session_store_unsupported"

        # Default HistoryRetention (not explicit): keeps full history inline without pruning.
        agent_default, _ = await open_compaction_agent(
            "min-default-retention",
            primary_responses=["r1", "r2", "r3"],
            compaction_responses=["summary-default"],
            compaction=merry.CompactionConfig.disabled(retained_model_turns=1),
            session_store=minimal,
            session_lock=False,
        )
        async with agent_default:
            for prompt in ("turn 1", "turn 2", "turn 3"):
                await agent_default.run(prompt)
            before_replace = minimal.replace_calls
            outcome = await agent_default.compact(
                policy=merry.CompactionPolicy(retained_model_turns=1)
            )
            assert outcome is not None
            assert minimal.replace_calls == before_replace
            assert minimal.append_calls > 0
            assert await minimal.contains_session("min-default-retention")

        # Explicit HistoryRetention.context_only(): compacts and prunes via replace_journal.
        agent_ctx, _ = await open_compaction_agent(
            "min-context-only",
            primary_responses=["c1", "c2", "c3"],
            compaction_responses=["summary-ctx"],
            compaction=merry.CompactionConfig.disabled(retained_model_turns=1),
            session_store=minimal,
            session_lock=False,
            history_retention=merry.HistoryRetention.context_only(),
        )
        async with agent_ctx:
            for prompt in ("turn 1", "turn 2", "turn 3"):
                await agent_ctx.run(prompt)
            before_replace = minimal.replace_calls
            outcome = await agent_ctx.compact(
                policy=merry.CompactionPolicy(retained_model_turns=1)
            )
            assert outcome is not None
            assert minimal.replace_calls == before_replace + 1

    asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))


def test_simulated_redis_open_resume_cursor_reuse_and_cross_store_export(
    tmp_path: Path,
) -> None:
    store = SimulatedRedisStore()
    file_backup = merry.FileSessionStore(tmp_path / "exported")
    mem_backup = merry.InMemorySessionStore()

    async def scenario() -> None:
        # Agent.open via async with + explicit save + PendingAgent reuse error.
        pending = merry.Agent.open(
            session_id="redis-open-1",
            provider=dummy_provider(),
            session_store=store,
        )
        async with pending as opened:
            assert opened.session_id == "redis-open-1"
            assert await store.is_locked("redis-open-1")
            await opened.save_session()
            assert await store.contains_session("redis-open-1")
        assert not await store.is_locked("redis-open-1")

        with pytest.raises(merry.MerryRuntimeError) as reused_err:
            await pending
        assert reused_err.value.code == "pending_agent_consumed"
        assert reused_err.value.info.hint is not None
        assert "Agent.open" in reused_err.value.info.hint
        assert "Agent.resume" in reused_err.value.info.hint

        # AgentBuilder.open via direct await + Agent.resume via direct await.
        manual = await (
            merry.Agent.builder("redis-open-2")
            .provider(dummy_provider())
            .session_store(store)
            .open()
        )
        try:
            await manual.save_session()
        finally:
            await manual.close()

        resumed_manual = await merry.Agent.resume(
            "redis-open-2",
            provider=dummy_provider(),
            session_store=store,
        )
        try:
            assert resumed_manual.session_id == "redis-open-2"
        finally:
            await resumed_manual.close()

        # Auto-savepoint, same-object save_session(store) incremental cursor reuse (no redundant append),
        # and cross-backend export from both Agent and AgentRun.
        agent = await open_scripted_turns_agent(
            turns=[
                {"kind": "text", "text": "first turn"},
                {"kind": "text", "text": "second turn"},
            ],
            session_store=store,
            session_id="redis-export",
        )
        async with agent:
            res1 = await agent.run("alpha")
            assert res1.final_output == "first turn"
            appends_after_turn1 = store.append_calls
            assert appends_after_turn1 > 0

            # Same Python object reuses Weak cursor; nothing dirty -> zero new appends.
            await agent.save_session(store)
            assert store.append_calls == appends_after_turn1

            # Cross-store export from Agent to FileSessionStore.
            await agent.save_session(file_backup)
            assert await file_backup.contains_session("redis-export")

            # Cross-store export from AgentRun to InMemorySessionStore at idle boundary.
            async with agent.start_session() as run:
                await run.send("beta")
                async for message in run:
                    if isinstance(message, merry.Event) and isinstance(
                        message.payload, merry.events.AssistantMessagePayload
                    ):
                        assert message.payload.text == "second turn"
                        break
                await run.save_session(mem_backup)
                assert await mem_backup.contains_session("redis-export")

        # Resume from both exported stores cleanly (including AgentBuilder.resume(store)).
        async with (
            merry.Agent.builder("redis-export")
            .provider(dummy_provider())
            .resume(file_backup)
        ) as from_file:
            assert from_file.session_id == "redis-export"

        async with merry.Agent.resume(
            "redis-export",
            provider=dummy_provider(),
            session_store=mem_backup,
        ) as from_mem:
            assert from_mem.session_id == "redis-export"

        with pytest.raises(TypeError):
            await _await_unchecked(
                merry.Agent.builder("bad-resume").provider(dummy_provider()).resume,
                123,
            )

    asyncio.run(asyncio.wait_for(scenario(), timeout=15.0))


def test_compaction_rotation_archive_and_context_only_image_gc() -> None:
    async def scenario() -> None:
        # 1. HistoryRetention.archive(): rotates archive blobs and keeps archived image blob.
        archive_store = SimulatedRedisStore(identity="sim:archive")
        sid_archive = "img-archive"
        await seed_image_session(
            sid_archive,
            archive_store,
            text="inspect screenshot [Image #1]",
            label="[Image #1]",
            png_bytes=MINIMAL_PNG,
            reply_text="Observed screenshot.",
        )
        initial_images = [
            key for key in archive_store.blobs[sid_archive] if key.startswith("images/")
        ]
        assert len(initial_images) == 1

        agent, recorder = await open_compaction_agent(
            sid_archive,
            primary_responses=["follow-up 1", "follow-up 2"],
            compaction_responses=["archived summary with screenshot context"],
            compaction=merry.CompactionConfig.disabled(retained_model_turns=1),
            session_store=archive_store,
            history_retention=merry.HistoryRetention.archive(),
            resume=True,
        )
        async with agent:
            await agent.run("second turn")
            await agent.run("third turn")
            # Resumed model request received the reloaded seeded image blob.
            primary_reqs = [
                req for req in recorder.requests() if req["role"] == "primary"
            ]
            assert primary_reqs[0]["image_count"] == 1

            outcome = await agent.compact(
                policy=merry.CompactionPolicy(retained_model_turns=1)
            )
            assert outcome is not None

        archive_keys = set(archive_store.blobs[sid_archive].keys())
        assert "archive/seg_0001.jsonl" in archive_keys
        assert "archive/seg_0001.md" in archive_keys
        assert "archive/INDEX.md" in archive_keys
        assert initial_images[0] in archive_keys
        assert archive_store.replace_calls >= 1

        # Verify journal lines remain valid JSON after compaction rotation.
        journal_lines = [
            line
            for line in archive_store.journals[sid_archive].decode("utf-8").splitlines()
            if line.strip()
        ]
        assert len(journal_lines) >= 2
        for line in journal_lines:
            json.loads(line)

        # 2. HistoryRetention.context_only(): orphan image blob is GC'd via delete_blob.
        ctx_store = SimulatedRedisStore(identity="sim:ctx")
        sid_ctx = "img-ctx-gc"
        await seed_image_session(
            sid_ctx,
            ctx_store,
            text="temporary screenshot [Image #1]",
            label="[Image #1]",
            png_bytes=MINIMAL_PNG,
            reply_text="Observed temporary screenshot.",
        )
        seeded_img = next(
            key for key in ctx_store.blobs[sid_ctx] if key.startswith("images/")
        )

        ctx_agent, _ = await open_compaction_agent(
            sid_ctx,
            primary_responses=["next 1", "next 2"],
            compaction_responses=["context-only summary"],
            compaction=merry.CompactionConfig.disabled(retained_model_turns=1),
            session_store=ctx_store,
            history_retention=merry.HistoryRetention.context_only(),
            resume=True,
        )
        async with ctx_agent:
            await ctx_agent.run("turn two")
            await ctx_agent.run("turn three")
            outcome = await ctx_agent.compact(
                policy=merry.CompactionPolicy(retained_model_turns=1)
            )
            assert outcome is not None

        assert seeded_img in ctx_store.delete_blob_calls
        assert seeded_img not in ctx_store.blobs.get(sid_ctx, {})
        assert not any(
            k.startswith("archive/") for k in ctx_store.blobs.get(sid_ctx, {})
        )

    asyncio.run(asyncio.wait_for(scenario(), timeout=15.0))
