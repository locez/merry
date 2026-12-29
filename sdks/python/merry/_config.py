"""Typed construction configuration for the Python SDK."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import StrEnum
from os import PathLike
from pathlib import Path
from types import MappingProxyType
from typing import Literal, TypeAlias

from ._compaction import CompactionConfig
from ._json import (
    JsonObject,
    require_json_object,
    require_positive_int,
    require_text,
    sanitize_required_text,
)

PathInput: TypeAlias = str | PathLike[str]


def _paths(value: Sequence[PathInput], label: str) -> tuple[Path, ...]:
    if isinstance(value, (str, bytes, PathLike)):
        raise TypeError(f"{label} must be a sequence of paths")
    return tuple(Path(path) for path in value)


class OpenAIServiceTier(StrEnum):
    """OpenAI / OpenAI-compatible request processing tier."""

    ULTRAFAST = "ultrafast"
    FAST = "fast"
    PRIORITY = "priority"
    FLEX = "flex"
    DEFAULT = "default"
    AUTO = "auto"
    SCALE = "scale"


class AnthropicSpeed(StrEnum):
    """Anthropic Messages API speed mode."""

    FAST = "fast"
    STANDARD = "standard"


def _freeze_headers(headers: Mapping[str, str]) -> Mapping[str, str]:
    if not isinstance(headers, Mapping):
        raise TypeError("headers must be a mapping of string header names to strings")
    copied: dict[str, str] = {}
    for name, value in headers.items():
        if not isinstance(name, str) or not isinstance(value, str):
            raise TypeError("headers keys and values must be strings")
        copied[name] = value
    return MappingProxyType(copied)


def _normalize_provider_extensions(
    target: object,
    headers: Mapping[str, str] | None,
    extra_body: JsonObject | None,
) -> None:
    if headers is not None:
        object.__setattr__(target, "headers", _freeze_headers(headers))
    if extra_body is not None:
        object.__setattr__(
            target,
            "extra_body",
            require_json_object(extra_body, "extra_body"),
        )


def _validate_provider(p: Provider) -> None:
    require_text("api_key", p.api_key)
    require_text("model", p.model)
    if p.base_url is not None:
        require_text("base_url", p.base_url)
    if p.context_window_tokens is not None:
        require_positive_int("context_window_tokens", p.context_window_tokens)
    if p.files_api_enabled is not None and type(p.files_api_enabled) is not bool:
        raise TypeError("files_api_enabled must be a boolean or None")
    _normalize_provider_extensions(p, p.headers, p.extra_body)


def _provider_repr(p: Provider, extra: str) -> str:
    b = None if p.base_url is None else "<configured>"
    h = None if p.headers is None else f"<redacted:{len(p.headers)}>"
    eb = None if p.extra_body is None else f"<redacted:{len(p.extra_body)}>"
    return (
        f"{type(p).__name__}(api_key='<redacted>', model={p.model!r}, base_url={b!r}, "
        f"context_window_tokens={p.context_window_tokens!r}, {extra}, "
        f"headers={h!r}, extra_body={eb!r}, files_api_enabled={p.files_api_enabled!r})"
    )


@dataclass(frozen=True, slots=True, repr=False)
class OpenAICompatible:
    """OpenAI Responses or Chat Completions compatible provider settings."""

    api_key: str
    model: str
    base_url: str | None = None
    protocol: Literal["responses", "chat_completions"] = "responses"
    context_window_tokens: int | None = None
    service_tier: OpenAIServiceTier | None = None
    headers: Mapping[str, str] | None = None
    extra_body: JsonObject | None = None
    files_api_enabled: bool | None = None

    def __post_init__(self) -> None:
        _validate_provider(self)
        if self.protocol not in {"responses", "chat_completions"}:
            raise ValueError("protocol must be 'responses' or 'chat_completions'")
        if self.service_tier is not None and not isinstance(
            self.service_tier, OpenAIServiceTier
        ):
            raise TypeError("service_tier must be an OpenAIServiceTier value or None")
        if (
            self.protocol == "chat_completions"
            and self.service_tier is OpenAIServiceTier.ULTRAFAST
        ):
            raise ValueError("service_tier='ultrafast' requires protocol='responses'")

    def __repr__(self) -> str:
        return _provider_repr(
            self, f"protocol={self.protocol!r}, service_tier={self.service_tier!r}"
        )


@dataclass(frozen=True, slots=True, repr=False)
class Anthropic:
    """Anthropic Messages provider settings."""

    api_key: str
    model: str
    base_url: str | None = None
    context_window_tokens: int | None = None
    speed: AnthropicSpeed | None = None
    headers: Mapping[str, str] | None = None
    extra_body: JsonObject | None = None
    files_api_enabled: bool | None = None

    def __post_init__(self) -> None:
        _validate_provider(self)
        if self.speed is not None and not isinstance(self.speed, AnthropicSpeed):
            raise TypeError("speed must be an AnthropicSpeed value or None")

    def __repr__(self) -> str:
        return _provider_repr(self, f"speed={self.speed!r}")


@dataclass(frozen=True, slots=True, repr=False)
class Gemini:
    """Google Gemini GenerateContent provider settings."""

    api_key: str
    model: str
    base_url: str | None = None
    context_window_tokens: int | None = None
    thinking_budget: int | None = None
    headers: Mapping[str, str] | None = None
    extra_body: JsonObject | None = None
    files_api_enabled: bool | None = None

    def __post_init__(self) -> None:
        _validate_provider(self)
        if self.thinking_budget is not None:
            if type(self.thinking_budget) is not int:
                raise TypeError("thinking_budget must be an integer or None")
            if self.thinking_budget < 0 or self.thinking_budget > 0xFFFF_FFFF:
                raise ValueError(
                    "thinking_budget must fit in an unsigned 32-bit integer"
                )

    def __repr__(self) -> str:
        return _provider_repr(self, f"thinking_budget={self.thinking_budget!r}")


@dataclass(frozen=True, slots=True)
class PromptBlock:
    """One named prompt block (used in stable session prefixes and ephemeral turn context)."""

    tag: str
    text: str

    def __post_init__(self) -> None:
        require_text("prompt block tag", self.tag)
        if not all(
            ch.isascii() and (ch.isalnum() or ch in {"_", "-"}) for ch in self.tag
        ):
            raise ValueError(
                "prompt block tag must contain only ASCII letters, digits, '_' or '-'"
            )
        object.__setattr__(
            self, "text", sanitize_required_text("prompt block text", self.text)
        )

    def to_wire(self) -> JsonObject:
        """Serialize this prompt block into its wire JSON object."""

        return {"tag": self.tag, "text": self.text}


def _validate_unique_prompt_blocks(
    blocks: Sequence[PromptBlock],
    label: str,
) -> tuple[PromptBlock, ...]:
    if isinstance(blocks, (str, bytes)):
        raise TypeError(f"{label} must be a sequence of PromptBlock instances")
    normalized = tuple(blocks)
    seen_tags: set[str] = set()
    for block in normalized:
        if not isinstance(block, PromptBlock):
            raise TypeError(f"{label} must contain PromptBlock instances")
        if block.tag in seen_tags:
            raise ValueError(f"duplicate prompt block tag: {block.tag!r}")
        seen_tags.add(block.tag)
    return normalized


class EphemeralContextScope(StrEnum):
    """Controls how long turn-level ephemeral prompt blocks remain active."""

    FIRST_STEP = "first_step"
    ALL_STEPS = "all_steps"


@dataclass(frozen=True, slots=True, init=False)
class EphemeralContext:
    """Turn-level non-persisted prompt blocks appended after the cacheable prefix."""

    blocks: tuple[PromptBlock, ...]
    scope: EphemeralContextScope

    def __init__(
        self,
        blocks: Sequence[PromptBlock] = (),
        *,
        scope: EphemeralContextScope = EphemeralContextScope.FIRST_STEP,
    ) -> None:
        if not isinstance(scope, EphemeralContextScope):
            raise TypeError("scope must be an EphemeralContextScope value")
        normalized = _validate_unique_prompt_blocks(blocks, "blocks")
        object.__setattr__(self, "blocks", normalized)
        object.__setattr__(self, "scope", scope)

    def to_wire(self) -> JsonObject:
        """Serialize this ephemeral turn context into its wire JSON object."""

        return {
            "blocks": [block.to_wire() for block in self.blocks],
            "scope": self.scope.value,
        }


class ReasoningVisibility(StrEnum):
    """Controls whether model reasoning/thinking is user-facing or private."""

    USER_FACING = "user_facing"
    PRIVATE = "private"


@dataclass(frozen=True, slots=True, init=False)
class PromptProfile:
    """Stable prompt composition applied to the session's cached prefix."""

    base_instructions: str | None
    progress_commentary: bool | None
    progress_commentary_instructions: str | None
    stable_blocks: tuple[PromptBlock, ...]
    reasoning_visibility: ReasoningVisibility

    def __init__(
        self,
        base_instructions: str | None = None,
        *,
        progress_commentary: bool | None = None,
        progress_commentary_instructions: str | None = None,
        stable_blocks: Sequence[PromptBlock] = (),
        reasoning_visibility: ReasoningVisibility = ReasoningVisibility.USER_FACING,
    ) -> None:
        if base_instructions is not None:
            base_instructions = sanitize_required_text(
                "base_instructions", base_instructions
            )
        if progress_commentary is not None and not isinstance(
            progress_commentary, bool
        ):
            raise TypeError("progress_commentary must be a boolean or None")
        if progress_commentary_instructions is not None:
            progress_commentary_instructions = sanitize_required_text(
                "progress_commentary_instructions",
                progress_commentary_instructions,
            )
        if not isinstance(reasoning_visibility, ReasoningVisibility):
            raise TypeError("reasoning_visibility must be a ReasoningVisibility value")
        blocks = _validate_unique_prompt_blocks(stable_blocks, "stable_blocks")
        object.__setattr__(self, "base_instructions", base_instructions)
        object.__setattr__(self, "progress_commentary", progress_commentary)
        object.__setattr__(
            self,
            "progress_commentary_instructions",
            progress_commentary_instructions,
        )
        object.__setattr__(self, "stable_blocks", blocks)
        object.__setattr__(self, "reasoning_visibility", reasoning_visibility)


class ParallelToolCalls(StrEnum):
    """Provider-neutral preference for model-generated parallel tool calls."""

    AUTO = "auto"
    ENABLED = "enabled"
    DISABLED = "disabled"


@dataclass(frozen=True, slots=True)
class GenerationConfig:
    """Provider-neutral model generation controls."""

    max_output_tokens: int | None = None
    parallel_tool_calls: ParallelToolCalls = ParallelToolCalls.AUTO
    reasoning_effort: str | None = None

    def __post_init__(self) -> None:
        if self.max_output_tokens is not None:
            require_positive_int("max_output_tokens", self.max_output_tokens)
        if not isinstance(self.parallel_tool_calls, ParallelToolCalls):
            raise TypeError("parallel_tool_calls must be a ParallelToolCalls value")
        if self.reasoning_effort is not None:
            require_text("reasoning_effort", self.reasoning_effort)


@dataclass(frozen=True, slots=True)
class WorkspaceLimits:
    """Positive workspace bound overrides; None inherits the Rust default."""

    max_read_bytes: int | None = None
    max_read_lines: int | None = None
    max_write_bytes: int | None = None
    max_patch_bytes: int | None = None

    def __post_init__(self) -> None:
        for name, value in (
            ("max_read_bytes", self.max_read_bytes),
            ("max_read_lines", self.max_read_lines),
            ("max_write_bytes", self.max_write_bytes),
            ("max_patch_bytes", self.max_patch_bytes),
        ):
            if value is not None:
                require_positive_int(name, value)


@dataclass(frozen=True, slots=True, init=False)
class PatchConfig:
    """Explicit workspace patch scope."""

    write_scope: tuple[Path, ...]
    forbidden_paths: tuple[Path, ...]

    def __init__(
        self,
        write_scope: Sequence[PathInput],
        forbidden_paths: Sequence[PathInput] = (),
    ) -> None:
        normalized_scope = _paths(write_scope, "write_scope")
        if not normalized_scope:
            raise ValueError("PatchConfig.write_scope must contain at least one path")
        object.__setattr__(self, "write_scope", normalized_scope)
        object.__setattr__(
            self,
            "forbidden_paths",
            _paths(forbidden_paths, "forbidden_paths"),
        )


@dataclass(frozen=True, slots=True, init=False)
class WorkspaceConfig:
    """Rust coding-profile workspace configuration."""

    root: Path
    readonly_resource_roots: tuple[Path, ...]
    patch: PatchConfig | None
    forbidden_paths: tuple[Path, ...]
    limits: WorkspaceLimits

    def __init__(
        self,
        root: PathInput,
        *,
        readonly_resource_roots: Sequence[PathInput] = (),
        patch: PatchConfig | None = None,
        forbidden_paths: Sequence[PathInput] = (),
        limits: WorkspaceLimits | None = None,
    ) -> None:
        if isinstance(root, str) and not root.strip():
            raise ValueError("WorkspaceConfig.root must not be blank")
        normalized_root = Path(root)
        if patch is not None and not isinstance(patch, PatchConfig):
            raise TypeError("patch must be a PatchConfig or None")
        if limits is not None and not isinstance(limits, WorkspaceLimits):
            raise TypeError("limits must be a WorkspaceLimits or None")
        object.__setattr__(self, "root", normalized_root)
        object.__setattr__(
            self,
            "readonly_resource_roots",
            _paths(readonly_resource_roots, "readonly_resource_roots"),
        )
        object.__setattr__(self, "patch", patch)
        object.__setattr__(
            self,
            "forbidden_paths",
            _paths(forbidden_paths, "forbidden_paths"),
        )
        object.__setattr__(
            self,
            "limits",
            WorkspaceLimits() if limits is None else limits,
        )


class HistoryRetentionMode(StrEnum):
    """Policy governing how compacted session history is retained."""

    ARCHIVE = "archive"
    CONTEXT_ONLY = "context_only"


@dataclass(frozen=True, slots=True)
class HistoryRetention:
    """Typed compaction history retention policy orthogonal to session_store."""

    mode: HistoryRetentionMode = HistoryRetentionMode.ARCHIVE
    max_segments: int | None = None
    max_bytes: int | None = None
    export_markdown: bool = True

    def __post_init__(self) -> None:
        if not isinstance(self.mode, HistoryRetentionMode):
            raise TypeError("mode must be a HistoryRetentionMode value")
        if type(self.export_markdown) is not bool:
            raise TypeError("export_markdown must be a boolean")
        if self.max_segments is not None:
            require_positive_int("max_segments", self.max_segments)
        if self.max_bytes is not None:
            require_positive_int("max_bytes", self.max_bytes)
        if self.mode != HistoryRetentionMode.ARCHIVE and (
            self.max_segments is not None
            or self.max_bytes is not None
            or self.export_markdown
        ):
            raise ValueError(
                "max_segments, max_bytes, and export_markdown are only valid for archive retention"
            )

    @classmethod
    def archive(
        cls,
        *,
        max_segments: int | None = None,
        max_bytes: int | None = None,
        export_markdown: bool = True,
    ) -> HistoryRetention:
        """Rotate compacted history into `<session_dir>/archive/` (unbounded by default)."""

        return cls(
            mode=HistoryRetentionMode.ARCHIVE,
            max_segments=max_segments,
            max_bytes=max_bytes,
            export_markdown=export_markdown,
        )

    @classmethod
    def context_only(cls) -> HistoryRetention:
        """Prune compacted history from hot memory and live journal.jsonl."""

        return cls(mode=HistoryRetentionMode.CONTEXT_ONLY, export_markdown=False)


class StructuredOutputMode(StrEnum):
    """Transport strategy for structured final output."""

    AUTO = "auto"
    TOOL = "tool"
    NATIVE_SCHEMA = "native_schema"
    JSON_OBJECT = "json_object"


@dataclass(frozen=True, slots=True)
class StructuredOutputOptions:
    """Explicit transport, strictness, and fence options for structured final output."""

    mode: StructuredOutputMode = StructuredOutputMode.TOOL
    strict: bool = True
    lenient_fence: bool = False

    def __post_init__(self) -> None:
        if not isinstance(self.mode, StructuredOutputMode):
            raise TypeError("mode must be a StructuredOutputMode value")
        if type(self.strict) is not bool:
            raise TypeError("strict must be a boolean")
        if type(self.lenient_fence) is not bool:
            raise TypeError("lenient_fence must be a boolean")

    def to_wire(self) -> JsonObject:
        """Serialize options into the native wire representation."""

        return {
            "mode": self.mode.value,
            "strict": self.strict,
            "lenient_fence": self.lenient_fence,
        }


@dataclass(frozen=True, slots=True)
class StructuredOutputRetryPolicy:
    """Retry policy for structured final-output decoding failures."""

    max_retries: int = 0

    def __post_init__(self) -> None:
        if type(self.max_retries) is not int:
            raise TypeError("max_retries must be an integer")
        if self.max_retries < 0:
            raise ValueError("max_retries must be non-negative")

    @classmethod
    def disabled(cls) -> StructuredOutputRetryPolicy:
        """Disable structured-output retries after the first attempt."""

        return cls(max_retries=0)


class _UnsetSentinel:
    """Sentinel type distinguishing an omitted optional update from explicit None."""

    __slots__ = ()

    def __repr__(self) -> str:
        return "UNSET"


UNSET = _UnsetSentinel()


@dataclass(frozen=True, slots=True)
class InteractiveSettingsUpdate:
    """Settings applied by an interactive session at the next model-request boundary.

    Fields left as `UNSET` remain unchanged. Setting `context_window_tokens=None`
    explicitly clears an existing session override so resolution falls back to
    provider capabilities or defaults. Setting `compaction_provider=None` clears
    a dedicated compaction provider override so compaction falls back to the
    primary provider.
    """

    context_window_tokens: int | None | _UnsetSentinel = UNSET
    generation: GenerationConfig | None = None
    compaction: CompactionConfig | None = None
    compaction_provider: Provider | None | _UnsetSentinel = UNSET
    max_parallel_tool_calls: int | None = None

    def __post_init__(self) -> None:
        if (
            not isinstance(self.context_window_tokens, _UnsetSentinel)
            and self.context_window_tokens is not None
        ):
            require_positive_int("context_window_tokens", self.context_window_tokens)
        if self.generation is not None and not isinstance(
            self.generation, GenerationConfig
        ):
            raise TypeError("generation must be a GenerationConfig or None")
        if self.compaction is not None and not isinstance(
            self.compaction, CompactionConfig
        ):
            raise TypeError("compaction must be a CompactionConfig or None")
        if (
            not isinstance(self.compaction_provider, _UnsetSentinel)
            and self.compaction_provider is not None
            and not isinstance(
                self.compaction_provider, (OpenAICompatible, Anthropic, Gemini)
            )
        ):
            raise TypeError(
                "compaction_provider must be OpenAICompatible, Anthropic, Gemini, None, or UNSET"
            )
        if self.max_parallel_tool_calls is not None:
            require_positive_int(
                "max_parallel_tool_calls", self.max_parallel_tool_calls
            )


def provider_to_wire(provider: Provider) -> JsonObject:
    """Serialize a typed Provider config into the native JSON wire representation."""

    if not isinstance(provider, (OpenAICompatible, Anthropic, Gemini)):
        raise TypeError("provider must be OpenAICompatible, Anthropic, or Gemini")
    headers_wire: JsonObject | None = (
        None
        if provider.headers is None
        else {name: value for name, value in provider.headers.items()}
    )
    base: JsonObject = {
        "api_key": provider.api_key,
        "model": provider.model,
        "base_url": provider.base_url,
        "context_window_tokens": provider.context_window_tokens,
        "headers": headers_wire,
        "extra_body": provider.extra_body,
        "files_api_enabled": provider.files_api_enabled,
    }
    if isinstance(provider, OpenAICompatible):
        tier = None if provider.service_tier is None else provider.service_tier.value
        return {
            **base,
            "kind": "openai_compatible",
            "protocol": provider.protocol,
            "service_tier": tier,
        }
    if isinstance(provider, Anthropic):
        speed = None if provider.speed is None else provider.speed.value
        return {**base, "kind": "anthropic", "speed": speed}
    return {**base, "kind": "gemini", "thinking_budget": provider.thinking_budget}


Provider: TypeAlias = OpenAICompatible | Anthropic | Gemini
