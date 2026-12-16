"""Wire decoders for native host-bridged lifecycle hook invocations."""

from __future__ import annotations

from ._config import GenerationConfig, ParallelToolCalls
from ._event_types import EventDiagnostic
from ._hooks import (
    AfterModelStepContext,
    AfterToolCallContext,
    BeforeModelStepContext,
    BeforeToolCallContext,
    HookInvocation,
    HookPoint,
    HookToolStatus,
    _HookSubmitter,
)
from ._json import JsonObject, require_json_object
from ._models import (
    JsonContent,
    SessionUsage,
    TextContent,
    ToolContent,
    parse_session_usage,
)


def parse_hook_invocation(
    data: JsonObject,
    submitter: _HookSubmitter,
) -> HookInvocation:
    invocation_id = _required_string(data, "id")
    request = require_json_object(data["request"], "native hook request")
    point_str = _required_string(request, "point")
    try:
        point = HookPoint(point_str)
    except ValueError as error:
        raise TypeError(f"native hook point is unsupported: {point_str}") from error

    if point == HookPoint.BEFORE_MODEL_STEP:
        usage_val = request.get("session_usage")
        session_usage = None if usage_val is None else _parse_usage(usage_val)
        generation = _parse_generation_config(request["generation_config"])
        return HookInvocation(
            id=invocation_id,
            point=point,
            context=BeforeModelStepContext(
                session_id=_required_string(request, "session_id"),
                model_turn=_required_int(request, "model_turn"),
                max_model_turns=_required_int(request, "max_model_turns"),
                session_usage=session_usage,
                generation=generation,
            ),
            _submitter=submitter,
        )

    if point == HookPoint.AFTER_MODEL_STEP:
        usage_val = request.get("session_usage")
        session_usage = None if usage_val is None else _parse_usage(usage_val)
        raw_tools = request.get("pending_tool_names")
        if not isinstance(raw_tools, list):
            raise TypeError("native hook pending_tool_names must be a list of strings")
        pending_tool_names: list[str] = []
        for item in raw_tools:
            if not isinstance(item, str):
                raise TypeError(
                    "native hook pending_tool_names must be a list of strings"
                )
            pending_tool_names.append(item)
        is_final = request.get("is_final_turn")
        if type(is_final) is not bool:
            raise TypeError("native hook is_final_turn must be a boolean")
        return HookInvocation(
            id=invocation_id,
            point=point,
            context=AfterModelStepContext(
                session_id=_required_string(request, "session_id"),
                model_turn=_required_int(request, "model_turn"),
                max_model_turns=_required_int(request, "max_model_turns"),
                assistant_text=_optional_string(
                    request.get("assistant_text"), "assistant_text"
                ),
                pending_tool_names=tuple(pending_tool_names),
                is_final_turn=is_final,
                session_usage=session_usage,
            ),
            _submitter=submitter,
        )

    if point == HookPoint.BEFORE_TOOL_CALL:
        is_bridge = request.get("is_bridge_tool")
        if type(is_bridge) is not bool:
            raise TypeError("native hook is_bridge_tool must be a boolean")
        return HookInvocation(
            id=invocation_id,
            point=point,
            context=BeforeToolCallContext(
                session_id=_required_string(request, "session_id"),
                model_turn=_required_int(request, "model_turn"),
                call_id=_required_string(request, "call_id"),
                tool_name=_required_string(request, "tool_name"),
                arguments=require_json_object(
                    request["arguments"], "hook tool arguments"
                ),
                is_bridge_tool=is_bridge,
            ),
            _submitter=submitter,
        )

    is_bridge = request.get("is_bridge_tool")
    if type(is_bridge) is not bool:
        raise TypeError("native hook is_bridge_tool must be a boolean")
    status_raw = _required_string(request, "status")
    status: HookToolStatus
    if status_raw == "succeeded":
        status = "succeeded"
    elif status_raw == "failed":
        status = "failed"
    else:
        raise TypeError(f"unsupported hook tool status: {status_raw}")
    diag_raw = request.get("diagnostic")
    diagnostic: EventDiagnostic | None = None
    if diag_raw is not None:
        diag_obj = require_json_object(diag_raw, "hook tool diagnostic")
        diagnostic = EventDiagnostic(
            code=_required_string(diag_obj, "code"),
            message=_required_string(diag_obj, "message"),
        )
    return HookInvocation(
        id=invocation_id,
        point=point,
        context=AfterToolCallContext(
            session_id=_required_string(request, "session_id"),
            model_turn=_required_int(request, "model_turn"),
            call_id=_required_string(request, "call_id"),
            tool_name=_required_string(request, "tool_name"),
            arguments=require_json_object(request["arguments"], "hook tool arguments"),
            status=status,
            output=_parse_tool_output(request["output"]),
            diagnostic=diagnostic,
            is_bridge_tool=is_bridge,
        ),
        _submitter=submitter,
    )


def _parse_tool_output(value: object) -> ToolContent:
    data = require_json_object(value, "hook tool output")
    kind = _required_string(data, "kind")
    if kind == "text":
        return TextContent(_required_string(data, "text"))
    if kind == "json":
        return JsonContent(_required_string(data, "json"))
    raise TypeError(f"unsupported tool output kind: {kind}")


def _parse_generation_config(value: object) -> GenerationConfig:
    data = require_json_object(value, "hook generation config")
    max_output_raw = data.get("max_output_tokens")
    max_output: int | None
    if max_output_raw is None:
        max_output = None
    elif type(max_output_raw) is int and max_output_raw >= 1:
        max_output = max_output_raw
    else:
        raise TypeError("generation max_output_tokens must be a positive int or None")
    parallel_raw = data.get("parallel_tool_calls")
    parallel = (
        ParallelToolCalls(parallel_raw)
        if isinstance(parallel_raw, str)
        else ParallelToolCalls.AUTO
    )
    reasoning_raw = data.get("reasoning_effort")
    reasoning = _optional_string(reasoning_raw, "reasoning_effort")
    return GenerationConfig(
        max_output_tokens=max_output,
        parallel_tool_calls=parallel,
        reasoning_effort=reasoning,
    )


def _parse_usage(value: object) -> SessionUsage:
    return parse_session_usage(value)


def _required_string(data: JsonObject, key: str) -> str:
    value = data[key]
    if not isinstance(value, str):
        raise TypeError(f"native protocol field {key!r} must be a string")
    return value


def _optional_string(value: object, key: str) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise TypeError(f"native protocol field {key!r} must be a string or null")
    return value


def _required_int(data: JsonObject, key: str) -> int:
    value = data[key]
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"native protocol field {key!r} must be an integer")
    return value
