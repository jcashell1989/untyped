"""Unit tests for the prosody sidecar pure helpers (no GPU required)."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

np = pytest.importorskip("numpy")

from prosody_sidecar.app import is_word_stressed
from prosody_sidecar.features import clean_words_for_alignment
from prosody_sidecar.harvest_export import export_labeling_sheet, parse_labeling_sheet
from prosody_sidecar.model import score_question_linear


def test_clean_words_for_alignment_strips_markup_and_punctuation() -> None:
    pairs = clean_words_for_alignment("I *really* don\u2019t want **that**, okay?")
    assert pairs == [
        ("I", "i"),
        ("really", "really"),
        ("don\u2019t", "don't"),
        ("want", "want"),
        ("that,", "that"),
        ("okay?", "okay"),
    ]


def test_score_question_linear_distinguishes_rising_and_falling_pitch() -> None:
    coef = np.array([[2.0, 0.0]], dtype=np.float64)
    intercept = np.array([0.0], dtype=np.float64)
    mean = np.array([0.0, 0.0], dtype=np.float64)
    scale = np.array([1.0, 1.0], dtype=np.float64)

    rising = score_question_linear(np.array([3.0, 0.0]), coef, intercept, mean, scale)
    falling = score_question_linear(np.array([-3.0, 0.0]), coef, intercept, mean, scale)

    assert rising > 0.99
    assert falling < 0.01


def test_is_word_stressed_uses_higher_bar_for_function_words() -> None:
    assert is_word_stressed("cookies", 0.75, 0.72, 0.88) is True
    assert is_word_stressed("cookies", 0.70, 0.72, 0.88) is False
    assert is_word_stressed("at", 0.75, 0.72, 0.88) is False
    assert is_word_stressed("so,", 0.80, 0.72, 0.88) is False
    assert is_word_stressed("I", 0.75, 0.72, 0.88) is False
    assert is_word_stressed("I", 0.91, 0.72, 0.88) is True


def test_harvest_export_and_parse_round_trip(tmp_path: Path) -> None:
    harvest = tmp_path / "harvest"
    harvest.mkdir()
    (harvest / "20261205T000000Z-abc1.wav").write_bytes(b"RIFF")
    (harvest / "20261205T000000Z-abc1.json").write_text(
        json.dumps(
            {
                "raw_text": "I think that will work",
                "text": "I *think* *that'll* work.",
                "style": "chat",
                "app_name": "Ghostty",
            }
        ),
        encoding="utf-8",
    )

    sheet = tmp_path / "labels.md"
    assert export_labeling_sheet(harvest, sheet) == 1
    content = sheet.read_text(encoding="utf-8")
    assert "- [20261205T000000Z-abc1] I *think* *that'll* work." in content

    # Simulate human editing out the false emphasis on *that'll* and adding '?'.
    sheet.write_text(
        content.replace("I *think* *that'll* work.", "I *think* that'll work?"),
        encoding="utf-8",
    )
    manifest = tmp_path / "manifest.jsonl"
    assert parse_labeling_sheet(sheet, harvest, manifest) == 1
    row = json.loads(manifest.read_text(encoding="utf-8").strip())
    assert row["stressed_words"] == ["think"]
    assert row["is_question"] is True
    assert row["raw_text"] == "I think that will work"
