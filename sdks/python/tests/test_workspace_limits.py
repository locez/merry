from __future__ import annotations

import asyncio
import json
from collections.abc import Callable, Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from queue import Queue
from typing import Literal

import pytest
from _support import loopback_http_server
from pydantic import BaseModel

import merry
from merry import events


class SchemaProperty(BaseModel):
    maximum: int | None = None


class ToolSchema(BaseModel):
    properties: dict[str, SchemaProperty]


class ToolFunction(BaseModel):
    name: str
    parameters: ToolSchema


class RequestTool(BaseModel):
    function: ToolFunction


class ModelRequest(BaseModel):
    tools: list[RequestTool]


class ReadArguments(BaseModel):
    path: str
    max_lines: int | None = None


class PatchArguments(BaseModel):
    patch: str


class ReadOutput(BaseModel):
    content: str
    lines: int
    truncated: bool


@contextmanager
def capture_model_request(
    tool_response: bytes | None = None,
) -> Generator[tuple[str, Queue[bytes]]]:
    final_response = (
        b'data: {"choices":[{"index":0,"delta":{"content":"done"},'
        b'"finish_reason":"stop"}]}\n\n'
        b"data: [DONE]\n\n"
    )
    responses: Queue[bytes] = Queue(maxsize=2)
    if tool_response is not None:
        responses.put_nowait(tool_response)
    responses.put_nowait(final_response)
    requests: Queue[bytes] = Queue(maxsize=responses.qsize())

    class Handler(BaseHTTPRequestHandler):
        timeout = 5

        def do_POST(self) -> None:
            content_length = int(self.headers["Content-Length"])
            requests.put_nowait(self.rfile.read(content_length))
            response = responses.get_nowait()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        def log_message(self, format: str, *args: str | int) -> None:
            pass

    with loopback_http_server(Handler, name="workspace-limits-provider") as port:
        yield f"http://127.0.0.1:{port}/v1", requests


@pytest.mark.parametrize(
    ("limits", "expected_max_lines"),
    [
        (merry.WorkspaceLimits(), 2_000),
        (merry.WorkspaceLimits(max_read_lines=17), 17),
        (merry.WorkspaceLimits(max_read_bytes=2048), 2_000),
    ],
)
def test_workspace_limits_reach_rust_tool_schema(
    tmp_path: Path,
    limits: merry.WorkspaceLimits,
    expected_max_lines: int,
) -> None:
    with capture_model_request() as (base_url, requests):
        agent = (
            merry.AgentBuilder("workspace-limit-contract")
            .provider(
                merry.OpenAICompatible(
                    api_key="test-key",
                    model="test-model",
                    base_url=base_url,
                    protocol="chat_completions",
                )
            )
            .workspace(merry.WorkspaceConfig(root=tmp_path, limits=limits))
            .build()
        )

        async def run() -> None:
            await asyncio.wait_for(agent.run("Reply with done."), timeout=5)

        asyncio.run(run())
        request = ModelRequest.model_validate_json(requests.get(timeout=1))

    read_tool = next(
        tool.function for tool in request.tools if tool.function.name == "read_file"
    )
    assert read_tool.parameters.properties["max_lines"].maximum == expected_max_lines


def run_workspace_tool(
    root: Path,
    limits: merry.WorkspaceLimits,
    name: Literal["read_file", "apply_patch"],
    arguments: ReadArguments | PatchArguments,
) -> events.ToolCallFinishedPayload:
    chunk = json.dumps(
        {
            "choices": [
                {
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "workspace-tool-call",
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": arguments.model_dump_json(
                                        exclude_none=True
                                    ),
                                },
                            }
                        ]
                    },
                    "finish_reason": "tool_calls",
                }
            ]
        }
    )
    response = f"data: {chunk}\n\ndata: [DONE]\n\n".encode()
    with capture_model_request(response) as (base_url, requests):
        agent = (
            merry.AgentBuilder("workspace-tool-limits")
            .provider(
                merry.OpenAICompatible(
                    api_key="test-key",
                    model="test-model",
                    base_url=base_url,
                    protocol="chat_completions",
                )
            )
            .workspace(
                merry.WorkspaceConfig(
                    root=root,
                    limits=limits,
                    patch=merry.PatchConfig(write_scope=["note.txt"]),
                )
            )
            .build()
        )

        async def run() -> tuple[merry.Event, ...]:
            result = await asyncio.wait_for(agent.run("Execute the tool."), timeout=5)
            assert result.status is merry.RunStatus.COMPLETED
            return result.events

        emitted_events = asyncio.run(run())
        assert requests.qsize() == 2

    finished = [
        event.payload
        for event in emitted_events
        if isinstance(event.payload, events.ToolCallFinishedPayload)
    ]
    assert len(finished) == 1
    return finished[0]


@pytest.mark.parametrize(
    ("content", "limits", "expected_content", "expected_lines", "expected_truncated"),
    [
        ("界\n", merry.WorkspaceLimits(), "界\n", 1, False),
        (
            "界\n",
            merry.WorkspaceLimits(max_read_bytes=2),
            "... [line truncated; 4 bytes total]\n",
            1,
            True,
        ),
        (
            "界\n",
            merry.WorkspaceLimits(max_read_bytes=3),
            "界... [line truncated; 4 bytes total]\n",
            1,
            True,
        ),
        ("界\n", merry.WorkspaceLimits(max_read_bytes=4), "界\n", 1, False),
        (
            "界\n",
            merry.WorkspaceLimits(max_write_bytes=1, max_patch_bytes=1),
            "界\n",
            1,
            False,
        ),
        (
            "界\r\n",
            merry.WorkspaceLimits(max_read_bytes=4),
            "界\r... [line truncated; 5 bytes total]\n",
            1,
            True,
        ),
        ("界\r\n", merry.WorkspaceLimits(max_read_bytes=5), "界\r\n", 1, False),
        ("one\ntwo\n", merry.WorkspaceLimits(max_read_bytes=5), "one\n", 1, True),
        ("a\nb\nc\n", merry.WorkspaceLimits(max_read_bytes=4), "a\nb\n", 2, True),
    ],
)
def test_read_byte_limits_are_enforced_without_changing_other_limits(
    tmp_path: Path,
    content: str,
    limits: merry.WorkspaceLimits,
    expected_content: str,
    expected_lines: int,
    expected_truncated: bool,
) -> None:
    path = tmp_path / "note.txt"
    encoded_content = content.encode("utf-8")
    path.write_bytes(encoded_content)
    finished = run_workspace_tool(
        tmp_path, limits, "read_file", ReadArguments(path="note.txt")
    )

    assert_tool_status(finished, None)
    assert finished.output is not None
    output = ReadOutput.model_validate_json(finished.output.value)
    assert output.content == expected_content
    assert output.lines == expected_lines
    assert output.truncated is expected_truncated
    assert path.read_bytes() == encoded_content


@pytest.mark.parametrize("line_ending", ["\n", "\r\n"], ids=["lf", "crlf"])
@pytest.mark.parametrize("requested_lines", [None, 2, 3])
def test_read_line_override_controls_default_window_and_explicit_limit(
    tmp_path: Path, requested_lines: int | None, line_ending: str
) -> None:
    content = f"one{line_ending}two{line_ending}three{line_ending}"
    (tmp_path / "note.txt").write_bytes(content.encode("utf-8"))
    finished = run_workspace_tool(
        tmp_path,
        merry.WorkspaceLimits(max_read_lines=2),
        "read_file",
        ReadArguments(path="note.txt", max_lines=requested_lines),
    )

    expected_error = "tool_input_schema_invalid" if requested_lines == 3 else None
    assert_tool_status(finished, expected_error)
    if expected_error is None:
        assert finished.output is not None
        output = ReadOutput.model_validate_json(finished.output.value)
        assert output.content == f"one{line_ending}two{line_ending}"
        assert output.lines == 2
        assert output.truncated


PATCH = (
    "*** Begin Patch\n*** Update File: note.txt\n@@\n-old\n+changed\n*** End Patch\n"
)


@pytest.mark.parametrize(
    ("limits", "expected_error"),
    [
        (merry.WorkspaceLimits(), None),
        (merry.WorkspaceLimits(max_write_bytes=7), "workspace_file_too_large"),
        (merry.WorkspaceLimits(max_write_bytes=8), None),
        (
            merry.WorkspaceLimits(max_patch_bytes=len(PATCH.encode()) - 1),
            "tool_input_schema_invalid",
        ),
        (merry.WorkspaceLimits(max_patch_bytes=len(PATCH.encode())), None),
        (merry.WorkspaceLimits(max_read_bytes=4, max_read_lines=1), None),
    ],
)
def test_patch_limits_are_enforced_before_writes(
    tmp_path: Path, limits: merry.WorkspaceLimits, expected_error: str | None
) -> None:
    path = tmp_path / "note.txt"
    path.write_bytes(b"old\n")
    finished = run_workspace_tool(
        tmp_path, limits, "apply_patch", PatchArguments(patch=PATCH)
    )

    assert_tool_status(finished, expected_error)
    expected_content = "changed\n" if expected_error is None else "old\n"
    assert path.read_bytes() == expected_content.encode("utf-8")


def test_patch_preserves_crlf_for_pure_crlf_file(tmp_path: Path) -> None:
    path = tmp_path / "note.txt"
    path.write_bytes(b"old\r\n")
    finished = run_workspace_tool(
        tmp_path, merry.WorkspaceLimits(), "apply_patch", PatchArguments(patch=PATCH)
    )

    assert_tool_status(finished, None)
    assert path.read_bytes() == b"changed\r\n"


def test_patch_rejects_mixed_lf_and_crlf_file_without_modifying_bytes(
    tmp_path: Path,
) -> None:
    path = tmp_path / "note.txt"
    original = b"old\r\ntail\n"
    path.write_bytes(original)
    finished = run_workspace_tool(
        tmp_path, merry.WorkspaceLimits(), "apply_patch", PatchArguments(patch=PATCH)
    )

    assert_tool_status(finished, "apply_patch_preimage_absent")
    assert finished.result.diagnostic is not None
    assert finished.result.diagnostic.message == (
        "workspace patch preimage was not found; all 1 hunk line(s) match at line 1, "
        "but the file has mixed LF and CRLF line endings and this tool matches bytes "
        "exactly; normalize the file's line endings first or edit it without apply_patch"
    )
    assert path.read_bytes() == original


@pytest.mark.parametrize(
    "make_limits",
    [
        lambda value: merry.WorkspaceLimits(max_read_bytes=value),
        lambda value: merry.WorkspaceLimits(max_read_lines=value),
        lambda value: merry.WorkspaceLimits(max_write_bytes=value),
        lambda value: merry.WorkspaceLimits(max_patch_bytes=value),
    ],
)
@pytest.mark.parametrize("invalid_value", [0, -1])
def test_invalid_limits_are_rejected_instead_of_inheriting_defaults(
    make_limits: Callable[[int], merry.WorkspaceLimits], invalid_value: int
) -> None:
    with pytest.raises(ValueError, match="must be greater than zero"):
        make_limits(invalid_value)


def assert_tool_status(
    finished: events.ToolCallFinishedPayload, expected_error: str | None
) -> None:
    if expected_error is None:
        assert finished.result.status is events.RuntimeToolResultStatus.SUCCEEDED
        assert finished.result.diagnostic is None
    else:
        assert finished.result.status is events.RuntimeToolResultStatus.FAILED
        assert finished.result.diagnostic is not None
        assert finished.result.diagnostic.code == expected_error
