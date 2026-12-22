"""Awaitable and async context manager wrapper for opened or resumed agents."""

from __future__ import annotations

from collections.abc import Callable, Coroutine, Generator
from types import TracebackType
from typing import TYPE_CHECKING

from ._errors import pending_agent_consumed_error

if TYPE_CHECKING:
    from ._agent import Agent


class PendingAgent:
    """Awaitable and async context manager returned by `Agent.open`, `AgentBuilder.open`, `Agent.resume`, and `AgentBuilder.resume`.

    Supports both `async with merry.Agent.open(...) as agent:` /
    `async with merry.Agent.resume(...) as agent:` and
    `agent = await merry.Agent.open(...)` /
    `agent = await merry.Agent.resume(...)` with unified Rust-owned session
    locking and cleanup semantics.
    """

    def __init__(
        self,
        factory: Callable[[], Coroutine[object, object, Agent]],
    ) -> None:
        self._factory = factory
        self._started = False
        self._agent: Agent | None = None

    async def _resolve(self) -> Agent:
        if self._started:
            raise pending_agent_consumed_error()
        self._started = True
        return await self._factory()

    def __await__(self) -> Generator[object, None, Agent]:
        return self._resolve().__await__()

    async def __aenter__(self) -> Agent:
        agent = await self._resolve()
        self._agent = agent
        return agent

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        agent = self._agent
        self._agent = None
        if agent is not None:
            await agent.__aexit__(exc_type, exc, tb)
