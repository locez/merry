"""Internal agent construction and stream option encoding helpers."""

from __future__ import annotations

from collections.abc import Sequence
from typing import TYPE_CHECKING

from pydantic import BaseModel

from ._compaction import CompactionConfig
from ._config import (
    EphemeralContext,
    GenerationConfig,
    HistoryRetention,
    PromptProfile,
    Provider,
    StructuredOutputMode,
    StructuredOutputOptions,
    StructuredOutputRetryPolicy,
    WorkspaceConfig,
)
from ._hook_registry import Hooks
from ._json import dump_json, require_json_object
from ._schema import validate_model
from ._session_store import SessionStoreInput
from ._tools import ToolRegistration

if TYPE_CHECKING:
    from ._builder import AgentBuilder


def configure_builder(
    *,
    session_id: str | None,
    provider: Provider,
    system_prompt: str | PromptProfile | None,
    generation: GenerationConfig | None,
    context_window_tokens: int | None,
    compaction: CompactionConfig | None,
    compaction_provider: Provider | None,
    workspace: WorkspaceConfig | None,
    session_store: SessionStoreInput | None,
    session_lock: bool,
    history_retention: HistoryRetention | None,
    tools: Sequence[ToolRegistration],
    hooks: Hooks | None,
    max_model_turns: int | None,
    structured_output_retry_policy: StructuredOutputRetryPolicy | None,
    event_buffer_size: int | None,
) -> AgentBuilder:
    from ._builder import AgentBuilder

    builder = AgentBuilder(session_id).provider(provider)
    if system_prompt is not None:
        builder.system_prompt(system_prompt)
    if generation is not None:
        builder.generation(generation)
    if context_window_tokens is not None:
        builder.context_window_tokens(context_window_tokens)
    if compaction is not None:
        builder.compaction(compaction)
    if compaction_provider is not None:
        builder.compaction_provider(compaction_provider)
    if workspace is not None:
        builder.workspace(workspace)
    if session_store is not None:
        builder.session_store(session_store)
    builder.session_lock(session_lock)
    if history_retention is not None:
        builder.history_retention(history_retention)
    if max_model_turns is not None:
        builder.max_model_turns(max_model_turns)
    if structured_output_retry_policy is not None:
        builder.structured_output_retry_policy(structured_output_retry_policy)
    if event_buffer_size is not None:
        builder.event_buffer_size(event_buffer_size)
    if hooks is not None:
        builder.hooks(hooks)
    if tools:
        builder.tools(tools)
    return builder


def encode_stream_args(
    *,
    final_output_model: type[BaseModel] | None,
    structured_output_options: StructuredOutputOptions | None,
    ephemeral_context: EphemeralContext | None,
) -> tuple[str | None, str | None, str | None]:
    """Validate and encode optional `Agent.stream()` wire payloads."""

    if structured_output_options is not None and not isinstance(
        structured_output_options, StructuredOutputOptions
    ):
        raise TypeError(
            "structured_output_options must be a StructuredOutputOptions or None"
        )
    if structured_output_options is not None and final_output_model is None:
        raise ValueError("structured_output_options requires final_output_model")

    schema_json: str | None = None
    options_json: str | None = None
    if final_output_model is not None:
        effective_options = (
            StructuredOutputOptions()
            if structured_output_options is None
            else structured_output_options
        )
        require_descriptions = (
            effective_options.strict
            and effective_options.mode != StructuredOutputMode.JSON_OBJECT
        )
        validate_model(
            final_output_model,
            "final output model",
            strict=effective_options.strict,
            require_descriptions=require_descriptions,
        )
        schema = require_json_object(
            final_output_model.model_json_schema(),
            "final output schema",
        )
        schema_json = dump_json(schema, "final output schema")
        if structured_output_options is not None:
            options_json = dump_json(
                structured_output_options.to_wire(),
                "structured output options",
            )
    ephemeral_json: str | None = None
    if ephemeral_context is not None:
        if not isinstance(ephemeral_context, EphemeralContext):
            raise TypeError("ephemeral_context must be an EphemeralContext or None")
        ephemeral_json = dump_json(ephemeral_context.to_wire(), "ephemeral context")
    return schema_json, ephemeral_json, options_json
