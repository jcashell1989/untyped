"""Loopback FastAPI service for word-level emphasis and question-intonation scoring."""

from __future__ import annotations

import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Annotated, Any

import numpy as np
from fastapi import FastAPI, File, Form, HTTPException, Request, UploadFile

from .features import ProsodyFeatureExtractor, decode_audio_bytes
from .model import (
    ProsodyAnalysis,
    WordStressScore,
    build_emphasis_bigru,
    score_question_linear,
)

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

        emph_ckpt = torch.load(
            model_dir / "emphasis_bigru.pt", map_location="cpu", weights_only=False
        )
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

        q_ckpt = torch.load(
            model_dir / "question_f0.pt", map_location="cpu", weights_only=False
        )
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


def create_app(engine: ProsodyEngine | None = None) -> FastAPI:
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

    app = FastAPI(title="Untyped Prosody Sidecar", version="0.1.0", lifespan=lifespan)

    @app.get("/healthz")
    async def healthz() -> dict[str, str]:
        return {"status": "ok"}

    @app.post("/analyze")
    async def analyze(
        request: Request,
        audio: Annotated[UploadFile, File()],
        text: Annotated[str, Form()],
    ) -> dict[str, Any]:
        payload = await audio.read()
        if not payload or not text.strip():
            raise HTTPException(status_code=400, detail="audio and text are required")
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
