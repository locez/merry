from __future__ import annotations

import asyncio
import json
from collections.abc import Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from queue import Queue
from threading import Thread
from typing import Literal

import pytest
from pydantic import BaseModel, ConfigDict, Field

import merry
from merry._event_payloads import FinalOutputRecordedPayload
from merry._json import JsonObject

ProtocolKind = Literal["responses", "chat_completions"]


class StrictAnswer(BaseModel):
    model_config = ConfigDict(extra="forbid")
    answer: str = Field(description="Final answer text.")


class NestedDefaultExtra(BaseModel):
    tag: str


class DescribedIgnoreAnswer(BaseModel):
    model_config = ConfigDict(extra="ignore")
    answer: str = Field(description="Described answer with extra=ignore.")


class LenientAnswer(BaseModel):
    model_config = ConfigDict(extra="ignore")
    answer: str
    nested: NestedDefaultExtra | None = None


class AllowExtraAnswer(BaseModel):
    model_config = ConfigDict(extra="allow")
    answer: str = Field(description="Disallowed extra=allow model.")


class NestedAllowExtra(BaseModel):
    model_config = ConfigDict(extra="allow")
    tag: str


class ParentWithAllowChild(BaseModel):
    model_config = ConfigDict(extra="ignore")
    child: NestedAllowExtra


def _sse_payload(protocol: ProtocolKind, text: str) -> bytes:
    encoded = json.dumps(text)
    if protocol == "responses":
        return (
            f'data: {{"type":"response.output_text.delta","delta":{encoded}}}\n\n'
            f'data: {{"type":"response.completed","response":{{"status":"completed",'
            f'"output":[{{"type":"message","content":[{{"type":"output_text","text":{encoded}}}]}}],'
            f'"usage":{{"input_tokens":4,"output_tokens":2,"total_tokens":6}}}}}}\n\n'
        ).encode()
    return (
        f'data: {{"id":"chatcmpl-1","choices":[{{"index":0,"delta":{{"role":"assistant",'
        f'"content":{encoded}}},"finish_reason":null}}]}}\n\n'
        'data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],'
        '"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}\n\n'
        "data: [DONE]\n\n"
    ).encode()


@contextmanager
def mock_structured_server(
    protocol: ProtocolKind,
    text: str,
) -> Generator[tuple[str, Queue[JsonObject]]]:
    reply = _sse_payload(protocol, text)
    captured: Queue[JsonObject] = Queue(maxsize=4)

    class Handler(BaseHTTPRequestHandler):
        timeout = 5

        def do_POST(self) -> None:
            content_length = int(self.headers["Content-Length"])
            parsed = json.loads(self.rfile.read(content_length).decode("utf-8"))
            if not isinstance(parsed, dict):
                raise TypeError("expected JSON object body")
            captured.put_nowait(parsed)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

        def log_message(self, format: str, *args: str | int) -> None:
            pass

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(
            target=server.serve_forever,
            kwargs={"poll_interval": 0.05},
            name=f"mock-so-{protocol}",
        )
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/v1", captured
        finally:
            server.shutdown()
            worker.join(timeout=10)


def test_native_schema_lenient_fence_and_non_strict_model_end_to_end() -> None:
    fenced = '```json\n{"answer": "from-native", "nested": {"tag": "v1"}}\n```'
    with mock_structured_server("responses", fenced) as (base_url, captured):
        provider = merry.OpenAICompatible(
            api_key="sk-test",
            model="gpt-5",
            base_url=base_url,
            protocol="responses",
        )
        options = merry.StructuredOutputOptions(
            mode=merry.StructuredOutputMode.NATIVE_SCHEMA,
            strict=False,
            lenient_fence=True,
        )

        async def scenario() -> merry.RunResult[LenientAnswer]:
            async with merry.Agent(
                session_id="py-native-so",
                provider=provider,
            ) as agent:
                return await agent.run(
                    "Return structured output.",
                    final_output_model=LenientAnswer,
                    structured_output_options=options,
                )

        result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output is None
    assert result.structured_output == LenientAnswer(
        answer="from-native", nested=NestedDefaultExtra(tag="v1")
    )
    assert result.final_output_record is not None
    assert result.final_output_record.call_id is None
    recorded_events = [
        event.payload
        for event in result.events
        if isinstance(event.payload, FinalOutputRecordedPayload)
    ]
    assert len(recorded_events) == 1
    assert recorded_events[0].call_id is None

    body = captured.get_nowait()
    assert body.get("tools") is None
    text_cfg = body["text"]
    assert isinstance(text_cfg, dict)
    fmt = text_cfg["format"]
    assert isinstance(fmt, dict)
    assert fmt["type"] == "json_schema"
    assert fmt["strict"] is False


def test_json_object_mode_relaxes_descriptions_and_renders_json_object() -> None:
    class JsonObjModel(BaseModel):
        model_config = ConfigDict(extra="forbid")
        answer: str

    with mock_structured_server("chat_completions", '{"answer": "obj-ok"}') as (
        base_url,
        captured,
    ):
        provider = merry.OpenAICompatible(
            api_key="sk-test",
            model="gpt-5",
            base_url=base_url,
            protocol="chat_completions",
        )
        options = merry.StructuredOutputOptions(
            mode=merry.StructuredOutputMode.JSON_OBJECT,
        )

        async def scenario() -> merry.RunResult[JsonObjModel]:
            async with merry.Agent(
                session_id="py-json-obj",
                provider=provider,
            ) as agent:
                return await agent.run(
                    "Return JSON object.",
                    final_output_model=JsonObjModel,
                    structured_output_options=options,
                )

        result = asyncio.run(scenario())

    assert result.status is merry.RunStatus.COMPLETED
    assert result.final_output is None
    assert result.structured_output == JsonObjModel(answer="obj-ok")
    body = captured.get_nowait()
    assert body["response_format"] == {"type": "json_object"}


def test_python_schema_validation_strict_vs_non_strict_and_tools_conflict() -> None:
    provider = merry.OpenAICompatible(
        api_key="sk-test",
        model="gpt-5",
        base_url="http://127.0.0.1:9/v1",
    )

    @merry.tool(description="Echo text.")
    async def echo(text: str = Field(description="Text to echo.")) -> str:
        return text

    async def scenario() -> None:
        async with merry.Agent(
            session_id="py-so-validation",
            provider=provider,
            tools=[echo],
        ) as agent:
            with pytest.raises(ValueError, match="requires final_output_model"):
                agent.stream(
                    "hi",
                    structured_output_options=merry.StructuredOutputOptions(
                        mode=merry.StructuredOutputMode.NATIVE_SCHEMA
                    ),
                )
            with pytest.raises(ValueError, match="Field\\(description="):
                agent.stream("hi", final_output_model=LenientAnswer)
            with pytest.raises(ValueError, match="extra='forbid'"):
                agent.stream("hi", final_output_model=DescribedIgnoreAnswer)
            with pytest.raises(ValueError, match="extra='allow'"):
                agent.stream(
                    "hi",
                    final_output_model=AllowExtraAnswer,
                    structured_output_options=merry.StructuredOutputOptions(
                        mode=merry.StructuredOutputMode.TOOL, strict=False
                    ),
                )
            with pytest.raises(ValueError, match="extra='allow'"):
                agent.stream(
                    "hi",
                    final_output_model=ParentWithAllowChild,
                    structured_output_options=merry.StructuredOutputOptions(
                        mode=merry.StructuredOutputMode.TOOL, strict=False
                    ),
                )
            with pytest.raises(merry.MerryConfigError):
                agent.stream(
                    "hi",
                    final_output_model=StrictAnswer,
                    structured_output_options=merry.StructuredOutputOptions(
                        mode=merry.StructuredOutputMode.NATIVE_SCHEMA
                    ),
                )

    asyncio.run(scenario())
