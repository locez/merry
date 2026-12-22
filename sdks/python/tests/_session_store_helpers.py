"""Shared native test factories and pure-Python fake SessionStores."""

from __future__ import annotations

import asyncio
import json
import struct
import zlib
from collections.abc import Awaitable, Callable, Generator, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from typing import Protocol, runtime_checkable
from uuid import uuid4

import merry
from merry import _merry
from merry._errors import NativeMerryError, _decode_native_error
from merry._json import JsonObject, JsonValue, dump_json
from merry._session_store import SessionStoreInput, resolve_store_arg
from merry._tools import ToolRegistration


def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def make_test_png(rgba: tuple[int, int, int, int] = (255, 0, 0, 255)) -> bytes:
    """Build a valid minimal 1x1 RGBA PNG byte payload without external dependencies."""

    ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0)
    raw = b"\x00" + bytes(rgba)
    idat = zlib.compress(raw)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


MINIMAL_PNG = make_test_png()


def dummy_provider() -> merry.OpenAICompatible:
    return merry.OpenAICompatible(
        api_key="sk-test",
        model="gpt-test",
        base_url="https://api.example.test/v1",
    )


@contextmanager
def two_loops() -> Generator[
    tuple[asyncio.AbstractEventLoop, asyncio.AbstractEventLoop]
]:
    first, second = asyncio.new_event_loop(), asyncio.new_event_loop()
    try:
        yield first, second
    finally:
        for loop in (first, second):
            if not loop.is_closed():
                loop.close()


@runtime_checkable
class _RecordedRequestsProtocol(Protocol):
    def requests_json(self) -> str: ...


class CompactionRecorder:
    """Typed reader for recorded requests emitted by the Rust compaction test provider."""

    def __init__(self, native: _RecordedRequestsProtocol) -> None:
        self._native = native

    def requests(self) -> list[JsonObject]:
        raw: object = json.loads(self._native.requests_json())
        if not isinstance(raw, list):
            raise TypeError("recorded requests payload must be a list")
        result: list[JsonObject] = []
        for item in raw:
            if not isinstance(item, dict):
                raise TypeError("recorded request entry must be a dict")
            result.append(item)
        return result


@runtime_checkable
class _OpenScriptedTurnsFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        turns_json: str,
        tool_names: list[str],
        session_store: object | None = None,
        session_lock: bool = True,
        resume: bool = False,
        /,
    ) -> Awaitable[_merry.Agent]: ...


@runtime_checkable
class _OpenCompactionAgentFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        primary_responses: list[str],
        compaction_responses: list[str] | None = None,
        compaction_context_window_tokens: int | None = None,
        explicit_context_window_tokens: int | None = None,
        compaction_config_json: str | None = None,
        session_store: object | None = None,
        session_lock: bool = True,
        history_retention_mode: str | None = None,
        history_retention_max_segments: int | None = None,
        history_retention_max_bytes: int | None = None,
        history_retention_export_markdown: bool | None = None,
        resume: bool = False,
        /,
    ) -> Awaitable[tuple[_merry.Agent, _RecordedRequestsProtocol]]: ...


@runtime_checkable
class _SeedImageSessionFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        store: object,
        text: str,
        label: str,
        png_bytes: bytes,
        width: int,
        height: int,
        reply_text: str | None = None,
        /,
    ) -> Awaitable[None]: ...


@runtime_checkable
class _SaveViaSubagentsStoreFactory(Protocol):
    def __call__(
        self,
        parent_store: object,
        parent_session_id: str,
        child_session_id: str,
        /,
    ) -> Awaitable[bool]: ...


async def open_scripted_turns_agent(
    turns: Sequence[JsonValue],
    *,
    tools: Sequence[ToolRegistration] = (),
    session_store: SessionStoreInput | None = None,
    session_lock: bool = True,
    resume: bool = False,
    session_id: str = "python-open-scripted-turns",
) -> merry.Agent:
    factory: object = getattr(_merry, "test_open_agent_with_scripted_turns", None)
    if not isinstance(factory, _OpenScriptedTurnsFactory):
        raise TypeError("test-utils native extension is required")
    turns_json = json.dumps(list(turns), ensure_ascii=False, separators=(",", ":"))
    resolved = None if session_store is None else resolve_store_arg(session_store)
    try:
        native = await factory(
            session_id,
            turns_json,
            [item.name for item in tools],
            resolved,
            session_lock,
            resume,
        )
    except NativeMerryError as error:
        raise _decode_native_error(error) from error
    return merry.Agent._from_native(native, tools=tuple(tools))


async def open_compaction_agent(
    session_id: str,
    primary_responses: Sequence[str],
    *,
    compaction_responses: Sequence[str] | None = None,
    compaction_context_window_tokens: int | None = None,
    explicit_context_window_tokens: int | None = None,
    compaction: merry.CompactionConfig | None = None,
    session_store: SessionStoreInput | None = None,
    session_lock: bool = True,
    history_retention: merry.HistoryRetention | None = None,
    resume: bool = False,
) -> tuple[merry.Agent, CompactionRecorder]:
    factory: object = getattr(_merry, "test_open_agent_for_compaction", None)
    if not isinstance(factory, _OpenCompactionAgentFactory):
        raise TypeError("test-utils native extension is required")
    compaction_json = (
        None
        if compaction is None
        else dump_json(compaction.to_wire(), "compaction config")
    )
    resolved = None if session_store is None else resolve_store_arg(session_store)
    try:
        native_agent, native_recorder = await factory(
            session_id,
            list(primary_responses),
            None if compaction_responses is None else list(compaction_responses),
            compaction_context_window_tokens,
            explicit_context_window_tokens,
            compaction_json,
            resolved,
            session_lock,
            None if history_retention is None else history_retention.mode.value,
            None if history_retention is None else history_retention.max_segments,
            None if history_retention is None else history_retention.max_bytes,
            None if history_retention is None else history_retention.export_markdown,
            resume,
        )
    except NativeMerryError as error:
        raise _decode_native_error(error) from error
    return merry.Agent._from_native(native_agent), CompactionRecorder(native_recorder)


async def seed_image_session(
    session_id: str,
    store: SessionStoreInput,
    *,
    text: str,
    label: str,
    png_bytes: bytes,
    width: int = 1,
    height: int = 1,
    reply_text: str | None = None,
) -> None:
    factory: object = getattr(_merry, "test_seed_image_session", None)
    if not isinstance(factory, _SeedImageSessionFactory):
        raise TypeError("test-utils native extension is required")
    try:
        await factory(
            session_id,
            resolve_store_arg(store),
            text,
            label,
            png_bytes,
            width,
            height,
            reply_text,
        )
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


async def save_via_subagents_store(
    parent_store: object,
    parent_session_id: str,
    child_session_id: str,
) -> bool:
    factory: object = getattr(_merry, "test_save_via_subagents_store", None)
    if not isinstance(factory, _SaveViaSubagentsStoreFactory):
        raise TypeError("test-utils native extension is required")
    try:
        return await factory(parent_store, parent_session_id, child_session_id)
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


class MinimalJournalStore(merry.SessionStore):
    """4-method minimal SessionStore subclass (`supports_blobs() is False`, no locking)."""

    def __init__(self) -> None:
        self.journals: dict[str, bytes] = {}
        self.read_calls = 0
        self.append_calls = 0
        self.replace_calls = 0
        self.delete_calls = 0

    async def read_journal(self, session_id: str) -> bytes | None:
        self.read_calls += 1
        return self.journals.get(session_id)

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        self.append_calls += 1
        existing = self.journals.get(session_id)
        if not existing:
            self.journals[session_id] = header + commit
        else:
            self.journals[session_id] = existing + commit

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        self.replace_calls += 1
        self.journals[session_id] = data

    async def delete_session(self, session_id: str) -> None:
        self.delete_calls += 1
        self.journals.pop(session_id, None)


class ProxySessionStore(merry.SessionStore):
    """Wrapper demonstrating forwarding the 4 blob methods + `supports_blobs()` override."""

    def __init__(self, inner: merry.SessionStore) -> None:
        self._inner = inner

    def supports_blobs(self) -> bool:
        return self._inner.supports_blobs()

    async def read_journal(self, session_id: str) -> bytes | None:
        return await self._inner.read_journal(session_id)

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        await self._inner.append_journal(session_id, header, commit)

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        await self._inner.replace_journal(session_id, data)

    async def delete_session(self, session_id: str) -> None:
        await self._inner.delete_session(session_id)

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        await self._inner.put_blob(session_id, key, data)

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        return await self._inner.get_blob(session_id, key)

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[merry.SessionBlobEntry]:
        return await self._inner.list_blobs(session_id, prefix)

    async def delete_blob(self, session_id: str, key: str) -> None:
        await self._inner.delete_blob(session_id, key)


class _SimulatedLock:
    def __init__(self, store: SimulatedRedisStore, session_id: str, token: str) -> None:
        self._store = store
        self._session_id = session_id
        self._token = token
        self._released = False

    async def release(self) -> None:
        if self._released:
            return
        self._released = True
        self._store.release_calls += 1
        if self._store.release_started is not None:
            self._store.release_started.set()
        if self._store.release_gate is not None:
            await self._store.release_gate.wait()
        if self._store.locks.get(self._session_id) == self._token:
            self._store.locks.pop(self._session_id, None)
        if self._store.release_completed is not None:
            self._store.release_completed.set()


SubagentStore = merry.SessionStore | merry.FileSessionStore | merry.InMemorySessionStore
SubagentFactory = Callable[[str], SubagentStore | None]


class SimulatedRedisStore(merry.SessionStore):
    """Pure-Python Redis-style async store with journals, blobs, locks, and instrumentation."""

    def __init__(
        self,
        *,
        identity: str | None = None,
        context_var: ContextVar[str | None] | None = None,
        subagent_factory: SubagentFactory | None = None,
        release_started: asyncio.Event | None = None,
        release_gate: asyncio.Event | None = None,
        release_completed: asyncio.Event | None = None,
    ) -> None:
        self._identity = identity
        self._context_var = context_var
        self._subagent_factory = subagent_factory
        self.journals: dict[str, bytes] = {}
        self.blobs: dict[str, dict[str, bytes]] = {}
        self.locks: dict[str, str] = {}
        self.read_calls = 0
        self.append_calls = 0
        self.replace_calls = 0
        self.put_blob_calls: list[str] = []
        self.delete_blob_calls: list[str] = []
        self.release_calls = 0
        self.observed_context_values: list[str | None] = []
        self.observed_loop_ids: list[int] = []
        self.acquire_started: asyncio.Event | None = None
        self.acquire_gate: asyncio.Event | None = None
        self.acquire_cancelled = False
        self.acquire_cancelled_event: asyncio.Event | None = None
        self.release_started: asyncio.Event | None = release_started
        self.release_gate: asyncio.Event | None = release_gate
        self.release_completed: asyncio.Event | None = release_completed

    def _record_call_context(self) -> None:
        self.observed_loop_ids.append(id(asyncio.get_running_loop()))
        if self._context_var is not None:
            self.observed_context_values.append(self._context_var.get())

    def store_identity(self) -> str | None:
        return self._identity

    def subagents_store(self, parent_session_id: str) -> SubagentStore | None:
        if self._subagent_factory is not None:
            return self._subagent_factory(parent_session_id)
        return None

    async def read_journal(self, session_id: str) -> bytes | None:
        self._record_call_context()
        self.read_calls += 1
        return self.journals.get(session_id)

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        self._record_call_context()
        self.append_calls += 1
        existing = self.journals.get(session_id)
        if not existing:
            self.journals[session_id] = header + commit
        else:
            self.journals[session_id] = existing + commit

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        self._record_call_context()
        self.replace_calls += 1
        self.journals[session_id] = data

    async def contains_session(self, session_id: str) -> bool:
        self._record_call_context()
        return session_id in self.journals

    async def delete_session(self, session_id: str) -> None:
        self._record_call_context()
        if session_id in self.locks:
            raise merry.MerrySessionLockedError.for_session(session_id)
        self.journals.pop(session_id, None)
        self.blobs.pop(session_id, None)

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        self._record_call_context()
        self.put_blob_calls.append(key)
        self.blobs.setdefault(session_id, {})[key] = data

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        self._record_call_context()
        return self.blobs.get(session_id, {}).get(key)

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[merry.SessionBlobEntry]:
        self._record_call_context()
        session_blobs = self.blobs.get(session_id, {})
        return [
            merry.SessionBlobEntry(key=key, size_bytes=len(payload))
            for key, payload in sorted(session_blobs.items())
            if key.startswith(prefix)
        ]

    async def delete_blob(self, session_id: str, key: str) -> None:
        self._record_call_context()
        self.delete_blob_calls.append(key)
        session_blobs = self.blobs.get(session_id)
        if session_blobs is not None:
            session_blobs.pop(key, None)

    async def acquire_lock(self, session_id: str) -> merry.SessionLock:
        self._record_call_context()
        if self.acquire_started is not None:
            self.acquire_started.set()
        if self.acquire_gate is not None:
            try:
                await self.acquire_gate.wait()
            except asyncio.CancelledError:
                self.acquire_cancelled = True
                if self.acquire_cancelled_event is not None:
                    self.acquire_cancelled_event.set()
                raise
        if session_id in self.locks:
            raise merry.MerrySessionLockedError.for_session(session_id)
        token = uuid4().hex
        self.locks[session_id] = token
        return _SimulatedLock(self, session_id, token)

    async def is_locked(self, session_id: str) -> bool:
        self._record_call_context()
        return session_id in self.locks
