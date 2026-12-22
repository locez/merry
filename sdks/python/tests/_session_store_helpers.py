from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Generator
from contextlib import closing, contextmanager
from contextvars import ContextVar
from functools import wraps
from typing import Protocol, TypeAlias, TypeVar, runtime_checkable

import pytest
from _support import CompactionRecorder
from _support import _RecordedRequestsProtocol as _Recorded

import merry
from merry import FileSessionStore, InMemorySessionStore, SessionStore
from merry import SessionBlobEntry as BlobEntry
from merry._merry import AgentBuilder as _NativeBuilder

_ErrT = TypeVar("_ErrT", bound=BaseException)
_Loop: TypeAlias = asyncio.AbstractEventLoop
_SubStore: TypeAlias = FileSessionStore | InMemorySessionStore | SessionStore


@runtime_checkable
class _TestApi(Protocol):
    def test_fake_builder(self, *a: object) -> tuple[_NativeBuilder, _Recorded]: ...
    def test_save_via_subagents_store(self, *a: object) -> Awaitable[bool]: ...
    def test_seed_image_session(self, *a: object) -> Awaitable[None]: ...


assert isinstance(merry._merry, _TestApi)
_API: _TestApi = merry._merry
save_via_subagents = _API.test_save_via_subagents_store
seed_image_session = _API.test_seed_image_session
PROVIDER = merry.OpenAICompatible(api_key="k", model="m", base_url="https://x.test/v1")
TRACE: ContextVar[str | None] = ContextVar("merry_store_trace", default=None)
MINIMAL_PNG: bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc```\x00\x00\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82"


def async_test(fn: Callable[..., Awaitable[None]]) -> Callable[..., None]:
    return wraps(fn)(lambda *a, **k: asyncio.run(asyncio.wait_for(fn(*a, **k), 15)))


async def expect_error(
    exc_type: type[_ErrT], target: object, *cases: object, code: str = "", **kw: object
) -> _ErrT:
    for case in cases or ((),):
        args = case if isinstance(case, tuple) else (case,)
        with pytest.raises(exc_type) as info:
            res = target(*args, **kw) if callable(target) else target
            if isinstance(res, Awaitable):
                await res
        val = info.value
        assert not code or (isinstance(val, merry.MerryError) and val.code == code)
    return val


@contextmanager
def two_loops() -> Generator[tuple[_Loop, _Loop]]:
    with closing(asyncio.new_event_loop()) as a, closing(asyncio.new_event_loop()) as b:
        yield a, b


def fake_builder(sid: str, store: object, *, lock: bool = True) -> _NativeBuilder:
    builder, _ = _API.test_fake_builder(sid, ["x"], None)
    builder.with_session_store(store)
    builder.with_session_lock(lock)
    return builder


async def open_fake(
    sid: str,
    store: object,
    primary: list[str],
    compaction: list[str] | None = None,
    *,
    lock: bool = True,
    mode: str | None = None,
    resume: bool = False,
) -> tuple[merry.Agent, CompactionRecorder]:
    builder, rec = _API.test_fake_builder(sid, primary, compaction)
    builder.with_session_store(store)
    builder.with_session_lock(lock)
    if compaction is not None:
        builder.with_compaction('{"enabled":false,"retained_model_turns":1}')
    if mode is not None:
        args = (1, None, True) if mode == "archive" else (None, None, None)
        builder.with_history_retention(mode, *args)
    native = await (builder.resume() if resume else builder.open())
    return merry.Agent._from_native(native), CompactionRecorder(rec)


def _ev(ready: bool = False) -> asyncio.Event:
    ev = asyncio.Event()
    if ready:
        ev.set()
    return ev


class MinimalJournalStore(SessionStore):
    def __init__(self, *block: str, read_error: BaseException | None = None) -> None:
        self.journals: dict[str, bytes] = {}
        self.locks: set[str] = set()
        self.blobs: dict[str, dict[str, bytes]] = {}
        self.blob_ops: set[tuple[str, str]] = set()
        self.seen_contexts: set[tuple[int, str | None]] = set()
        self.read_error = read_error
        self.append_calls = self.replace_calls = self.release_calls = 0
        self.subagents_hook: Callable[[str], _SubStore | None] | None = None
        self.acquire_started, self.acquire_done = _ev(), _ev()
        self.release_started, self.release_done = _ev(), _ev()
        self.append_started, self.append_done = _ev(), _ev()
        self.acquire_gate = _ev("acquire" not in block)
        self.release_gate = _ev("release" not in block)
        self.append_gate = _ev("append" not in block)

    async def _gate(
        self, started: asyncio.Event, gate: asyncio.Event, done: asyncio.Event
    ) -> None:
        self.seen_contexts.add((id(asyncio.get_running_loop()), TRACE.get()))
        started.set()
        try:
            await gate.wait()
        finally:
            done.set()

    async def read_journal(self, session_id: str) -> bytes | None:
        if self.read_error is not None:
            raise self.read_error
        return self.journals.get(session_id)

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        await self._gate(self.append_started, self.append_gate, self.append_done)
        self.append_calls += 1
        self.journals[session_id] = self.journals.get(session_id, header) + commit

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        self.replace_calls += 1
        self.journals[session_id] = data

    async def delete_session(self, session_id: str) -> None:
        self.journals.pop(session_id, None)


class _SimulatedLock:
    def __init__(self, store: SimulatedRedisStore, session_id: str) -> None:
        self._store, self._session_id, self._released = store, session_id, False

    async def release(self) -> None:
        if self._released:
            return
        self._released = True
        store = self._store
        store.release_calls += 1
        store.locks.discard(self._session_id)
        await store._gate(store.release_started, store.release_gate, store.release_done)


class SimulatedRedisStore(MinimalJournalStore):
    def subagents_store(self, parent_session_id: str) -> _SubStore | None:
        return self.subagents_hook(parent_session_id) if self.subagents_hook else None

    async def delete_session(self, session_id: str) -> None:
        if session_id in self.locks:
            raise merry.MerrySessionLockedError.for_session(session_id)
        self.journals.pop(session_id, None)
        self.blobs.pop(session_id, None)

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        self.blob_ops.add(("put", key))
        self.blobs.setdefault(session_id, {})[key] = data

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        self.blob_ops.add(("get", key))
        return self.blobs.get(session_id, {}).get(key)

    async def list_blobs(self, session_id: str, prefix: str = "") -> list[BlobEntry]:
        self.blob_ops.add(("list", prefix))
        items = sorted(self.blobs.get(session_id, {}).items())
        return [BlobEntry(k, len(v)) for k, v in items if k.startswith(prefix)]

    async def delete_blob(self, session_id: str, key: str) -> None:
        self.blob_ops.add(("del", key))
        self.blobs.get(session_id, {}).pop(key, None)

    async def acquire_lock(self, session_id: str) -> merry.SessionLock:
        await self._gate(self.acquire_started, self.acquire_gate, self.acquire_done)
        if session_id in self.locks:
            raise merry.MerrySessionLockedError.for_session(session_id)
        self.locks.add(session_id)
        return _SimulatedLock(self, session_id)

    async def is_locked(self, session_id: str) -> bool:
        return session_id in self.locks
