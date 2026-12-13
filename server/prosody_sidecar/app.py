"""Loopback FastAPI service for word-level emphasis and question-intonation scoring."""

from __future__ import annotations

import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Annotated, Any

import numpy as np
from fastapi import FastAPI, HTTPException, Request
from starlette.datastructures import UploadFile

from .features import ProsodyFeatureExtractor, decode_audio_bytes
from .model import (
    ProsodyAnalysis,
    WordStressScore,
    build_emphasis_bigru,
    score_question_linear,
)

DEFAULT_MAX_AUDIO_BYTES = 25 * 1024 * 1024
DEFAULT_MAX_TEXT_CHARS = 16 * 1024
MULTIPART_OVERHEAD_BYTES = 64 * 1024


class _PayloadTooLargeError(Exception):
    """Raised when a streamed prosody upload exceeds the configured byte limit."""


def _numpy_safe_globals() -> list[Any]:
    """Return the minimal NumPy array/scalar globals required for weights_only=True."""
    allowed: list[Any] = [np.ndarray, np.dtype]
    dtypes_mod = getattr(np, "dtypes", None)
    if dtypes_mod is not None:
        for name in (
            "Float16DType",
            "Float32DType",
            "Float64DType",
            "Int32DType",
            "Int64DType",
            "UInt8DType",
            "BoolDType",
        ):
            dt_cls = getattr(dtypes_mod, name, None)
            if dt_cls is not None:
                allowed.append(dt_cls)

    core_mod = getattr(np, "_core", None) or getattr(np, "core", None)
    if core_mod is not None:
        multiarray = getattr(core_mod, "multiarray", None)
        for attr, legacy_path in (
            ("_reconstruct", "numpy.core.multiarray._reconstruct"),
            ("scalar", "numpy.core.multiarray.scalar"),
        ):
            fn = getattr(multiarray, attr, None) if multiarray is not None else None
            if fn is not None:
                allowed.append(fn)
                if getattr(fn, "__module__", "") != "numpy.core.multiarray":
                    allowed.append((fn, legacy_path))
        numeric = getattr(core_mod, "numeric", None)
        frombuffer = getattr(numeric, "_frombuffer", None) if numeric is not None else None
        if frombuffer is not None:
            allowed.append(frombuffer)
            if getattr(frombuffer, "__module__", "") != "numpy.core.numeric":
                allowed.append((frombuffer, "numpy.core.numeric._frombuffer"))
    return allowed


def _load_checkpoint_safe(torch_mod: Any, checkpoint_path: Path) -> dict[str, Any]:
    """Load a PyTorch prosody checkpoint using weights_only=True restricted unpickling."""
    if checkpoint_path.is_symlink():
        raise ValueError(f"Refusing to load symlinked checkpoint: {checkpoint_path}")
    with torch_mod.serialization.safe_globals(_numpy_safe_globals()):
        checkpoint = torch_mod.load(
            checkpoint_path, map_location="cpu", weights_only=True
        )
    if not isinstance(checkpoint, dict):
        raise TypeError(f"Expected dict checkpoint in {checkpoint_path}")
    return checkpoint

# Common unstressed function/filler words require a higher confidence bar to avoid
# false emphasis from natural conversational pitch movement.
_FUNCTION_WORDS = frozenset(
    {
        "a",
        "an",
        "and",
        "are",
        "as",
        "at",
        "be",
        "been",
        "but",
        "by",
        "for",
        "from",
        "i",
        "if",
        "in",
        "is",
        "it",
        "like",
        "of",
        "on",
        "or",
        "so",
        "than",
        "that",
        "the",
        "to",
        "was",
        "were",
        "with",
    }
)


def is_word_stressed(
    word: str,
    prob: float,
    threshold: float,
    function_word_threshold: float,
) -> bool:
    normalized = word.strip().strip("*`.,!?;:\"'").lower()
    cutoff = function_word_threshold if normalized in _FUNCTION_WORDS else threshold
    return bool(prob >= cutoff)


class ProsodyEngine:
    def __init__(self, model_dir: Path, device: str = "cuda") -> None:
        import torch

        self._torch = torch
        self.device = device
        self.extractor = ProsodyFeatureExtractor(device=device)

        emph_ckpt = _load_checkpoint_safe(torch, model_dir / "emphasis_bigru.pt")
        self._emph_mean = np.asarray(emph_ckpt["mean"], dtype=np.float32)
        self._emph_std = np.asarray(emph_ckpt["std"], dtype=np.float32)
        self._emph_threshold = float(
            os.getenv(
                "PROSODY_EMPHASIS_THRESHOLD", str(emph_ckpt.get("threshold", 0.55))
            )
        )
        self._func_threshold = float(
            os.getenv(
                "PROSODY_FUNCTION_WORD_THRESHOLD",
                str(max(self._emph_threshold, 0.88)),
            )
        )
        self._emph_net = build_emphasis_bigru(in_dim=self._emph_mean.shape[-1]).to(
            device
        )
        self._emph_net.load_state_dict(emph_ckpt["state_dict"])
        self._emph_net.eval()

        q_ckpt = _load_checkpoint_safe(torch, model_dir / "question_f0.pt")
        self._q_coef = np.asarray(q_ckpt["coef"], dtype=np.float64)
        self._q_intercept = np.asarray(q_ckpt["intercept"], dtype=np.float64)
        self._q_mean = np.asarray(q_ckpt["mean"], dtype=np.float64)
        self._q_scale = np.asarray(q_ckpt["scale"], dtype=np.float64)

    def analyze(self, audio_bytes: bytes, text: str) -> ProsodyAnalysis:
        waveform = decode_audio_bytes(audio_bytes)
        extracted = self.extractor.extract(waveform, text)
        if extracted is None:
            return ProsodyAnalysis(stressed_words=(), word_scores=(), question_prob=0.0)

        normed = ((extracted.word_features - self._emph_mean) / self._emph_std).astype(
            np.float32
        )
        tensor = self._torch.from_numpy(normed).unsqueeze(0).to(self.device)
        with self._torch.no_grad():
            probs = self._torch.sigmoid(self._emph_net(tensor))[0].cpu().numpy()

        word_scores = tuple(
            WordStressScore(
                word=word,
                score=round(float(prob), 4),
                stressed=is_word_stressed(
                    word,
                    float(prob),
                    self._emph_threshold,
                    self._func_threshold,
                ),
            )
            for word, prob in zip(extracted.words, probs, strict=True)
        )
        stressed_words = tuple(item.word for item in word_scores if item.stressed)
        question_prob = round(
            score_question_linear(
                extracted.intonation_features,
                self._q_coef,
                self._q_intercept,
                self._q_mean,
                self._q_scale,
            ),
            4,
        )
        return ProsodyAnalysis(
            stressed_words=stressed_words,
            word_scores=word_scores,
            question_prob=question_prob,
        )


def create_app(
    engine: ProsodyEngine | None = None,
    *,
    max_audio_bytes: int | None = None,
    max_text_chars: int | None = None,
) -> FastAPI:
    audio_limit = (
        max_audio_bytes
        if max_audio_bytes is not None
        else int(os.getenv("PROSODY_MAX_AUDIO_BYTES", str(DEFAULT_MAX_AUDIO_BYTES)))
    )
    text_limit = (
        max_text_chars
        if max_text_chars is not None
        else int(os.getenv("PROSODY_MAX_TEXT_CHARS", str(DEFAULT_MAX_TEXT_CHARS)))
    )
    if audio_limit <= 0 or text_limit <= 0:
        raise ValueError(
            "PROSODY_MAX_AUDIO_BYTES and PROSODY_MAX_TEXT_CHARS must be positive"
        )

    @asynccontextmanager
    async def lifespan(app: FastAPI) -> AsyncIterator[None]:
        if engine is not None:
            app.state.engine = engine
        else:
            model_dir = Path(
                os.getenv("PROSODY_MODEL_DIR", "/mnt/voice-2070/prosody-models")
            )
            device = os.getenv("PROSODY_DEVICE", "cuda")
            app.state.engine = ProsodyEngine(model_dir=model_dir, device=device)
        yield

    app = FastAPI(
        title="Untyped Prosody Sidecar",
        version="0.1.0",
        lifespan=lifespan,
        docs_url=None,
        redoc_url=None,
        openapi_url=None,
    )

    @app.get("/healthz")
    async def healthz() -> dict[str, str]:
        return {"status": "ok"}

    @app.post("/analyze")
    async def analyze(request: Request) -> dict[str, Any]:
        max_wire_bytes = audio_limit + text_limit * 4 + MULTIPART_OVERHEAD_BYTES
        content_length_hdr = request.headers.get("content-length")
        if content_length_hdr is not None:
            try:
                declared_length = int(content_length_hdr)
            except ValueError as exc:
                raise HTTPException(
                    status_code=400, detail="Invalid Content-Length header"
                ) from exc
            if declared_length < 0:
                raise HTTPException(
                    status_code=400, detail="Invalid Content-Length header"
                )
            if declared_length > max_wire_bytes:
                raise HTTPException(
                    status_code=413, detail="Prosody payload exceeds size limit"
                )

        received_bytes = 0
        orig_receive = request._receive

        async def bounded_receive() -> dict[str, Any]:
            nonlocal received_bytes
            message = await orig_receive()
            if message.get("type") == "http.request":
                received_bytes += len(message.get("body", b""))
                if received_bytes > max_wire_bytes:
                    raise _PayloadTooLargeError
            return message

        bounded_request = Request(request.scope, receive=bounded_receive)
        form = None
        try:
            try:
                form = await bounded_request.form(max_files=1, max_fields=4)
            except _PayloadTooLargeError as exc:
                raise HTTPException(
                    status_code=413, detail="Prosody payload exceeds size limit"
                ) from exc
            except HTTPException:
                raise
            except Exception as exc:
                raise HTTPException(
                    status_code=400, detail="Malformed multipart form upload"
                ) from exc

            audio = form.get("audio")
            text = form.get("text")
            if not isinstance(audio, UploadFile) or not isinstance(text, str):
                raise HTTPException(
                    status_code=400, detail="audio and text are required"
                )
            if len(text) > text_limit:
                raise HTTPException(
                    status_code=413, detail="Transcript text exceeds size limit"
                )
            payload = await audio.read(audio_limit + 1)
            if not payload or not text.strip():
                raise HTTPException(
                    status_code=400, detail="audio and text are required"
                )
            if len(payload) > audio_limit:
                raise HTTPException(
                    status_code=413, detail="Audio upload exceeds size limit"
                )
        finally:
            if form is not None:
                await form.close()

        result: ProsodyAnalysis = request.app.state.engine.analyze(payload, text)
        return {
            "stressed_words": list(result.stressed_words),
            "word_scores": [
                {"word": item.word, "score": item.score, "stressed": item.stressed}
                for item in result.word_scores
            ],
            "question_prob": result.question_prob,
        }

    return app


app = create_app()
