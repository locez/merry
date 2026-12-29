"""Async-first Python facade over the Rust-owned Merry agent."""

from __future__ import annotations

import asyncio
from collections.abc import Sequence
from types import TracebackType
from typing import TYPE_CHECKING, Literal, Self, TypeVar, overload

from pydantic import BaseModel

from . import _merry
from ._compaction import CompactionConfig, CompactionOutcome, CompactionPolicy
from ._config import (
    EphemeralContext,
    GenerationConfig,
    HistoryRetention,
    PromptProfile,
    Provider,
    StructuredOutputMode,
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
from ._json import dump_json, require_json_object
from ._media import MediaAttachment, MediaHandle, encode_attachments
from ._models import RunResult, ToolCallBatch, ToolSubmission
from ._pending import PendingAgent
from ._protocol import decode_optional_compaction_outcome, encode_compact_args
from ._run import AgentRun, ManualHookAgentRun
from ._schema import validate_model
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
        builder = _configure_builder(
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
        """Asynchronously create a session (supports custom async store locks)."""
        return _configure_builder(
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
        ).open()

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
        """Resume a persisted Rust-owned session from its session store."""
        builder = _configure_builder(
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

    @property
    def media(self) -> MediaHandle:
        """Return the scoped media handle for this session."""
        return MediaHandle(self._native_agent)

    async def execute_tool_batch(self, batch: ToolCallBatch) -> ToolSubmission:
        """Execute a pending host tool batch using this agent's registered tools."""
        return await self._registry.execute(batch)

    @overload
    def stream(
        self,
        task: str = "",
        *,
        attachments: Sequence[MediaAttachment] = (),
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: Literal[True] = True,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT]: ...

    @overload
    def stream(
        self,
        task: str = "",
        *,
        attachments: Sequence[MediaAttachment] = (),
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: Literal[False],
        auto_tools: bool = False,
    ) -> ManualHookAgentRun[FinalOutputT]: ...

    @overload
    def stream(
        self,
        task: str = "",
        *,
        attachments: Sequence[MediaAttachment] = (),
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: bool,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT] | ManualHookAgentRun[FinalOutputT]: ...

    def stream(
        self,
        task: str = "",
        *,
        attachments: Sequence[MediaAttachment] = (),
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
        auto_hooks: bool = True,
        auto_tools: bool = False,
    ) -> AgentRun[FinalOutputT] | ManualHookAgentRun[FinalOutputT]:
        """Start a message-first run with optional attachments and typed final output."""
        encoded_attachments = encode_attachments(attachments)
        if structured_output_options is not None and not isinstance(
            structured_output_options, StructuredOutputOptions
        ):
            raise TypeError(
                "structured_output_options must be a StructuredOutputOptions or None"
            )
        if structured_output_options is not None and final_output_model is None:
            raise ValueError("structured_output_options requires final_output_model")

        schema_json: str | None = None
        options_json: str | None = None
        if final_output_model is not None:
            effective_options = (
                StructuredOutputOptions()
                if structured_output_options is None
                else structured_output_options
            )
            require_descriptions = (
                effective_options.strict
                and effective_options.mode != StructuredOutputMode.JSON_OBJECT
            )
            validate_model(
                final_output_model,
                "final output model",
                strict=effective_options.strict,
                require_descriptions=require_descriptions,
            )
            schema = require_json_object(
                final_output_model.model_json_schema(),
                "final output schema",
            )
            schema_json = dump_json(schema, "final output schema")
            if structured_output_options is not None:
                options_json = dump_json(
                    structured_output_options.to_wire(),
                    "structured output options",
                )
        ephemeral_json: str | None = None
        if ephemeral_context is not None:
            if not isinstance(ephemeral_context, EphemeralContext):
                raise TypeError("ephemeral_context must be an EphemeralContext or None")
            ephemeral_json = dump_json(ephemeral_context.to_wire(), "ephemeral context")
        try:
            native_run = self._native_agent.stream(
                task,
                schema_json,
                ephemeral_json,
                options_json,
                encoded_attachments,
            )
        except NativeMerryError as error:
            raise _decode_native_error(error) from error
        run_cls = AgentRun if auto_hooks else ManualHookAgentRun
        return run_cls(
            native_run,
            final_output_model,
            hooks=self._hooks,
            tools=self._registry,
            auto_tools=auto_tools,
        )

    async def run(
        self,
        task: str = "",
        *,
        attachments: Sequence[MediaAttachment] = (),
        final_output_model: type[FinalOutputT] | None = None,
        structured_output_options: StructuredOutputOptions | None = None,
        ephemeral_context: EphemeralContext | None = None,
    ) -> RunResult[FinalOutputT]:
        """Run a task, executing registered host tools and lifecycle hooks in Python."""
        async with self.stream(
            task,
            attachments=attachments,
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
        run_cls = AgentRun if auto_hooks else ManualHookAgentRun
        return run_cls(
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
        """Close this session, releasing any held OS or custom async session lock."""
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
        resolved = None if store is None else resolve_store_arg(store)
        try:
            await self._native_agent.save_session(resolved)
        except NativeMerryError as error:
            raise _decode_native_error(error) from error


def _configure_builder(
    *,
    session_id: str | None,
    provider: Provider,
    system_prompt: str | PromptProfile | None,
    generation: GenerationConfig | None,
    context_window_tokens: int | None,
    compaction: CompactionConfig | None,
    compaction_provider: Provider | None,
    workspace: WorkspaceConfig | None,
    session_store: SessionStoreInput | None,
    session_lock: bool,
    history_retention: HistoryRetention | None,
    tools: Sequence[ToolRegistration],
    hooks: Hooks | None,
    max_model_turns: int | None,
    structured_output_retry_policy: StructuredOutputRetryPolicy | None,
    event_buffer_size: int | None,
) -> AgentBuilder:
    from ._builder import AgentBuilder

    builder = AgentBuilder(session_id).provider(provider)
    if system_prompt is not None:
        builder.system_prompt(system_prompt)
    if generation is not None:
        builder.generation(generation)
    if context_window_tokens is not None:
        builder.context_window_tokens(context_window_tokens)
    if compaction is not None:
        builder.compaction(compaction)
    if compaction_provider is not None:
        builder.compaction_provider(compaction_provider)
    if workspace is not None:
        builder.workspace(workspace)
    if session_store is not None:
        builder.session_store(session_store)
    builder.session_lock(session_lock)
    if history_retention is not None:
        builder.history_retention(history_retention)
    if max_model_turns is not None:
        builder.max_model_turns(max_model_turns)
    if structured_output_retry_policy is not None:
        builder.structured_output_retry_policy(structured_output_retry_policy)
    if event_buffer_size is not None:
        builder.event_buffer_size(event_buffer_size)
    if hooks is not None:
        builder.hooks(hooks)
    if tools:
        builder.tools(tools)
    return builder
