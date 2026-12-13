"""Composable Python hook registry with middleware chaining and filtering."""

from __future__ import annotations

import inspect
from collections.abc import Awaitable, Callable, Sequence
from typing import overload

from ._config import GenerationConfig, PromptBlock
from ._hooks import (
    AfterModelCallback,
    AfterModelDecision,
    AfterModelStepContext,
    AfterToolCallback,
    AfterToolCallContext,
    AfterToolDecision,
    BeforeModelCallback,
    BeforeModelDecision,
    BeforeModelStepContext,
    BeforeToolCallback,
    BeforeToolCallContext,
    BeforeToolDecision,
    HookDecision,
    HookInvocation,
    _require_nonblank,
)
from ._json import JsonObject, JsonValue


def _merge_prompt_blocks(
    base: list[PromptBlock],
    incoming: Sequence[PromptBlock],
) -> None:
    """Merge prompt blocks across distinct hooks; later blocks replace same-tag ones in place."""

    for block in incoming:
        for index, existing in enumerate(base):
            if existing.tag == block.tag:
                base[index] = block
                break
        else:
            base.append(block)


class Hooks:
    """Composable Python hook registry with middleware chaining and zero-cost filtering."""

    def __init__(self) -> None:
        self._before_model: list[BeforeModelCallback] = []
        self._after_model: list[AfterModelCallback] = []
        self._before_tool: list[tuple[frozenset[str] | None, BeforeToolCallback]] = []
        self._after_tool: list[tuple[frozenset[str] | None, AfterToolCallback]] = []

    def is_empty(self) -> bool:
        """Whether no hooks have been registered on this container."""

        return (
            not self._before_model
            and not self._after_model
            and not self._before_tool
            and not self._after_tool
        )

    def before_model_step(self, callback: BeforeModelCallback) -> BeforeModelCallback:
        """Register a `before_model_step` hook callback."""

        self._before_model.append(callback)
        return callback

    def after_model_step(self, callback: AfterModelCallback) -> AfterModelCallback:
        """Register an `after_model_step` hook callback."""

        self._after_model.append(callback)
        return callback

    @overload
    def before_tool_call(self, callback: BeforeToolCallback) -> BeforeToolCallback: ...

    @overload
    def before_tool_call(
        self, *, tools: Sequence[str] | None = None
    ) -> Callable[[BeforeToolCallback], BeforeToolCallback]: ...

    def before_tool_call(
        self,
        callback: BeforeToolCallback | None = None,
        *,
        tools: Sequence[str] | None = None,
    ) -> BeforeToolCallback | Callable[[BeforeToolCallback], BeforeToolCallback]:
        """Register a `before_tool_call` hook, optionally scoped to specific tool names."""

        filter_set = _normalize_tool_filter(tools)

        def register(fn: BeforeToolCallback) -> BeforeToolCallback:
            self._before_tool.append((filter_set, fn))
            return fn

        if callback is None:
            return register
        return register(callback)

    @overload
    def after_tool_call(self, callback: AfterToolCallback) -> AfterToolCallback: ...

    @overload
    def after_tool_call(
        self, *, tools: Sequence[str] | None = None
    ) -> Callable[[AfterToolCallback], AfterToolCallback]: ...

    def after_tool_call(
        self,
        callback: AfterToolCallback | None = None,
        *,
        tools: Sequence[str] | None = None,
    ) -> AfterToolCallback | Callable[[AfterToolCallback], AfterToolCallback]:
        """Register an `after_tool_call` hook, optionally scoped to specific tool names."""

        filter_set = _normalize_tool_filter(tools)

        def register(fn: AfterToolCallback) -> AfterToolCallback:
            self._after_tool.append((filter_set, fn))
            return fn

        if callback is None:
            return register
        return register(callback)

    def copy(self) -> Hooks:
        """Return a shallow snapshot copy so later mutations do not affect built agents."""

        cloned = Hooks()
        cloned._before_model = list(self._before_model)
        cloned._after_model = list(self._after_model)
        cloned._before_tool = list(self._before_tool)
        cloned._after_tool = list(self._after_tool)
        return cloned

    def subscriptions_wire(self) -> JsonObject:
        """Serialize only the subscribed hook points and tool matchers for Rust."""

        return {
            "before_model_step": bool(self._before_model),
            "after_model_step": bool(self._after_model),
            "before_tool_call": _tool_filter_to_wire(
                [flt for flt, _ in self._before_tool]
            ),
            "after_tool_call": _tool_filter_to_wire(
                [flt for flt, _ in self._after_tool]
            ),
        }

    async def evaluate(self, invocation: HookInvocation) -> HookDecision:
        """Run all matching callbacks in order and return the merged or short-circuited decision."""

        ctx = invocation.context
        if isinstance(ctx, BeforeModelStepContext):
            return await self._eval_before_model(ctx)
        if isinstance(ctx, AfterModelStepContext):
            return await self._eval_after_model(ctx)
        if isinstance(ctx, BeforeToolCallContext):
            return await self._eval_before_tool(ctx)
        return await self._eval_after_tool(ctx)

    async def _eval_before_model(
        self, ctx: BeforeModelStepContext
    ) -> BeforeModelDecision:
        current_ctx = ctx
        merged_generation: GenerationConfig | None = None
        notes: list[str] = []
        force_compact = False
        ephemeral_blocks: list[PromptBlock] = []
        compaction_contexts: list[str] = []
        for callback in self._before_model:
            decision = await _resolve_before_model(callback(current_ctx))
            if decision.action == "stop_turn":
                return decision
            if decision.generation_override is not None:
                merged_generation = decision.generation_override
                current_ctx = BeforeModelStepContext(
                    session_id=current_ctx.session_id,
                    model_turn=current_ctx.model_turn,
                    max_model_turns=current_ctx.max_model_turns,
                    session_usage=current_ctx.session_usage,
                    generation=merged_generation,
                )
            if decision.dynamic_steering_note is not None:
                notes.append(decision.dynamic_steering_note)
            force_compact = force_compact or decision.force_compact
            if decision.ephemeral_blocks:
                _merge_prompt_blocks(ephemeral_blocks, decision.ephemeral_blocks)
            if decision.compaction_user_context is not None:
                compaction_contexts.append(decision.compaction_user_context)
        return BeforeModelDecision.continue_normally(
            generation_override=merged_generation,
            dynamic_steering_note="\n\n".join(notes) if notes else None,
            force_compact=force_compact,
            ephemeral_blocks=ephemeral_blocks,
            compaction_user_context=(
                "\n\n".join(compaction_contexts) if compaction_contexts else None
            ),
        )

    async def _eval_after_model(self, ctx: AfterModelStepContext) -> AfterModelDecision:
        for callback in self._after_model:
            decision = await _resolve_after_model(callback(ctx))
            if decision.action != "accept":
                return decision
        return AfterModelDecision.accept()

    async def _eval_before_tool(self, ctx: BeforeToolCallContext) -> BeforeToolDecision:
        current_ctx = ctx
        modified = False
        for tool_filter, callback in self._before_tool:
            if tool_filter is not None and current_ctx.tool_name not in tool_filter:
                continue
            decision = await _resolve_before_tool(callback(current_ctx))
            if decision.action == "allow":
                continue
            if decision.action == "modify_input":
                if decision.arguments is None:
                    raise ValueError("modify_input decision is missing arguments")
                current_ctx = BeforeToolCallContext(
                    session_id=current_ctx.session_id,
                    model_turn=current_ctx.model_turn,
                    call_id=current_ctx.call_id,
                    tool_name=current_ctx.tool_name,
                    arguments=decision.arguments,
                    is_bridge_tool=current_ctx.is_bridge_tool,
                )
                modified = True
                continue
            return decision
        if modified:
            return BeforeToolDecision.modify_input(current_ctx.arguments)
        return BeforeToolDecision.allow()

    async def _eval_after_tool(self, ctx: AfterToolCallContext) -> AfterToolDecision:
        current_ctx = ctx
        modified = False
        for tool_filter, callback in self._after_tool:
            if tool_filter is not None and current_ctx.tool_name not in tool_filter:
                continue
            decision = await _resolve_after_tool(callback(current_ctx))
            if decision.action == "continue":
                continue
            if decision.action == "modify_output":
                if decision.output is None:
                    raise ValueError("modify_output decision is missing output")
                current_ctx = AfterToolCallContext(
                    session_id=current_ctx.session_id,
                    model_turn=current_ctx.model_turn,
                    call_id=current_ctx.call_id,
                    tool_name=current_ctx.tool_name,
                    arguments=current_ctx.arguments,
                    status=current_ctx.status,
                    output=decision.output,
                    diagnostic=current_ctx.diagnostic,
                    is_bridge_tool=current_ctx.is_bridge_tool,
                )
                modified = True
                continue
            return decision
        if modified:
            return AfterToolDecision.modify_output(current_ctx.output)
        return AfterToolDecision.continue_normally()


def _normalize_tool_filter(tools: Sequence[str] | None) -> frozenset[str] | None:
    if tools is None:
        return None
    if isinstance(tools, (str, bytes)):
        raise TypeError("tools must be a sequence of tool names, not a string")
    normalized: set[str] = set()
    for name in tools:
        _require_nonblank("tool name", name, allow_newline_tab=False)
        normalized.add(name)
    return frozenset(normalized)


def _tool_filter_to_wire(filters: Sequence[frozenset[str] | None]) -> JsonObject:
    if not filters:
        return {"mode": "none"}
    merged: set[str] = set()
    for flt in filters:
        if flt is None:
            return {"mode": "all"}
        merged.update(flt)
    if not merged:
        return {"mode": "none"}
    tools_list: list[JsonValue] = [*sorted(merged)]
    return {"mode": "only", "tools": tools_list}


async def _resolve_before_model(
    result: BeforeModelDecision | Awaitable[BeforeModelDecision],
) -> BeforeModelDecision:
    resolved = await result if inspect.isawaitable(result) else result
    if not isinstance(resolved, BeforeModelDecision):
        raise TypeError("before_model_step hook must return BeforeModelDecision")
    return resolved


async def _resolve_after_model(
    result: AfterModelDecision | Awaitable[AfterModelDecision],
) -> AfterModelDecision:
    resolved = await result if inspect.isawaitable(result) else result
    if not isinstance(resolved, AfterModelDecision):
        raise TypeError("after_model_step hook must return AfterModelDecision")
    return resolved


async def _resolve_before_tool(
    result: BeforeToolDecision | Awaitable[BeforeToolDecision],
) -> BeforeToolDecision:
    resolved = await result if inspect.isawaitable(result) else result
    if not isinstance(resolved, BeforeToolDecision):
        raise TypeError("before_tool_call hook must return BeforeToolDecision")
    return resolved


async def _resolve_after_tool(
    result: AfterToolDecision | Awaitable[AfterToolDecision],
) -> AfterToolDecision:
    resolved = await result if inspect.isawaitable(result) else result
    if not isinstance(resolved, AfterToolDecision):
        raise TypeError("after_tool_call hook must return AfterToolDecision")
    return resolved
