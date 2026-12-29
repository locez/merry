from __future__ import annotations

import asyncio
import json
import socket
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler
from queue import Queue
from typing import Literal

import pytest
from _support import loopback_http_server

import merry
from merry._json import JsonObject

ProtocolKind = Literal["responses", "chat_completions", "anthropic", "gemini"]


@dataclass(frozen=True, slots=True)
class CapturedRequest:
    path: str
    headers: dict[str, str]
    body: JsonObject


def _sse_reply(protocol: ProtocolKind) -> bytes:
    if protocol == "responses":
        return (
            b'data: {"type":"response.output_text.delta","delta":"ok"}\n\n'
            b'data: {"type":"response.completed","response":{"status":"completed",'
            b'"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],'
            b'"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}}\n\n'
        )
    if protocol == "chat_completions":
        return (
            b'data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant",'
            b'"content":"ok"},"finish_reason":null}]}\n\n'
            b'data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],'
            b'"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}\n\n'
            b"data: [DONE]\n\n"
        )
    if protocol == "gemini":
        return (
            b'data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},'
            b'"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,'
            b'"candidatesTokenCount":2,"totalTokenCount":6}}\n\n'
        )
    return (
        b"event: message_start\n"
        b'data: {"type":"message_start","message":{"id":"msg_1","type":"message",'
        b'"role":"assistant","content":[],"model":"claude-test","stop_reason":null,'
        b'"usage":{"input_tokens":4,"output_tokens":0}}}\n\n'
        b"event: content_block_start\n"
        b'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        b"event: content_block_delta\n"
        b'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}\n\n'
        b"event: content_block_stop\n"
        b'data: {"type":"content_block_stop","index":0}\n\n'
        b"event: message_delta\n"
        b'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},'
        b'"usage":{"output_tokens":2}}\n\n'
        b"event: message_stop\n"
        b'data: {"type":"message_stop"}\n\n'
    )


@contextmanager
def capture_provider_request(
    protocol: ProtocolKind,
) -> Generator[tuple[str, Queue[CapturedRequest]]]:
    reply = _sse_reply(protocol)
    captured: Queue[CapturedRequest] = Queue(maxsize=4)

    class Handler(BaseHTTPRequestHandler):
        timeout = 5

        def do_POST(self) -> None:
            content_length = int(self.headers["Content-Length"])
            raw_body = self.rfile.read(content_length)
            parsed = json.loads(raw_body.decode("utf-8"))
            if not isinstance(parsed, dict):
                raise TypeError("expected JSON object body")
            header_map = {key.lower(): value for key, value in self.headers.items()}
            captured.put_nowait(
                CapturedRequest(path=self.path, headers=header_map, body=parsed)
            )
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

        def log_message(self, format: str, *args: str | int) -> None:
            pass

    with loopback_http_server(Handler, name=f"mock-{protocol}-provider") as port:
        suffix = "" if protocol in {"anthropic", "gemini"} else "/v1"
        yield f"http://127.0.0.1:{port}{suffix}", captured


def test_loopback_mock_server_skips_reverse_dns(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def fail_getfqdn(_name: str = "") -> str:
        raise AssertionError("loopback HTTP server must not invoke socket.getfqdn()")

    monkeypatch.setattr(socket, "getfqdn", fail_getfqdn)
    with capture_provider_request("chat_completions") as (base_url, _captured):
        assert base_url.startswith("http://127.0.0.1:")
        assert base_url.endswith("/v1")


@pytest.mark.parametrize(
    "protocol", ["responses", "chat_completions", "anthropic", "gemini"]
)
def test_provider_headers_and_extra_body_reach_wire_across_protocols(
    protocol: ProtocolKind,
) -> None:
    session_id = f"py-ext-{protocol}"
    headers = {
        "X-Session-Id": "${session_id}",
        "X-Tenant": "acme",
    }
    extra_body: JsonObject = {"metadata": {"tenant": "acme", "env": "test"}}

    with capture_provider_request(protocol) as (base_url, captured):
        provider: merry.Provider
        if protocol == "anthropic":
            provider = merry.Anthropic(
                api_key="sk-ant-test",
                model="claude-sonnet-4-5",
                base_url=base_url,
                headers=headers,
                extra_body=extra_body,
            )
        elif protocol == "gemini":
            provider = merry.Gemini(
                api_key="gm-test",
                model="gemini-2.5-flash",
                base_url=base_url,
                headers=headers,
                extra_body=extra_body,
                files_api_enabled=False,
            )
        else:
            provider = merry.OpenAICompatible(
                api_key="sk-test",
                model="gpt-5",
                base_url=base_url,
                protocol=protocol,
                headers=headers,
                extra_body=extra_body,
            )

        agent = merry.Agent(session_id=session_id, provider=provider)
        result = asyncio.run(agent.run("hello"))

    assert result.status is merry.RunStatus.COMPLETED
    req = captured.get_nowait()
    assert req.headers["x-session-id"] == session_id
    assert req.headers["x-tenant"] == "acme"
    assert req.body["metadata"] == {"tenant": "acme", "env": "test"}


def test_provider_extensions_reject_invalid_values() -> None:
    with pytest.raises(TypeError, match="non-finite"):
        merry.OpenAICompatible(
            api_key="sk-test",
            model="gpt-5",
            extra_body={"temperature": float("nan")},
        )

    with pytest.raises(merry.MerryConfigError):
        merry.Agent(
            session_id="bad-header",
            provider=merry.OpenAICompatible(
                api_key="sk-test",
                model="gpt-5",
                headers={"Host": "evil.example"},
            ),
        )
    with pytest.raises(merry.MerryConfigError):
        merry.Agent(
            session_id="bad-extra-body",
            provider=merry.Anthropic(
                api_key="sk-ant-test",
                model="claude-sonnet-4-5",
                extra_body={"stream": False},
            ),
        )


def test_interactive_update_settings_forwards_and_validates_compaction_provider_extensions() -> (
    None
):
    async def scenario() -> None:
        agent = merry.Agent(
            session_id="interactive-ext-settings",
            provider=merry.OpenAICompatible(
                api_key="sk-test",
                model="gpt-5",
                base_url="http://127.0.0.1:9/v1",
            ),
        )
        async with agent.start_session() as session:
            await session.update_settings(
                compaction_provider=merry.Anthropic(
                    api_key="sk-ant-test",
                    model="claude-sonnet-4-5",
                    base_url="http://127.0.0.1:9",
                    headers={"X-Session-Id": "${session_id}"},
                    extra_body={"metadata": {"role": "compaction"}},
                )
            )
            with pytest.raises(merry.MerryConfigError):
                await session.update_settings(
                    compaction_provider=merry.OpenAICompatible(
                        api_key="sk-test",
                        model="gpt-5",
                        headers={"Content-Type": "text/plain"},
                    )
                )

    asyncio.run(scenario())
