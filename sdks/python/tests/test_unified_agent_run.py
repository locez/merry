"""Regression tests for unified AgentRun concurrency, fail-fast, and manual-hook sessions."""

from __future__ import annotations

import asyncio
from typing import Annotated

import pytest
from _support import (
    context_and_hooks_agent,
    pending_native_agent,
    scripted_turns_agent,
)
from pydantic import BaseModel, Field

import merry
from merry import (
    BeforeModelDecision,
    BeforeModelStepContext,
    Event,
    HookInvocation,
    HookPoint,
    Hooks,
    events,
)


def test_concurrent_session_close_during_iteration_releases_permit_before_aexit() -> (
    None
):
    agent = scripted_turns_agent(
        turns=[{"kind": "text", "text": "next turn after concurrent close"}],
        session_id="concurrent-session-close-permit",
    )

    async def scenario() -> merry.RunResult[BaseModel]:
        pending_agent = merry.Agent._from_native(
            pending_native_agent("concurrent-session-close-pending")
        )
        running_model = asyncio.Event()
        close_task: asyncio.Task[None] | None = None

        async with pending_agent.start_session() as session:
            await session.send("start hanging model")

            async def trigger_close() -> None:
                await running_model.wait()
                await session.close()

            close_task = asyncio.create_task(trigger_close())
            async for message in session:
                if (
                    isinstance(message, Event)
                    and isinstance(message.payload, events.AgentRunStateChangedPayload)
                    and message.payload.state is events.AgentRunState.RUNNING_MODEL
                ):
                    running_model.set()

        # Prove `__aexit__` already released ActiveStepPermit BEFORE awaiting `close_task`.
        async with pending_agent.start_session() as follow_up:
            first = await follow_up.next()
            assert isinstance(first, Event)
        assert close_task is not None
        await close_task

        # Same proof for `agent.run(...)` immediately after concurrent `close()` + `__aexit__`.
        async with agent.start_session() as s2:
            initial = await s2.next()
            assert isinstance(initial, Event)
            close_s2 = asyncio.create_task(s2.close())
            async for _ in s2:
                pass
        result = await agent.run("immediate run after close")
        await close_s2
        return result

    result = asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))
    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output == "next turn after concurrent close"


def test_cancelled_session_close_still_releases_permit() -> None:
    agent = merry.Agent._from_native(pending_native_agent("cancelled-session-close"))

    async def scenario() -> None:
        session = agent.start_session()
        await session.send("hang before cancelled close")
        async for message in session:
            if (
                isinstance(message, Event)
                and isinstance(message.payload, events.AgentRunStateChangedPayload)
                and message.payload.state is events.AgentRunState.RUNNING_MODEL
            ):
                break

        close_task = asyncio.create_task(session.close())
        await asyncio.sleep(0)
        close_task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await close_task

        # Even though the outer `close()` caller was cancelled, shielded cleanup must have
        # completed and released ActiveStepPermit so a fresh session starts immediately.
        async with agent.start_session() as next_session:
            first = await next_session.next()
            assert isinstance(first, Event)

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_auto_tools_cancellation_cleans_up_and_releases_permit() -> None:
    tool_entered = asyncio.Event()
    never = asyncio.Event()

    @merry.tool
    async def hang_tool(
        tag: Annotated[str, Field(description="Tag.")],
    ) -> str:
        """Hang inside tool execution until cancelled."""
        tool_entered.set()
        await never.wait()
        return tag

    agent = scripted_turns_agent(
        turns=[
            {
                "kind": "tool_calls",
                "calls": [
                    {
                        "id": "call-hang",
                        "name": "hang_tool",
                        "arguments": {"tag": "t1"},
                    }
                ],
            },
            {"kind": "text", "text": "recovered after auto_tools cancel"},
        ],
        tools=[hang_tool],
        session_id="auto-tools-cancel-cleanup",
    )

    async def scenario() -> merry.RunResult[BaseModel]:
        async def drive_stream() -> None:
            run = agent.stream("trigger hanging tool", auto_tools=True)
            async for _ in run:
                pass

        driver = asyncio.create_task(drive_stream())
        await tool_entered.wait()
        driver.cancel()
        with pytest.raises(asyncio.CancelledError):
            await driver

        return await agent.run("follow up after tool cancellation")

    result = asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))
    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output == "recovered after auto_tools cancel"


def test_concurrent_stream_cancel_allows_immediate_result_inside_async_with() -> None:
    agent = merry.Agent._from_native(pending_native_agent("concurrent-stream-cancel"))

    async def scenario() -> tuple[
        merry.RunResult[BaseModel],
        merry.RunResult[BaseModel],
        merry.RunResult[BaseModel],
    ]:
        started = asyncio.Event()
        cancel_task: asyncio.Task[merry.RunResult[BaseModel]] | None = None

        async with agent.stream("hang until concurrently cancelled") as run:

            async def trigger_cancel() -> merry.RunResult[BaseModel]:
                await started.wait()
                return await run.cancel()

            cancel_task = asyncio.create_task(trigger_cancel())
            async for message in run:
                if (
                    isinstance(message, Event)
                    and message.type is merry.EventType.MODEL_OUTPUT_RATE_UPDATED
                ):
                    started.set()
            in_block_result = await run.result()

        assert cancel_task is not None
        cancelled_result = await cancel_task
        after_block_result = await run.result()
        return in_block_result, cancelled_result, after_block_result

    in_block_result, cancelled_result, after_block_result = asyncio.run(
        asyncio.wait_for(scenario(), timeout=5.0)
    )
    assert in_block_result.status is merry.RunStatus.CANCELLED
    assert cancelled_result == in_block_result
    assert after_block_result == in_block_result


def test_session_result_and_cancel_fail_fast_without_disrupting_live_session() -> None:
    agent = scripted_turns_agent(
        turns=[{"kind": "text", "text": "still alive after fail-fast"}],
        session_id="session-fail-fast-live",
    )

    async def scenario() -> str:
        async with agent.start_session() as session:
            initial = await session.next()
            assert isinstance(initial, Event)

            for unsupported in (session.result, session.cancel):
                with pytest.raises(merry.MerryRuntimeError) as raised:
                    await unsupported()
                assert raised.value.code == "runtime.session_run_unsupported_operation"

            with pytest.raises(merry.MerryConfigError):
                await session.save_session("   ")

            assert not session.closed
            await session.send("are you still alive?")
            async for message in session:
                if isinstance(message, Event) and isinstance(
                    message.payload, events.AssistantMessagePayload
                ):
                    return message.payload.text
        raise AssertionError("expected assistant reply from live session")

    reply = asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))
    assert reply == "still alive after fail-fast"


def test_single_turn_stream_steer_and_manual_hook_session() -> None:
    @merry.tool
    async def wait_gate(
        tag: Annotated[str, Field(description="Gate tag.")],
    ) -> str:
        """Hold the turn open at a tool boundary."""
        return f"gate:{tag}"

    stream_agent = scripted_turns_agent(
        turns=[
            {
                "kind": "tool_calls",
                "calls": [
                    {
                        "id": "call-steer",
                        "name": "wait_gate",
                        "arguments": {"tag": "s1"},
                    }
                ],
            },
            {"kind": "text", "text": "steered single-turn complete"},
        ],
        tools=[wait_gate],
        session_id="single-turn-steer",
    )

    hooks = Hooks()

    @hooks.before_model_step
    def dummy_before_model(ctx: BeforeModelStepContext) -> BeforeModelDecision:
        return BeforeModelDecision.continue_normally()

    hook_agent = context_and_hooks_agent(
        "manual-hook-session",
        [{"kind": "text", "text": "manual hook approved"}],
        hooks=hooks,
    )

    async def scenario() -> tuple[str, str]:
        async with stream_agent.stream("run single turn") as run:
            async for message in run:
                if isinstance(message, merry.ToolCallBatch):
                    steered = await run.steer("focus on summary")
                    assert steered.text == "focus on summary"
                    await stream_agent.execute_tool_batch(message)
            stream_res = await run.result()
        assert stream_res.status is merry.RunStatus.COMPLETED
        assert stream_res.final_output is not None

        manual_reply: str | None = None
        saw_hook = False
        async with hook_agent.start_session(auto_hooks=False) as manual_session:
            assert isinstance(manual_session, merry.ManualHookAgentRun)
            await manual_session.send("hello manual hook")
            async for message in manual_session:
                if isinstance(message, HookInvocation):
                    assert message.point is HookPoint.BEFORE_MODEL_STEP
                    await message.submit(BeforeModelDecision.continue_normally())
                    saw_hook = True
                elif isinstance(message, Event) and isinstance(
                    message.payload, events.AssistantMessagePayload
                ):
                    manual_reply = message.payload.text
                    break
        assert saw_hook
        assert manual_reply is not None
        return stream_res.final_output, manual_reply

    stream_output, manual_reply = asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))
    assert stream_output == "steered single-turn complete"
    assert manual_reply == "manual hook approved"


def test_concurrent_cancel_during_tool_batch_submission_releases_permit_and_preserves_result() -> (
    None
):
    @merry.tool
    async def lookup(
        key: Annotated[str, Field(description="Lookup key.")],
    ) -> str:
        """Return a deterministic value."""
        return f"val:{key}"

    agent = scripted_turns_agent(
        turns=[
            {
                "kind": "tool_calls",
                "calls": [
                    {
                        "id": "call-cancel-submit",
                        "name": "lookup",
                        "arguments": {"key": "k1"},
                    }
                ],
            },
            {"kind": "text", "text": "fresh run after cancelled batch"},
        ],
        tools=[lookup],
        session_id="concurrent-cancel-tool-submit",
    )

    async def scenario() -> tuple[
        merry.RunResult[BaseModel],
        merry.RunResult[BaseModel],
        merry.RunResult[BaseModel],
    ]:
        cancel_task: asyncio.Task[merry.RunResult[BaseModel]] | None = None
        async with agent.stream("call lookup") as run:
            async for message in run:
                if isinstance(message, merry.ToolCallBatch):
                    cancel_task = asyncio.create_task(run.cancel())
                    try:
                        await agent.execute_tool_batch(message)
                    except merry.MerryRuntimeError as err:
                        assert err.code == "operation_cancelled"
                    break

        # ActiveStepPermit must already be released on `__aexit__` BEFORE awaiting `cancel_task`,
        # and `run.result()` must return `CANCELLED` (not cached `operation_cancelled`).
        next_result = await agent.run("follow up after cancelled batch")
        run_result = await run.result()
        assert cancel_task is not None
        cancel_result = await cancel_task
        return run_result, cancel_result, next_result

    run_result, cancel_result, next_result = asyncio.run(
        asyncio.wait_for(scenario(), timeout=5.0)
    )
    assert run_result.status is merry.RunStatus.CANCELLED
    assert cancel_result == run_result
    assert next_result.status is merry.RunStatus.COMPLETED
    assert next_result.final_output == "fresh run after cancelled batch"
