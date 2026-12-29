"""Typed multimodal media primitives and scoped session MediaHandle."""

from __future__ import annotations

from collections.abc import Awaitable, Sequence
from dataclasses import dataclass
from enum import StrEnum
from os import PathLike, fspath
from typing import TYPE_CHECKING, Literal, TypeAlias, TypeVar

from pydantic import TypeAdapter, ValidationError

from ._config import PathInput
from ._errors import (
    MerryInternalError,
    NativeMerryError,
    _decode_native_error,
    _malformed_native_info,
)
from ._json import require_text

if TYPE_CHECKING:
    from . import _merry

NativeMediaPayload: TypeAlias = str | bytes | bytearray | memoryview
NativeMediaTuple: TypeAlias = tuple[
    str, NativeMediaPayload, str | None, str | None, str | None
]
_T = TypeVar("_T")


class MediaKind(StrEnum):
    """Provider-neutral media modality category."""

    IMAGE = "image"
    AUDIO = "audio"
    VIDEO = "video"
    DOCUMENT = "document"
    BINARY = "binary"


@dataclass(frozen=True, slots=True)
class MediaSummary:
    """Metadata describing one session-managed media artifact."""

    kind: MediaKind
    mime_type: str
    label: str
    byte_len: int
    sha256: str
    artifact_id: str | None = None
    filename: str | None = None
    width: int | None = None
    height: int | None = None
    duration_ms: int | None = None
    page_count: int | None = None


_SUMMARY_TA = TypeAdapter(MediaSummary)
_SUMMARIES_TA = TypeAdapter(tuple[MediaSummary, ...])


@dataclass(frozen=True, slots=True)
class MediaRef:
    """Reference to an existing session media artifact by ArtifactId."""

    artifact_id: str
    summary: MediaSummary | None = None

    def __post_init__(self) -> None:
        require_text("artifact_id", self.artifact_id)
        if self.summary is not None and not isinstance(self.summary, MediaSummary):
            raise TypeError("summary must be a MediaSummary or None")


def _path_str(path: PathInput, label: str) -> str:
    if not isinstance(path, (str, PathLike)) or not isinstance(p := fspath(path), str):
        raise TypeError(f"{label} must be a str or os.PathLike[str]")
    if not p.strip() or "\x00" in p:
        raise ValueError(f"{label} must not be blank or contain NUL")
    return p


@dataclass(frozen=True, slots=True, repr=False)
class MediaInput:
    """Lazy, zero-IO multimodal attachment specification validated by Rust."""

    _kind: Literal["path", "bytes", "url", "ref"]
    _payload: NativeMediaPayload
    media_type: str | None = None
    filename: str | None = None
    label: str | None = None

    def __post_init__(self) -> None:
        for v in (self.media_type, self.filename, self.label):
            if v is not None and not isinstance(v, str):
                raise TypeError("media_type, filename, and label must be str or None")

    @classmethod
    def from_path(
        cls, path: PathInput, *, media_type: str | None = None, label: str | None = None
    ) -> MediaInput:
        return cls("path", _path_str(path, "path"), media_type, None, label)

    @classmethod
    def from_bytes(
        cls,
        data: bytes | bytearray | memoryview,
        *,
        media_type: str,
        filename: str | None = None,
        label: str | None = None,
    ) -> MediaInput:
        if not isinstance(data, (bytes, bytearray, memoryview)):
            raise TypeError("data must be bytes, bytearray, or memoryview")
        if not isinstance(media_type, str):
            raise TypeError("media_type must be a string")
        return cls("bytes", data, media_type, filename, label)

    @classmethod
    def from_url(
        cls, url: str, *, media_type: str, label: str | None = None
    ) -> MediaInput:
        if not isinstance(url, str) or not isinstance(media_type, str):
            raise TypeError("url and media_type must be strings")
        return cls("url", url, media_type, None, label)

    @classmethod
    def from_ref(cls, ref: MediaRef | str, *, label: str | None = None) -> MediaInput:
        if isinstance(ref, MediaRef):
            s = ref.summary
            lbl = s.label if label is None and s else label
            return cls("ref", ref.artifact_id, s.mime_type if s else None, None, lbl)
        if isinstance(ref, str):
            require_text("ref", ref)
            return cls("ref", ref, None, None, label)
        raise TypeError("ref must be a MediaRef or str")

    def _to_native(self) -> NativeMediaTuple:
        return (self._kind, self._payload, self.media_type, self.filename, self.label)

    def __repr__(self) -> str:
        p = self._payload
        val = f"<bytes:{len(p)}>" if self._kind == "bytes" else repr(p)
        return f"MediaInput(kind={self._kind!r}, payload={val}, mt={self.media_type!r})"


MediaAttachment: TypeAlias = MediaInput | MediaRef
_BAD_SEQ = (str, bytes, bytearray, memoryview, MediaInput, MediaRef)


def resolve_artifact_id(artifact_id: str | MediaRef) -> str:
    if isinstance(artifact_id, MediaRef):
        return artifact_id.artifact_id
    require_text("artifact_id", artifact_id)
    return artifact_id


def _as_media(x: MediaAttachment) -> MediaInput:
    if isinstance(x, MediaInput):
        return x
    if isinstance(x, MediaRef):
        return MediaInput.from_ref(x)
    raise TypeError("media items must be MediaInput or MediaRef")


def normalize_media_seq(items: Sequence[MediaAttachment]) -> tuple[MediaInput, ...]:
    if isinstance(items, _BAD_SEQ):
        raise TypeError("media must be a sequence of MediaInput or MediaRef")
    return tuple(_as_media(x) for x in items)


def normalize_artifact_ids(items: Sequence[MediaRef | str]) -> tuple[str, ...]:
    if isinstance(items, (str, bytes, MediaRef)):
        raise TypeError("artifacts must be a sequence of MediaRef or str")
    return tuple(resolve_artifact_id(x) for x in items)


def encode_attachments(
    attachments: Sequence[MediaAttachment],
) -> list[NativeMediaTuple] | None:
    return [x._to_native() for x in normalize_media_seq(attachments)] or None


async def _call(coro: Awaitable[_T]) -> _T:
    try:
        return await coro
    except NativeMerryError as error:
        raise _decode_native_error(error) from error


async def _json(coro: Awaitable[str], ta: TypeAdapter[_T], label: str) -> _T:
    raw = await _call(coro)
    try:
        if isinstance(raw, str):
            return ta.validate_json(raw)
    except ValidationError:
        pass
    raise MerryInternalError(_malformed_native_info(f"invalid native {label}"))


class MediaHandle:
    """Scoped session media handle: ingest, list, read_bytes, export."""

    __slots__ = ("_native",)

    def __init__(self, native: _merry.Agent) -> None:
        self._native = native

    async def ingest(self, source: MediaInput) -> MediaSummary:
        if not isinstance(source, MediaInput):
            raise TypeError("source must be a MediaInput")
        c = self._native.media_ingest(source._to_native())
        return await _json(c, _SUMMARY_TA, "media summary")

    async def list(self) -> tuple[MediaSummary, ...]:
        return await _json(self._native.media_list(), _SUMMARIES_TA, "media list")

    async def read_bytes(self, artifact_id: str | MediaRef) -> bytes:
        aid = resolve_artifact_id(artifact_id)
        data = await _call(self._native.media_read_bytes(aid))
        if isinstance(data, bytes):
            return data
        raise MerryInternalError(_malformed_native_info("invalid native media bytes"))

    async def export(
        self, artifact_id: str | MediaRef, dest_path: PathInput
    ) -> MediaSummary:
        aid, dest = resolve_artifact_id(artifact_id), _path_str(dest_path, "dest_path")
        c = self._native.media_export(aid, dest)
        return await _json(c, _SUMMARY_TA, "media summary")
