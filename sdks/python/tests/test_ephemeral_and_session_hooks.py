"""Deterministic tests for session hook stop-turn recovery and ephemeral context isolation."""

from __future__ import annotations

import asyncio

import pytest
from _support import context_and_hooks_agent
from test_provider_extensions import capture_provider_request

import merry
from merry import (
    BeforeModelDecision,
    BeforeModelStepContext,
    BeforeToolCallContext,
    BeforeToolDecision,
    EphemeralContext,
    EphemeralContextScope,
    Event,
    Hooks,
    OpenAICompatible,
    PromptBlock,
    RunStatus,
    events,
)


def test_session_stop_turn_returns_cleanly_to_idle_for_next_send() -> None:
    calls_seen = 0

    @merry.tool
    async def escalate() -> str:
        """Escalate a request to an operator."""
        return "escalated"

    hooks = Hooks()

    @hooks.before_tool_call(tools=["escalate"])
    def stop_first(ctx: BeforeToolCallContext) -> BeforeToolDecision:
        nonlocal calls_seen
        calls_seen += 1
        return BeforeToolDecision.stop_turn("escalated to operator")

    async def scenario() -> None:
        agent = context_and_hooks_agent(
            "py-session-stop-turn",
            [
                {
                    "kind": "tool_calls",
                    "calls": [{"id": "c1", "name": "escalate", "arguments": {}}],
                },
                {"kind": "text", "text": "recovered on next turn"},
            ],
            tools=(escalate,),
            hooks=hooks,
        )
        async with agent.start_session(auto_hooks=True, auto_tools=True) as session:
            first_state = await session.next()
            assert isinstance(first_state, Event)

            # Turn 1: model calls escalate -> hook StopTurn -> session returns to waiting_for_input
            await session.send("please escalate")
            while True:
                item = await session.next()
                assert isinstance(item, Event)
                if (
                    isinstance(item.payload, events.AgentRunStateChangedPayload)
                    and item.payload.state is events.AgentRunState.WAITING_FOR_INPUT
                ):
                    break
            assert calls_seen == 1

            # Turn 2: session is still healthy and handles next user input cleanly
            await session.send("continue normally")
            seen_completed = False
            while True:
                item = await session.next()
                assert isinstance(item, Event)
                if isinstance(item.payload, events.StepCompletedPayload):
                    seen_completed = True
                if (
                    isinstance(item.payload, events.AgentRunStateChangedPayload)
                    and item.payload.state is events.AgentRunState.WAITING_FOR_INPUT
                ):
                    break
            assert seen_completed

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_ephemeral_context_and_hook_merging_and_session_isolation() -> None:
    with pytest.raises(ValueError, match="duplicate prompt block tag"):
        EphemeralContext([PromptBlock("dup", "a"), PromptBlock("dup", "b")])
    with pytest.raises(ValueError, match="duplicate prompt block tag"):
        BeforeModelDecision.continue_normally(
            ephemeral_blocks=[PromptBlock("dup", "a"), PromptBlock("dup", "b")]
        )

    hooks = Hooks()

    @hooks.before_model_step
    def hook_one(_ctx: BeforeModelStepContext) -> BeforeModelDecision:
        return BeforeModelDecision.continue_normally(
            ephemeral_blocks=[
                PromptBlock("shared", "from-hook-1"),
                PromptBlock("only_1", "one"),
            ],
            compaction_user_context="anchor-one",
        )

    @hooks.before_model_step
    def hook_two(_ctx: BeforeModelStepContext) -> BeforeModelDecision:
        return BeforeModelDecision.continue_normally(
            ephemeral_blocks=[PromptBlock("shared", "from-hook-2")],
            compaction_user_context="anchor-two",
        )

    with capture_provider_request("chat_completions") as (base_url, captured):

        async def scenario() -> None:
            merged = await hooks._eval_before_model(
                BeforeModelStepContext(
                    session_id="py-ephemeral-hooks-1",
                    model_turn=1,
                    max_model_turns=4,
                    session_usage=None,
                    generation=merry.GenerationConfig(),
                )
            )
            assert merged.compaction_user_context == "anchor-one\n\nanchor-two"
            assert merged.ephemeral_blocks == (
                PromptBlock("shared", "from-hook-2"),
                PromptBlock("only_1", "one"),
            )
            agent = merry.Agent(
                session_id="py-ephemeral-hooks-1",
                provider=OpenAICompatible(
                    api_key="sk-test",
                    model="mock-model",
                    base_url=base_url,
                    protocol="chat_completions",
                ),
                hooks=hooks,
            )
            async with agent:
                result = await agent.run(
                    "inspect",
                    ephemeral_context=EphemeralContext(
                        [
                            PromptBlock("shared", "from-turn"),
                            PromptBlock("turn_only", "turn-val"),
                        ],
                        scope=EphemeralContextScope.FIRST_STEP,
                    ),
                )
                assert result.status is RunStatus.COMPLETED

                async with agent.start_session(auto_hooks=True) as session:
                    first_state = await session.next()
                    assert isinstance(first_state, Event)
                    await session.send(
                        "session-1",
                        ephemeral_context=EphemeralContext(
                            [PromptBlock("ctx", "i1-only")],
                            scope=EphemeralContextScope.FIRST_STEP,
                        ),
                    )
                    async for item in session:
                        if (
                            isinstance(item, Event)
                            and isinstance(
                                item.payload, events.AgentRunStateChangedPayload
                            )
                            and item.payload.state
                            is events.AgentRunState.WAITING_FOR_INPUT
                        ):
                            break
                    await session.send("session-2")
                    async for item in session:
                        if (
                            isinstance(item, Event)
                            and isinstance(
                                item.payload, events.AgentRunStateChangedPayload
                            )
                            and item.payload.state
                            is events.AgentRunState.WAITING_FOR_INPUT
                        ):
                            break

        asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))

    req_run = captured.get_nowait().body
    req_i1 = captured.get_nowait().body
    req_i2 = captured.get_nowait().body
    assert captured.empty()

    run_msgs = req_run["messages"]
    assert isinstance(run_msgs, list)
    run_texts: list[str] = []
    for message in run_msgs:
        if isinstance(message, dict):
            content = message.get("content")
            if isinstance(content, str):
                run_texts.append(content)
    assert any("<turn_only>\nturn-val\n</turn_only>" in t for t in run_texts)
    assert any("<shared>\nfrom-hook-2\n</shared>" in t for t in run_texts)
    assert not any("from-turn" in t or "from-hook-1" in t for t in run_texts)

    i1_str = str(req_i1["messages"])
    i2_str = str(req_i2["messages"])
    assert "i1-only" in i1_str
    assert "i1-only" not in i2_str
