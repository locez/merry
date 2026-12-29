"""Unified async Python run handle for single-turn and long-lived sessions."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Sequence
from types import TracebackType
from typing import Generic, Self, TypeVar

from pydantic import BaseModel

from ._errors import MerryError, NativeMerryError, _decode_native_error
from ._events import Event
from ._hook_registry import Hooks
from ._hooks import HookDecision, HookInvocation
from ._input_queue import (
    InputQueue,
    _NativeRun,
    _RunControlMixin,
    consume_task_exception,
    protocol_error,
    session_run_unsupported_error,
)
from ._json import dump_json
from ._models import RunResult, ToolCallBatch, ToolResult, ToolSubmission
from ._protocol import parse_message, parse_run_result, parse_submission
from ._tools import ToolRegistry

_LOGGER = logging.getLogger(__name__)
OutputT = TypeVar("OutputT", bound=BaseModel)

_NON_TERMINAL_ERROR_CODES = frozenset(
    {
        "agent_run_not_finished",
        "hook_invocation_not_pending",
        "hook_invocation_pending",
        "operation_cancelled",
        "runtime.run_state",
        "tool_batch_mismatch",
        "tool_batch_not_pending",
        "tool_batch_pending",
        "tool_batch_resolved",
        "unsupported_tool_result_content",
    }
)


class _AgentRunCore(_RunControlMixin, Generic[OutputT]):
    """Shared implementation for single-turn and long-lived session runs."""

    def __init__(
        self,
        native: _NativeRun,
        output_model: type[OutputT] | None,
        *,
        hooks: Hooks | None = None,
        tools: ToolRegistry | None = None,
        auto_hooks: bool = True,
        auto_tools: bool = False,
        session: bool = False,
    ) -> None:
        self._native = native
        self._output_model = output_model
        self._queue = InputQueue(native)
        self._hooks = hooks
        self._tools = tools
        self._auto_hooks = auto_hooks
        self._auto_tools = auto_tools
        self._session = session
        self._eof = False
        self._closed = False
        self._close_task: asyncio.Task[None] | None = None
        self._cancel_task: asyncio.Task[RunResult[OutputT]] | None = None
        self._result: RunResult[OutputT] | None = None
        self._terminal_error: MerryError | None = None

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        if exc_type is asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            return
        if exc_type is not None:
            try:
                await self.close()
            except MerryError:
                pass
            return
        await self.close()

    def __aiter__(self) -> Self:
        return self

    @property
    def finished(self) -> bool:
        """Whether a terminal result, EOF, or close has been observed."""
        return (
            self._result is not None
            or self._terminal_error is not None
            or self._eof
            or self._closed
        )

    @property
    def closed(self) -> bool:
        """Whether this run has reached EOF or been closed."""
        return self._closed or self._eof

    async def _next_raw(self) -> Event | ToolCallBatch | HookInvocation | None:
        self._raise_terminal_error()
        while True:
            if self._eof or self._closed:
                return None
            try:
                payload = await self._native.next()
                if payload is None:
                    self._eof = True
                    return None
                if not isinstance(payload, str):
                    raise TypeError("native AgentRun.next() must return str or None")
                try:
                    message = parse_message(payload, self, self)
                except (TypeError, KeyError, ValueError):
                    error = protocol_error(
                        "protocol.native_message_invalid",
                        "The native run message did not match the SDK protocol.",
                    )
                    if not self._session:
                        self._cache_terminal_error(error)
                    raise error from None
            except NativeMerryError as error:
                decoded = _decode_native_error(error)
                if not self._session and self._is_terminal_native_error(decoded):
                    self._cache_terminal_error(decoded)
                raise decoded from error
            except asyncio.CancelledError:
                await self._cleanup_after_task_cancellation()
                raise

            if (
                isinstance(message, HookInvocation)
                and self._auto_hooks
                and self._hooks is not None
            ):
                try:
                    decision = await self._hooks.evaluate(message)
                except asyncio.CancelledError:
                    await self._cleanup_after_task_cancellation()
                    raise
                except Exception as hook_error:
                    try:
                        await message.fail(f"{type(hook_error).__name__}: {hook_error}")
                    except MerryError:
                        pass
                    raise
                await message.submit(decision)
                continue

            if (
                isinstance(message, ToolCallBatch)
                and self._auto_tools
                and self._tools is not None
            ):
                try:
                    await self._tools.execute(message)
                except asyncio.CancelledError:
                    await self._cleanup_after_task_cancellation()
                    raise
                continue

            return message

    async def result(self) -> RunResult[OutputT]:
        """Return terminal evidence after a bounded run reaches EOF."""
        if self._session:
            raise session_run_unsupported_error("result")
        if self._result is not None:
            return self._result
        self._raise_terminal_error()
        if self._cancel_task is not None:
            try:
                return await asyncio.shield(self._cancel_task)
            except asyncio.CancelledError:
                await self._cleanup_after_task_cancellation()
                raise
        try:
            payload = await self._native.result()
        except NativeMerryError as error:
            decoded = _decode_native_error(error)
            if self._eof and decoded.code not in _NON_TERMINAL_ERROR_CODES:
                self._cache_terminal_error(decoded)
            raise decoded from error
        except asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            raise

        try:
            result = self._parse_result(payload)
        except MerryError as error:
            self._cache_terminal_error(error)
            raise
        self._result = result
        return result

    async def cancel(self) -> RunResult[OutputT]:
        """Cancel a bounded run and return its durable terminal result."""
        if self._session:
            raise session_run_unsupported_error("cancel")
        if self._result is not None:
            return self._result
        self._raise_terminal_error()
        task = self._ensure_cancel_task()
        try:
            return await asyncio.shield(task)
        except asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            raise

    def _ensure_cancel_task(self) -> asyncio.Task[RunResult[OutputT]]:
        task = self._cancel_task
        if task is None or task.done():
            task = asyncio.create_task(self._run_cancel())
            task.add_done_callback(consume_task_exception)
            self._cancel_task = task
        return task

    def _ensure_session_close_task(self) -> asyncio.Task[None]:
        task = self._close_task
        if task is None or task.done():
            task = asyncio.create_task(self._run_session_close())
            task.add_done_callback(consume_task_exception)
            self._close_task = task
        return task

    async def _run_cancel(self) -> RunResult[OutputT]:
        try:
            payload = await self._native.cancel()
        except NativeMerryError as error:
            decoded = _decode_native_error(error)
            self._cache_terminal_error(decoded)
            raise decoded from error
        try:
            result = self._parse_result(payload)
        except MerryError as error:
            self._cache_terminal_error(error)
            raise
        self._result = result
        self._eof = True
        self._closed = True
        return result

    async def _run_session_close(self) -> None:
        try:
            await self._native.close()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        self._closed = True
        self._eof = True

    async def close(self) -> None:
        """Close a session run or finalize/cancel a bounded single-turn run."""
        if self._session:
            if self._closed:
                return
            task = self._ensure_session_close_task()
            try:
                await asyncio.shield(task)
            except asyncio.CancelledError:
                await self._cleanup_after_task_cancellation()
                raise
            return

        if self._cancel_task is not None:
            if not self._cancel_task.done() or (
                self._terminal_error is None and self._result is None
            ):
                try:
                    await asyncio.shield(self._cancel_task)
                except asyncio.CancelledError:
                    await self._cleanup_after_task_cancellation()
                    raise
                except MerryError:
                    if self._terminal_error is None:
                        raise
            self._closed = True
            return

        if self._terminal_error is not None:
            return
        if not self.finished:
            await self.cancel()
        elif self._result is None:
            await self.result()
        self._closed = True

    async def _submit_batch(
        self,
        batch_id: str,
        results: Sequence[ToolResult],
    ) -> ToolSubmission:
        self._raise_terminal_error()
        payload = dump_json(
            [result.to_wire() for result in results],
            "tool result batch",
        )
        media_b = (
            [[m._to_native() for m in r.media] for r in results]
            if any(r.media for r in results)
            else None
        )
        art_b = (
            [list(r.artifacts) for r in results]
            if any(r.artifacts for r in results)
            else None
        )
        try:
            coro = (
                self._native.submit_tool_results(batch_id, payload)
                if media_b is None and art_b is None
                else self._native.submit_tool_results(batch_id, payload, media_b, art_b)
            )
            native_payload = await coro
            if not isinstance(native_payload, str):
                raise TypeError("native tool submission must return a JSON string")
            try:
                return parse_submission(native_payload)
            except (TypeError, KeyError, ValueError):
                error = protocol_error(
                    "protocol.native_submission_invalid",
                    "The native tool submission did not match the SDK protocol.",
                )
                if not self._session:
                    self._cache_terminal_error(error)
                raise error from None
        except NativeMerryError as error:
            decoded = _decode_native_error(error)
            if not self._session and self._is_terminal_native_error(decoded):
                self._cache_terminal_error(decoded)
            raise decoded from error
        except asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            raise

    async def _submit_hook_decision(
        self,
        invocation_id: str,
        decision: HookDecision,
    ) -> None:
        self._raise_terminal_error()
        payload = dump_json(decision.to_wire(), "hook decision")
        try:
            await self._native.submit_hook_decision(invocation_id, payload)
        except NativeMerryError as error:
            decoded = _decode_native_error(error)
            if not self._session and self._is_terminal_native_error(decoded):
                self._cache_terminal_error(decoded)
            raise decoded from error
        except asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            raise

    async def _fail_hook_invocation(
        self,
        invocation_id: str,
        message: str,
    ) -> None:
        self._raise_terminal_error()
        try:
            await self._native.fail_hook_invocation(invocation_id, message)
        except NativeMerryError as error:
            decoded = _decode_native_error(error)
            if not self._session and self._is_terminal_native_error(decoded):
                self._cache_terminal_error(decoded)
            raise decoded from error
        except asyncio.CancelledError:
            await self._cleanup_after_task_cancellation()
            raise

    async def _cleanup_after_task_cancellation(self) -> None:
        try:
            if self._session:
                if self._closed:
                    return
                await asyncio.shield(self._ensure_session_close_task())
            else:
                cancel_pending = (
                    self._cancel_task is not None and not self._cancel_task.done()
                )
                if self._result is not None or (
                    self._terminal_error is not None and not cancel_pending
                ):
                    return
                await asyncio.shield(self._ensure_cancel_task())
        except (
            asyncio.CancelledError,
            MerryError,
            OSError,
            RuntimeError,
            TypeError,
        ) as cleanup_error:
            _LOGGER.warning(
                "failed to clean up an AgentRun after task cancellation; error_type=%s",
                type(cleanup_error).__name__,
            )

    def _parse_result(self, payload: object) -> RunResult[OutputT]:
        try:
            if not isinstance(payload, str):
                raise TypeError("native AgentRun result must be a JSON string")
            return parse_run_result(payload, self._output_model)
        except MerryError:
            raise
        except (TypeError, KeyError, ValueError):
            raise protocol_error(
                "protocol.native_result_invalid",
                "The native run result did not match the SDK protocol.",
            ) from None

    def _cache_terminal_error(self, error: MerryError) -> None:
        self._terminal_error = error
        self._eof = True

    def _raise_terminal_error(self) -> None:
        error = self._terminal_error
        if error is not None:
            raise error

    @staticmethod
    def _is_terminal_native_error(error: MerryError) -> bool:
        return error.code not in _NON_TERMINAL_ERROR_CODES


class AgentRun(_AgentRunCore[OutputT]):
    """Unified single-consumer async run with automatic hook dispatch."""

    def __init__(
        self,
        native: _NativeRun,
        output_model: type[OutputT] | None = None,
        *,
        hooks: Hooks | None = None,
        tools: ToolRegistry | None = None,
        auto_tools: bool = False,
        session: bool = False,
    ) -> None:
        super().__init__(
            native,
            output_model,
            hooks=hooks,
            tools=tools,
            auto_hooks=True,
            auto_tools=auto_tools,
            session=session,
        )

    async def __anext__(self) -> Event | ToolCallBatch:
        message = await self.next()
        if message is None:
            raise StopAsyncIteration
        return message

    async def next(self) -> Event | ToolCallBatch | None:
        """Return the next event or tool call batch, or `None` at EOF."""
        message = await self._next_raw()
        if isinstance(message, HookInvocation):
            error = protocol_error(
                "protocol.unexpected_hook_invocation",
                "Received a native hook invocation without registered Python hooks.",
            )
            if not self._session:
                self._cache_terminal_error(error)
            raise error
        return message


class ManualHookAgentRun(_AgentRunCore[OutputT]):
    """Unified single-consumer async run yielding `HookInvocation` manually."""

    def __init__(
        self,
        native: _NativeRun,
        output_model: type[OutputT] | None = None,
        *,
        hooks: Hooks | None = None,
        tools: ToolRegistry | None = None,
        auto_tools: bool = False,
        session: bool = False,
    ) -> None:
        super().__init__(
            native,
            output_model,
            hooks=hooks,
            tools=tools,
            auto_hooks=False,
            auto_tools=auto_tools,
            session=session,
        )

    async def __anext__(self) -> Event | ToolCallBatch | HookInvocation:
        message = await self.next()
        if message is None:
            raise StopAsyncIteration
        return message

    async def next(self) -> Event | ToolCallBatch | HookInvocation | None:
        """Return the next event, tool batch, or hook invocation, or `None` at EOF."""
        return await self._next_raw()
