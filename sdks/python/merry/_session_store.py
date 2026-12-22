"""Native session store wrappers and custom async `SessionStore` protocol."""

from __future__ import annotations

import os
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, TypeAlias, final

from . import _merry
from ._config import PathInput
from ._errors import NativeMerryError, _decode_native_error
from ._json import _contains_control


class _NativeSessionStore(Protocol):
    def contains_session(self, session_id: str) -> Awaitable[bool]: ...

    def delete_session(self, session_id: str) -> Awaitable[None]: ...

    def is_locked(self, session_id: str) -> Awaitable[bool]: ...


def _coerce_path_input(path: PathInput, param_name: str) -> str:
    if isinstance(path, str):
        return path
    if isinstance(path, os.PathLike):
        raw: object = os.fspath(path)
        if isinstance(raw, str):
            return raw
    raise TypeError(f"{param_name} must be a str or os.PathLike[str]")


def _require_session_id(session_id: str) -> str:
    if not isinstance(session_id, str):
        raise TypeError("session_id must be a string")
    return session_id


async def _native_contains_session(
    native: _NativeSessionStore, session_id: str
) -> bool:
    validated = _require_session_id(session_id)
    try:
        return await native.contains_session(validated)
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


async def _native_delete_session(native: _NativeSessionStore, session_id: str) -> None:
    validated = _require_session_id(session_id)
    try:
        await native.delete_session(validated)
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


async def _native_is_locked(native: _NativeSessionStore, session_id: str) -> bool:
    validated = _require_session_id(session_id)
    try:
        return await native.is_locked(validated)
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


@final
class FileSessionStore:
    """Rust-native filesystem session store (zero GIL callbacks, OS flock, sync build fast-path)."""

    def __init__(self, path: PathInput) -> None:
        raw_path = _coerce_path_input(path, "path")
        try:
            self._native: _merry.FileSessionStore = _merry.FileSessionStore(raw_path)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    @property
    def path(self) -> Path:
        """Return the root sessions directory managed by this store."""

        return Path(self._native.path())

    async def contains_session(self, session_id: str) -> bool:
        """Return whether committed journal state exists for `session_id`."""

        return await _native_contains_session(self._native, session_id)

    async def delete_session(self, session_id: str) -> None:
        """Delete persisted files for `session_id` (fails closed while locked)."""

        await _native_delete_session(self._native, session_id)

    async def is_locked(self, session_id: str) -> bool:
        """Return whether another live handle currently owns `session_id`'s lock."""

        return await _native_is_locked(self._native, session_id)


@final
class InMemorySessionStore:
    """Rust-native in-memory session store for zero-disk testing and ephemeral hosts."""

    def __init__(self) -> None:
        self._native: _merry.InMemorySessionStore = _merry.InMemorySessionStore()

    async def contains_session(self, session_id: str) -> bool:
        """Return whether committed journal state exists for `session_id`."""

        return await _native_contains_session(self._native, session_id)

    async def delete_session(self, session_id: str) -> None:
        """Delete in-memory state for `session_id` (fails closed while locked)."""

        await _native_delete_session(self._native, session_id)

    async def is_locked(self, session_id: str) -> bool:
        """Return whether a live handle currently owns `session_id`'s lock."""

        return await _native_is_locked(self._native, session_id)


@dataclass(frozen=True, slots=True)
class SessionBlobEntry:
    """Metadata for one stored session blob returned by `SessionStore.list_blobs`."""

    key: str
    size_bytes: int

    def __post_init__(self) -> None:
        if not isinstance(self.key, str):
            raise TypeError("blob key must be a string")
        if not self.key.strip():
            raise ValueError("blob key must not be blank")
        if _contains_control(self.key):
            raise ValueError("blob key must not contain control characters")
        if isinstance(self.size_bytes, bool) or not isinstance(self.size_bytes, int):
            raise TypeError("size_bytes must be a non-negative integer")
        if self.size_bytes < 0:
            raise ValueError("size_bytes must be non-negative")


class SessionLock(Protocol):
    """Exclusive reservation handle returned by `SessionStore.acquire_lock`."""

    async def release(self) -> None:
        """Release the exclusive lock (must be idempotent)."""
        ...


class SessionStoreBackendError(Exception):
    """Backend transport or storage failure raised by a custom `SessionStore`.

    Raise this exception from custom `SessionStore` methods to mark transient
    failures with `retryable=True`; other exceptions are mapped as non-retryable
    backend errors.
    """

    def __init__(self, message: str, *, retryable: bool = False) -> None:
        if not isinstance(message, str):
            raise TypeError("message must be a string")
        if type(retryable) is not bool:
            raise TypeError("retryable must be a boolean")
        self.message: str = message
        self.retryable: bool = retryable
        super().__init__(message)


class SessionStore(ABC):
    """Base class for custom async session storage backends (Redis, Postgres, S3, etc.)."""

    @abstractmethod
    async def read_journal(self, session_id: str) -> bytes | None:
        """Return the complete live journal bytes for `session_id`, or `None` if absent."""

    @abstractmethod
    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        """Atomically append `commit` (prepending `header` when absent or empty)."""

    @abstractmethod
    async def replace_journal(self, session_id: str, data: bytes) -> None:
        """Atomically replace the entire live journal for `session_id` with `data`."""

    @abstractmethod
    async def delete_session(self, session_id: str) -> None:
        """Delete the live journal and associated blobs for `session_id`."""

    async def contains_session(self, session_id: str) -> bool:
        """Return whether committed journal state exists for `session_id`."""

        return (await self.read_journal(session_id)) is not None

    def supports_blobs(self) -> bool:
        """Return whether this backend implements the 4 optional blob methods.

        Proxy/wrapper subclasses (e.g. `LoggingSessionStore(inner)`) that
        override the 4 blob methods to forward calls must also override
        `supports_blobs()` to return `self._inner.supports_blobs()`.
        """

        cls = type(self)
        return (
            cls.put_blob is not SessionStore.put_blob
            and cls.get_blob is not SessionStore.get_blob
            and cls.list_blobs is not SessionStore.list_blobs
            and cls.delete_blob is not SessionStore.delete_blob
        )

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        """Store opaque binary bytes at `key` (idempotent overwrite)."""

        raise NotImplementedError

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        """Read opaque binary bytes at `key`, or `None` if absent."""

        raise NotImplementedError

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[SessionBlobEntry]:
        """List all blobs whose full key starts with `prefix`."""

        raise NotImplementedError

    async def delete_blob(self, session_id: str, key: str) -> None:
        """Delete the blob at `key` (idempotent when absent)."""

        raise NotImplementedError

    async def acquire_lock(self, session_id: str) -> SessionLock:
        """Acquire exclusive ownership of `session_id` asynchronously.

        Raise `MerrySessionLockedError.for_session(session_id)` on contention.
        """

        raise NotImplementedError

    async def is_locked(self, session_id: str) -> bool:
        """Return whether another live handle currently owns `session_id`'s lock."""

        raise NotImplementedError

    def store_identity(self) -> str | None:
        """Return a stable logical namespace identity for incremental cursor reuse."""

        return None

    def subagents_store(
        self, parent_session_id: str
    ) -> SessionStore | FileSessionStore | InMemorySessionStore | None:
        """Return a child-scoped store for subagent persistence, or `None` to disable."""

        return None


SessionStoreInput: TypeAlias = (
    PathInput | FileSessionStore | InMemorySessionStore | SessionStore
)
NativeStoreArg: TypeAlias = (
    str | _merry.FileSessionStore | _merry.InMemorySessionStore | SessionStore
)


def resolve_store_arg(
    store: SessionStoreInput, *, param_name: str = "store"
) -> NativeStoreArg:
    """Validate and unwrap a Python store input for the native PyO3 boundary."""

    if isinstance(store, FileSessionStore):
        return store._native
    if isinstance(store, InMemorySessionStore):
        return store._native
    if isinstance(store, SessionStore):
        return store
    if isinstance(store, str):
        return store
    if isinstance(store, os.PathLike):
        raw: object = os.fspath(store)
        if isinstance(raw, str):
            return raw
    raise TypeError(
        f"{param_name} must be a path, FileSessionStore, "
        "InMemorySessionStore, or SessionStore"
    )
