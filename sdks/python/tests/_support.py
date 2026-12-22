from __future__ import annotations

import json
from collections.abc import Generator, Sequence
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from socketserver import TCPServer
from threading import Thread
from typing import Protocol, runtime_checkable

import merry
from merry import Hooks, _merry
from merry._json import JsonObject, JsonValue, dump_json
from merry._session_store import SessionStoreInput, resolve_store_arg
from merry._tools import ToolRegistration


@runtime_checkable
class _FakeResponseFactory(Protocol):
    def __call__(self, session_id: str, final_text: str, /) -> _merry.Agent: ...


@runtime_checkable
class _StreamedTextDeltaFactory(Protocol):
    def __call__(
        self, session_id: str, delta: str, final_text: str, /
    ) -> _merry.Agent: ...


@runtime_checkable
class _ScriptedToolFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        tool_name: str,
        arguments_json: str,
        final_text: str,
        /,
    ) -> _merry.Agent: ...


@runtime_checkable
class _ParallelToolCallsFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        calls_json: str,
        final_text: str,
        /,
    ) -> _merry.Agent: ...


@runtime_checkable
class _ScriptedTurnsFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        turns_json: str,
        tool_names: list[str],
        session_store: object | None,
        /,
    ) -> _merry.Agent: ...


@runtime_checkable
class _EchoRequestFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        base_instructions: str | None,
        progress_commentary: bool | None,
        progress_commentary_instructions: str | None,
        stable_blocks: list[tuple[str, str]],
        max_output_tokens: int | None,
        parallel_tool_calls: str | None,
        reasoning_effort: str | None,
        reasoning_visibility: str | None = None,
        /,
    ) -> _merry.Agent: ...


@runtime_checkable
class _FinalOutputFactory(Protocol):
    def __call__(
        self, session_id: str, arguments_json: str, final_text: str, /
    ) -> _merry.Agent: ...


@runtime_checkable
class _PendingResponseFactory(Protocol):
    def __call__(self, session_id: str, /) -> _merry.Agent: ...


@runtime_checkable
class _ContextAndHooksFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        turns_json: str,
        tool_names: list[str],
        provider_context_window_tokens: int | None = None,
        explicit_context_window_tokens: int | None = None,
        hook_subscriptions_json: str | None = None,
        max_model_turns: int | None = None,
        /,
    ) -> _merry.Agent: ...


@runtime_checkable
class _RecordedRequestsProtocol(Protocol):
    def requests_json(self) -> str: ...


@runtime_checkable
class _CompactionAgentFactory(Protocol):
    def __call__(
        self,
        session_id: str,
        primary_responses: list[str],
        compaction_responses: list[str] | None = None,
        compaction_context_window_tokens: int | None = None,
        explicit_context_window_tokens: int | None = None,
        compaction_config_json: str | None = None,
        /,
    ) -> tuple[_merry.Agent, _RecordedRequestsProtocol]: ...


def _fake_response_native(session_id: str, final_text: str) -> _merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_fake_response", None)
    if not isinstance(factory, _FakeResponseFactory):
        raise TypeError("test-utils native extension is required")
    return factory(session_id, final_text)


def _scripted_tool_native(
    session_id: str,
    tool_name: str,
    arguments_json: str,
    final_text: str,
) -> _merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_scripted_tool_call", None)
    if not isinstance(factory, _ScriptedToolFactory):
        raise TypeError("test-utils native extension is required")
    return factory(session_id, tool_name, arguments_json, final_text)


def streamed_text_delta_agent(
    *,
    delta: str,
    final_text: str = "done",
    session_id: str = "python-streamed-delta",
) -> merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_streamed_text_delta", None)
    if not isinstance(factory, _StreamedTextDeltaFactory):
        raise TypeError("test-utils native extension is required")
    native = factory(session_id, delta, final_text)
    return merry.Agent._from_native(native)


def _final_output_native(
    session_id: str, arguments_json: str, final_text: str
) -> _merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_final_output", None)
    if not isinstance(factory, _FinalOutputFactory):
        raise TypeError("test-utils native extension is required")
    return factory(session_id, arguments_json, final_text)


def pending_native_agent(session_id: str) -> _merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_pending_response", None)
    if not isinstance(factory, _PendingResponseFactory):
        raise TypeError("test-utils native extension is required")
    return factory(session_id)


def fake_agent(
    final_text: str = "done", *, session_id: str = "python-fake"
) -> merry.Agent:
    native = _fake_response_native(session_id, final_text)
    return merry.Agent._from_native(native)


def scripted_native_agent(
    *,
    tool_name: str,
    arguments: JsonObject,
    final_text: str = "done",
    session_id: str = "python-scripted",
) -> _merry.Agent:
    arguments_json = json.dumps(arguments, ensure_ascii=False, separators=(",", ":"))
    return _scripted_tool_native(session_id, tool_name, arguments_json, final_text)


def scripted_agent(
    tool: ToolRegistration,
    *,
    arguments: JsonObject,
    final_text: str = "done",
    session_id: str = "python-scripted",
) -> merry.Agent:
    native = scripted_native_agent(
        tool_name=tool.name,
        arguments=arguments,
        final_text=final_text,
        session_id=session_id,
    )
    return merry.Agent._from_native(native, tools=(tool,))


def parallel_tools_agent(
    tools: Sequence[ToolRegistration],
    *,
    calls: Sequence[JsonObject],
    final_text: str = "done",
    session_id: str = "python-parallel-tools",
) -> merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_parallel_tool_calls", None)
    if not isinstance(factory, _ParallelToolCallsFactory):
        raise TypeError("test-utils native extension is required")
    calls_json = json.dumps(list(calls), ensure_ascii=False, separators=(",", ":"))
    native = factory(session_id, calls_json, final_text)
    return merry.Agent._from_native(native, tools=tuple(tools))


def scripted_turns_agent(
    turns: Sequence[JsonValue],
    *,
    tools: Sequence[ToolRegistration] = (),
    session_store: SessionStoreInput | None = None,
    session_id: str = "python-scripted-turns",
) -> merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_scripted_turns", None)
    if not isinstance(factory, _ScriptedTurnsFactory):
        raise TypeError("test-utils native extension is required")
    turns_json = json.dumps(list(turns), ensure_ascii=False, separators=(",", ":"))
    native = factory(
        session_id,
        turns_json,
        [item.name for item in tools],
        None if session_store is None else resolve_store_arg(session_store),
    )
    return merry.Agent._from_native(native, tools=tuple(tools))


def echo_request_agent(
    *,
    session_id: str = "python-echo-request",
    prompt: merry.PromptProfile | None = None,
    generation: merry.GenerationConfig | None = None,
) -> merry.Agent:
    factory: object = getattr(_merry, "test_agent_echoing_request", None)
    if not isinstance(factory, _EchoRequestFactory):
        raise TypeError("test-utils native extension is required")
    native = factory(
        session_id,
        None if prompt is None else prompt.base_instructions,
        None if prompt is None else prompt.progress_commentary,
        None if prompt is None else prompt.progress_commentary_instructions,
        []
        if prompt is None
        else [(block.tag, block.text) for block in prompt.stable_blocks],
        None if generation is None else generation.max_output_tokens,
        None if generation is None else generation.parallel_tool_calls.value,
        None if generation is None else generation.reasoning_effort,
        None if prompt is None else prompt.reasoning_visibility.value,
    )
    return merry.Agent._from_native(native)


def final_output_agent(
    arguments: JsonObject,
    *,
    session_id: str = "python-final-output",
) -> merry.Agent:
    arguments_json = json.dumps(arguments, ensure_ascii=False, separators=(",", ":"))
    native = _final_output_native(session_id, arguments_json, "unused")
    return merry.Agent._from_native(native)


def context_and_hooks_agent(
    session_id: str,
    turns: Sequence[JsonValue],
    *,
    tools: Sequence[ToolRegistration] = (),
    hooks: Hooks | None = None,
    provider_context_window_tokens: int | None = None,
    explicit_context_window_tokens: int | None = None,
    max_model_turns: int | None = None,
) -> merry.Agent:
    factory: object = getattr(_merry, "test_agent_with_context_and_hooks", None)
    if not isinstance(factory, _ContextAndHooksFactory):
        raise TypeError("test-utils native extension is required")
    subs_json: str | None = None
    if hooks is not None and not hooks.is_empty():
        subs_json = dump_json(hooks.subscriptions_wire(), "hook subscriptions")
    turns_json = json.dumps(list(turns), ensure_ascii=False, separators=(",", ":"))
    native = factory(
        session_id,
        turns_json,
        [item.name for item in tools],
        provider_context_window_tokens,
        explicit_context_window_tokens,
        subs_json,
        max_model_turns,
    )
    return merry.Agent._from_native(native, tools=tuple(tools), hooks=hooks)


class CompactionRecorder:
    """Typed reader for recorded requests emitted by the Rust compaction test provider."""

    def __init__(self, native: _RecordedRequestsProtocol) -> None:
        self._native = native

    def requests(self) -> list[JsonObject]:
        raw: object = json.loads(self._native.requests_json())
        if not isinstance(raw, list):
            raise TypeError("recorded requests payload must be a list")
        result: list[JsonObject] = []
        for item in raw:
            if not isinstance(item, dict):
                raise TypeError("recorded request entry must be a dict")
            result.append(item)
        return result


def compaction_agent(
    session_id: str,
    primary_responses: Sequence[str],
    *,
    compaction_responses: Sequence[str] | None = None,
    compaction_context_window_tokens: int | None = None,
    explicit_context_window_tokens: int | None = None,
    compaction: merry.CompactionConfig | None = None,
) -> tuple[merry.Agent, CompactionRecorder]:
    factory: object = getattr(_merry, "test_agent_for_compaction", None)
    if not isinstance(factory, _CompactionAgentFactory):
        raise TypeError("test-utils native extension is required")
    compaction_json = (
        None
        if compaction is None
        else dump_json(compaction.to_wire(), "compaction config")
    )
    native_agent, native_recorder = factory(
        session_id,
        list(primary_responses),
        None if compaction_responses is None else list(compaction_responses),
        compaction_context_window_tokens,
        explicit_context_window_tokens,
        compaction_json,
    )
    return merry.Agent._from_native(native_agent), CompactionRecorder(native_recorder)


class _LoopbackHTTPServer(HTTPServer):
    """Loopback HTTPServer that skips `socket.getfqdn()` reverse-DNS lookups."""

    def server_bind(self) -> None:
        TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = str(host)
        self.server_port = int(port)


@contextmanager
def loopback_http_server(
    handler_cls: type[BaseHTTPRequestHandler],
    *,
    name: str,
) -> Generator[int]:
    """Run a loopback HTTP server in a background thread and yield its bound port."""

    with _LoopbackHTTPServer(("127.0.0.1", 0), handler_cls) as server:
        worker = Thread(
            target=server.serve_forever,
            kwargs={"poll_interval": 0.05},
            name=name,
        )
        worker.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            worker.join(timeout=10)
            if worker.is_alive():
                raise RuntimeError(f"{name} server did not stop")
