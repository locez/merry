from __future__ import annotations

import merry
from merry import config, errors, events, session_store, tools


def test_import_exposes_pythonic_agent_sdk_contract() -> None:
    assert isinstance(merry.__version__, str)
    assert merry.__version__
    assert merry.Agent is not None
    assert merry.AgentBuilder is not None
    assert merry.AgentRun is not None
    assert merry.ManualHookAgentRun is not None
    assert not hasattr(merry, "InteractiveSession")
    assert not hasattr(merry, "ManualHookInteractiveSession")
    assert not hasattr(merry._merry, "InteractiveRun")
    assert events.AgentRunState is not None
    assert events.AgentRunStateChangedPayload is not None
    assert merry.InputQueue is not None
    assert merry.Tool is not None
    assert callable(merry.tool)
    assert merry.ToolCallBatch is not None
    assert merry.PromptProfile is not None
    assert merry.GenerationConfig is not None
    assert merry.FileSessionStore is not None
    assert merry.InMemorySessionStore is not None
    assert merry.SessionStore is not None
    assert merry.SessionBlobEntry is not None
    assert merry.SessionLock is not None
    assert merry.SessionStoreBackendError is not None
    assert merry.SessionStoreInput is not None


def test_import_exposes_public_submodules_and_keeps_top_level_curated() -> None:
    assert config.OpenAICompatible is merry.OpenAICompatible
    assert errors.MerryError is merry.MerryError
    assert errors.SessionStoreBackendError is merry.SessionStoreBackendError
    assert events.Event is merry.Event
    assert session_store.FileSessionStore is merry.FileSessionStore
    assert session_store.InMemorySessionStore is merry.InMemorySessionStore
    assert session_store.SessionBlobEntry is merry.SessionBlobEntry
    assert session_store.SessionLock is merry.SessionLock
    assert session_store.SessionStore is merry.SessionStore
    assert session_store.SessionStoreBackendError is merry.SessionStoreBackendError
    assert session_store.SessionStoreInput is merry.SessionStoreInput
    assert tools.tool is merry.tool
    assert "AssistantMessagePayload" not in merry.__all__
    assert hasattr(events, "AssistantMessagePayload")
    assert "AnthropicProvider" not in merry.__all__
    assert "OpenAICompatibleProvider" not in merry.__all__
