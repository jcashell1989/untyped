"""Unit tests for the prosody sidecar pure helpers (no GPU required)."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

np = pytest.importorskip("numpy")

from prosody_sidecar.app import (
    _load_checkpoint_safe,
    _numpy_safe_globals,
    create_app,
    is_word_stressed,
)
from prosody_sidecar.features import clean_words_for_alignment
from prosody_sidecar.harvest_export import export_labeling_sheet, parse_labeling_sheet
from prosody_sidecar.model import ProsodyAnalysis, WordStressScore, score_question_linear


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
    assert (sheet.stat().st_mode & 0o777) == 0o600
    assert (manifest.stat().st_mode & 0o777) == 0o600
    row = json.loads(manifest.read_text(encoding="utf-8").strip())
    assert row["stressed_words"] == ["think"]
    assert row["is_question"] is True
    assert row["raw_text"] == "I think that will work"

    # Symlinked output target must be refused.
    sentinel = tmp_path / "sentinel.txt"
    sentinel.write_text("keep", encoding="utf-8")
    sym_sheet = tmp_path / "sym_sheet.md"
    sym_sheet.symlink_to(sentinel)
    with pytest.raises(ValueError, match="symlink"):
        export_labeling_sheet(harvest, sym_sheet)
    assert sentinel.read_text(encoding="utf-8") == "keep"


def test_load_checkpoint_safe_enforces_weights_only_and_refuses_symlinks(
    tmp_path: Path,
) -> None:
    from contextlib import contextmanager
    from types import SimpleNamespace

    seen: dict[str, object] = {}

    @contextmanager
    def fake_safe_globals(items: list[object]):
        seen["globals"] = list(items)
        yield

    def fake_load(path: Path, *, map_location: str, weights_only: bool):
        seen["path"] = path
        seen["map_location"] = map_location
        seen["weights_only"] = weights_only
        return {"mean": [0.0], "std": [1.0]}

    fake_torch = SimpleNamespace(
        load=fake_load,
        serialization=SimpleNamespace(safe_globals=fake_safe_globals),
    )

    ckpt = tmp_path / "question_f0.pt"
    ckpt.write_bytes(b"stub")
    loaded = _load_checkpoint_safe(fake_torch, ckpt)
    assert loaded == {"mean": [0.0], "std": [1.0]}
    assert seen["weights_only"] is True
    assert seen["map_location"] == "cpu"
    assert np.ndarray in _numpy_safe_globals()

    sym_ckpt = tmp_path / "sym.pt"
    sym_ckpt.symlink_to(ckpt)
    with pytest.raises(ValueError, match="symlink"):
        _load_checkpoint_safe(fake_torch, sym_ckpt)


def test_prosody_sidecar_http_enforces_upload_and_text_bounds() -> None:
    from fastapi.testclient import TestClient

    class _StubEngine:
        def analyze(self, audio_bytes: bytes, text: str) -> ProsodyAnalysis:
            return ProsodyAnalysis(
                stressed_words=("right",),
                word_scores=(WordStressScore(word="right", score=0.91, stressed=True),),
                question_prob=0.12,
            )

    app = create_app(_StubEngine(), max_audio_bytes=64, max_text_chars=32)  # type: ignore[arg-type]
    with TestClient(app) as client:
        ok = client.post(
            "/analyze",
            files={"audio": ("c.wav", b"RIFF1234", "audio/wav")},
            data={"text": "use the right one"},
        )
        assert ok.status_code == 200
        assert ok.json()["stressed_words"] == ["right"]

        big_audio = client.post(
            "/analyze",
            files={"audio": ("c.wav", b"A" * 128, "audio/wav")},
            data={"text": "short"},
        )
        assert big_audio.status_code == 413

        big_text = client.post(
            "/analyze",
            files={"audio": ("c.wav", b"RIFF", "audio/wav")},
            data={"text": "x" * 100},
        )
        assert big_text.status_code == 413


@pytest.mark.parametrize("word", ["i", "like", "being", "its", "into", "about", "up", "out"])
def test_function_words_match_feature_and_stress_threshold(word: str) -> None:
    from prosody_sidecar.features import FUNCTION_WORDS

    assert word in FUNCTION_WORDS
    assert not is_word_stressed(word.upper() + ",", 0.80, 0.72, 0.88)
    assert is_word_stressed(word, 0.88, 0.72, 0.88)
