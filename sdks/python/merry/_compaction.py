"""Typed compaction configuration, policy, prompt, and outcome models for the Python SDK."""

from __future__ import annotations

from dataclasses import dataclass

from ._json import (
    JsonObject,
    require_positive_int,
    require_text,
    sanitize_required_text,
)

DEFAULT_COMPACTION_TRIGGER_THRESHOLD_PERCENT: int = 85


def _require_nonnegative_int(name: str, value: int) -> None:
    if type(value) is not int:
        raise TypeError(f"{name} must be an integer")
    if value < 0:
        raise ValueError(f"{name} must be non-negative")


def _require_percent_int(name: str, value: int) -> None:
    if type(value) is not int:
        raise TypeError(f"{name} must be an integer")
    if value < 1 or value > 100:
        raise ValueError(f"{name} must be between 1 and 100")


def _validate_compaction_policy_fields(
    *,
    retained_model_turns: int,
    target_output_tokens: int | None,
    max_accepted_output_bytes: int | None,
    one_shot_retained_tool_exchanges: int,
) -> None:
    require_positive_int("retained_model_turns", retained_model_turns)
    if target_output_tokens is not None:
        require_positive_int("target_output_tokens", target_output_tokens)
    if max_accepted_output_bytes is not None:
        require_positive_int("max_accepted_output_bytes", max_accepted_output_bytes)
    _require_nonnegative_int(
        "one_shot_retained_tool_exchanges",
        one_shot_retained_tool_exchanges,
    )


def _coerce_compaction_prompt(
    value: CompactionPrompt | str | None,
) -> CompactionPrompt | None:
    if value is None:
        return None
    if isinstance(value, CompactionPrompt):
        return value
    if type(value) is str:
        return CompactionPrompt.custom(value)
    raise TypeError("prompt must be a CompactionPrompt, str, or None")


@dataclass(frozen=True, slots=True)
class CompactionPrompt:
    """Optional prompt customization for automatic and manual compaction.

    All fields are optional. By default, compaction uses Merry's built-in
    handoff summary instructions.

    Attributes:
        instructions: Optional custom summary instructions replacing Merry's
            built-in prompt. Plain text or Markdown works out of the box —
            ``<summary>...</summary>`` tags are optional (if present, Merry
            strips any leading ``<analysis>`` scratchpad and extracts the
            ``<summary>`` body; otherwise non-empty output is kept verbatim).
        user_context: Optional persistent focus guidance applied to every
            automatic and manual compaction. When manual ``compact(focus=...)``
            is also passed, Merry appends that per-call ``focus`` after
            ``user_context`` automatically.
    """

    instructions: str | None = None
    user_context: str | None = None

    def __post_init__(self) -> None:
        if self.instructions is not None:
            object.__setattr__(
                self,
                "instructions",
                sanitize_required_text("instructions", self.instructions),
            )
        if self.user_context is not None:
            object.__setattr__(
                self,
                "user_context",
                sanitize_required_text("user_context", self.user_context),
            )

    @classmethod
    def default(cls) -> CompactionPrompt:
        """Return the default compaction prompt (built-in instructions, no extra user context)."""

        return cls()

    @classmethod
    def custom(cls, instructions: str) -> CompactionPrompt:
        """Create a compaction prompt with custom summary instructions."""

        return cls(instructions=instructions)

    def with_user_context(self, user_context: str | None) -> CompactionPrompt:
        """Return a copy with persistent user-context guidance set or cleared."""

        return CompactionPrompt(
            instructions=self.instructions,
            user_context=user_context,
        )

    def to_wire(self) -> JsonObject:
        """Serialize this prompt into the strict native JSON wire object."""

        return {
            "instructions": self.instructions,
            "user_context": self.user_context,
        }


@dataclass(frozen=True, slots=True)
class CompactionPolicy:
    """Summary acceptance limits and preferred raw-history retention for compaction.

    Attributes:
        retained_model_turns: Preferred number of most-recent model turns kept
            raw after compaction (must be >= 1, default 5).
        target_output_tokens: Soft summary length target in tokens guided to
            the compaction model (``None`` derives from the model window).
        max_accepted_output_bytes: Hard upper bound in UTF-8 bytes accepted
            for the rendered compaction summary (``None`` uses Rust defaults).
        one_shot_retained_tool_exchanges: Tool exchanges retained raw during
            payload-mode fallback compaction (must be >= 0, default 5).
    """

    retained_model_turns: int = 5
    target_output_tokens: int | None = None
    max_accepted_output_bytes: int | None = None
    one_shot_retained_tool_exchanges: int = 5

    def __post_init__(self) -> None:
        _validate_compaction_policy_fields(
            retained_model_turns=self.retained_model_turns,
            target_output_tokens=self.target_output_tokens,
            max_accepted_output_bytes=self.max_accepted_output_bytes,
            one_shot_retained_tool_exchanges=self.one_shot_retained_tool_exchanges,
        )

    def to_wire(self) -> JsonObject:
        """Serialize this policy into the strict native JSON wire object."""

        return {
            "retained_model_turns": self.retained_model_turns,
            "target_output_tokens": self.target_output_tokens,
            "max_accepted_output_bytes": self.max_accepted_output_bytes,
            "one_shot_retained_tool_exchanges": self.one_shot_retained_tool_exchanges,
        }


@dataclass(frozen=True, slots=True, init=False)
class CompactionConfig:
    """Runtime policy for automatic and manual checkpoint compaction.

    Attributes:
        enabled: Whether automatic compaction triggers before provider turns
            when dynamic-body usage reaches ``trigger_threshold_percent``.
        reasoning_effort: Optional reasoning effort level applied only to
            compaction requests (``None`` uses provider defaults).
        retained_model_turns: Preferred number of recent model turns kept raw.
        target_output_tokens: Optional soft summary token target.
        max_accepted_output_bytes: Optional hard summary byte ceiling.
        one_shot_retained_tool_exchanges: Tool exchanges retained in fallback
            one-shot compaction.
        trigger_threshold_percent: Percentage (``1..=100``, default ``85``) of
            the dynamic-body budget at which automatic compaction triggers.
        prompt: Optional :class:`CompactionPrompt` (or plain ``str`` shorthand
            converted to ``CompactionPrompt.custom(...)``). ``None`` uses
            Merry's built-in compaction prompt.
    """

    enabled: bool
    reasoning_effort: str | None
    retained_model_turns: int
    target_output_tokens: int | None
    max_accepted_output_bytes: int | None
    one_shot_retained_tool_exchanges: int
    trigger_threshold_percent: int
    prompt: CompactionPrompt | None

    def __init__(
        self,
        enabled: bool = True,
        reasoning_effort: str | None = None,
        retained_model_turns: int = 5,
        target_output_tokens: int | None = None,
        max_accepted_output_bytes: int | None = None,
        one_shot_retained_tool_exchanges: int = 5,
        trigger_threshold_percent: int = DEFAULT_COMPACTION_TRIGGER_THRESHOLD_PERCENT,
        prompt: CompactionPrompt | str | None = None,
    ) -> None:
        if type(enabled) is not bool:
            raise TypeError("CompactionConfig.enabled must be a boolean")
        if reasoning_effort is not None:
            require_text("reasoning_effort", reasoning_effort)
        _validate_compaction_policy_fields(
            retained_model_turns=retained_model_turns,
            target_output_tokens=target_output_tokens,
            max_accepted_output_bytes=max_accepted_output_bytes,
            one_shot_retained_tool_exchanges=one_shot_retained_tool_exchanges,
        )
        _require_percent_int("trigger_threshold_percent", trigger_threshold_percent)
        coerced_prompt = _coerce_compaction_prompt(prompt)

        object.__setattr__(self, "enabled", enabled)
        object.__setattr__(self, "reasoning_effort", reasoning_effort)
        object.__setattr__(self, "retained_model_turns", retained_model_turns)
        object.__setattr__(self, "target_output_tokens", target_output_tokens)
        object.__setattr__(self, "max_accepted_output_bytes", max_accepted_output_bytes)
        object.__setattr__(
            self,
            "one_shot_retained_tool_exchanges",
            one_shot_retained_tool_exchanges,
        )
        object.__setattr__(self, "trigger_threshold_percent", trigger_threshold_percent)
        object.__setattr__(self, "prompt", coerced_prompt)

    @property
    def policy(self) -> CompactionPolicy:
        """Return the summary acceptance and tail-retention policy view."""

        return CompactionPolicy(
            retained_model_turns=self.retained_model_turns,
            target_output_tokens=self.target_output_tokens,
            max_accepted_output_bytes=self.max_accepted_output_bytes,
            one_shot_retained_tool_exchanges=self.one_shot_retained_tool_exchanges,
        )

    @classmethod
    def from_policy(
        cls,
        policy: CompactionPolicy,
        *,
        enabled: bool = True,
        reasoning_effort: str | None = None,
        trigger_threshold_percent: int = DEFAULT_COMPACTION_TRIGGER_THRESHOLD_PERCENT,
        prompt: CompactionPrompt | str | None = None,
    ) -> CompactionConfig:
        """Build a CompactionConfig from an explicit CompactionPolicy."""

        if not isinstance(policy, CompactionPolicy):
            raise TypeError("policy must be a CompactionPolicy")
        return cls(
            enabled=enabled,
            reasoning_effort=reasoning_effort,
            retained_model_turns=policy.retained_model_turns,
            target_output_tokens=policy.target_output_tokens,
            max_accepted_output_bytes=policy.max_accepted_output_bytes,
            one_shot_retained_tool_exchanges=policy.one_shot_retained_tool_exchanges,
            trigger_threshold_percent=trigger_threshold_percent,
            prompt=prompt,
        )

    @classmethod
    def disabled(
        cls,
        *,
        reasoning_effort: str | None = None,
        retained_model_turns: int = 5,
        target_output_tokens: int | None = None,
        max_accepted_output_bytes: int | None = None,
        one_shot_retained_tool_exchanges: int = 5,
        prompt: CompactionPrompt | str | None = None,
    ) -> CompactionConfig:
        """Disable automatic checkpoint compaction while optionally customizing manual compaction defaults."""

        return cls(
            enabled=False,
            reasoning_effort=reasoning_effort,
            retained_model_turns=retained_model_turns,
            target_output_tokens=target_output_tokens,
            max_accepted_output_bytes=max_accepted_output_bytes,
            one_shot_retained_tool_exchanges=one_shot_retained_tool_exchanges,
            prompt=prompt,
        )

    def to_wire(self) -> JsonObject:
        """Serialize this config into the strict native JSON wire object."""

        return {
            "enabled": self.enabled,
            "reasoning_effort": self.reasoning_effort,
            **self.policy.to_wire(),
            "trigger_threshold_percent": self.trigger_threshold_percent,
            "prompt": None if self.prompt is None else self.prompt.to_wire(),
        }


@dataclass(frozen=True, slots=True)
class CompactionOutcome:
    """Summary returned by a manual compaction that created a checkpoint."""

    checkpoint_id: str
    covered_model_turn_count: int
    covered_history_item_count: int
    retained_history_item_count: int
