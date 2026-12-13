"""Deterministic tests for compaction customization across config, builder, Agent, and InteractiveSession."""

from __future__ import annotations

import asyncio

import pytest
from _support import compaction_agent
from test_provider_extensions import capture_provider_request

import merry
from merry import (
    Anthropic,
    BeforeModelDecision,
    BeforeModelStepContext,
    CompactionConfig,
    CompactionPolicy,
    CompactionPrompt,
    Event,
    EventType,
    Hooks,
    MerryCompactionError,
    MerryConfigError,
    MerryProviderError,
    OpenAICompatible,
    RunStatus,
    events,
)
from merry._errors import NativeMerryError, _decode_native_error


def test_compaction_policy_prompt_and_config_validation_and_builder_wiring() -> None:
    with pytest.raises(ValueError, match="greater than zero"):
        CompactionPolicy(retained_model_turns=0)
    with pytest.raises(ValueError, match="greater than zero"):
        CompactionPolicy(target_output_tokens=0)
    with pytest.raises(ValueError, match="greater than zero"):
        CompactionPolicy(max_accepted_output_bytes=0)
    with pytest.raises(ValueError, match="non-negative"):
        CompactionPolicy(one_shot_retained_tool_exchanges=-1)
    with pytest.raises(TypeError, match="integer"):
        CompactionPolicy(one_shot_retained_tool_exchanges=True)

    with pytest.raises(ValueError, match="between 1 and 100"):
        CompactionConfig(trigger_threshold_percent=0)
    with pytest.raises(ValueError, match="between 1 and 100"):
        CompactionConfig(trigger_threshold_percent=101)
    with pytest.raises(TypeError, match="integer"):
        CompactionConfig(trigger_threshold_percent=True)
    with pytest.raises(ValueError, match="must not be blank"):
        CompactionConfig(prompt="   \n\t ")
    with pytest.raises(ValueError, match="must not be blank"):
        CompactionPrompt.default().with_user_context("  \n ")
    with pytest.raises(ValueError, match="must not be blank"):
        CompactionPrompt.custom("  \t ")

    # Zero one_shot_retained_tool_exchanges is accepted; CompactionPrompt sanitizes text
    zero_exchanges = CompactionPolicy(
        retained_model_turns=3,
        target_output_tokens=1_024,
        max_accepted_output_bytes=16_384,
        one_shot_retained_tool_exchanges=0,
    )
    prompt = CompactionPrompt.custom(
        "Keep\x00 key invariants.\r\nBe brief."
    ).with_user_context("Preserve\x00 auth\r\ndecisions.")
    assert prompt.instructions == "Keep key invariants.\nBe brief."
    assert prompt.user_context == "Preserve auth\ndecisions."
    assert prompt.with_user_context(None).user_context is None

    sanitized = CompactionConfig.from_policy(
        zero_exchanges,
        reasoning_effort="low",
        trigger_threshold_percent=65,
        prompt=prompt,
    )
    assert sanitized.prompt == prompt
    assert sanitized.policy == zero_exchanges

    # Plain string shorthand coerces to CompactionPrompt.custom(...)
    shorthand = CompactionConfig(prompt="Short manual handoff.")
    assert shorthand.prompt == CompactionPrompt.custom("Short manual handoff.")

    # Builder and direct Agent construction accept compaction + compaction_provider across both providers
    primary = OpenAICompatible(
        api_key="k-primary",
        model="gpt-4.1",
        base_url="http://127.0.0.1:8080/v1",
    )
    compactor_oai = OpenAICompatible(
        api_key="k-compact",
        model="gpt-4.1-mini",
        base_url="http://127.0.0.1:8080/v1",
        context_window_tokens=128_000,
    )
    compactor_ant = Anthropic(
        api_key="k-ant",
        model="claude-haiku-4-5",
        context_window_tokens=200_000,
    )

    built_via_builder = (
        merry.Agent.builder("py-compact-builder")
        .provider(primary)
        .compaction_provider(compactor_oai)
        .compaction(sanitized)
        .build()
    )
    assert built_via_builder.session_id == "py-compact-builder"

    built_via_ctor = merry.Agent(
        session_id="py-compact-ctor",
        provider=primary,
        compaction=CompactionConfig.disabled(
            reasoning_effort="low",
            retained_model_turns=2,
            prompt="Short manual handoff.",
        ),
        compaction_provider=compactor_ant,
    )
    assert built_via_ctor.session_id == "py-compact-ctor"

    # Native boundary preserves MerryConfigError vs MerryProviderError domains
    raw_builder = merry._merry.AgentBuilder("py-native-domain-check")
    with pytest.raises(NativeMerryError) as bad_proto:
        raw_builder.with_compaction_openai_compatible(
            "k", "m", None, "unsupported_proto", None
        )
    assert isinstance(_decode_native_error(bad_proto.value), MerryConfigError)
    with pytest.raises(NativeMerryError) as zero_window:
        raw_builder.with_compaction_anthropic("k", "m", None, 0)
    assert isinstance(_decode_native_error(zero_window.value), MerryConfigError)
    with pytest.raises(NativeMerryError) as bad_key:
        raw_builder.with_compaction_anthropic("", "m", None, None)
    assert isinstance(_decode_native_error(bad_key.value), MerryProviderError)


def test_agent_manual_compact_routes_to_compaction_provider_with_prompt_and_policy() -> (
    None
):
    async def scenario() -> None:
        config = CompactionConfig(
            enabled=False,
            reasoning_effort="low",
            retained_model_turns=3,
            target_output_tokens=1_024,
            max_accepted_output_bytes=16_384,
            one_shot_retained_tool_exchanges=2,
            trigger_threshold_percent=70,
            prompt=CompactionPrompt.custom(
                "Summarize deployment state concisely."
            ).with_user_context("Always record service versions."),
        )
        agent, recorder = compaction_agent(
            "py-manual-compact",
            primary_responses=["reply 1", "reply 2", "reply 3"],
            compaction_responses=["deployment summary v1"],
            explicit_context_window_tokens=64_000,
            compaction=config,
        )

        # Run 3 turns; configured retained_model_turns=3 leaves nothing compressible
        await agent.run("turn 1")
        await agent.run("turn 2")
        await agent.run("turn 3")
        assert await agent.compact() is None

        # Per-call policy override and manual focus merged after persistent user_context
        outcome = await agent.compact(
            focus="preserve rollback steps",
            policy=CompactionPolicy(
                retained_model_turns=1,
                target_output_tokens=700,
            ),
        )
        assert outcome is not None
        assert outcome.covered_model_turn_count == 2
        assert outcome.checkpoint_id

        compaction_reqs = [
            req for req in recorder.requests() if req["role"] == "compaction"
        ]
        assert len(compaction_reqs) == 1
        req = compaction_reqs[0]
        assert req["model"] == "compaction-test-model"
        assert req["reasoning_effort"] == "low"
        directive = req["last_user_message"]
        assert isinstance(directive, str)
        assert "Summarize deployment state concisely." in directive
        assert "Always record service versions.\n\npreserve rollback steps" in directive
        assert "Aim for at most 700 tokens." in directive

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_custom_trigger_threshold_fires_auto_compaction_with_default_prompt_user_context() -> (
    None
):
    async def scenario() -> None:
        # 16k window, 20% trigger threshold fires well below the default 85% trigger;
        # CompactionPrompt.default().with_user_context(...) keeps built-in prompt + persistent guidance.
        config = CompactionConfig(
            enabled=True,
            retained_model_turns=1,
            target_output_tokens=512,
            trigger_threshold_percent=20,
            prompt=CompactionPrompt.default().with_user_context(
                "Always retain auth invariants during auto-compaction."
            ),
        )
        agent, recorder = compaction_agent(
            "py-auto-compact-threshold",
            primary_responses=[
                "ack 1 " + ("alpha " * 700),
                "ack 2 " + ("beta " * 700),
                "ack 3 final",
            ],
            compaction_responses=[
                "auto compacted early",
                "auto compacted second",
            ],
            explicit_context_window_tokens=16_000,
            compaction=config,
        )

        first = await agent.run("turn 1 " + ("payload " * 700))
        assert first.session_usage is not None
        assert first.session_usage.compaction is not None
        assert (
            first.session_usage.compaction.compact_at_tokens
            < first.session_usage.compaction.body_budget_tokens // 4
        )

        second = await agent.run("turn 2 " + ("payload " * 700))
        third = await agent.run("turn 3 " + ("payload " * 700))
        assert any(
            isinstance(ev.payload, events.CompactionCompletedPayload)
            for ev in (*second.events, *third.events)
        )

        compaction_reqs = [
            req for req in recorder.requests() if req["role"] == "compaction"
        ]
        assert len(compaction_reqs) >= 1
        directive = compaction_reqs[0]["last_user_message"]
        assert isinstance(directive, str)
        assert "1. Primary Request and Intent:" in directive
        assert "Always retain auth invariants during auto-compaction." in directive

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_interactive_hot_update_compaction_config_and_provider_switch_and_clear() -> (
    None
):
    async def wait_idle(session: merry.InteractiveSession) -> list[Event]:
        seen: list[Event] = []
        while True:
            item = await session.next()
            assert isinstance(item, Event)
            seen.append(item)
            if (
                isinstance(item.payload, events.InteractiveRunStateChangedPayload)
                and item.payload.state is events.InteractiveRunState.WAITING_FOR_INPUT
            ):
                return seen

    async def scenario() -> None:
        agent, recorder = compaction_agent(
            "py-interactive-compact-custom",
            primary_responses=[
                "turn 1 reply",
                "turn 2 reply",
                # After clearing compaction_provider=None, primary handles compaction
                "primary fallback summary",
                "turn 3 reply",
            ],
            compaction_responses=[
                "dedicated compactor summary",
            ],
            explicit_context_window_tokens=64_000,
            compaction=CompactionConfig(
                enabled=False,
                retained_model_turns=1,
                trigger_threshold_percent=80,
                prompt="Initial prompt.",
            ),
        )

        async with agent.interactive() as session:
            initial = await session.next()
            assert isinstance(initial, Event)

            # Turn 1 with initial 80% threshold
            await session.send("first interactive turn")
            first_events = await wait_idle(session)
            initial_usage = [
                ev.payload.usage.compaction
                for ev in first_events
                if isinstance(ev.payload, events.UsageUpdatedPayload)
                and ev.payload.usage.compaction is not None
            ][-1]

            # Hot-update threshold to 50%, reasoning_effort, and plain string prompt
            await session.update_settings(
                compaction=CompactionConfig(
                    enabled=False,
                    reasoning_effort="medium",
                    retained_model_turns=1,
                    target_output_tokens=640,
                    trigger_threshold_percent=50,
                    prompt="Updated interactive compaction prompt.",
                )
            )
            await session.send("second interactive turn")
            second_events = await wait_idle(session)
            updated_usage = [
                ev.payload.usage.compaction
                for ev in second_events
                if isinstance(ev.payload, events.UsageUpdatedPayload)
                and ev.payload.usage.compaction is not None
            ][-1]
            assert updated_usage.compact_at_tokens < initial_usage.compact_at_tokens

            # Manual compact routes to dedicated compaction provider; focus is appended automatically
            outcome1 = await session.compact(
                focus="keep API contract",
                policy=CompactionPolicy(
                    retained_model_turns=1, target_output_tokens=640
                ),
            )
            assert outcome1 is not None
            assert outcome1.covered_model_turn_count == 1
            await wait_idle(session)

            # Hot-swapping to a configured provider crosses the native JSON wire cleanly
            await session.update_settings(
                compaction_provider=OpenAICompatible(
                    api_key="k-hot",
                    model="gpt-4.1-mini",
                    base_url="http://127.0.0.1:8080/v1",
                    context_window_tokens=128_000,
                )
            )

            # Clearing compaction_provider=None falls back to primary for subsequent compactions
            await session.update_settings(compaction_provider=None)
            await session.send("third interactive turn")
            await wait_idle(session)

            outcome2 = await session.compact(
                focus="keep latest state",
                policy=CompactionPolicy(retained_model_turns=1),
            )
            assert outcome2 is not None
            await wait_idle(session)

        recorded = recorder.requests()
        comp_reqs = [req for req in recorded if req["role"] == "compaction"]
        assert len(comp_reqs) == 1
        assert comp_reqs[0]["reasoning_effort"] == "medium"
        first_directive = comp_reqs[0]["last_user_message"]
        assert isinstance(first_directive, str)
        assert "Updated interactive compaction prompt." in first_directive
        assert "keep API contract" in first_directive

        primary_compaction_reqs = [
            req
            for req in recorded
            if req["role"] == "primary"
            and isinstance(req["last_user_message"], str)
            and "Updated interactive compaction prompt." in req["last_user_message"]
        ]
        assert len(primary_compaction_reqs) == 1
        assert "keep latest state" in str(
            primary_compaction_reqs[0]["last_user_message"]
        )

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_compaction_error_maps_to_merry_compaction_error() -> None:
    async def scenario() -> None:
        # Compaction provider with a smaller context window than primary fails as MerryCompactionError
        agent, _ = compaction_agent(
            "py-compact-error",
            primary_responses=["reply 1", "reply 2"],
            compaction_responses=["unused"],
            compaction_context_window_tokens=8_000,
            explicit_context_window_tokens=64_000,
            compaction=CompactionConfig(enabled=False, retained_model_turns=1),
        )
        await agent.run("turn 1")
        await agent.run("turn 2")

        with pytest.raises(MerryCompactionError) as raised:
            await agent.compact(
                policy=CompactionPolicy(retained_model_turns=1),
            )
        assert raised.value.code == "compaction_model_window_too_small"

    asyncio.run(asyncio.wait_for(scenario(), timeout=5.0))


def test_before_model_force_compact_emits_compaction_events_in_stream_and_run() -> None:
    force_enabled = False
    hooks = Hooks()

    @hooks.before_model_step
    def maybe_force_compact(_ctx: BeforeModelStepContext) -> BeforeModelDecision:
        if force_enabled:
            return BeforeModelDecision.continue_normally(
                force_compact=True,
                compaction_user_context="preserve-force-compact-anchor",
            )
        return BeforeModelDecision.continue_normally()

    def assert_compaction_event_sequence(
        recorded: tuple[Event, ...] | list[Event],
    ) -> None:
        started_idx = next(
            (
                i
                for i, ev in enumerate(recorded)
                if ev.type is EventType.COMPACTION_STARTED
            ),
            None,
        )
        completed_idx = next(
            (
                i
                for i, ev in enumerate(recorded)
                if ev.type is EventType.COMPACTION_COMPLETED
                and isinstance(ev.payload, events.CompactionCompletedPayload)
                and bool(ev.payload.checkpoint_id)
                and ev.payload.covered_history_item_count > 0
            ),
            None,
        )
        step_idx = next(
            (i for i, ev in enumerate(recorded) if ev.type is EventType.STEP_STARTED),
            None,
        )
        assert started_idx is not None
        assert completed_idx is not None
        assert step_idx is not None
        assert started_idx < completed_idx < step_idx

    with capture_provider_request("chat_completions") as (base_url, captured):

        async def scenario() -> None:
            nonlocal force_enabled
            agent = merry.Agent(
                session_id="py-force-compact-events",
                provider=OpenAICompatible(
                    api_key="sk-test",
                    model="mock-model",
                    base_url=base_url,
                    protocol="chat_completions",
                ),
                compaction=CompactionConfig(enabled=False, retained_model_turns=1),
                hooks=hooks,
            )
            async with agent:
                for prompt in ("seed 1", "seed 2"):
                    res = await agent.run(prompt)
                    assert res.status is RunStatus.COMPLETED
                    captured.get_nowait()

                # 1. Agent.stream: live events and RunResult.events both receive compaction events
                force_enabled = True
                live_events: list[Event] = []
                async with agent.stream("turn 3 stream") as run:
                    async for item in run:
                        if isinstance(item, Event):
                            live_events.append(item)
                    stream_result = await run.result()
                assert stream_result.status is RunStatus.COMPLETED
                compaction_req = captured.get_nowait().body
                captured.get_nowait()
                assert "preserve-force-compact-anchor" in str(
                    compaction_req["messages"]
                )
                assert_compaction_event_sequence(live_events)
                assert_compaction_event_sequence(stream_result.events)

                # 2. Agent.run: RunResult.events receives compaction events
                force_enabled = False
                seed3 = await agent.run("seed 3")
                assert seed3.status is RunStatus.COMPLETED
                captured.get_nowait()

                force_enabled = True
                run_result = await agent.run("turn 4 run")
                assert run_result.status is RunStatus.COMPLETED
                captured.get_nowait()
                captured.get_nowait()
                assert_compaction_event_sequence(run_result.events)

        asyncio.run(asyncio.wait_for(scenario(), timeout=10.0))
