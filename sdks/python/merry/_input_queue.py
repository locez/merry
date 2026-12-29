"""Input queue controller, native run protocol, and settings wire encoding."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Sequence
from dataclasses import dataclass
from typing import Protocol, TypeVar

from ._compaction import CompactionConfig, CompactionOutcome, CompactionPolicy
from ._config import (
    UNSET,
    EphemeralContext,
    GenerationConfig,
    InteractiveSettingsUpdate,
    Provider,
    _UnsetSentinel,
    provider_to_wire,
)
from ._errors import (
    MerryErrorInfo,
    MerryInternalError,
    MerryRuntimeError,
    NativeMerryError,
    _decode_native_error,
)
from ._event_types import QueuedInputs
from ._json import JsonValue, dump_json
from ._media import MediaAttachment, NativeMediaTuple, encode_attachments
from ._protocol import (
    decode_optional_compaction_outcome,
    encode_compact_args,
    parse_interactive_input_item,
    parse_interactive_snapshot,
)
from ._session_store import SessionStoreInput, resolve_store_arg


class _NativeRun(Protocol):
    def next(self) -> Awaitable[str | None]: ...

    def submit_tool_results(
        self,
        batch_id: str,
        results_json: str,
        media_batches: list[list[NativeMediaTuple]] | None = None,
        artifact_batches: list[list[str]] | None = None,
    ) -> Awaitable[str]: ...

    def submit_hook_decision(
        self, invocation_id: str, decision_json: str
    ) -> Awaitable[None]: ...

    def fail_hook_invocation(
        self, invocation_id: str, message: str
    ) -> Awaitable[None]: ...

    def result(self) -> Awaitable[str]: ...

    def cancel(self) -> Awaitable[str]: ...

    def submit(
        self,
        text: str,
        ephemeral_context_json: str | None = None,
        attachments: list[NativeMediaTuple] | None = None,
    ) -> Awaitable[str]: ...

    def steer(
        self,
        text: str,
        attachments: list[NativeMediaTuple] | None = None,
    ) -> Awaitable[str]: ...

    def queue(
        self,
        text: str,
        attachments: list[NativeMediaTuple] | None = None,
    ) -> Awaitable[str]: ...

    def update_input(self, input_id: int, text: str) -> Awaitable[None]: ...

    def remove_input(self, input_id: int) -> Awaitable[None]: ...

    def set_paused(self, paused: bool) -> Awaitable[None]: ...

    def flush(self) -> Awaitable[None]: ...

    def snapshot(self) -> Awaitable[str]: ...

    def interrupt(self) -> Awaitable[None]: ...

    def save_session(self, store: object | None = None) -> Awaitable[None]: ...

    def update_settings(self, settings_json: str) -> Awaitable[None]: ...

    def compact(
        self, focus: str | None = None, policy_json: str | None = None
    ) -> Awaitable[str | None]: ...

    def close(self) -> Awaitable[None]: ...


@dataclass(frozen=True, slots=True)
class InteractiveInputItem:
    """Handle for one queued input item assigned by the Rust runtime."""

    id: int
    text: str
    _queue: InputQueue

    async def update(self, text: str) -> None:
        """Replace the text of this pending input before it is accepted."""

        await self._queue.update(self.id, text)

    async def remove(self) -> None:
        """Remove this pending input before it is accepted."""

        await self._queue.remove(self.id)


class InputQueue:
    """Controls for the Rust-owned pending input queue of an active agent run."""

    def __init__(self, native: _NativeRun) -> None:
        self._native = native

    async def pause(self) -> None:
        """Pause automatic dispatch of pending queued inputs at turn boundaries."""

        try:
            await self._native.set_paused(True)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def resume(self) -> None:
        """Resume automatic dispatch and send queued inputs if the run is idle."""

        try:
            await self._native.set_paused(False)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def flush(self) -> None:
        """Unpause and immediately dispatch all pending queued inputs when idle."""

        try:
            await self._native.flush()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def snapshot(self) -> QueuedInputs:
        """Return a snapshot of the current pending input queue."""

        try:
            payload = await self._native.snapshot()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        try:
            return parse_interactive_snapshot(payload)
        except (TypeError, KeyError, ValueError):
            raise protocol_error(
                "protocol.native_interactive_snapshot_invalid",
                "The native input queue snapshot was invalid.",
            ) from None

    async def update(self, input_id: int, text: str) -> None:
        """Update a pending queued input by its runtime-assigned id."""

        _require_nonnegative_int("input_id", input_id)
        try:
            await self._native.update_input(input_id, text)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def remove(self, input_id: int) -> None:
        """Remove a pending queued input by its runtime-assigned id."""

        _require_nonnegative_int("input_id", input_id)
        try:
            await self._native.remove_input(input_id)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error


def encode_settings_update(
    update: InteractiveSettingsUpdate | None = None,
    *,
    context_window_tokens: int | None | _UnsetSentinel = UNSET,
    generation: GenerationConfig | None = None,
    compaction: CompactionConfig | None = None,
    compaction_provider: Provider | None | _UnsetSentinel = UNSET,
    max_parallel_tool_calls: int | None = None,
) -> str:
    """Validate and serialize a live runtime settings update payload."""

    if update is not None:
        if not isinstance(update, InteractiveSettingsUpdate):
            raise TypeError("update must be an InteractiveSettingsUpdate or None")
        if (
            not isinstance(context_window_tokens, _UnsetSentinel)
            or generation is not None
            or compaction is not None
            or not isinstance(compaction_provider, _UnsetSentinel)
            or max_parallel_tool_calls is not None
        ):
            raise ValueError(
                "pass either an InteractiveSettingsUpdate object or keyword fields, not both"
            )
        resolved = update
    else:
        resolved = InteractiveSettingsUpdate(
            context_window_tokens=context_window_tokens,
            generation=generation,
            compaction=compaction,
            compaction_provider=compaction_provider,
            max_parallel_tool_calls=max_parallel_tool_calls,
        )

    wire: dict[str, JsonValue] = {}
    if not isinstance(resolved.context_window_tokens, _UnsetSentinel):
        wire["context_window_tokens"] = resolved.context_window_tokens
    if resolved.generation is not None:
        gen = resolved.generation
        wire["generation"] = {
            "max_output_tokens": gen.max_output_tokens,
            "parallel_tool_calls": gen.parallel_tool_calls.value,
            "reasoning_effort": gen.reasoning_effort,
        }
    if resolved.compaction is not None:
        wire["compaction"] = resolved.compaction.to_wire()
    if not isinstance(resolved.compaction_provider, _UnsetSentinel):
        wire["compaction_provider"] = (
            None
            if resolved.compaction_provider is None
            else provider_to_wire(resolved.compaction_provider)
        )
    if resolved.max_parallel_tool_calls is not None:
        wire["max_parallel_tool_calls"] = resolved.max_parallel_tool_calls
    return dump_json(wire, "interactive settings update")


def protocol_error(code: str, message: str) -> MerryInternalError:
    return MerryInternalError(
        MerryErrorInfo(
            code=code,
            domain="internal",
            message=message,
            hint="Rebuild the Merry native extension from the matching source.",
            retryability="not_retryable",
        )
    )


def session_run_unsupported_error(operation: str) -> MerryRuntimeError:
    return MerryRuntimeError(
        MerryErrorInfo(
            code="runtime.session_run_unsupported_operation",
            domain="runtime",
            message=(
                f"{operation}() is only available on single-turn runs from Agent.stream(); "
                "use close() or interrupt() on long-lived sessions from Agent.start_session()."
            ),
            hint="Use close() to end a session run or interrupt() to stop the active turn.",
            retryability="not_retryable",
        )
    )


_TaskT = TypeVar("_TaskT")


def consume_task_exception(task: asyncio.Task[_TaskT]) -> None:
    if not task.cancelled():
        task.exception()


def _require_nonnegative_int(name: str, value: int) -> None:
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"{name} must be an integer")
    if value < 0:
        raise ValueError(f"{name} must be non-negative")


class _RunControlMixin:
    """Shared input submission and live control operations for unified agent runs."""

    _native: _NativeRun
    _queue: InputQueue

    @property
    def input_queue(self) -> InputQueue:
        """Return the pending input queue controller for this run."""

        return self._queue

    async def send(
        self,
        text: str = "",
        *,
        ephemeral_context: EphemeralContext | None = None,
        attachments: Sequence[MediaAttachment] = (),
    ) -> InteractiveInputItem:
        """Submit user input (runs immediately when idle, otherwise queues)."""
        ephemeral_json: str | None = None
        if ephemeral_context is not None:
            if not isinstance(ephemeral_context, EphemeralContext):
                raise TypeError("ephemeral_context must be an EphemeralContext or None")
            ephemeral_json = dump_json(ephemeral_context.to_wire(), "ephemeral context")
        encoded = encode_attachments(attachments)
        return await self._await_input(
            self._native.submit(text, ephemeral_json, encoded)
        )

    async def steer(
        self, text: str = "", *, attachments: Sequence[MediaAttachment] = ()
    ) -> InteractiveInputItem:
        """Submit a steering message injected at the next safe step boundary."""
        encoded = encode_attachments(attachments)
        return await self._await_input(self._native.steer(text, encoded))

    async def queue(
        self, text: str = "", *, attachments: Sequence[MediaAttachment] = ()
    ) -> InteractiveInputItem:
        """Queue a follow-up message to run after the active turn completes."""
        encoded = encode_attachments(attachments)
        return await self._await_input(self._native.queue(text, encoded))

    async def _await_input(self, coro: Awaitable[str]) -> InteractiveInputItem:
        try:
            payload = await coro
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        return self._parse_input_item(payload)

    async def interrupt(self) -> None:
        """Interrupt the active model or tool turn and return to idle."""

        try:
            await self._native.interrupt()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def save_session(self, store: SessionStoreInput | None = None) -> None:
        """Persist the session at an idle boundary."""

        resolved = None if store is None else resolve_store_arg(store)
        try:
            await self._native.save_session(resolved)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def update_settings(
        self,
        update: InteractiveSettingsUpdate | None = None,
        *,
        context_window_tokens: int | None | _UnsetSentinel = UNSET,
        generation: GenerationConfig | None = None,
        compaction: CompactionConfig | None = None,
        compaction_provider: Provider | None | _UnsetSentinel = UNSET,
        max_parallel_tool_calls: int | None = None,
    ) -> None:
        """Apply runtime settings at the next model-request boundary."""

        payload = encode_settings_update(
            update,
            context_window_tokens=context_window_tokens,
            generation=generation,
            compaction=compaction,
            compaction_provider=compaction_provider,
            max_parallel_tool_calls=max_parallel_tool_calls,
        )
        try:
            await self._native.update_settings(payload)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def compact(
        self,
        focus: str | None = None,
        *,
        policy: CompactionPolicy | None = None,
    ) -> CompactionOutcome | None:
        """Manually compact session history while the run is at an idle boundary."""

        policy_json = encode_compact_args(focus, policy)
        try:
            payload = await self._native.compact(focus, policy_json)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        return decode_optional_compaction_outcome(payload, "AgentRun.compact()")

    def _parse_input_item(self, payload: object) -> InteractiveInputItem:
        if not isinstance(payload, str):
            raise TypeError("native input acknowledgement must return a JSON string")
        try:
            input_id, accepted_text = parse_interactive_input_item(payload)
        except (TypeError, KeyError, ValueError):
            raise protocol_error(
                "protocol.native_interactive_input_invalid",
                "The native input acknowledgement was invalid.",
            ) from None
        return InteractiveInputItem(
            id=input_id,
            text=accepted_text,
            _queue=self._queue,
        )
