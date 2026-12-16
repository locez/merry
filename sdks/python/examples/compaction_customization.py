"""Example demonstrating context compaction customization across Agent and AgentRun."""

from __future__ import annotations

import asyncio
import logging
import os

from pydantic import BaseModel

import merry
from merry import (
    CompactionConfig,
    CompactionOutcome,
    CompactionPolicy,
    CompactionPrompt,
    Event,
    OpenAICompatible,
    events,
)

logger = logging.getLogger(__name__)


def build_providers() -> tuple[OpenAICompatible, OpenAICompatible]:
    api_key = os.environ.get("MERRY_OPENAI_API_KEY")
    primary_model = os.environ.get("MERRY_OPENAI_MODEL")
    if api_key is None or primary_model is None:
        raise SystemExit(
            "Set MERRY_OPENAI_API_KEY and MERRY_OPENAI_MODEL before running."
        )

    base_url = os.environ.get("MERRY_OPENAI_BASE_URL")
    compaction_model = os.environ.get("MERRY_COMPACTION_MODEL", primary_model)

    primary = OpenAICompatible(
        api_key=api_key,
        model=primary_model,
        base_url=base_url,
        context_window_tokens=128_000,
    )
    compaction_provider = OpenAICompatible(
        api_key=api_key,
        model=compaction_model,
        base_url=base_url,
        context_window_tokens=128_000,
    )
    return primary, compaction_provider


def build_agent(
    primary: OpenAICompatible,
    compaction_provider: OpenAICompatible,
) -> merry.Agent:
    return merry.Agent(
        session_id="python-compaction-customization-example",
        provider=primary,
        # Optional dedicated model/provider for RuntimeModelRole::ContextCompaction.
        compaction_provider=compaction_provider,
        compaction=CompactionConfig(
            enabled=True,
            retained_model_turns=3,
            target_output_tokens=2048,
            max_accepted_output_bytes=32_768,
            one_shot_retained_tool_exchanges=3,
            trigger_threshold_percent=75,
            reasoning_effort="low",
            # Optional structured prompt: plain text or Markdown works (no required tags
            # or placeholders). Use CompactionPrompt.default().with_user_context(...) to
            # keep Merry's built-in prompt while adding persistent focus guidance.
            prompt=CompactionPrompt.custom(
                "Produce a concise engineering handoff covering confirmed decisions, "
                "modified file paths, and open blockers."
            ).with_user_context("Preserve explicit architectural decisions verbatim."),
        ),
        system_prompt="You are a concise engineering assistant.",
    )


def log_outcome(label: str, outcome: CompactionOutcome | None) -> None:
    if outcome is None:
        logger.info("%s: nothing eligible to compact yet", label)
        return
    logger.info(
        "%s: checkpoint=%s covered_turns=%d covered_items=%d retained_items=%d",
        label,
        outcome.checkpoint_id,
        outcome.covered_model_turn_count,
        outcome.covered_history_item_count,
        outcome.retained_history_item_count,
    )


async def wait_for_assistant_turn(session: merry.AgentRun[BaseModel]) -> None:
    async for message in session:
        if isinstance(message, Event) and isinstance(
            message.payload, events.AssistantMessagePayload
        ):
            logger.info("assistant=%s", message.payload.text)
            return


async def main() -> None:
    primary, compaction_provider = build_providers()

    async with build_agent(primary, compaction_provider) as agent:
        # 1. Non-interactive turns + manual compaction with a one-off policy override.
        await agent.run("Decision A: use SQLite WAL mode for local session journals.")
        await agent.run("Decision B: keep compaction prompts cache-friendly.")
        await agent.run("List both decisions in one sentence.")

        outcome = await agent.compact(
            focus="Keep Decision A and Decision B verbatim.",
            policy=CompactionPolicy(retained_model_turns=1),
        )
        log_outcome("agent.compact", outcome)

        # 2. Long-lived session: hot-update compaction settings and provider override.
        async with agent.start_session(auto_tools=True) as session:
            await session.update_settings(
                compaction=CompactionConfig.from_policy(
                    CompactionPolicy(
                        retained_model_turns=2,
                        target_output_tokens=1536,
                    ),
                    trigger_threshold_percent=80,
                    # Keep Merry's built-in prompt and attach persistent user context.
                    prompt=CompactionPrompt.default().with_user_context(
                        "Highlight API contracts and breaking changes."
                    ),
                ),
                compaction_provider=compaction_provider,
            )

            await session.send(
                "Decision C: support interactive compaction hot-updates."
            )
            await wait_for_assistant_turn(session)

            await session.send(
                "Decision D: allow clearing compaction_provider to None."
            )
            await wait_for_assistant_turn(session)

            # Manual interactive compaction with an ad-hoc stricter retention policy.
            interactive_outcome = await session.compact(
                focus="Preserve Decisions A-D.",
                policy=CompactionPolicy(retained_model_turns=1),
            )
            log_outcome("session.compact", interactive_outcome)

            # Clear the dedicated compaction provider so future compactions fall back
            # to the session's primary provider.
            await session.update_settings(compaction_provider=None)


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    asyncio.run(main())
