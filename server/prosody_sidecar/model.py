"""Lightweight word-level emphasis and utterance question-intonation heads."""

from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Any

import numpy as np


@dataclass(frozen=True, slots=True)
class WordStressScore:
    word: str
    score: float
    stressed: bool


@dataclass(frozen=True, slots=True)
class ProsodyAnalysis:
    stressed_words: tuple[str, ...]
    word_scores: tuple[WordStressScore, ...]
    question_prob: float


def build_emphasis_bigru(in_dim: int = 1554, hidden_dim: int = 128) -> Any:
    """Construct the bidirectional GRU word-stress head without importing torch at module import."""
    from torch import nn

    class ProsodyBiGRU(nn.Module):
        def __init__(self) -> None:
            super().__init__()
            self.proj = nn.Sequential(
                nn.Linear(in_dim, hidden_dim),
                nn.LayerNorm(hidden_dim),
                nn.GELU(),
                nn.Dropout(0.3),
            )
            self.gru = nn.GRU(
                hidden_dim,
                hidden_dim // 2,
                num_layers=1,
                batch_first=True,
                bidirectional=True,
            )
            self.head = nn.Linear(hidden_dim, 1)

        def forward(self, x: Any) -> Any:
            hidden = self.proj(x)
            seq, _ = self.gru(hidden)
            return self.head(seq).squeeze(-1)

    return ProsodyBiGRU()


def score_question_linear(
    features: np.ndarray,
    coef: np.ndarray,
    intercept: np.ndarray,
    mean: np.ndarray,
    scale: np.ndarray,
) -> float:
    """Compute rising-intonation question probability from standardized F0 tail features."""
    standardized = (features.astype(np.float64) - mean.reshape(-1)) / np.where(
        scale.reshape(-1) == 0.0, 1.0, scale.reshape(-1)
    )
    logit = float(
        np.dot(standardized, coef.reshape(-1)) + float(intercept.reshape(-1)[0])
    )
    if logit >= 0:
        exp_neg = math.exp(-logit)
        return 1.0 / (1.0 + exp_neg)
    exp_pos = math.exp(logit)
    return exp_pos / (1.0 + exp_pos)
