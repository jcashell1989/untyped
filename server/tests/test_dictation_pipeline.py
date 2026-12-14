"""Pipeline regression tests: deterministic corrections and cleanup fallback."""

from __future__ import annotations

import json
import sys
import types
from collections.abc import Callable, Mapping
from typing import Any

import pytest

WHISPER_URL = "http://stt.test/inference"
CLEANUP_URL = "http://cleanup.test/clean"

try:
    import httpx
except ModuleNotFoundError:
    # The gate environment has pytest and pyyaml only. The stand-in reproduces
    # what pipeline.py observes from httpx, captured from the real client:
    # multipart field order and framing, request.url/content, response
    # json/raise_for_status, and HTTPStatusError as an HTTPError subclass, so a
    # cleanup failure takes the same branch in both environments.
    class HTTPError(Exception):
        pass

    class HTTPStatusError(HTTPError):
        pass

    class URL:
        def __init__(self, value: str) -> None:
            self._value = value

        def __eq__(self, other: object) -> bool:
            # httpx.URL compares equal to a str and to another URL, nothing else.
            if isinstance(other, URL | str):
                return self._value == str(other)
            return NotImplemented

        def __hash__(self) -> int:
            return hash(self._value)

        def __str__(self) -> str:
            return self._value

    class Request:
        def __init__(self, url: str, content: bytes = b"") -> None:
            self.url = URL(url)
            self.content = content

    class Response:
        def __init__(self, status_code: int, **kwargs: Any) -> None:
            self.status_code = status_code
            self._json = kwargs.get("json")
            self.content = (
                json.dumps(self._json).encode() if self._json is not None else b""
            )

        def json(self) -> Any:
            # httpx raises JSONDecodeError for a body it cannot decode, and a
            # transport that sets `json=` always produced a JSON body.
            if self._json is None:
                raise json.JSONDecodeError("no JSON body", "", 0)
            return self._json

        def raise_for_status(self) -> None:
            if self.status_code >= 400:
                raise HTTPStatusError(f"{self.status_code} for {self.content!r}")

    class MockTransport:
        def __init__(self, handler: Callable[[Request], Response]) -> None:
            self.handler = handler

        def __call__(self, request: Request) -> Response:
            return self.handler(request)

    def _assert_stand_in_is_live() -> None:
        """Fail loudly if the gateway bound a different `httpx` than these tests."""
        from untyped_gateway import pipeline

        assert pipeline.httpx is httpx, (
            "pipeline.py imported a different httpx module, so the stand-in "
            "below would not be exercised"
        )
        try:
            MockTransport(lambda request: Response(503))(
                Request(WHISPER_URL)
            ).raise_for_status()
        except HTTPStatusError:
            return
        raise AssertionError("the httpx stand-in does not report HTTP errors")

    BOUNDARY = "boundary"

    class AsyncClient:
        def __init__(
            self,
            *,
            transport: MockTransport | None = None,
            timeout: float | None = None,
        ) -> None:
            self.transport = transport
            self.timeout = timeout
            self.requests: list[Request] = []

        async def post(
            self,
            url: str,
            *,
            json: Mapping[str, Any] | None = None,
            files: Mapping[str, Any] | None = None,
            data: Mapping[str, Any] | None = None,
            timeout: float | None = None,
        ) -> Response:
            json_payload = json
            if files:
                (field, (filename, _audio, content_type)) = next(iter(files.items()))
                # Field order and framing follow httpx: text fields first, then
                # the file part, each introduced by its own boundary line.
                parts = [
                    f'--{BOUNDARY}\r\nContent-Disposition: form-data; name="{key}"'
                    f"\r\n\r\n{value}\r\n".encode()
                    for key, value in (data or {}).items()
                ]
                parts.append(
                    f'--{BOUNDARY}\r\nContent-Disposition: form-data; name="{field}"; '
                    f'filename="{filename}"\r\nContent-Type: {content_type}'
                    f"\r\n\r\n".encode()
                    + _audio
                    + b"\r\n"
                )
                body = b"".join(parts) + f"--{BOUNDARY}--\r\n".encode()
            else:
                body = json.dumps(dict(json_payload)).encode()
            request = Request(url, body)
            self.requests.append(request)
            assert self.transport is not None, "test must pass a MockTransport"
            return self.transport(request)

        async def aclose(self) -> None:
            return None

    # Registered, not just bound locally: pipeline.py does its own `import httpx`.
    httpx = types.ModuleType("httpx")
    httpx.AsyncClient = AsyncClient  # type: ignore[attr-defined]
    httpx.HTTPError = HTTPError  # type: ignore[attr-defined]
    httpx.HTTPStatusError = HTTPStatusError  # type: ignore[attr-defined]
    httpx.MockTransport = MockTransport  # type: ignore[attr-defined]
    httpx.Request = Request  # type: ignore[attr-defined]
    httpx.Response = Response  # type: ignore[attr-defined]
    sys.modules["httpx"] = httpx
    _assert_stand_in_is_live()


from untyped_gateway.config import Settings
from untyped_gateway.pipeline import (
    SILENT_AUDIO_WARNING,
    DictationPipeline,
    DictationResult,
    ProsodyHints,
    apply_emphasis,
    capture_dictation,
    format_prosody_candidates,
    is_silent_wav,
    resolve_style,
)

PROSODY_URL = "http://prosody.test/analyze"

# `pytest.mark.anyio` runs these through anyio's plugin, which conftest.py
# registers together with the asyncio backend whenever anyio is importable
# (it is in requirements.txt).


def settings(**overrides: object) -> Settings:
    values: dict[str, object] = {
        "whisper_url": WHISPER_URL,
        "deterministic_corrections": (("i", "I"), ("node zero", "node0")),
        **overrides,
    }
    return Settings(**values)  # type: ignore[arg-type]


def test_correct_matches_whole_words_only_and_preserves_case() -> None:
    pipeline = DictationPipeline(settings(), client=httpx.AsyncClient())
    assert pipeline.correct("i think it is") == "I think it is"
    assert pipeline.correct("i'm sure") == "I'm sure"
    assert pipeline.correct("I SAID IT") == "I SAID IT"
    assert pipeline.correct("node zero is up") == "node0 is up"
    assert pipeline.correct("mypve zeroed") == "mypve zeroed"
    assert pipeline.correct("  spaced   out\ttext ") == "spaced out text"


def test_correct_treats_source_as_literal_text() -> None:
    pipeline = DictationPipeline(
        settings(deterministic_corrections=(("a+b", "plus"),)),
        client=httpx.AsyncClient(),
    )
    assert pipeline.correct("x a+b y") == "x plus y"
    assert pipeline.correct("aab") == "aab"


@pytest.mark.anyio
async def test_process_returns_raw_text_when_cleanup_is_not_configured() -> None:
    def whisper(request: httpx.Request) -> httpx.Response:
        assert request.url == WHISPER_URL
        body = request.content
        assert b'name="response_format"' in body and b"json" in body
        return httpx.Response(200, json={"text": "hello i think"})

    client = httpx.AsyncClient(transport=httpx.MockTransport(whisper))
    pipeline = DictationPipeline(settings(), client=client)
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav")

    assert result.text == "hello I think"
    assert result.raw_text == "hello I think"
    assert result.cleanup_backend is None
    assert result.cleanup_fallback_used is False
    assert result.warnings == ()
    await client.aclose()


@pytest.mark.anyio
async def test_process_falls_back_to_raw_transcript_when_cleanup_fails() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "um hello there"})
        assert request.url == CLEANUP_URL
        return httpx.Response(503)

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(settings(cleanup_url=CLEANUP_URL), client=client)
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav")

    assert result.text == "um hello there"
    assert result.cleanup_fallback_used is True
    assert result.warnings == ("cleanup_unavailable_raw_transcript_returned",)
    await client.aclose()


@pytest.mark.anyio
async def test_transcribe_rejects_response_without_text() -> None:
    client = httpx.AsyncClient(
        transport=httpx.MockTransport(lambda request: httpx.Response(200, json={}))
    )
    pipeline = DictationPipeline(settings(), client=client)

    with pytest.raises(TypeError):
        await pipeline.transcribe(b"RIFF", "clip.wav", "audio/wav")
    await client.aclose()


def test_resolve_style_prefers_explicit_and_maps_common_apps() -> None:
    assert resolve_style("code", "Slack") == "code"
    assert resolve_style(None, "Ghostty") == "code"
    assert resolve_style(None, "Visual Studio Code") == "code"
    assert resolve_style(None, "Slack") == "chat"
    assert resolve_style(None, "T3 Code") == "chat"
    assert resolve_style(None, "Apple Mail") == "email"
    assert resolve_style(None, "Obsidian") == "notes"
    assert resolve_style(None, "UnknownApp", "general") == "general"

    with pytest.raises(ValueError, match="Unsupported style"):
        resolve_style("shouting", None)


def test_apply_emphasis_wraps_plain_prose_and_skips_existing_markdown() -> None:
    assert apply_emphasis("Put it on node0 not node1.", ("node0", "node1")) == (
        "Put it on *node0* not *node1*."
    )
    assert apply_emphasis("Check backup_status on node0.", ("node0",)) == (
        "Check backup_status on *node0*."
    )
    for marked in (
        "Check `status` now.",
        "Run `git status --short` now.",
        "I *really* mean it.",
        "Use *very important words* here.",
        "Use *very\nimportant words* here.",
        "Use _very\nimportant words_ here.",
        "***very important** words*",
        "***very important* words**",
        "```bash\ngit status\n```\nCheck status.",
        "~~~bash\ngit status\n~~~",
        "````md\n```\ngit status\n```\n````\nCheck status.",
        "Use `open\n~~~\n`closed` status\n~~~\nCheck status.",
    ):
        assert apply_emphasis(marked, ("status", "really", "important")) == marked


def test_apply_emphasis_preserves_repeated_word_occurrence_positions() -> None:
    assert (
        apply_emphasis("No, no, I meant tomorrow.", ("no",), (("no", 1),))
        == "No, *no*, I meant tomorrow."
    )
    assert (
        apply_emphasis(
            "No, no, I meant tomorrow.", ("no", "no"), (("no", 0), ("no", 1))
        )
        == "*No*, *no*, I meant tomorrow."
    )


@pytest.mark.anyio
async def test_openai_cleanup_and_prosody_pipeline() -> None:
    seen_cleanup_payload: dict[str, Any] = {}

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(
                200, json={"text": "um put it on pve zero not pve one"}
            )
        if request.url == PROSODY_URL:
            return httpx.Response(
                200, json={"stressed_words": ["node0", "node1"], "question_prob": 0.12}
            )
        assert request.url == CLEANUP_URL
        seen_cleanup_payload.update(json.loads(request.content.decode()))
        return httpx.Response(
            200,
            json={
                "choices": [
                    {"message": {"content": "</think>\n\nPut it on node0, not node1."}}
                ]
            },
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            cleanup_model="qwen3-4b",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav", app_name="Slack")

    assert result.style == "chat"
    assert result.text == "Put it on *node0*, not *node1*."
    assert result.cleanup_backend == "openai:qwen3-4b"
    assert result.cleanup_fallback_used is False
    assert result.prosody is not None
    assert result.prosody.stressed_words == ("node0", "node1")
    assert seen_cleanup_payload["chat_template_kwargs"] == {"enable_thinking": False}
    await client.aclose()


@pytest.mark.anyio
async def test_code_style_preserves_backticks_and_emphasizes_plain_prompts() -> None:
    responses = iter(
        [
            ("check backup underscore status", ["status"], "Check `backup_status`."),
            (
                "I do not need that right now",
                ["need"],
                "I don't need that right now.",
            ),
        ]
    )
    current: dict[str, Any] = {}

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            raw, stressed, cleaned = next(responses)
            current.update({"stressed": stressed, "cleaned": cleaned})
            return httpx.Response(200, json={"text": raw})
        if request.url == PROSODY_URL:
            return httpx.Response(
                200,
                json={"stressed_words": current["stressed"], "question_prob": 0.05},
            )
        return httpx.Response(
            200, json={"choices": [{"message": {"content": current["cleaned"]}}]}
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    code_result = await pipeline.process(
        b"RIFF", "clip.wav", "audio/wav", app_name="Ghostty"
    )
    assert code_result.style == "code"
    assert code_result.text == "Check `backup_status`."

    prompt_result = await pipeline.process(
        b"RIFF", "clip.wav", "audio/wav", app_name="Ghostty"
    )
    assert prompt_result.style == "code"
    assert prompt_result.text == "I don't *need* that right now."
    await client.aclose()


@pytest.mark.anyio
async def test_transcribe_forwards_preserve_terms_as_whisper_prompt() -> None:
    seen_body: list[bytes] = []

    def whisper(request: httpx.Request) -> httpx.Response:
        seen_body.append(request.content)
        return httpx.Response(200, json={"text": "check subagents on node0"})

    client = httpx.AsyncClient(transport=httpx.MockTransport(whisper))
    pipeline = DictationPipeline(
        settings(cleanup_preserve_terms=("node0",)), client=client
    )
    result = await pipeline.process(
        b"RIFF", "clip.wav", "audio/wav", preserve_terms=("subagents", "node0")
    )
    assert result.text == "check subagents on node0"
    assert b'name="prompt"' in seen_body[0]
    assert b"node0, subagents" in seen_body[0]
    await client.aclose()


@pytest.mark.anyio
async def test_raw_style_bypasses_prosody_and_cleanup() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url == WHISPER_URL
        return httpx.Response(200, json={"text": "um raw words"})

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav", style="raw")

    assert result.text == "um raw words"
    assert result.cleanup_backend is None
    assert result.prosody is None
    assert result.warnings == ()
    await client.aclose()


@pytest.mark.anyio
async def test_prosody_failure_degrades_gracefully_and_runaway_cleanup_falls_back() -> (
    None
):
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "short sentence"})
        if request.url == PROSODY_URL:
            return httpx.Response(503)
        return httpx.Response(
            200,
            json={"choices": [{"message": {"content": "word " * 120}}]},
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav")

    assert result.text == "short sentence"
    assert result.cleanup_fallback_used is True
    assert result.warnings == (
        "prosody_unavailable",
        "cleanup_unavailable_raw_transcript_returned",
    )
    await client.aclose()


@pytest.mark.anyio
async def test_openai_cleanup_rejects_truncated_and_unclosed_think_responses() -> None:
    for bad_choice in (
        {"finish_reason": "length", "message": {"content": "Truncated half"}},
        {
            "finish_reason": "stop",
            "message": {"content": "<think>still reasoning without closing"},
        },
        {
            "finish_reason": "stop",
            "message": {"content": "Partial answer <think>dangling"},
        },
    ):

        def handler(
            request: httpx.Request, choice: dict[str, Any] = bad_choice
        ) -> httpx.Response:
            if request.url == WHISPER_URL:
                return httpx.Response(
                    200, json={"text": "full original transcript stays intact"}
                )
            return httpx.Response(200, json={"choices": [choice]})

        client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
        pipeline = DictationPipeline(
            settings(cleanup_url=CLEANUP_URL, cleanup_backend="openai"),
            client=client,
        )
        result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav")
        assert result.text == "full original transcript stays intact"
        assert result.cleanup_backend is None
        assert result.cleanup_fallback_used is True
        assert result.warnings == ("cleanup_unavailable_raw_transcript_returned",)
        await client.aclose()


@pytest.mark.anyio
async def test_prosody_word_scores_highlight_exact_repeated_word_occurrence() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "no, no, wait"})
        assert request.url == PROSODY_URL
        return httpx.Response(
            200,
            json={
                "stressed_words": ["no"],
                "word_scores": [
                    {"word": "no", "score": 0.12, "stressed": False},
                    {"word": "no", "score": 0.91, "stressed": True},
                    {"word": "wait", "score": 0.08, "stressed": False},
                ],
                "question_prob": 0.05,
            },
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(prosody_url=PROSODY_URL),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav", app_name="Slack")

    assert result.text == "no, *no*, wait"
    assert result.prosody is not None
    assert result.prosody.stressed_occurrences == (("no", 1),)
    await client.aclose()


def test_capture_dictation_writes_private_files_and_respects_cap(
    tmp_path: Any,
) -> None:
    result = DictationResult(
        text="Officer, *I* didn't kill him.",
        raw_text="Officer, I didn't kill him.",
        cleanup_backend="openai:qwen3-4b",
        cleanup_fallback_used=False,
        warnings=(),
        style="chat",
        prosody=ProsodyHints(
            stressed_words=("I",),
            question_prob=0.05,
            word_scores=({"word": "I", "score": 0.92, "stressed": True},),
        ),
    )
    assert (
        capture_dictation(None, 10, request_id="r0", audio=b"RIFF", result=result)
        is False
    )

    harvest = tmp_path / "harvest"
    assert (
        capture_dictation(
            str(harvest),
            1,
            request_id="r1",
            audio=b"RIFF1",
            result=result,
            app_name="Ghostty",
        )
        is True
    )
    assert (harvest.stat().st_mode & 0o777) == 0o700
    wav_files = list(harvest.glob("*.wav"))
    json_files = list(harvest.glob("*.json"))
    assert len(wav_files) == 1
    assert len(json_files) == 1
    assert (wav_files[0].stat().st_mode & 0o777) == 0o600
    assert (json_files[0].stat().st_mode & 0o777) == 0o600
    meta = json.loads(json_files[0].read_text())
    assert meta["app_name"] == "Ghostty"
    assert meta["prosody"]["word_scores"][0]["word"] == "I"

    # Cap of 1 clip prevents further writes.
    assert (
        capture_dictation(
            str(harvest), 1, request_id="r2", audio=b"RIFF2", result=result
        )
        is False
    )
    assert len(list(harvest.glob("*.wav"))) == 1

    # Path traversal request_id and symlinked capture directory must be rejected.
    assert (
        capture_dictation(
            str(tmp_path / "harvest2"),
            10,
            request_id="../escape",
            audio=b"RIFF",
            result=result,
        )
        is False
    )
    sym_capture = tmp_path / "sym_capture"
    sym_capture.symlink_to(harvest)
    assert (
        capture_dictation(
            str(sym_capture),
            10,
            request_id="r3",
            audio=b"RIFF",
            result=result,
        )
        is False
    )


def test_format_prosody_candidates_ranks_and_filters() -> None:
    assert format_prosody_candidates(None) == "none"
    hints = ProsodyHints(
        word_scores=(
            {"word": "the", "score": 0.12, "stressed": False},
            {"word": "bad_inf", "score": float("inf"), "stressed": True},
            {"word": "bad_nan", "score": float("nan"), "stressed": True},
            {"word": "bad_hi", "score": 1.5, "stressed": True},
            {"word": "bad_bool", "score": True, "stressed": True},
            {"word": "right,", "score": 0.87, "stressed": True},
            {"word": "need", "score": 0.41, "stressed": True},
            {"word": "to", "score": 0.25, "stressed": False},
        )
    )
    assert format_prosody_candidates(hints) == "right(0.87), need(0.41), to(0.25)"


@pytest.mark.anyio
async def test_cleanup_handles_emphasis_passes_candidates_and_skips_post_hoc() -> None:
    seen_payloads: list[dict[str, Any]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "give me the right commands"})
        if request.url == PROSODY_URL:
            return httpx.Response(
                200,
                json={
                    "stressed_words": ["the", "right"],
                    "word_scores": [
                        {"word": "give", "score": 0.09, "stressed": False},
                        {"word": "the", "score": 0.52, "stressed": True},
                        {"word": "right", "score": 0.91, "stressed": True},
                    ],
                    "question_prob": 0.04,
                },
            )
        payload = json.loads(request.content.decode())
        seen_payloads.append(payload)
        return httpx.Response(
            200,
            json={
                "choices": [{"message": {"content": "Give me the *right* commands."}}]
            },
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            cleanup_model="qwen3-4b",
            cleanup_handles_emphasis=True,
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav", app_name="Slack")

    # Post-hoc apply_emphasis must not re-italicize noisy "the".
    assert result.text == "Give me the *right* commands."
    assert len(seen_payloads[0]["messages"]) == 2
    user_content = seen_payloads[0]["messages"][1]["content"]
    assert "Emphasis: on\n" in user_content
    assert "ProsodyCandidates: right(0.91), the(0.52)\n" in user_content

    # In code style, Emphasis must be off so the LoRA emits no italics.
    await pipeline.process(b"RIFF", "clip.wav", "audio/wav", app_name="Ghostty")
    code_user = seen_payloads[1]["messages"][1]["content"]
    assert "Emphasis: off\n" in code_user
    assert "ProsodyCandidates: none\n" in code_user
    await client.aclose()


@pytest.mark.anyio
async def test_cleanup_handles_emphasis_falls_back_to_apply_emphasis_on_error() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "use the right one"})
        if request.url == PROSODY_URL:
            return httpx.Response(
                200, json={"stressed_words": ["right"], "question_prob": 0.05}
            )
        return httpx.Response(503)

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            cleanup_handles_emphasis=True,
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(b"RIFF", "clip.wav", "audio/wav", app_name="Slack")
    assert result.cleanup_fallback_used is True
    assert result.text == "use the *right* one"
    await client.aclose()


def _make_wav(
    frames: bytes, *, sampwidth: int = 2, nchannels: int = 1, framerate: int = 16000
) -> bytes:
    import io
    import wave

    buf = io.BytesIO()
    with wave.open(buf, "wb") as wav:
        wav.setnchannels(nchannels)
        wav.setsampwidth(sampwidth)
        wav.setframerate(framerate)
        wav.writeframes(frames)
    return buf.getvalue()


def test_is_silent_wav_handles_pcm_widths_and_non_wav() -> None:
    assert is_silent_wav(_make_wav(b"\x00\x00" * 1600)) is True
    assert is_silent_wav(_make_wav(b"")) is True
    assert (
        is_silent_wav(_make_wav((4).to_bytes(2, "little", signed=True) * 100)) is True
    )
    assert (
        is_silent_wav(_make_wav((50).to_bytes(2, "little", signed=True) * 100)) is False
    )
    assert (
        is_silent_wav(_make_wav((-32768).to_bytes(2, "little", signed=True) * 10))
        is False
    )

    assert is_silent_wav(_make_wav(bytes([128] * 100), sampwidth=1)) is True
    assert is_silent_wav(_make_wav(bytes([128, 130] * 50), sampwidth=1)) is False

    assert is_silent_wav(_make_wav(b"\x00\x00\x00" * 100, sampwidth=3)) is True
    assert (
        is_silent_wav(
            _make_wav((5000).to_bytes(3, "little", signed=True) * 10, sampwidth=3)
        )
        is False
    )

    assert is_silent_wav(_make_wav(b"\x00\x00\x00\x00" * 100, sampwidth=4)) is True
    assert (
        is_silent_wav(
            _make_wav((5_000_000).to_bytes(4, "little", signed=True) * 10, sampwidth=4)
        )
        is False
    )

    assert is_silent_wav(b"RIFF") is False
    assert is_silent_wav(b"not-a-wav-payload") is False

    # Stale RIFF chunk lengths (with/without extra chunks) and streaming zero-length data
    # headers can trigger wave RuntimeError or partial reads; all must fall through.
    speech_wav = _make_wav((500).to_bytes(2, "little", signed=True) * 100)
    stale_junk = bytearray(
        speech_wav[:36] + b"JUNK\x04\x00\x00\x00\x00\x00\x00\x00" + speech_wav[36:]
    )
    stale_junk[4:8] = (36).to_bytes(4, "little")
    assert is_silent_wav(bytes(stale_junk)) is False

    stale_riff = bytearray(speech_wav)
    stale_riff[4:8] = (36).to_bytes(4, "little")
    assert is_silent_wav(bytes(stale_riff)) is False

    streaming_zero = bytearray(speech_wav)
    streaming_zero[40:44] = (0).to_bytes(4, "little")
    assert is_silent_wav(bytes(streaming_zero)) is False


@pytest.mark.anyio
async def test_process_skips_backends_and_capture_on_silent_wav(
    tmp_path: Any,
) -> None:
    called = False

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal called
        called = True
        return httpx.Response(200, json={"text": "Thank you."})

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    silent_wav = _make_wav(b"\x00\x00" * 16000)
    result = await pipeline.process(
        silent_wav, "clip.wav", "audio/wav", app_name="Slack"
    )

    assert called is False
    assert result.text == ""
    assert result.raw_text == ""
    assert result.cleanup_backend is None
    assert result.prosody is None
    assert result.warnings == (SILENT_AUDIO_WARNING,)
    assert result.style == "chat"

    captured = capture_dictation(
        str(tmp_path),
        10,
        request_id="deadbeef",
        audio=silent_wav,
        result=result,
        app_name="Slack",
    )
    assert captured is False
    assert list(tmp_path.iterdir()) == []
    await client.aclose()


@pytest.mark.anyio
async def test_emphasis_follows_surviving_word_after_false_start_cleanup() -> None:
    """Stress on the second 'send' must survive when cleanup removes the false start."""

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url == WHISPER_URL:
            return httpx.Response(200, json={"text": "Send it, no, send it today"})
        if request.url == PROSODY_URL:
            return httpx.Response(
                200,
                json={
                    "stressed_words": ["send"],
                    "word_scores": [
                        {"word": "Send", "score": 0.12, "stressed": False},
                        {"word": "it,", "score": 0.08, "stressed": False},
                        {"word": "no,", "score": 0.15, "stressed": False},
                        {"word": "send", "score": 0.94, "stressed": True},
                        {"word": "it", "score": 0.10, "stressed": False},
                        {"word": "today", "score": 0.18, "stressed": False},
                    ],
                    "question_prob": 0.05,
                },
            )
        return httpx.Response(
            200,
            json={"choices": [{"message": {"content": "Send it today."}}]},
        )

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    pipeline = DictationPipeline(
        settings(
            cleanup_url=CLEANUP_URL,
            cleanup_backend="openai",
            prosody_url=PROSODY_URL,
        ),
        client=client,
    )
    result = await pipeline.process(
        _make_wav((500).to_bytes(2, "little", signed=True) * 100),
        "clip.wav",
        "audio/wav",
        app_name="Slack",
    )

    assert result.text == "*Send* it today."
    await client.aclose()


def test_apply_emphasis_does_not_transfer_deleted_or_ambiguous_stress() -> None:
    # Deleted first 'send' was stressed; surviving second 'send' was not stressed -> no emphasis.
    deleted_first_scores = (
        {"word": "Send", "score": 0.93, "stressed": True},
        {"word": "it,", "score": 0.10, "stressed": False},
        {"word": "no,", "score": 0.10, "stressed": False},
        {"word": "send", "score": 0.11, "stressed": False},
        {"word": "it", "score": 0.10, "stressed": False},
        {"word": "today", "score": 0.12, "stressed": False},
    )
    assert (
        apply_emphasis(
            "Send it today.",
            ("Send",),
            (("Send", 0),),
            raw_text="Send it, no, send it today",
            word_scores=deleted_first_scores,
        )
        == "Send it today."
    )

    # Ambiguous repeated phrase with no distinguishing suffix -> do not guess.
    ambiguous_scores = (
        {"word": "Send", "score": 0.10, "stressed": False},
        {"word": "it,", "score": 0.10, "stressed": False},
        {"word": "no,", "score": 0.10, "stressed": False},
        {"word": "send", "score": 0.91, "stressed": True},
        {"word": "it", "score": 0.10, "stressed": False},
    )
    assert (
        apply_emphasis(
            "Send it.",
            ("send",),
            (("send", 1),),
            raw_text="Send it, no, send it",
            word_scores=ambiguous_scores,
        )
        == "Send it."
    )


def test_apply_emphasis_handles_contractions_and_reordered_clauses() -> None:
    contraction_scores = (
        {"word": "Um,", "score": 0.05, "stressed": False},
        {"word": "don't", "score": 0.92, "stressed": True},
        {"word": "ship", "score": 0.12, "stressed": False},
        {"word": "yet", "score": 0.10, "stressed": False},
    )
    assert (
        apply_emphasis(
            "Don't ship yet.",
            ("don't",),
            (("don't", 0),),
            raw_text="Um, don't ship yet",
            word_scores=contraction_scores,
        )
        == "*Don't* ship yet."
    )

    reordered_scores = (
        {"word": "Tomorrow,", "score": 0.91, "stressed": True},
        {"word": "we", "score": 0.08, "stressed": False},
        {"word": "deploy", "score": 0.12, "stressed": False},
    )
    assert (
        apply_emphasis(
            "We deploy tomorrow.",
            ("Tomorrow",),
            (("Tomorrow", 0),),
            raw_text="Tomorrow, we deploy",
            word_scores=reordered_scores,
        )
        == "We deploy tomorrow."
    )

    # Hyphenated compound word preserves emphasis when it aligns unambiguously.
    hyphen_scores = (
        {"word": "We", "score": 0.08, "stressed": False},
        {"word": "need", "score": 0.12, "stressed": False},
        {"word": "real-time", "score": 0.93, "stressed": True},
        {"word": "alerts", "score": 0.15, "stressed": False},
    )
    assert (
        apply_emphasis(
            "We need real-time alerts.",
            ("real-time",),
            (("real-time", 0),),
            raw_text="We need real-time alerts",
            word_scores=hyphen_scores,
        )
        == "We need *real-time* alerts."
    )

    # Long repetitive transcript: only the uniquely stressed occurrence gets emphasized.
    repeated_words = (
        ["check"] * 4
        + ["the", "logs", "now"]
        + ["check"] * 4
        + ["the", "metrics", "later"]
    )
    repeated_scores = tuple(
        {
            "word": word,
            "score": 0.95 if idx == 6 else 0.10,
            "stressed": idx == 6,
        }
        for idx, word in enumerate(repeated_words)
    )
    raw_repeated = " ".join(repeated_words)
    assert (
        apply_emphasis(
            f"{raw_repeated}.",
            ("now",),
            (("now", 0),),
            raw_text=raw_repeated,
            word_scores=repeated_scores,
        )
        == "check check check check the logs *now* check check check check the metrics later."
    )


@pytest.mark.parametrize(("occurrence", "expected"), [(0, "Deploy on Thursday."), (1, "*Deploy* on Thursday.")])
def test_cleanup_maps_occurrences_without_per_word_scores(occurrence: int, expected: str) -> None:
    # Older sidecars can report occurrences without a complete word score list.
    assert apply_emphasis(
        "Deploy on Thursday.",
        ("deploy",),
        (("deploy", occurrence),),
        raw_text="deploy Wednesday no wait deploy on Thursday",
    ) == expected
