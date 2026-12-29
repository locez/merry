from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest
from _support import (
    fake_agent,
    final_output_agent,
    pending_native_agent,
    scripted_native_agent,
    streamed_text_delta_agent,
)
from pydantic import BaseModel, ConfigDict, Field

import merry
from merry import events
from merry._media import NativeMediaTuple
from merry._protocol import parse_message

_MT = list[NativeMediaTuple] | None
from merry._run import AgentRun


class FinalAnswer(BaseModel):
    model_config = ConfigDict(extra="forbid")

    answer: str = Field(description="Structured answer text.")


class _StubNativeRun:
    async def next(self) -> str | None:
        return None

    async def submit_tool_results(
        self,
        batch_id: str,
        results_json: str,
        media_batches: list[list[NativeMediaTuple]] | None = None,
        artifact_batches: list[list[str]] | None = None,
    ) -> str:
        raise AssertionError(f"unexpected submission: {batch_id}, {results_json}")

    async def submit_hook_decision(
        self, invocation_id: str, decision_json: str
    ) -> None:
        raise AssertionError(
            f"unexpected hook decision: {invocation_id}, {decision_json}"
        )

    async def fail_hook_invocation(self, invocation_id: str, message: str) -> None:
        raise AssertionError(f"unexpected hook failure: {invocation_id}, {message}")

    async def result(self) -> str:
        raise AssertionError("unexpected result call")

    async def cancel(self) -> str:
        raise AssertionError("unexpected cancel call")

    async def submit(
        self,
        text: str,
        ephemeral_context_json: str | None = None,
        attachments: _MT = None,
    ) -> str:
        raise AssertionError(f"unexpected submit: {text}, {ephemeral_context_json}")

    async def steer(self, text: str, attachments: _MT = None) -> str:
        raise AssertionError(f"unexpected steer: {text}")

    async def queue(self, text: str, attachments: _MT = None) -> str:
        raise AssertionError(f"unexpected queue: {text}")

    async def update_input(self, input_id: int, text: str) -> None:
        raise AssertionError(f"unexpected update_input: {input_id}, {text}")

    async def remove_input(self, input_id: int) -> None:
        raise AssertionError(f"unexpected remove_input: {input_id}")

    async def set_paused(self, paused: bool) -> None:
        raise AssertionError(f"unexpected set_paused: {paused}")

    async def flush(self) -> None:
        raise AssertionError("unexpected flush")

    async def snapshot(self) -> str:
        raise AssertionError("unexpected snapshot")

    async def interrupt(self) -> None:
        raise AssertionError("unexpected interrupt")

    async def save_session(self, store: object | None = None) -> None:
        raise AssertionError(f"unexpected save_session: {store}")

    async def update_settings(self, settings_json: str) -> None:
        raise AssertionError(f"unexpected update_settings: {settings_json}")

    async def compact(
        self, focus: str | None = None, policy_json: str | None = None
    ) -> str | None:
        raise AssertionError(f"unexpected compact: {focus}, {policy_json}")

    async def close(self) -> None:
        raise AssertionError("unexpected close")


class InvalidMessageNative(_StubNativeRun):
    def __init__(self) -> None:
        self.next_calls = 0

    async def next(self) -> str:
        self.next_calls += 1
        return json.dumps(
            {
                "kind": "event",
                "event": {
                    "type": "session_started",
                    "source": {"session_id": "invalid-message", "sequence": 1},
                    "unsupported": True,
                },
            }
        )


class InvalidResultNative(_StubNativeRun):
    def __init__(self) -> None:
        self.result_calls = 0

    async def result(self) -> str:
        self.result_calls += 1
        return '{"status":"completed"}'


def test_agent_run_preserves_event_order_and_terminal_result() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        agent = fake_agent("hello", session_id="event-order")
        seen_messages: list[merry.Event | merry.ToolCallBatch] = []
        async with agent.stream("Say hello.") as run:
            async for message in run:
                seen_messages.append(message)
            return await run.result()

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.model_turns_run == 1
    assert result.final_output == "hello"
    assert [message.type.value for message in result.events] == [
        "session_started",
        "step_started",
        "assistant_message",
        "step_completed",
    ]
    assert all(isinstance(message, merry.Event) for message in result.events)


def test_agent_run_preserves_multiline_assistant_output() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        async with fake_agent(
            "first line\nsecond line", session_id="multiline-run"
        ).stream("Return two lines.") as run:
            while await run.next() is not None:
                pass
            return await run.result()

    result = asyncio.run(scenario())

    assert result.final_output == "first line\nsecond line"
    message = result.events[2]
    assert isinstance(message.payload, events.AssistantMessagePayload)
    assert message.payload.text == "first line\nsecond line"


def test_pure_newline_delta_keeps_run_active() -> None:
    async def scenario() -> tuple[merry.RunResult[BaseModel], list[str]]:
        deltas: list[str] = []
        async with streamed_text_delta_agent(
            delta="\r\n",
            final_text="Order loaded.",
            session_id="newline-delta",
        ).stream("Stream a result.") as run:
            while (event := await run.next()) is not None:
                if isinstance(event, merry.Event) and isinstance(
                    event.payload, events.AssistantMessageDeltaPayload
                ):
                    deltas.append(event.payload.delta)
            return await run.result(), deltas

    result, deltas = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output == "Order loaded."
    assert deltas == ["\r\n"]
    assert not any(
        isinstance(event.payload, events.AssistantMessageDeltaPayload)
        for event in result.events
    )


def test_result_requires_eof_and_cancel_is_idempotent() -> None:
    async def scenario() -> tuple[
        merry.RunResult[BaseModel], merry.RunResult[BaseModel]
    ]:
        native = scripted_native_agent(
            tool_name="lookup_order",
            arguments={"order_id": "A123"},
            session_id="cancel-run",
        )
        run = merry.Agent._from_native(native).stream("Cancel me.")
        while True:
            message = await run.next()
            assert message is not None
            if isinstance(message, merry.ToolCallBatch):
                break
        with pytest.raises(merry.MerryRuntimeError) as raised:
            await run.result()
        assert raised.value.code == "agent_run_not_finished"
        first = await run.cancel()
        second = await run.cancel()
        return first, second

    first, second = asyncio.run(scenario())

    assert first.status is merry.RunStatus.CANCELLED
    assert second == first


def test_async_with_cancels_unfinished_run_on_early_break() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = pending_native_agent("async-with-cancel")
        async with merry.Agent._from_native(native).stream("Close on exit.") as run:
            first = await run.next()
            assert isinstance(first, merry.Event)
        return await run.result()

    result = asyncio.run(scenario())
    assert result.status is merry.RunStatus.CANCELLED


def test_close_after_terminal_error_does_not_re_raise() -> None:
    async def scenario() -> None:
        native = InvalidMessageNative()
        with pytest.raises(merry.MerryInternalError) as raised:
            async with AgentRun[BaseModel](native, None) as run:
                await run.next()
        assert raised.value.code == "protocol.native_message_invalid"

    asyncio.run(scenario())


def test_invalid_invocation_fields_are_rejected_at_the_protocol_boundary() -> None:
    native = InvalidMessageNative()
    run = AgentRun[BaseModel](native, None)
    payload = json.dumps(
        {
            "kind": "tool_invocations",
            "id": "batch-1",
            "invocations": [
                {
                    "id": "call-1",
                    "name": "lookup_order",
                    "arguments": {"order_id": "A123"},
                    "unsupported": True,
                }
            ],
        }
    )

    with pytest.raises(TypeError, match="unsupported fields"):
        parse_message(payload, run)


def test_invalid_native_message_error_is_terminal_and_repeatable() -> None:
    native = InvalidMessageNative()
    run = AgentRun[BaseModel](native, None)

    for operation in (run.next, run.next, run.result):
        with pytest.raises(merry.MerryInternalError) as raised:
            asyncio.run(operation())
        assert raised.value.code == "protocol.native_message_invalid"

    assert native.next_calls == 1


def test_invalid_native_result_error_is_terminal_and_repeatable() -> None:
    native = InvalidResultNative()
    run = AgentRun[BaseModel](native, None)

    for _ in range(2):
        with pytest.raises(merry.MerryInternalError) as raised:
            asyncio.run(run.result())
        assert raised.value.code == "protocol.native_result_invalid"

    assert native.result_calls == 1


def test_retryable_tool_result_error_keeps_the_batch_active() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = scripted_native_agent(
            tool_name="lookup_order",
            arguments={"order_id": "A123"},
            final_text="Order loaded.",
            session_id="retryable-result",
        )
        async with merry.Agent._from_native(native).stream("Load the order.") as run:
            batch: merry.ToolCallBatch | None = None
            while batch is None:
                message = await run.next()
                assert message is not None
                if isinstance(message, merry.ToolCallBatch):
                    batch = message

            with pytest.raises(merry.MerryRuntimeError) as raised:
                await batch.submit(
                    [
                        merry.ToolResult.succeeded(
                            batch.invocations[0].id, merry.TextContent("")
                        )
                    ]
                )
            assert raised.value.code == "unsupported_tool_result_content"
            assert not run.finished

            submission = await batch.submit(
                [
                    merry.ToolResult.succeeded(
                        batch.invocations[0].id,
                        merry.TextContent("loaded"),
                    )
                ]
            )
            assert submission is merry.ToolSubmission.ACCEPTED
            while await run.next() is not None:
                pass
            return await run.result()

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output == "Order loaded."


def test_explicit_tool_batch_must_be_submitted_before_run_advances() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = scripted_native_agent(
            tool_name="lookup_order",
            arguments={"order_id": "A123"},
            final_text="Order loaded.",
            session_id="manual-batch",
        )
        agent = merry.Agent._from_native(native)
        async with agent.stream("Load the order.") as run:
            batch: merry.ToolCallBatch | None = None
            while batch is None:
                message = await run.next()
                assert message is not None
                if isinstance(message, merry.ToolCallBatch):
                    batch = message

            with pytest.raises(merry.MerryToolError) as raised:
                await batch.submit([])
            assert raised.value.code == "tool_batch_mismatch"

            invocation = batch.invocations[0]
            submission = await batch.submit(
                [merry.ToolResult.succeeded(invocation.id, merry.TextContent("loaded"))]
            )
            assert submission is merry.ToolSubmission.ACCEPTED
            while await run.next() is not None:
                pass
            return await run.result()

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output == "Order loaded."


def test_structured_output_is_decoded_after_rust_records_it() -> None:
    async def scenario() -> merry.RunResult[FinalAnswer]:
        agent = final_output_agent({"answer": "structured"})
        return await agent.run(
            "Return a structured answer.",
            final_output_model=FinalAnswer,
        )

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.structured_output == FinalAnswer(answer="structured")
    assert result.final_output_json == {"answer": "structured"}


def test_session_store_save_and_resume_preserves_session_identity(
    tmp_path: Path,
) -> None:
    async def scenario() -> str:
        store_root = tmp_path / "sessions"
        provider = merry.OpenAICompatible(
            api_key="sk-test",
            model="gpt-test",
            base_url="https://api.example.test/v1",
        )
        async with merry.Agent(
            session_id="resume-test",
            provider=provider,
            session_store=store_root,
        ) as agent:
            await agent.save_session()
        async with merry.Agent.resume(
            "resume-test",
            provider=provider,
            session_store=store_root,
        ) as resumed:
            return resumed.session_id

    assert asyncio.run(scenario()) == "resume-test"


def test_close_cancels_an_unfinished_run_and_keeps_terminal_result() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = pending_native_agent("close-run")
        run = merry.Agent._from_native(native).stream("Close me.")
        await asyncio.wait_for(run.close(), timeout=5)
        return await run.result()

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.CANCELLED


def test_close_after_the_run_reached_eof_keeps_the_completed_result() -> None:
    async def scenario() -> tuple[
        merry.RunResult[BaseModel], merry.RunResult[BaseModel]
    ]:
        run = fake_agent(session_id="close-completed").stream("Close me.")
        while await run.next() is not None:
            pass
        before = await run.result()
        await asyncio.wait_for(run.close(), timeout=5)
        return before, await run.result()

    before, after = asyncio.run(scenario())

    assert before.status is merry.RunStatus.COMPLETED
    assert after.status is before.status


async def _drain_pending_turn_prefix(run: AgentRun[BaseModel]) -> None:
    for expected_type in (
        "agent_run_state_changed",
        "session_started",
        "step_started",
        "model_output_rate_updated",
    ):
        message = await run.next()
        assert isinstance(message, merry.Event)
        assert message.type.value == expected_type


def test_direct_next_cancellation_persists_a_terminal_result() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = pending_native_agent("direct-next-cancel")
        run = merry.Agent._from_native(native).stream("Wait for cancellation.")
        await _drain_pending_turn_prefix(run)
        next_task = asyncio.create_task(run.next())

        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(asyncio.shield(next_task), timeout=0.2)

        next_task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await next_task
        return await asyncio.wait_for(run.result(), timeout=1)

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.CANCELLED


def test_concurrent_next_is_rejected_without_disrupting_active_run() -> None:
    async def scenario() -> merry.RunResult[BaseModel]:
        native = pending_native_agent("concurrent-next")
        run = merry.Agent._from_native(native).stream("Wait for cancellation.")
        await _drain_pending_turn_prefix(run)

        active_task = asyncio.create_task(run.next())
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(asyncio.shield(active_task), timeout=0.2)

        with pytest.raises(merry.MerryRuntimeError) as raised:
            await run.next()
        assert raised.value.code == "runtime.run_state"

        active_task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await active_task
        return await asyncio.wait_for(run.result(), timeout=1)

    result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.CANCELLED
