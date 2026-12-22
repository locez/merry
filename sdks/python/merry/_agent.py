"""Async-first Python facade over the Rust-owned Merry agent."""

from __future__ import annotations

import asyncio
from collections.abc import Sequence
from types import TracebackType
from typing import TYPE_CHECKING, Literal, Self, TypeVar, overload

from pydantic import BaseModel

from . import _merry
from ._agent_setup import configure_builder, encode_stream_args
from ._compaction import CompactionConfig, CompactionOutcome, CompactionPolicy
from ._config import (
    EphemeralContext,
    GenerationConfig,
    HistoryRetention,
    PromptProfile,
    Provider,
    StructuredOutputOptions,
    StructuredOutputRetryPolicy,
    WorkspaceConfig,
)
from ._errors import (
    MerryError,
    NativeMerryError,
    _decode_native_error,
    session_closed_error,
)
from ._hook_registry import Hooks
from ._models import RunResult, ToolCallBatch, ToolSubmission
from ._pending import PendingAgent
from ._protocol import decode_optional_compaction_outcome, encode_compact_args
from ._run import AgentRun, ManualHookAgentRun
from ._session_store import SessionStoreInput, resolve_store_arg
from ._tools import ToolRegistration, ToolRegistry

if TYPE_CHECKING:
    from ._builder import AgentBuilder

_NativeAgent = _merry.Agent
FinalOutputT = TypeVar("FinalOutputT", bound=BaseModel)


class Agent:
    """An eagerly built Rust-owned session with a typed Python host tool registry."""

    def __init__(
        self,
        *,
        provider: Provider,
        session_id: str | None = None,
        system_prompt: str | PromptProfile | None = None,
        generation: GenerationConfig | None = None,
        context_window_tokens: int | None = None,
        compaction: CompactionConfig | None = None,
        compaction_provider: Provider | None = None,
        workspace: WorkspaceConfig | None = None,
        session_store: SessionStoreInput | None = None,
        session_lock: bool = True,
        history_retention: HistoryRetention | None = None,
        tools: Sequence[ToolRegistration] = (),
        hooks: Hooks | None = None,
        max_model_turns: int | None = None,
        structured_output_retry_policy: StructuredOutputRetryPolicy | None = None,
        event_buffer_size: int | None = None,
    ) -> None:
        builder = configure_builder(
            session_id=session_id,
            provider=provider,
            system_prompt=system_prompt,
            generation=generation,
            context_window_tokens=context_window_tokens,
            compaction=compaction,
            compaction_provider=compaction_provider,
            workspace=workspace,
            session_store=session_store,
            session_lock=session_lock,
            history_retention=history_retention,
            tools=tools,
            hooks=hooks,
            max_model_turns=max_model_turns,
            structured_output_retry_policy=structured_output_retry_policy,
            event_buffer_size=event_buffer_size,
        )
        built = builder.build()
        self._native_agent: _NativeAgent = built._native_agent
        self._session_id: str = built._session_id
        self._registry: ToolRegistry = built._registry
        self._hooks: Hooks | None = built._hooks

    @classmethod
    def open(
        cls,
        *,
        provider: Provider,
        session_id: str | None = None,
        system_prompt: str | PromptProfile | None = None,
        generation: GenerationConfig | None = None,
        context_window_tokens: int | None = None,
        compaction: CompactionConfig | None = None,
        compaction_provider: Provider | None = None,
        workspace: WorkspaceConfig | None = None,
        session_store: SessionStoreInput | None = None,
        session_lock: bool = True,
        history_retention: HistoryRetention | None = None,
        tools: Sequence[ToolRegistration] = (),
        hooks: Hooks | None = None,
        max_model_turns: int | None = None,
        structured_output_retry_policy: StructuredOutputRetryPolicy | None = None,
        event_buffer_size: int | None = None,
    ) -> PendingAgent:
        """Asynchronously create a new Rust-owned session (supports custom async store locks).

        Can be used either as `async with Agent.open(...) as agent:` or
        `agent = await Agent.open(...)`.
        """

        builder = configure_builder(
            session_id=session_id,
            provider=provider,
            system_prompt=system_prompt,
            generation=generation,
            context_window_tokens=context_window_tokens,
            compaction=compaction,
            compaction_provider=compaction_provider,
            workspace=workspace,
            session_store=session_store,
            session_lock=session_lock,
            history_retention=history_retention,
            tools=tools,
            hooks=hooks,
            max_model_turns=max_model_turns,
            structured_output_retry_policy=structured_output_retry_policy,
            event_buffer_size=event_buffer_size,
        )
        return builder.open()

    @classmethod
    def resume(
        cls,
        session_id: str,
        *,
        provider: Provider,
        session_store: SessionStoreInput,
        session_lock: bool = True,
        history_retention: HistoryRetention | None = None,
        system_prompt: str | PromptProfile | None = None,
        generation: GenerationConfig | None = None,
        context_window_tokens: int | None = None,
        compaction: CompactionConfig | None = None,
        compaction_provider: Provider | None = None,
        workspace: WorkspaceConfig | None = None,
        tools: Sequence[ToolRegistration] = (),
        hooks: Hooks | None = None,
        max_model_turns: int | None = None,
        structured_output_retry_policy: StructuredOutputRetryPolicy | None = None,
        event_buffer_size: int | None = None,
    ) -> PendingAgent:
        """Resume a persisted Rust-owned session from its session store.

        Can be used either as `async with Agent.resume(...) as agent:` or
        `agent = await Agent.resume(...)`.
        """

        builder = configure_builder(
            session_id=session_id,
            provider=provider,
            system_prompt=system_prompt,
            generation=generation,
            context_window_tokens=context_window_tokens,
            compaction=compaction,
            compaction_provider=compaction_provider,
            workspace=workspace,
            session_store=session_store,
            session_lock=session_lock,
            history_retention=history_retention,
            tools=tools,
            hooks=hooks,
            max_model_turns=max_model_turns,
            structured_output_retry_policy=structured_output_retry_policy,
            event_buffer_size=event_buffer_size,
        )
        return builder.resume()

    @classmethod
    def builder(cls, session_id: str | None = None) -> AgentBuilder:
        """Create a fresh typed AgentBuilder for fluent step-by-step construction."""

        from ._builder import AgentBuilder

        return AgentBuilder(session_id)

    @classmethod
    def _from_native(
        cls,
        native_agent: _NativeAgent,
        tools: Sequence[ToolRegistration] = (),
        hooks: Hooks | None = None,
    ) -> Agent:
        """Create an Agent from an already built native handle; reserved for adapters."""

        instance = cls.__new__(cls)
        instance._native_agent = native_agent
        instance._session_id = native_agent.session_id()
        instance._registry = ToolRegistry(tuple(tools))
        instance._hooks = None if hooks is None or hooks.is_empty() else hooks.copy()
        return instance

    @property
    def session_id(self) -> str:
        """Return the Rust-owned session identity."""

        return self._session_id

    @property
    def tools(self) -> ToolRegistry:
        """Return the host tool registry bound to this agent."""

        return self._registry

    async def execute_tool_batch(self, batch: ToolCallBatch) -> ToolSubmission:
        """Execute a pending host tool batch using this agent's registered tools."""

        return await self._registry.execute(batch)

    @overload
    def stream(
        self,
        task: str,
        *,
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: Literal[True] = True,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT]: ...

    @overload
    def stream(
        self,
        task: str,
        *,
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: Literal[False],
        auto_tools: bool = False,
    ) -> ManualHookAgentRun[FinalOutputT]: ...

    @overload
    def stream(
        self,
        task: str,
        *,
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: bool,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT] | ManualHookAgentRun[FinalOutputT]: ...

    def stream(
        self,
        task: str,
        *,
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: bool = True,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT] | ManualHookAgentRun[FinalOutputT]:
        """Start a message-first run with optional typed final output.

        When `auto_hooks=True` (the default), registered Python hooks run
        automatically on the caller's event loop before yielding the next
        message. Set `auto_hooks=False` to inspect and resolve `HookInvocation`
        messages manually. Set `auto_tools=True` to execute registered host
        tools automatically during streaming.
        """

        schema_json, ephemeral_json, options_json = encode_stream_args(
            final_output_model=final_output_model,
            structured_output_options=structured_output_options,
            ephemeral_context=ephemeral_context,
        )
        try:
            native_run = self._native_agent.stream(
                task, schema_json, ephemeral_json, options_json
            )
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        if auto_hooks:
            return AgentRun(
                native_run,
                final_output_model,
                hooks=self._hooks,
                tools=self._registry,
                auto_tools=auto_tools,
            )
        return ManualHookAgentRun(
            native_run,
            final_output_model,
            hooks=self._hooks,
            tools=self._registry,
            auto_tools=auto_tools,
        )

    async def run(
        self,
        task: str,
        *,
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
    ) -> RunResult[FinalOutputT]:
        """Run a task, executing registered host tools and lifecycle hooks in Python."""

        async with self.stream(
            task,
            final_output_model=final_output_model,
            structured_output_options=structured_output_options,
            ephemeral_context=ephemeral_context,
            auto_hooks=True,
            auto_tools=True,
        ) as run:
            async for _ in run:
                pass
            return await run.result()

    @overload
    def start_session(
        self,
        *,
        auto_hooks: Literal[True] = True,
        auto_tools: bool = False,
    ) -> AgentRun[BaseModel]: ...

    @overload
    def start_session(
        self,
        *,
        auto_hooks: Literal[False],
        auto_tools: bool = False,
    ) -> ManualHookAgentRun[BaseModel]: ...

    @overload
    def start_session(
        self,
        *,
        auto_hooks: bool,
        auto_tools: bool = False,
    ) -> AgentRun[BaseModel] | ManualHookAgentRun[BaseModel]: ...

    def start_session(
        self,
        *,
        auto_hooks: bool = True,
        auto_tools: bool = False,
    ) -> AgentRun[BaseModel] | ManualHookAgentRun[BaseModel]:
        """Start a long-lived session run with input queueing, steering, and interrupts."""

        try:
            native_run = self._native_agent.start_session()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        if auto_hooks:
            return AgentRun(
                native_run,
                None,
                hooks=self._hooks,
                tools=self._registry,
                auto_tools=auto_tools,
                session=True,
            )
        return ManualHookAgentRun(
            native_run,
            None,
            hooks=self._hooks,
            tools=self._registry,
            auto_tools=auto_tools,
            session=True,
        )

    @property
    def closed(self) -> bool:
        """Return whether `close()` has closed this Rust-owned session."""

        return self._native_agent.is_closed()

    async def close(self) -> None:
        """Close this session, releasing any held OS or custom async session lock.

        Closing is idempotent once completed. Subsequent operations on the
        closed agent fail with `MerryRuntimeError` (`code="session_closed"`).
        """

        try:
            await self._native_agent.close()
        except NativeMerryError as error:
            raise _decode_native_error(error) from error

    async def __aenter__(self) -> Self:
        if self.closed:
            raise session_closed_error(self._session_id)
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        if exc_type is asyncio.CancelledError:
            try:
                await asyncio.shield(self.close())
            except (MerryError, asyncio.CancelledError):
                pass
            return
        if exc_type is not None:
            try:
                await self.close()
            except MerryError:
                pass
            return
        await self.close()

    async def compact(
        self,
        focus: str | None = None,
        *,
        policy: CompactionPolicy | None = None,
    ) -> CompactionOutcome | None:
        """Manually compact session history outside an active run.

        Returns `None` when no compressible history exists before the retained tail.
        """

        policy_json = encode_compact_args(focus, policy)
        try:
            payload = await self._native_agent.compact(focus, policy_json)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        return decode_optional_compaction_outcome(payload, "Agent.compact()")

    async def save_session(self, store: SessionStoreInput | None = None) -> None:
        """Persist the current Rust-owned session to its configured or explicit store."""

        try:
            if store is None:
                await self._native_agent.save_session()
            else:
                await self._native_agent.save_session(
                    resolve_store_arg(store, param_name="store")
                )
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
