"""Native session stores (`FileSessionStore`, `InMemorySessionStore`) and `SessionStore` protocol."""

from __future__ import annotations

import os
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, TypeAlias, TypeVar, final

from . import _merry
from ._config import PathInput
from ._errors import NativeMerryError, _decode_native_error
from ._json import _contains_control

_T = TypeVar("_T")
_STORE_EXPECTED = "a path, FileSessionStore, InMemorySessionStore, or SessionStore"


def _coerce_path(value: object, param: str, expected: str) -> str:
    raw: object = os.fspath(value) if isinstance(value, os.PathLike) else value
    if isinstance(raw, str):
        return raw
    raise TypeError(f"{param} must be {expected}")


class _NativeStoreBase:
    def __init__(self, native: _merry.NativeSessionStore) -> None:
        self._native: _merry.NativeSessionStore = native

    async def _call(self, fn: Callable[[str], Awaitable[_T]], sid: str) -> _T:
        if not isinstance(sid, str):
            raise TypeError("session_id must be a string")
        try:
            return await fn(sid)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def contains_session(self, session_id: str) -> bool:
        return await self._call(self._native.contains_session, session_id)

    async def delete_session(self, session_id: str) -> None:
        await self._call(self._native.delete_session, session_id)

    async def is_locked(self, session_id: str) -> bool:
        return await self._call(self._native.is_locked, session_id)


@final
class FileSessionStore(_NativeStoreBase):
    def __init__(self, path: PathInput) -> None:
        raw = _coerce_path(path, "path", "a str or os.PathLike[str]")
        try:
            super().__init__(_merry.NativeSessionStore.file(raw))
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        self._path = Path(raw)

    @property
    def path(self) -> Path:
        return self._path


@final
class InMemorySessionStore(_NativeStoreBase):
    def __init__(self) -> None:
        super().__init__(_merry.NativeSessionStore.memory())


@dataclass(frozen=True, slots=True)
class SessionBlobEntry:
    key: str
    size_bytes: int

    def __post_init__(self) -> None:
        if not isinstance(self.key, str):
            raise TypeError("blob key must be a string")
        if isinstance(self.size_bytes, bool) or not isinstance(self.size_bytes, int):
            raise TypeError("size_bytes must be a non-negative integer")
        if not self.key.strip() or _contains_control(self.key) or self.size_bytes < 0:
            raise ValueError("key non-blank/no-control and size_bytes non-negative")


class SessionLock(Protocol):
    async def release(self) -> None: ...


class SessionStoreBackendError(Exception):
    def __init__(self, message: str, *, retryable: bool = False) -> None:
        if not isinstance(message, str) or type(retryable) is not bool:
            raise TypeError("message must be str and retryable must be bool")
        self.message, self.retryable = message, retryable
        super().__init__(message)


class SessionStore(ABC):
    """Base class for custom async session storage backends (Redis, Postgres, S3)."""

    @abstractmethod
    async def read_journal(self, session_id: str) -> bytes | None: ...
    @abstractmethod
    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None: ...
    @abstractmethod
    async def replace_journal(self, session_id: str, data: bytes) -> None: ...
    @abstractmethod
    async def delete_session(self, session_id: str) -> None: ...

    async def contains_session(self, session_id: str) -> bool:
        return (await self.read_journal(session_id)) is not None

    def supports_blobs(self) -> bool:
        """True if all 4 blob methods are overridden (proxies must override to forward)."""
        c, b = type(self), SessionStore
        return (
            c.put_blob is not b.put_blob
            and c.get_blob is not b.get_blob
            and c.list_blobs is not b.list_blobs
            and c.delete_blob is not b.delete_blob
        )

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        raise NotImplementedError

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        raise NotImplementedError

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[SessionBlobEntry]:
        raise NotImplementedError

    async def delete_blob(self, session_id: str, key: str) -> None:
        raise NotImplementedError

    async def acquire_lock(self, session_id: str) -> SessionLock:
        raise NotImplementedError

    async def is_locked(self, session_id: str) -> bool:
        raise NotImplementedError

    def store_identity(self) -> str | None:
        return None

    def subagents_store(
        self, parent_session_id: str
    ) -> FileSessionStore | InMemorySessionStore | SessionStore | None:
        return None


SessionStoreInput: TypeAlias = (
    PathInput | FileSessionStore | InMemorySessionStore | SessionStore
)
NativeStoreArg: TypeAlias = str | _merry.NativeSessionStore | SessionStore


def resolve_store_arg(
    store: SessionStoreInput, *, param_name: str = "store"
) -> NativeStoreArg:
    if isinstance(store, _NativeStoreBase):
        return store._native
    if isinstance(store, SessionStore):
        return store
    return _coerce_path(store, param_name, _STORE_EXPECTED)
