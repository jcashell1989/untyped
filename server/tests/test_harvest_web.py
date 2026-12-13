from __future__ import annotations

import json
import re
import shutil
import subprocess
import wave
from pathlib import Path

import pytest
from prosody_sidecar.harvest_export import parse_labeling_sheet
from prosody_sidecar.harvest_web import build_labeler_site, render_index_html


def _write_wav(path: Path, seconds: float = 1.0, rate: int = 16000) -> None:
    frames = b"\x00\x00" * int(seconds * rate)
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(rate)
        handle.writeframes(frames)


def _extract_js(html: str) -> str:
    match = re.search(r"<script>(.*)</script>", html, flags=re.DOTALL)
    assert match is not None
    return match.group(1)


def test_build_labeler_site_copies_audio_and_filters_unsafe_entries(tmp_path: Path):
    harvest = tmp_path / "harvest"
    harvest.mkdir()

    _write_wav(harvest / "clip_older.wav", seconds=1.5)
    (harvest / "clip_older.json").write_text(
        json.dumps(
            {
                "clip_id": "clip_older",
                "timestamp_utc": "2026-12-05T10:00:00+00:00",
                "style": "chat",
                "app_name": "T3 Code",
                "raw_text": "hello world",
                "text": "Hello *world*.",
                "prosody": {
                    "question_prob": 0.08,
                    "stressed_words": ["world"],
                    "word_scores": [
                        {"word": "hello", "score": 0.12, "stressed": False},
                        {"word": "world", "score": 0.87, "stressed": True},
                    ],
                },
            }
        ),
        encoding="utf-8",
    )

    _write_wav(harvest / "clip_newer.wav", seconds=2.0)
    (harvest / "clip_newer.json").write_text(
        json.dumps(
            {
                "clip_id": "clip_newer",
                "timestamp_utc": "2026-12-07T12:00:00+00:00",
                "style": "chat",
                "app_name": "T3 Code",
                "raw_text": "did it work",
                "text": "Did it work?",
                "prosody": {
                    "question_prob": 0.91,
                    "stressed_words": [],
                    "word_scores": [],
                },
            }
        ),
        encoding="utf-8",
    )

    # Empty 0-byte WAV must not crash the build with EOFError.
    (harvest / "clip_empty_wav.wav").write_bytes(b"")
    (harvest / "clip_empty_wav.json").write_text(
        json.dumps(
            {
                "clip_id": "clip_empty_wav",
                "timestamp_utc": "2026-12-06T12:00:00+00:00",
                "raw_text": "empty audio",
                "text": "Empty audio.",
            }
        ),
        encoding="utf-8",
    )

    # Unpaired JSON and symlinked WAV must be ignored.
    (harvest / "unpaired.json").write_text(
        json.dumps({"raw_text": "missing wav", "text": "missing wav"}), encoding="utf-8"
    )
    (harvest / "linked.wav").symlink_to(harvest / "clip_older.wav")
    (harvest / "linked.json").write_text(
        json.dumps({"raw_text": "sym", "text": "sym"}), encoding="utf-8"
    )

    out = tmp_path / "site"
    count = build_labeler_site(harvest, out)
    assert count == 3
    assert (out / "index.html").is_file()
    assert (out / "audio" / "clip_older.wav").is_file()
    assert (out / "audio" / "clip_newer.wav").is_file()
    assert (out / "audio" / "clip_empty_wav.wav").is_file()
    assert not (out / "audio" / "linked.wav").exists()

    payload = json.loads((out / "clips.json").read_text(encoding="utf-8"))
    assert payload["clip_count"] == 3
    assert [c["clip_id"] for c in payload["clips"]] == [
        "clip_newer",
        "clip_empty_wav",
        "clip_older",
    ]
    assert payload["clips"][0]["duration_s"] == 2.0
    assert payload["clips"][1]["duration_s"] is None
    assert payload["clips"][2]["duration_s"] == 1.5
    assert payload["clips"][2]["question_prob"] == 0.08
    assert payload["clips"][2]["word_scores"][1]["stressed"] is True


def test_build_labeler_site_refuses_output_symlinks(tmp_path: Path):
    harvest = tmp_path / "harvest"
    harvest.mkdir()
    _write_wav(harvest / "clip1.wav", seconds=0.5)
    (harvest / "clip1.json").write_text(
        json.dumps({"raw_text": "hi", "text": "Hi."}), encoding="utf-8"
    )

    outside_dir = tmp_path / "outside"
    outside_dir.mkdir()
    outside_file = outside_dir / "sentinel.txt"
    outside_file.write_text("original", encoding="utf-8")

    # Symlinked output_dir and symlinked ancestor directory
    sym_out = tmp_path / "sym_out"
    sym_out.symlink_to(outside_dir)
    with pytest.raises(ValueError, match="symlink"):
        build_labeler_site(harvest, sym_out)
    with pytest.raises(ValueError, match="symlink"):
        build_labeler_site(harvest, sym_out / "nested" / "site")
    assert not (outside_dir / "nested").exists()

    # Symlinked audio subdir
    out_audio = tmp_path / "out_audio"
    out_audio.mkdir()
    (out_audio / "audio").symlink_to(outside_dir)
    with pytest.raises(ValueError, match="symlink"):
        build_labeler_site(harvest, out_audio)

    # Symlinked target files
    for rel in ("index.html", "clips.json", "audio/clip1.wav"):
        out_case = tmp_path / f"out_{rel.replace('/', '_')}"
        (out_case / "audio").mkdir(parents=True)
        (out_case / rel).symlink_to(outside_file)
        with pytest.raises(ValueError, match="symlink"):
            build_labeler_site(harvest, out_case)
        assert outside_file.read_text(encoding="utf-8") == "original"


def test_rendered_html_js_logic_and_roundtrip(tmp_path: Path):
    html = render_index_html()
    assert "http://" not in html
    assert "https://" not in html

    js_source = _extract_js(html)
    script_path = tmp_path / "labeler.js"
    script_path.write_text(js_source, encoding="utf-8")

    node = shutil.which("node")
    if node is None:
        return

    proc = subprocess.run(
        [node, "--check", str(script_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr

    # Run behavioral assertions on the embedded helper functions in a stub DOM.
    harness = tmp_path / "harness.mjs"
    harness.write_text(
        """
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const src = fs.readFileSync(process.argv[2], "utf8");
const stubEl = () => ({
  addEventListener() {},
  classList: { add() {}, remove() {}, toggle() {} },
  textContent: "",
  innerHTML: "",
  value: "",
});
const sandbox = {
  console,
  URL,
  Blob,
  Date,
  Map,
  Set,
  setTimeout,
  clearTimeout,
  localStorage: { getItem: () => null, setItem() {} },
  document: {
    getElementById: () => stubEl(),
    addEventListener() {},
    querySelectorAll: () => [],
  },
  fetch: async () => ({ ok: true, json: async () => ({ clips: [] }) }),
};
vm.createContext(sandbox);
vm.runInContext(src, sandbox);

// 1. Multi-word emphasis span toggling keeps sibling emphasis intact.
assert.equal(
  sandbox.toggleTokenEmphasis("Keep *one two* here", 1, false),
  "Keep one *two* here"
);
assert.equal(
  sandbox.toggleTokenEmphasis("Keep *one two* here", 2, false),
  "Keep *one* two here"
);
assert.equal(
  sandbox.toggleTokenEmphasis("Keep **one two** here", 1, true),
  "Keep one **two** here"
);
assert.equal(
  sandbox.toggleTokenEmphasis("Line 1  *one two*\\nLine 2", 2, false),
  "Line 1  one *two*\\nLine 2"
);
assert.equal(
  sandbox.toggleTokenEmphasis("A *well known*—fact", 2, false),
  "A *well* known—fact"
);
assert.equal(
  sandbox.toggleTokenEmphasis("A *well known*—fact", 3, false),
  "A *well* *known*—*fact*"
);
const cafeToggled = sandbox.toggleTokenEmphasis("Meet at café today", 2, false);
assert.equal(cafeToggled, "Meet at *café* today");
assert.deepEqual(Array.from(sandbox.extractStressedWords(cafeToggled)), ["café"]);

// 2. JSON export preserves exact whitespace/newlines while Markdown collapses to one line.
vm.runInContext(`
  clips = [{
    clip_id: "clip_ws",
    timestamp_utc: "2026-12-07T00:00:00Z",
    duration_s: 2.5,
    style: "chat",
    app_name: "T3 Code",
    raw_text: "line one line two",
    text: "Line one\\\\nLine  *two*?"
  }];
  state = {
    clip_ws: {
      text: "Line one\\\\nLine  *two*?",
      reviewed: true,
      excluded: false,
      note: "keep break"
    }
  };
`, sandbox);
const exported = JSON.parse(sandbox.buildJsonExport());
assert.equal(exported.items[0].labeled_text, "Line one\\nLine  *two*?");
assert.equal(exported.items[0].plain_text, "Line one\\nLine  two?");
assert.deepEqual(exported.items[0].stressed_words, ["two"]);
assert.equal(exported.items[0].is_question, true);

const md = sandbox.buildMarkdownSheet();
assert.ok(md.includes("- [clip_ws] Line one Line *two*?"));

// 3. Prototype-polluting keys in localStorage or unvalidated clip_ids cannot pollute clipState.
const pollutedRaw = '{"__proto__":{"text":"HACKED","reviewed":true},"valid_1":{"text":"Safe","reviewed":true}}';
sandbox.localStorage.getItem = () => pollutedRaw;
vm.runInContext(`state = loadState();`, sandbox);
assert.equal(sandbox.clipState({ clip_id: "unseen_clip", text: "Original" }).text, "Original");
assert.equal(sandbox.clipState({ clip_id: "unseen_clip", text: "Original" }).reviewed, false);
assert.equal(sandbox.clipState({ clip_id: "valid_1", text: "Original" }).text, "Safe");
""",
        encoding="utf-8",
    )
    run = subprocess.run(
        [node, str(harness), str(script_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert run.returncode == 0, run.stderr + run.stdout


def test_exported_markdown_format_parses_with_harvest_export(tmp_path: Path):
    harvest = tmp_path / "harvest"
    harvest.mkdir()
    _write_wav(harvest / "20261207T000000Z-abc.wav", seconds=1.0)
    (harvest / "20261207T000000Z-abc.json").write_text(
        json.dumps({"raw_text": "check that now", "text": "Check *that* now."}),
        encoding="utf-8",
    )
    sheet = tmp_path / "labels.md"
    sheet.write_text(
        "# Dictation Prosody Labeling Sheet\n\n"
        "- [20261207T000000Z-abc] Check *that* now?\n",
        encoding="utf-8",
    )
    manifest = tmp_path / "manifest.jsonl"
    assert parse_labeling_sheet(sheet, harvest, manifest) == 1
    row = json.loads(manifest.read_text(encoding="utf-8").strip())
    assert row["stressed_words"] == ["that"]
    assert row["is_question"] is True
