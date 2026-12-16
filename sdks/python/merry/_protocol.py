"""Conversion between the native JSON protocol and typed Python models."""

from __future__ import annotations

import json
from typing import TypeVar

from pydantic import BaseModel

from ._compaction import CompactionOutcome, CompactionPolicy
from ._errors import MerryErrorInfo, MerryInternalError, output_decode_error
from ._event_parser import parse_event
from ._event_types import EventDiagnostic, QueuedInput, QueuedInputs
from ._events import Event
from ._hook_protocol import parse_hook_invocation
from ._hooks import HookInvocation, _HookSubmitter
from ._json import (
    JsonObject,
    dump_json,
    require_json_object,
    require_json_value,
    validate_object_keys,
)
from ._models import (
    BlockedReason,
    FinalOutputRecord,
    HookStopInfo,
    RunResult,
    RunStatus,
    SessionUsage,
    ToolCall,
    ToolCallBatch,
    ToolSubmission,
    _BatchSubmitter,
)

OutputT = TypeVar("OutputT", bound=BaseModel)


def parse_message(
    payload: str,
    submitter: _BatchSubmitter,
    hook_submitter: _HookSubmitter | None = None,
) -> Event | ToolCallBatch | HookInvocation:
    decoded: object = _decode_json(payload, "native run message")
    data = require_json_object(decoded, "native run message")
    kind = _required_string(data, "kind")
    if kind == "event":
        validate_object_keys(data, "native event message", required={"kind", "event"})
        event_value = data["event"]
        return parse_event(event_value)
    if kind == "tool_invocations":
        validate_object_keys(
            data,
            "native tool invocation message",
            required={"kind", "id", "invocations"},
        )
        return _parse_batch(data, submitter)
    if kind == "hook_invocation":
        validate_object_keys(
            data,
            "native hook invocation message",
            required={"kind", "id", "request"},
        )
        if hook_submitter is None:
            raise TypeError(
                "hook_submitter is required to decode native hook_invocation messages"
            )
        return parse_hook_invocation(data, hook_submitter)
    raise TypeError(f"native run message kind is unsupported: {kind}")


def _parse_batch(data: JsonObject, submitter: _BatchSubmitter) -> ToolCallBatch:
    validate_object_keys(
        data,
        "native tool invocation batch",
        required={"kind", "id", "invocations"},
    )
    batch_id = _required_string(data, "id")
    raw_invocations = data["invocations"]
    if not isinstance(raw_invocations, list) or not raw_invocations:
        raise TypeError("native tool invocation batch must contain invocations")
    invocations: list[ToolCall] = []
    for raw_invocation in raw_invocations:
        invocation = require_json_object(raw_invocation, "native tool invocation")
        validate_object_keys(
            invocation,
            "native tool invocation",
            required={"id", "name", "arguments"},
        )
        arguments = require_json_object(
            invocation["arguments"], "tool invocation arguments"
        )
        invocations.append(
            ToolCall(
                id=_required_string(invocation, "id"),
                name=_required_string(invocation, "name"),
                arguments=arguments,
            )
        )
    return ToolCallBatch(
        id=batch_id,
        invocations=tuple(invocations),
        _submitter=submitter,
    )


def parse_submission(payload: str) -> ToolSubmission:
    data = require_json_object(
        _decode_json(payload, "native tool submission"), "native tool submission"
    )
    validate_object_keys(data, "native tool submission", required={"status"})
    status = _required_string(data, "status")
    try:
        return ToolSubmission(status)
    except ValueError as error:
        raise TypeError(
            f"native tool submission status is unsupported: {status}"
        ) from error


def parse_interactive_input_item(payload: str) -> tuple[int, str]:
    data = require_json_object(
        _decode_json(payload, "native interactive input item"),
        "native interactive input item",
    )
    validate_object_keys(
        data,
        "native interactive input item",
        required={"id", "text"},
    )
    return _required_int(data, "id"), _required_string(data, "text")


def parse_interactive_snapshot(payload: str) -> QueuedInputs:
    data = require_json_object(
        _decode_json(payload, "native interactive snapshot"),
        "native interactive snapshot",
    )
    validate_object_keys(
        data,
        "native interactive snapshot",
        required={"items", "paused"},
    )
    paused = data["paused"]
    if not isinstance(paused, bool):
        raise TypeError("native interactive snapshot paused flag must be a bool")
    raw_items = data["items"]
    if not isinstance(raw_items, list):
        raise TypeError("native interactive snapshot items must be a list")
    items: list[QueuedInput] = []
    for entry in raw_items:
        item_data = require_json_object(entry, "native queued input")
        validate_object_keys(
            item_data,
            "native queued input",
            required={"id", "text", "position"},
        )
        items.append(
            QueuedInput(
                id=_required_int(item_data, "id"),
                text=_required_string(item_data, "text"),
                position=_required_int(item_data, "position"),
            )
        )
    return QueuedInputs(items=tuple(items), paused=paused)


def encode_compact_args(
    focus: str | None,
    policy: CompactionPolicy | None,
) -> str | None:
    """Validate manual compaction arguments and encode an optional policy override."""

    if focus is not None and not isinstance(focus, str):
        raise TypeError("focus must be a string or None")
    if policy is None:
        return None
    if not isinstance(policy, CompactionPolicy):
        raise TypeError("policy must be a CompactionPolicy or None")
    return dump_json(policy.to_wire(), "compaction policy")


def decode_optional_compaction_outcome(
    payload: str | None,
    caller: str,
) -> CompactionOutcome | None:
    """Decode a native optional compaction outcome JSON payload."""

    if payload is None:
        return None
    if not isinstance(payload, str):
        raise TypeError(f"native {caller} must return str or None")
    try:
        return parse_compaction_outcome(payload)
    except (TypeError, KeyError, ValueError):
        raise MerryInternalError(
            MerryErrorInfo(
                code="protocol.native_compaction_outcome_invalid",
                domain="internal",
                message="The native compaction outcome was invalid.",
                hint="Rebuild the Merry native extension from the matching source.",
                retryability="not_retryable",
            )
        ) from None


def parse_compaction_outcome(payload: str) -> CompactionOutcome:
    data = require_json_object(
        _decode_json(payload, "native compaction outcome"),
        "native compaction outcome",
    )
    validate_object_keys(
        data,
        "native compaction outcome",
        required={
            "checkpoint_id",
            "covered_model_turn_count",
            "covered_history_item_count",
            "retained_history_item_count",
        },
    )
    return CompactionOutcome(
        checkpoint_id=_required_string(data, "checkpoint_id"),
        covered_model_turn_count=_required_int(data, "covered_model_turn_count"),
        covered_history_item_count=_required_int(data, "covered_history_item_count"),
        retained_history_item_count=_required_int(data, "retained_history_item_count"),
    )


def parse_run_result(
    payload: str,
    output_model: type[OutputT] | None,
) -> RunResult[OutputT]:
    data = require_json_object(
        _decode_json(payload, "native run result"), "native run result"
    )
    validate_object_keys(
        data,
        "native run result",
        required={
            "status",
            "events",
            "model_turns_run",
            "final_output",
            "final_output_json",
            "session_usage",
        },
    )
    status_data = require_json_object(data["status"], "native run status")
    status_kind = _required_string(status_data, "kind")
    if status_kind in {"failed", "cancelled"}:
        validate_object_keys(
            status_data,
            "native failed run status",
            required={"kind", "diagnostic"},
        )
    elif status_kind == "blocked":
        validate_object_keys(
            status_data,
            "native blocked run status",
            required={"kind", "reason"},
        )
    elif status_kind == "stopped_by_hook":
        validate_object_keys(
            status_data,
            "native hook-stopped run status",
            required={"kind", "hook_point", "reason"},
        )
    else:
        validate_object_keys(
            status_data, "native completed run status", required={"kind"}
        )
    try:
        status = RunStatus(status_kind)
    except ValueError as error:
        raise TypeError(f"native run status is unsupported: {status_kind}") from error

    raw_events = data["events"]
    if not isinstance(raw_events, list):
        raise TypeError("native run result events must be a list")
    events = tuple(parse_event(item) for item in raw_events)
    final_output_value: object = data["final_output"]
    final_output = _optional_string(final_output_value, "final_output")
    final_output_record = _parse_final_output_json(data["final_output_json"])
    final_output_json = (
        None if final_output_record is None else final_output_record.value
    )
    structured_output: OutputT | None = None
    if output_model is not None and final_output_json is not None:
        if not isinstance(final_output_json, dict):
            raise TypeError("native final_output_json must be an object")
        try:
            structured_output = output_model.model_validate(final_output_json)
        except ValueError:
            raise output_decode_error() from None

    usage_value: object = data["session_usage"]
    session_usage = None if usage_value is None else _parse_usage(usage_value)
    diagnostic = _parse_diagnostic(status_data)
    blocked_reason = _parse_blocked_reason(status_data)
    hook_stop = _parse_hook_stop(status_data)
    return RunResult(
        status=status,
        events=events,
        model_turns_run=_required_int(data, "model_turns_run"),
        final_output=final_output,
        final_output_json=final_output_json,
        structured_output=structured_output,
        session_usage=session_usage,
        diagnostic=diagnostic,
        blocked_reason=blocked_reason,
        final_output_record=final_output_record,
        hook_stop=hook_stop,
    )


def _parse_hook_stop(status: JsonObject) -> HookStopInfo | None:
    if status.get("kind") != "stopped_by_hook":
        return None
    return HookStopInfo(
        hook_point=_required_string(status, "hook_point"),
        reason=_required_string(status, "reason"),
    )


def _parse_final_output_json(value: object) -> FinalOutputRecord | None:
    if value is None:
        return None
    data = require_json_object(value, "native final output")
    validate_object_keys(
        data,
        "native final output",
        required={"json"},
        optional={"call_id"},
    )
    json_value: object = data["json"]
    if not isinstance(json_value, str):
        raise TypeError("native final output JSON field must be a string")
    try:
        decoded: object = json.loads(json_value)
    except json.JSONDecodeError as error:
        raise TypeError("native final output contains invalid JSON") from error
    return FinalOutputRecord(
        call_id=_optional_string(data.get("call_id"), "call_id"),
        value=require_json_value(decoded, "native final output JSON"),
    )


def _parse_diagnostic(status: JsonObject) -> EventDiagnostic | None:
    if "diagnostic" not in status:
        return None
    value: object = status["diagnostic"]
    data = require_json_object(value, "native diagnostic")
    validate_object_keys(data, "native diagnostic", required={"code", "message"})
    return EventDiagnostic(
        code=_required_string(data, "code"),
        message=_required_string(data, "message"),
    )


_BLOCKED_REASON_FIELDS: dict[str, frozenset[str]] = {
    "max_model_turns_reached": frozenset({"kind", "max_model_turns"}),
    "multiple_pending_tool_calls": frozenset({"kind", "pending_count"}),
    "step_completed_with_pending_tool_call": frozenset({"kind", "pending_count"}),
    "step_ended_without_terminal_event": frozenset({"kind"}),
    "final_output_tool_not_called": frozenset({"kind"}),
    "bridge_tool_call_requested": frozenset({"kind", "call_id", "tool_name"}),
    "active_timeout": frozenset({"kind", "timeout_secs", "elapsed_wall_secs"}),
    "wait_timeout": frozenset({"kind", "wall_timeout_secs"}),
    "token_budget_exceeded": frozenset({"kind", "used_tokens", "max_total_tokens"}),
    "interrupted": frozenset({"kind", "reason"}),
}

_BLOCKED_REASON_INT_FIELDS = (
    "pending_count",
    "max_model_turns",
    "timeout_secs",
    "elapsed_wall_secs",
    "wall_timeout_secs",
    "used_tokens",
    "max_total_tokens",
)

_BLOCKED_REASON_STR_FIELDS = ("call_id", "tool_name", "reason")


def _parse_blocked_reason(status: JsonObject) -> BlockedReason | None:
    if status.get("kind") != "blocked" or "reason" not in status:
        return None
    reason = require_json_object(status["reason"], "native blocked reason")
    kind = _required_string(reason, "kind")
    try:
        required = _BLOCKED_REASON_FIELDS[kind]
    except KeyError as error:
        raise TypeError(f"native blocked reason is unsupported: {kind}") from error
    validate_object_keys(reason, "native blocked reason", required=required)
    for key in _BLOCKED_REASON_INT_FIELDS:
        if key in reason:
            value = _required_int(reason, key)
            if value < 0:
                raise TypeError(f"native protocol field {key!r} must be non-negative")
    for key in _BLOCKED_REASON_STR_FIELDS:
        if key in reason:
            _required_string(reason, key)
    data: JsonObject = {key: value for key, value in reason.items() if key != "kind"}
    return BlockedReason(kind=kind, data=data)


def _parse_usage(value: object) -> SessionUsage:
    from ._models import parse_session_usage

    return parse_session_usage(value)


def _decode_json(payload: str, label: str) -> object:
    try:
        return json.loads(payload)
    except json.JSONDecodeError as error:
        raise TypeError(f"{label} is not valid JSON") from error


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
