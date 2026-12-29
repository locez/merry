from __future__ import annotations

import json
from collections.abc import Sequence
from pathlib import Path
from typing import Protocol, runtime_checkable

import pytest
from _session_store_helpers import MINIMAL_PNG as PNG
from _session_store_helpers import async_test, expect_error
from _support import CompactionRecorder, _RecordedRequestsProtocol
from test_provider_extensions import capture_provider_request

import merry
from merry import Gemini, MediaHandle, MediaKind, MediaRef, ToolOutput, _merry, events
from merry import MediaInput as MI
from merry._json import JsonObject, JsonValue
from merry._session_store import SessionStoreInput, resolve_store_arg
from merry._tools import ToolRegistration

WAV, PDF = b"RIFF\x24\x00\x00\x00WAVEfmt ", b"%PDF-1.4\n%%EOF\n"
MP4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isom"


@runtime_checkable
class _MMFactory(Protocol):
    def __call__(
        self, sid: str, turns: str, tools: list[str], store: object | None = None, /
    ) -> tuple[_merry.Agent, _RecordedRequestsProtocol]: ...


def _mm_agent(
    sid: str,
    turns: Sequence[JsonValue],
    *,
    tools: Sequence[ToolRegistration] = (),
    store: SessionStoreInput | None = None,
) -> tuple[merry.Agent, CompactionRecorder]:
    fn: object = getattr(_merry, "test_multimodal_agent", None)
    assert isinstance(fn, _MMFactory)
    raw = json.dumps(list(turns), ensure_ascii=False, separators=(",", ":"))
    st = None if store is None else resolve_store_arg(store)
    native, rec = fn(sid, raw, [t.name for t in tools], st)
    return merry.Agent._from_native(native, tools=tuple(tools)), CompactionRecorder(rec)


def _media(req: JsonObject) -> list[dict[str, JsonValue]]:
    raw = req["media"]
    assert isinstance(raw, list)
    return [m for m in raw if isinstance(m, dict)]


@async_test
async def test_media_surface_zero_io_and_handle_crud(tmp_path: Path) -> None:
    assert (merry.media.MediaKind, merry.media.MediaRef) == (MediaKind, MediaRef)
    assert (merry.media.MediaInput, merry.media.MediaHandle) == (MI, MediaHandle)
    assert merry.media.MediaSummary is merry.MediaSummary
    assert merry.tools.ToolOutput is ToolOutput and merry.config.Gemini is Gemini
    assert not hasattr(merry, "MediaDeliveryPolicy")
    pub = {n for n in dir(MediaHandle) if not n.startswith("_")}
    assert pub == {"ingest", "list", "read_bytes", "export"}
    assert MI.from_path("/nonexistent/lazy.png").media_type is None
    mv = MI.from_bytes(memoryview(PNG), media_type="image/png")
    assert "PNG" not in repr(mv) and "<bytes:" in repr(mv)
    await expect_error(ValueError, MediaRef, "   ")
    await expect_error(TypeError, MI.from_bytes, "bad", media_type="image/png")

    pdf = tmp_path / "spec.pdf"
    pdf.write_bytes(PDF)
    st = merry.FileSessionStore(tmp_path / "st")
    agent, _ = _mm_agent("mm-crud", [{"kind": "text", "text": "ok"}], store=st)
    async with agent:
        src = MI.from_bytes(bytearray(PNG), media_type="image/png", filename="d.png")
        img = await agent.media.ingest(src)
        doc = await agent.media.ingest(MI.from_path(pdf))
        assert img.artifact_id and doc.artifact_id and img.filename == "d.png"
        assert img.kind is MediaKind.IMAGE and (img.width, img.height) == (1, 1)
        assert doc.kind is MediaKind.DOCUMENT and len(await agent.media.list()) == 2
        assert await agent.media.read_bytes(img.artifact_id) == PNG
        assert await agent.media.read_bytes(MediaRef(doc.artifact_id, doc)) == PDF
        out = tmp_path / "exported.png"
        assert await agent.media.export(MediaRef(img.artifact_id), out) == img
        assert out.read_bytes() == PNG
        await expect_error(merry.MerryConfigError, agent.media.read_bytes, "missing")


@async_test
async def test_multimodal_prompts_turns_and_tool_outputs(tmp_path: Path) -> None:
    wav_p, chart_p = tmp_path / "clip.wav", tmp_path / "chart.png"
    wav_p.write_bytes(WAV)
    chart_p.write_bytes(PNG)
    seed_ids: list[str] = []

    @merry.tool
    async def render_report() -> ToolOutput:
        """Render multimodal report media and durable artifact refs."""
        m = [
            MI.from_path(chart_p, label="c"),
            MI.from_bytes(WAV, media_type="audio/wav", label="v"),
        ]
        return ToolOutput("", media=m, artifacts=[MediaRef(seed_ids[0])])

    c = {"id": "c1", "name": "render_report", "arguments": {}}
    turns: list[JsonValue] = [
        {"kind": "text", "text": "ok"},
        {"kind": "tool_calls", "calls": [c]},
        {"kind": "text", "text": "tool-done"},
        {"kind": "text", "text": "s1"},
        {"kind": "text", "text": "s2"},
    ]
    agent, rec = _mm_agent("mm-turns", turns, tools=[render_report])
    async with agent:
        seed = await agent.media.ingest(MI.from_bytes(PNG, media_type="image/png"))
        assert seed.artifact_id
        seed_ids.append(seed.artifact_id)
        ref = MediaRef(seed.artifact_id, seed)
        atts = [
            MI.from_ref(ref),
            MI.from_path(wav_p),
            MI.from_bytes(memoryview(MP4), media_type="video/mp4"),
            MI.from_url("https://example.test/doc.pdf", media_type="application/pdf"),
        ]
        assert (
            await agent.run("", attachments=atts)
        ).status is merry.RunStatus.COMPLETED
        got = [(m["kind"], m["mime_type"]) for m in _media(rec.requests()[0])]
        assert got == [
            ("image", "image/png"),
            ("audio", "audio/wav"),
            ("video", "video/mp4"),
            ("document", "application/pdf"),
        ]
        assert (await agent.run("Report")).final_output == "tool-done"
        t2 = [
            (m["mime_type"], m["label"])
            for m in _media(rec.requests()[2])
            if m["origin"] == "tool"
        ]
        assert t2 == [("image/png", "c"), ("audio/wav", "v")]
        assert len(await agent.media.list()) >= 4

        async with agent.start_session() as s:
            await s.send("", attachments=[ref])
            p_att = [MI.from_bytes(PDF, media_type="application/pdf")]
            await s.queue("", attachments=p_att)
            seen = 0
            async for msg in s:
                if isinstance(msg, events.Event) and isinstance(
                    msg.payload, events.AssistantMessagePayload
                ):
                    seen += 1
                    if seen == 1:
                        await s.steer(
                            "focus",
                            attachments=[MI.from_bytes(WAV, media_type="audio/wav")],
                        )
                    if seen >= 2:
                        break
        assert any(
            m["mime_type"] == "application/pdf" for m in _media(rec.requests()[-1])
        )


@async_test
async def test_gemini_provider_and_files_api_wiring() -> None:
    gem = Gemini(
        "gm-secret",
        "gemini-2.5-flash",
        thinking_budget=512,
        headers={"X-S": "sec"},
        files_api_enabled=False,
    )
    assert "gm-secret" not in repr(gem) and "sec" not in repr(gem)
    assert "files_api_enabled=False" in repr(gem)
    oai = merry.OpenAICompatible("k", "gpt-5", files_api_enabled=True)
    ant = merry.Anthropic("k", "claude-sonnet-4-5", files_api_enabled=False)
    assert oai.files_api_enabled is True and ant.files_api_enabled is False
    with pytest.raises(ValueError, match="thinking_budget"):
        Gemini("k", "gemini-2.5-flash", thinking_budget=-1)
    await expect_error(TypeError, Gemini, "k", "gemini-2.5-flash", files_api_enabled=1)

    with capture_provider_request("gemini") as (base_url, captured):
        prov = Gemini(
            "gm-wire",
            "gemini-2.5-flash",
            base_url=base_url,
            thinking_budget=512,
            files_api_enabled=False,
        )
        async with merry.Agent(
            session_id="gem-wire", provider=prov, compaction_provider=prov
        ) as agent:
            img = [MI.from_bytes(PNG, media_type="image/png")]
            assert (await agent.run("ping", attachments=img)).final_output == "ok"
            async with agent.start_session() as s:
                await s.update_settings(compaction_provider=prov)

    req = captured.get_nowait()
    gen = req.body["generationConfig"]
    assert "gemini-2.5-flash:streamGenerateContent" in req.path
    assert isinstance(gen, dict) and isinstance(gen["thinkingConfig"], dict)
    assert gen["thinkingConfig"]["thinkingBudget"] == 512
