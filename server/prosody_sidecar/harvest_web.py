"""Build a self-contained static web app for reviewing and labeling harvested dictation clips."""

from __future__ import annotations

import argparse
import json
import os
import re
import wave
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

_CLIP_ID_RE = re.compile(r"^[A-Za-z0-9_-]+$")


def _wav_duration_seconds(wav_path: Path) -> float | None:
    try:
        with wave.open(str(wav_path), "rb") as handle:
            rate = handle.getframerate()
            if rate <= 0:
                return None
            return round(handle.getnframes() / float(rate), 2)
    except (OSError, wave.Error, EOFError):
        return None


def collect_harvest_clips(harvest_dir: Path) -> list[dict[str, Any]]:
    """Collect paired .wav/.json clips sorted newest-first without mutating source files."""
    clips: list[dict[str, Any]] = []
    for meta_path in sorted(harvest_dir.glob("*.json")):
        clip_id = meta_path.stem
        if not _CLIP_ID_RE.fullmatch(clip_id):
            continue
        wav_path = harvest_dir / f"{clip_id}.wav"
        if not wav_path.is_file() or wav_path.is_symlink() or meta_path.is_symlink():
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        text = " ".join(str(meta.get("text") or meta.get("raw_text") or "").split())
        raw_text = " ".join(str(meta.get("raw_text") or "").split())
        if not text and not raw_text:
            continue
        prosody = meta.get("prosody") if isinstance(meta.get("prosody"), dict) else None
        word_scores = []
        if prosody and isinstance(prosody.get("word_scores"), list):
            for entry in prosody["word_scores"]:
                if isinstance(entry, dict) and isinstance(entry.get("word"), str):
                    word_scores.append(
                        {
                            "word": entry["word"],
                            "score": entry.get("score"),
                            "stressed": bool(entry.get("stressed")),
                        }
                    )
        clips.append(
            {
                "clip_id": clip_id,
                "timestamp_utc": meta.get("timestamp_utc") or "",
                "duration_s": _wav_duration_seconds(wav_path),
                "style": meta.get("style") or "general",
                "app_name": meta.get("app_name") or "",
                "raw_text": raw_text,
                "text": text,
                "cleanup_backend": meta.get("cleanup_backend") or "",
                "cleanup_fallback_used": bool(meta.get("cleanup_fallback_used")),
                "question_prob": (
                    prosody.get("question_prob") if prosody is not None else None
                ),
                "stressed_words": (
                    list(prosody.get("stressed_words", []))
                    if prosody is not None
                    and isinstance(prosody.get("stressed_words"), list)
                    else []
                ),
                "word_scores": word_scores,
                "audio_url": f"audio/{clip_id}.wav",
            }
        )
    clips.sort(key=lambda item: item["timestamp_utc"] or item["clip_id"], reverse=True)
    return clips


def render_index_html() -> str:
    """Return a self-contained static HTML/CSS/JS review and labeling interface."""
    return """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Voice Harvest Labeler</title>
  <style>
    :root {
      color-scheme: light dark;
      --bg: #0f1115;
      --surface: #171b22;
      --surface-2: #1f2530;
      --border: #2c3444;
      --text: #e6ebf5;
      --muted: #98a4bc;
      --accent: #6ea8fe;
      --accent-bg: rgba(110, 168, 254, 0.16);
      --emph: #f5b942;
      --emph-bg: rgba(245, 185, 66, 0.18);
      --emph-border: rgba(245, 185, 66, 0.55);
      --ok: #3fb950;
      --ok-bg: rgba(63, 185, 80, 0.16);
      --danger: #f85149;
      --danger-bg: rgba(248, 81, 73, 0.14);
      --radius: 10px;
      --mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      --sans: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    }
    @media (prefers-color-scheme: light) {
      :root {
        --bg: #f6f8fb;
        --surface: #ffffff;
        --surface-2: #f0f3f8;
        --border: #d7dee9;
        --text: #161b26;
        --muted: #5a667a;
        --accent: #1d64d8;
        --accent-bg: rgba(29, 100, 216, 0.10);
        --emph: #9a5b00;
        --emph-bg: rgba(245, 185, 66, 0.24);
        --emph-border: rgba(180, 110, 0, 0.50);
        --ok: #1a7f37;
        --ok-bg: rgba(26, 127, 55, 0.12);
        --danger: #cf222e;
        --danger-bg: rgba(207, 34, 46, 0.10);
      }
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      font-family: var(--sans);
      background: var(--bg);
      color: var(--text);
      line-height: 1.45;
    }
    header {
      position: sticky;
      top: 0;
      z-index: 20;
      background: var(--surface);
      border-bottom: 1px solid var(--border);
      padding: 12px 18px;
    }
    .header-inner {
      max-width: 1080px;
      margin: 0 auto;
      display: flex;
      flex-direction: column;
      gap: 10px;
    }
    .top-row {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 10px;
    }
    h1 {
      margin: 0;
      font-size: 1.1rem;
      font-weight: 650;
      letter-spacing: -0.01em;
    }
    .stats {
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
      font-size: 0.84rem;
      color: var(--muted);
    }
    .pill {
      display: inline-flex;
      align-items: center;
      gap: 5px;
      padding: 2px 9px;
      border-radius: 999px;
      background: var(--surface-2);
      border: 1px solid var(--border);
      font-size: 0.8rem;
      color: var(--text);
    }
    .pill.ok { background: var(--ok-bg); border-color: var(--ok); color: var(--ok); }
    .pill.emph { background: var(--emph-bg); border-color: var(--emph-border); color: var(--emph); }
    .pill.danger { background: var(--danger-bg); border-color: var(--danger); color: var(--danger); }
    .controls-row {
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
      align-items: center;
      justify-content: space-between;
    }
    .filters, .actions {
      display: flex;
      flex-wrap: wrap;
      gap: 6px;
      align-items: center;
    }
    button, .file-btn {
      font: inherit;
      font-size: 0.83rem;
      padding: 6px 11px;
      border-radius: 7px;
      border: 1px solid var(--border);
      background: var(--surface-2);
      color: var(--text);
      cursor: pointer;
      transition: border-color 0.12s, background 0.12s;
    }
    button:hover, .file-btn:hover { border-color: var(--accent); }
    button.active {
      background: var(--accent-bg);
      border-color: var(--accent);
      color: var(--accent);
      font-weight: 600;
    }
    button.primary {
      background: #2563eb;
      border-color: #2563eb;
      color: #ffffff;
      font-weight: 600;
    }
    button.primary:hover { filter: brightness(1.08); }
    button.danger-btn:hover { border-color: var(--danger); color: var(--danger); }
    input[type="search"], input[type="text"], textarea {
      font: inherit;
      background: var(--bg);
      color: var(--text);
      border: 1px solid var(--border);
      border-radius: 7px;
      padding: 6px 10px;
    }
    input[type="search"] { width: 200px; font-size: 0.84rem; }
    main {
      max-width: 1080px;
      margin: 18px auto 64px;
      padding: 0 18px;
      display: flex;
      flex-direction: column;
      gap: 14px;
    }
    .help-banner {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: var(--radius);
      padding: 10px 14px;
      font-size: 0.84rem;
      color: var(--muted);
      display: flex;
      flex-wrap: wrap;
      justify-content: space-between;
      gap: 8px;
    }
    .help-banner kbd {
      font-family: var(--mono);
      font-size: 0.78rem;
      padding: 1px 5px;
      border: 1px solid var(--border);
      border-radius: 4px;
      background: var(--surface-2);
      color: var(--text);
    }
    .card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: var(--radius);
      padding: 14px 16px;
      display: flex;
      flex-direction: column;
      gap: 11px;
      transition: border-color 0.12s, opacity 0.12s;
    }
    .card.focused { border-color: var(--accent); box-shadow: 0 0 0 1px var(--accent); }
    .card.reviewed { border-left: 4px solid var(--ok); }
    .card.excluded { opacity: 0.55; border-left: 4px solid var(--danger); }
    .card-head {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
    }
    .meta-group {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 6px;
      font-size: 0.8rem;
      color: var(--muted);
    }
    .clip-id { font-family: var(--mono); font-size: 0.78rem; color: var(--muted); }
    .audio-row {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 8px;
    }
    audio {
      flex: 1 1 280px;
      height: 36px;
      min-width: 220px;
    }
    .speed-group { display: inline-flex; gap: 4px; }
    .speed-group button { padding: 4px 8px; font-size: 0.76rem; }
    .raw-box {
      font-size: 0.83rem;
      color: var(--muted);
      background: var(--surface-2);
      border-radius: 7px;
      padding: 7px 10px;
    }
    .raw-box strong { color: var(--text); font-weight: 600; margin-right: 6px; }
    .chips-header {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      font-size: 0.8rem;
      color: var(--muted);
    }
    .chips {
      display: flex;
      flex-wrap: wrap;
      gap: 6px;
      padding: 8px 10px;
      border-radius: 8px;
      background: var(--bg);
      border: 1px solid var(--border);
    }
    .word-chip {
      position: relative;
      display: inline-flex;
      flex-direction: column;
      align-items: center;
      padding: 4px 8px;
      border-radius: 6px;
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--text);
      font-size: 0.9rem;
      cursor: pointer;
      user-select: none;
    }
    .word-chip:hover { border-color: var(--accent); }
    .word-chip.stressed {
      background: var(--emph-bg);
      border-color: var(--emph-border);
      color: var(--emph);
      font-style: italic;
      font-weight: 600;
    }
    .word-chip.strong {
      font-style: normal;
      font-weight: 750;
      border-width: 2px;
    }
    .score-bar {
      width: 100%;
      height: 3px;
      margin-top: 3px;
      border-radius: 2px;
      background: var(--border);
      overflow: hidden;
    }
    .score-fill {
      height: 100%;
      background: var(--emph);
    }
    textarea.edit-text {
      width: 100%;
      min-height: 62px;
      resize: vertical;
      font-size: 0.94rem;
      line-height: 1.5;
    }
    .preview {
      font-size: 0.92rem;
      padding: 6px 10px;
      border-radius: 7px;
      background: var(--surface-2);
      border: 1px dashed var(--border);
    }
    .preview em { color: var(--emph); font-weight: 600; }
    .preview strong { color: var(--emph); }
    .note-row {
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
      align-items: center;
    }
    .note-row input[type="text"] { flex: 1 1 240px; font-size: 0.83rem; }
    .toast {
      position: fixed;
      right: 18px;
      bottom: 18px;
      background: var(--surface);
      border: 1px solid var(--accent);
      color: var(--text);
      padding: 9px 14px;
      border-radius: 8px;
      font-size: 0.86rem;
      box-shadow: 0 8px 24px rgba(0, 0, 0, 0.35);
      opacity: 0;
      pointer-events: none;
      transition: opacity 0.18s;
      z-index: 40;
    }
    .toast.show { opacity: 1; }
    .empty {
      text-align: center;
      color: var(--muted);
      padding: 40px 16px;
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: var(--radius);
    }
    .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0,0,0,0); }
  </style>
</head>
<body>
  <header>
    <div class="header-inner">
      <div class="top-row">
        <div>
          <h1>Voice Harvest Labeler</h1>
          <div class="stats" id="stats">Loading clips…</div>
        </div>
        <div class="actions">
          <button class="primary" id="copyMdBtn" title="Copy harvest_export.py compatible Markdown">Copy Markdown</button>
          <button id="downloadMdBtn" title="Download harvest_export.py compatible .md sheet">Download .md</button>
          <button id="downloadJsonBtn" title="Download full JSON for prosody, cleanup, or end-to-end LoRA">Download JSON</button>
          <label class="file-btn" title="Restore previously exported JSON labels">
            Import JSON
            <input type="file" id="importJsonInput" accept="application/json" class="sr-only">
          </label>
          <button class="danger-btn" id="resetAllBtn" title="Clear all local edits">Reset all</button>
        </div>
      </div>
      <div class="controls-row">
        <div class="filters" id="filterBar">
          <button data-filter="all" class="active">All</button>
          <button data-filter="unreviewed">Unreviewed</button>
          <button data-filter="emphasis">Has *emphasis*</button>
          <button data-filter="questions">Questions (?)</button>
          <button data-filter="edited">Edited</button>
          <button data-filter="excluded">Excluded</button>
        </div>
        <input type="search" id="searchInput" placeholder="Filter text or clip id…">
      </div>
    </div>
  </header>

  <main>
    <div class="help-banner">
      <span>Click any word chip to toggle <code>*emphasis*</code> (Shift+click for <code>**strong**</code>), or edit the box directly to fix cleanup phrasing and <code>?</code>. Edits auto-save locally.</span>
      <span>Shortcuts: <kbd>Space</kbd> play/pause · <kbd>R</kbd> replay · <kbd>J</kbd>/<kbd>K</kbd> next/prev · <kbd>M</kbd> mark reviewed · <kbd>X</kbd> exclude</span>
    </div>
    <div id="clipList"></div>
  </main>

  <div class="toast" id="toast" role="status" aria-live="polite"></div>

  <script>
    const STORAGE_KEY = "voice_harvest_labeler_v1";
    const CLIP_ID_RE = /^[A-Za-z0-9_-]+$/;
    let clips = [];
    let state = loadState();
    let currentFilter = "all";
    let searchQuery = "";
    let focusedClipId = null;

    function loadState() {
      const clean = Object.create(null);
      try {
        const raw = localStorage.getItem(STORAGE_KEY);
        if (!raw) return clean;
        const parsed = JSON.parse(raw);
        if (!parsed || typeof parsed !== "object") return clean;
        for (const [key, val] of Object.entries(parsed)) {
          if (CLIP_ID_RE.test(key) && val && typeof val === "object") {
            clean[key] = val;
          }
        }
        return clean;
      } catch {
        return clean;
      }
    }

    function saveState() {
      try {
        localStorage.setItem(STORAGE_KEY, JSON.stringify(state));
      } catch {
        showToast("Could not save to localStorage");
      }
    }

    function clipState(clip) {
      const saved =
        state && Object.prototype.hasOwnProperty.call(state, clip.clip_id)
          ? state[clip.clip_id] || {}
          : {};
      return {
        text: typeof saved.text === "string" ? saved.text : clip.text,
        reviewed: Boolean(saved.reviewed),
        excluded: Boolean(saved.excluded),
        note: typeof saved.note === "string" ? saved.note : "",
      };
    }

    function updateClipState(clip, patch) {
      if (!CLIP_ID_RE.test(clip.clip_id)) return clipState(clip);
      const next = { ...clipState(clip), ...patch };
      state[clip.clip_id] = next;
      saveState();
      return next;
    }

    function showToast(msg) {
      const el = document.getElementById("toast");
      el.textContent = msg;
      el.classList.add("show");
      clearTimeout(showToast._timer);
      showToast._timer = setTimeout(() => el.classList.remove("show"), 2200);
    }

    function stripEmphasis(text) {
      return text.replace(/\\*{1,2}([^*\\n]+?)\\*{1,2}/g, "$1");
    }

    function extractStressedWords(text) {
      const stressed = [];
      const re = /\\*{1,2}([^*\\n]+?)\\*{1,2}/g;
      let match;
      while ((match = re.exec(text)) !== null) {
        for (const tok of match[1].split(/\\s+/)) {
          const cleaned = tok.replace(/^[*`.,!?;:"']+|[*`.,!?;:"']+$/g, "");
          if (cleaned) stressed.push(cleaned);
        }
      }
      return stressed;
    }

    function escapeHtml(text) {
      return text
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;")
        .replace(/'/g, "&#39;");
    }

    function renderFormattedHtml(text) {
      const escaped = escapeHtml(text);
      return escaped
        .replace(/\\*\\*([^*\\n]+?)\\*\\*/g, "<strong>$1</strong>")
        .replace(/\\*([^*\\n]+?)\\*/g, "<em>$1</em>");
    }

    const WORD_RE = /[\\p{L}\\p{N}]+(?:['’][\\p{L}\\p{N}]+)*/gu;

    function parseEmphasisRuns(text) {
      const runs = [];
      let i = 0;
      let plainStart = 0;
      const flushPlain = (end) => {
        if (end > plainStart) runs.push({ text: text.slice(plainStart, end), level: 0 });
      };
      while (i < text.length) {
        if (text[i] === "*") {
          const isStrong = text[i + 1] === "*";
          const delim = isStrong ? "**" : "*";
          const step = delim.length;
          const lineEnd = text.indexOf("\\n", i + step);
          const closeIdx = text.indexOf(delim, i + step);
          if (closeIdx > i + step && (lineEnd === -1 || closeIdx < lineEnd)) {
            const inner = text.slice(i + step, closeIdx);
            if (!inner.includes("*")) {
              flushPlain(i);
              runs.push({ text: inner, level: isStrong ? 2 : 1 });
              i = closeIdx + step;
              plainStart = i;
              continue;
            }
          }
        }
        i++;
      }
      flushPlain(text.length);
      return runs;
    }

    function splitIntoPieces(text) {
      const pieces = [];
      for (const run of parseEmphasisRuns(text)) {
        let last = 0;
        WORD_RE.lastIndex = 0;
        let match;
        while ((match = WORD_RE.exec(run.text)) !== null) {
          if (match.index > last) {
            pieces.push({ kind: "sep", text: run.text.slice(last, match.index), level: 0 });
          }
          pieces.push({ kind: "word", text: match[0], level: run.level });
          last = match.index + match[0].length;
        }
        if (last < run.text.length) {
          pieces.push({ kind: "sep", text: run.text.slice(last), level: 0 });
        }
      }
      return pieces;
    }

    function serializePieces(pieces) {
      return pieces
        .map((p) => {
          if (p.kind !== "word" || p.level === 0) return p.text;
          return p.level === 2 ? `**${p.text}**` : `*${p.text}*`;
        })
        .join("");
    }

    function tokenizeEditable(text) {
      return splitIntoPieces(text)
        .filter((p) => p.kind === "word")
        .map((p) => ({ raw: p.text, lead: "", inner: p.text, trail: "", level: p.level }));
    }

    function toggleTokenEmphasis(text, tokenIndex, useStrong) {
      const pieces = splitIntoPieces(text);
      let wordIdx = 0;
      let changed = false;
      for (const piece of pieces) {
        if (piece.kind !== "word") continue;
        if (wordIdx === tokenIndex) {
          piece.level = useStrong
            ? (piece.level === 2 ? 0 : 2)
            : (piece.level > 0 ? 0 : 1);
          changed = true;
          break;
        }
        wordIdx++;
      }
      return changed ? serializePieces(pieces) : text;
    }

    function buildScoreLookup(clip) {
      const map = new Map();
      const counts = new Map();
      for (const entry of clip.word_scores || []) {
        const norm = (entry.word || "").toLowerCase().replace(/[^\\p{L}\\p{N}'’]/gu, "");
        if (!norm) continue;
        const idx = counts.get(norm) || 0;
        counts.set(norm, idx + 1);
        map.set(`${norm}#${idx}`, entry.score);
      }
      return map;
    }

    function formatTime(iso) {
      if (!iso) return "";
      const d = new Date(iso);
      if (Number.isNaN(d.getTime())) return iso;
      return d.toLocaleString([], {
        month: "short",
        day: "numeric",
        hour: "numeric",
        minute: "2-digit",
      });
    }

    function matchesFilter(clip) {
      const st = clipState(clip);
      if (searchQuery) {
        const hay = `${clip.clip_id} ${clip.raw_text} ${st.text} ${st.note}`.toLowerCase();
        if (!hay.includes(searchQuery)) return false;
      }
      if (currentFilter === "unreviewed") return !st.reviewed && !st.excluded;
      if (currentFilter === "emphasis") return /\\*[^*\\n]+\\*/.test(st.text);
      if (currentFilter === "questions") return st.text.trim().endsWith("?");
      if (currentFilter === "edited") return st.text !== clip.text || Boolean(st.note);
      if (currentFilter === "excluded") return st.excluded;
      return true;
    }

    function renderStats() {
      let reviewed = 0;
      let excluded = 0;
      let edited = 0;
      let totalWords = 0;
      let totalSec = 0;
      for (const clip of clips) {
        const st = clipState(clip);
        if (st.reviewed) reviewed++;
        if (st.excluded) excluded++;
        if (st.text !== clip.text || st.note) edited++;
        if (!st.excluded) {
          totalWords += (st.text.match(/\\S+/g) || []).length;
          totalSec += Number(clip.duration_s || 0);
        }
      }
      const mins = (totalSec / 60).toFixed(1);
      const statsEl = document.getElementById("stats");
      statsEl.innerHTML = [
        `<span class="pill">${clips.length} clips</span>`,
        `<span class="pill">${totalWords} words · ${mins} min</span>`,
        `<span class="pill ok">${reviewed} reviewed</span>`,
        `<span class="pill emph">${edited} edited</span>`,
        excluded ? `<span class="pill danger">${excluded} excluded</span>` : "",
      ].join("");
    }

    function updateCardVisuals(card, clip, st) {
      card.classList.toggle("reviewed", st.reviewed);
      card.classList.toggle("excluded", st.excluded);

      const previewEl = card.querySelector(".preview");
      previewEl.innerHTML = renderFormattedHtml(st.text);

      const chipsEl = card.querySelector(".chips");
      const scoreMap = buildScoreLookup(clip);
      const seen = new Map();
      const tokens = tokenizeEditable(st.text);
      chipsEl.innerHTML = "";
      tokens.forEach((tok, idx) => {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "word-chip" + (tok.level === 1 ? " stressed" : tok.level === 2 ? " stressed strong" : "");
        const norm = tok.inner.toLowerCase().replace(/[^\\p{L}\\p{N}'’]/gu, "");
        const occ = seen.get(norm) || 0;
        seen.set(norm, occ + 1);
        const score = norm ? scoreMap.get(`${norm}#${occ}`) : undefined;
        btn.title = typeof score === "number"
          ? `Model emphasis score: ${(score * 100).toFixed(0)}% (click to toggle *word*, Shift+click for **word**)`
          : "Click to toggle *word* (Shift+click for **word**)";
        const label = document.createElement("span");
        label.textContent = `${tok.lead}${tok.inner}${tok.trail}`;
        btn.appendChild(label);
        if (typeof score === "number") {
          const bar = document.createElement("span");
          bar.className = "score-bar";
          const fill = document.createElement("span");
          fill.className = "score-fill";
          fill.style.width = `${Math.max(0, Math.min(100, Math.round(score * 100)))}%`;
          bar.appendChild(fill);
          btn.appendChild(bar);
        }
        btn.addEventListener("click", (ev) => {
          const nextText = toggleTokenEmphasis(clipState(clip).text, idx, ev.shiftKey);
          const nextSt = updateClipState(clip, { text: nextText });
          card.querySelector("textarea.edit-text").value = nextText;
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        chipsEl.appendChild(btn);
      });

      const revBtn = card.querySelector('[data-action="review"]');
      revBtn.classList.toggle("active", st.reviewed);
      revBtn.textContent = st.reviewed ? "Reviewed ✓" : "Mark reviewed";

      const excBtn = card.querySelector('[data-action="exclude"]');
      excBtn.classList.toggle("active", st.excluded);
      excBtn.textContent = st.excluded ? "Excluded" : "Exclude";
    }

    function setFocus(clipId, scrollIntoView = false) {
      focusedClipId = clipId;
      document.querySelectorAll(".card").forEach((el) => {
        const active = el.dataset.clipId === clipId;
        el.classList.toggle("focused", active);
        if (active && scrollIntoView) {
          el.scrollIntoView({ behavior: "smooth", block: "center" });
        }
      });
    }

    function renderClips() {
      const container = document.getElementById("clipList");
      const visible = clips.filter(matchesFilter);
      container.innerHTML = "";
      if (!visible.length) {
        container.innerHTML = '<div class="empty">No clips match the current filter.</div>';
        return;
      }
      if (!visible.some((c) => c.clip_id === focusedClipId)) {
        focusedClipId = visible[0].clip_id;
      }

      visible.forEach((clip, visibleIdx) => {
        const st = clipState(clip);
        const card = document.createElement("article");
        card.className = "card" + (clip.clip_id === focusedClipId ? " focused" : "");
        card.dataset.clipId = clip.clip_id;
        card.addEventListener("click", () => setFocus(clip.clip_id, false));

        const qBadge = typeof clip.question_prob === "number"
          ? `<span class="pill" title="Rising intonation model probability">Q: ${(clip.question_prob * 100).toFixed(0)}%</span>`
          : "";
        const durBadge = typeof clip.duration_s === "number"
          ? `<span class="pill">${clip.duration_s.toFixed(1)}s</span>`
          : "";
        const styleBadge = `<span class="pill">${escapeHtml(clip.style)}${clip.app_name ? " · " + escapeHtml(clip.app_name) : ""}</span>`;

        card.innerHTML = `
          <div class="card-head">
            <div class="meta-group">
              <strong>#${visibleIdx + 1}</strong>
              <span>${escapeHtml(formatTime(clip.timestamp_utc))}</span>
              ${durBadge}
              ${styleBadge}
              ${qBadge}
              <span class="clip-id">${escapeHtml(clip.clip_id)}</span>
            </div>
            <div class="actions">
              <button type="button" data-action="review"></button>
              <button type="button" data-action="exclude" class="danger-btn"></button>
              <button type="button" data-action="reset">Reset</button>
            </div>
          </div>
          <div class="audio-row">
            <audio controls preload="metadata" src="${escapeHtml(clip.audio_url)}"></audio>
            <div class="speed-group">
              <button type="button" data-speed="0.75">0.75×</button>
              <button type="button" data-speed="1" class="active">1×</button>
              <button type="button" data-speed="1.25">1.25×</button>
              <button type="button" data-action="replay">Replay</button>
            </div>
          </div>
          <div class="raw-box"><strong>Whisper raw:</strong><span>${escapeHtml(clip.raw_text || "(empty)")}</span></div>
          <div class="chips-header">
            <span>Click words to toggle <code>*emphasis*</code> (amber bar = current model score)</span>
            <div class="actions">
              <button type="button" data-action="clear-emph">Clear all *</button>
              <button type="button" data-action="toggle-q">Toggle ?</button>
              <button type="button" data-action="use-raw">Use raw Whisper</button>
            </div>
          </div>
          <div class="chips"></div>
          <textarea class="edit-text" aria-label="Edited labeled transcript"></textarea>
          <div class="preview"></div>
          <div class="note-row">
            <input type="text" class="note-input" placeholder="Optional note (e.g. cleanup phrasing habit or custom spelling)…">
          </div>
        `;

        const audioEl = card.querySelector("audio");
        audioEl.addEventListener("play", () => {
          document.querySelectorAll("audio").forEach((other) => {
            if (other !== audioEl && !other.paused) other.pause();
          });
          setFocus(clip.clip_id, false);
        });
        const textarea = card.querySelector("textarea.edit-text");
        const noteInput = card.querySelector("input.note-input");
        textarea.value = st.text;
        noteInput.value = st.note;

        textarea.addEventListener("input", () => {
          const nextSt = updateClipState(clip, { text: textarea.value });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        noteInput.addEventListener("input", () => {
          updateClipState(clip, { note: noteInput.value });
          renderStats();
        });

        card.querySelectorAll("[data-speed]").forEach((btn) => {
          btn.addEventListener("click", () => {
            audioEl.playbackRate = Number(btn.dataset.speed);
            card.querySelectorAll("[data-speed]").forEach((b) => b.classList.remove("active"));
            btn.classList.add("active");
          });
        });

        card.querySelector('[data-action="replay"]').addEventListener("click", () => {
          audioEl.currentTime = 0;
          audioEl.play().catch(() => {});
        });
        card.querySelector('[data-action="clear-emph"]').addEventListener("click", () => {
          const cleaned = stripEmphasis(clipState(clip).text);
          textarea.value = cleaned;
          const nextSt = updateClipState(clip, { text: cleaned });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        card.querySelector('[data-action="toggle-q"]').addEventListener("click", () => {
          let t = clipState(clip).text.trimEnd();
          if (t.endsWith("?")) {
            t = t.slice(0, -1) + ".";
          } else {
            t = t.replace(/[.!]+$/, "") + "?";
          }
          textarea.value = t;
          const nextSt = updateClipState(clip, { text: t });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        card.querySelector('[data-action="use-raw"]').addEventListener("click", () => {
          const raw = clip.raw_text || clip.text;
          textarea.value = raw;
          const nextSt = updateClipState(clip, { text: raw });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        card.querySelector('[data-action="review"]').addEventListener("click", () => {
          const cur = clipState(clip);
          const nextSt = updateClipState(clip, { reviewed: !cur.reviewed });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
          if (currentFilter === "unreviewed" && nextSt.reviewed) renderClips();
        });
        card.querySelector('[data-action="exclude"]').addEventListener("click", () => {
          const cur = clipState(clip);
          const nextSt = updateClipState(clip, { excluded: !cur.excluded });
          updateCardVisuals(card, clip, nextSt);
          renderStats();
        });
        card.querySelector('[data-action="reset"]').addEventListener("click", () => {
          delete state[clip.clip_id];
          saveState();
          const resetSt = clipState(clip);
          textarea.value = resetSt.text;
          noteInput.value = resetSt.note;
          updateCardVisuals(card, clip, resetSt);
          renderStats();
        });

        updateCardVisuals(card, clip, st);
        container.appendChild(card);
      });
    }

    function buildMarkdownSheet() {
      const lines = [
        "# Dictation Prosody Labeling Sheet",
        "",
        "Edit only the text after `[clip_id]` to keep/add `*word*` on genuinely emphasized",
        "words and `?` on rising questions. Delete a line to exclude that clip.",
        "",
      ];
      for (const clip of [...clips].reverse()) {
        const st = clipState(clip);
        if (st.excluded) continue;
        const singleLine = st.text.replace(/\\s+/g, " ").trim();
        if (!singleLine) continue;
        lines.push(`- [${clip.clip_id}] ${singleLine}`);
      }
      return lines.join("\\n") + "\\n";
    }

    function buildJsonExport() {
      return JSON.stringify(
        {
          exported_at_utc: new Date().toISOString(),
          clip_count: clips.length,
          items: [...clips].reverse().map((clip) => {
            const st = clipState(clip);
            const labeled = st.text;
            return {
              clip_id: clip.clip_id,
              timestamp_utc: clip.timestamp_utc,
              duration_s: clip.duration_s,
              style: clip.style,
              app_name: clip.app_name,
              raw_text: clip.raw_text,
              original_text: clip.text,
              labeled_text: labeled,
              plain_text: stripEmphasis(labeled),
              stressed_words: extractStressedWords(labeled),
              is_question: labeled.trimEnd().endsWith("?"),
              reviewed: st.reviewed,
              excluded: st.excluded,
              note: st.note,
            };
          }),
        },
        null,
        2
      ) + "\\n";
    }

    function downloadFile(filename, content, mime) {
      const blob = new Blob([content], { type: mime });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    }

    document.getElementById("copyMdBtn").addEventListener("click", async () => {
      const md = buildMarkdownSheet();
      try {
        await navigator.clipboard.writeText(md);
        showToast("Copied Markdown labeling sheet to clipboard");
      } catch {
        downloadFile("dictation-labels.md", md, "text/markdown");
        showToast("Clipboard blocked; downloaded dictation-labels.md");
      }
    });

    document.getElementById("downloadMdBtn").addEventListener("click", () => {
      const stamp = new Date().toISOString().slice(0, 10);
      downloadFile(`dictation-labels-${stamp}.md`, buildMarkdownSheet(), "text/markdown");
      showToast("Downloaded Markdown labeling sheet");
    });

    document.getElementById("downloadJsonBtn").addEventListener("click", () => {
      const stamp = new Date().toISOString().slice(0, 10);
      downloadFile(`dictation-labels-${stamp}.json`, buildJsonExport(), "application/json");
      showToast("Downloaded full JSON export");
    });

    document.getElementById("importJsonInput").addEventListener("change", async (ev) => {
      const file = ev.target.files && ev.target.files[0];
      if (!file) return;
      try {
        const parsed = JSON.parse(await file.text());
        const items = Array.isArray(parsed.items) ? parsed.items : [];
        let imported = 0;
        for (const item of items) {
          if (
            !item ||
            typeof item.clip_id !== "string" ||
            !CLIP_ID_RE.test(item.clip_id)
          ) {
            continue;
          }
          state[item.clip_id] = {
            text: typeof item.labeled_text === "string" ? item.labeled_text : "",
            reviewed: Boolean(item.reviewed),
            excluded: Boolean(item.excluded),
            note: typeof item.note === "string" ? item.note : "",
          };
          imported++;
        }
        saveState();
        renderStats();
        renderClips();
        showToast(`Imported ${imported} clip labels`);
      } catch {
        showToast("Invalid JSON file");
      } finally {
        ev.target.value = "";
      }
    });

    document.getElementById("resetAllBtn").addEventListener("click", () => {
      if (!confirm("Clear all locally saved edits and review marks?")) return;
      state = Object.create(null);
      saveState();
      renderStats();
      renderClips();
      showToast("Reset all local edits");
    });

    document.getElementById("filterBar").addEventListener("click", (ev) => {
      const btn = ev.target.closest("button[data-filter]");
      if (!btn) return;
      currentFilter = btn.dataset.filter;
      document.querySelectorAll("#filterBar button").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      renderClips();
    });

    document.getElementById("searchInput").addEventListener("input", (ev) => {
      searchQuery = ev.target.value.trim().toLowerCase();
      renderClips();
    });

    document.addEventListener("keydown", (ev) => {
      const tag = (document.activeElement && document.activeElement.tagName) || "";
      if (tag === "INPUT" || tag === "TEXTAREA" || ev.metaKey || ev.ctrlKey || ev.altKey) {
        return;
      }
      const cards = [...document.querySelectorAll(".card")];
      if (!cards.length) return;
      let idx = cards.findIndex((c) => c.dataset.clipId === focusedClipId);
      if (idx < 0) idx = 0;
      const card = cards[idx];
      const audio = card.querySelector("audio");

      if (ev.code === "Space") {
        ev.preventDefault();
        if (audio.paused) audio.play().catch(() => {});
        else audio.pause();
      } else if (ev.key === "r" || ev.key === "R") {
        ev.preventDefault();
        audio.currentTime = 0;
        audio.play().catch(() => {});
      } else if (ev.key === "j" || ev.key === "J" || ev.key === "ArrowDown") {
        ev.preventDefault();
        const next = cards[Math.min(cards.length - 1, idx + 1)];
        setFocus(next.dataset.clipId, true);
      } else if (ev.key === "k" || ev.key === "K" || ev.key === "ArrowUp") {
        ev.preventDefault();
        const prev = cards[Math.max(0, idx - 1)];
        setFocus(prev.dataset.clipId, true);
      } else if (ev.key === "m" || ev.key === "M") {
        ev.preventDefault();
        card.querySelector('[data-action="review"]').click();
        const next = cards[Math.min(cards.length - 1, idx + 1)];
        if (next && next !== card) setFocus(next.dataset.clipId, true);
      } else if (ev.key === "x" || ev.key === "X") {
        ev.preventDefault();
        card.querySelector('[data-action="exclude"]').click();
      }
    });

    async function init() {
      try {
        const res = await fetch("clips.json", { cache: "no-store" });
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const payload = await res.json();
        clips = Array.isArray(payload.clips) ? payload.clips : [];
        renderStats();
        renderClips();
      } catch (err) {
        document.getElementById("stats").textContent = "Failed to load clips.json";
        document.getElementById("clipList").innerHTML =
          `<div class="empty">Could not load clips.json (${escapeHtml(String(err))}).</div>`;
      }
    }

    init();
  </script>
</body>
</html>
"""


def _ensure_safe_dir(path: Path) -> None:
    for candidate in (path, *path.parents):
        if candidate.is_symlink():
            raise ValueError(f"Refusing to traverse symlink directory: {candidate}")
    path.mkdir(parents=True, exist_ok=True)
    for candidate in (path, *path.parents):
        if candidate.is_symlink():
            raise ValueError(f"Refusing to traverse symlink directory: {candidate}")
    if not path.is_dir():
        raise ValueError(f"Output path is not a regular directory: {path}")


def _write_bytes_nofollow(path: Path, data: bytes) -> None:
    if path.is_symlink():
        raise ValueError(f"Refusing to write through symlink: {path}")
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags, 0o600)
    with os.fdopen(fd, "wb") as handle:
        handle.write(data)


def _copy_file_nofollow(src: Path, dst: Path) -> None:
    if src.is_symlink():
        raise ValueError(f"Refusing to read through symlink: {src}")
    read_flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    src_fd = os.open(src, read_flags)
    with os.fdopen(src_fd, "rb") as handle:
        data = handle.read()
    _write_bytes_nofollow(dst, data)


def build_labeler_site(harvest_dir: Path, output_dir: Path) -> int:
    """Write a self-contained static labeling site + copied WAV audio into output_dir."""
    clips = collect_harvest_clips(harvest_dir)
    _ensure_safe_dir(output_dir)
    audio_dir = output_dir / "audio"
    _ensure_safe_dir(audio_dir)
    for clip in clips:
        src = harvest_dir / f"{clip['clip_id']}.wav"
        dst = audio_dir / f"{clip['clip_id']}.wav"
        _copy_file_nofollow(src, dst)
    payload = {
        "generated_at_utc": datetime.now(UTC).isoformat(),
        "clip_count": len(clips),
        "clips": clips,
    }
    _write_bytes_nofollow(
        output_dir / "clips.json",
        (json.dumps(payload, indent=2, ensure_ascii=False) + "\n").encode("utf-8"),
    )
    _write_bytes_nofollow(
        output_dir / "index.html",
        render_index_html().encode("utf-8"),
    )
    return len(clips)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    bld = sub.add_parser(
        "build", help="Build static web labeling site from harvest dir"
    )
    bld.add_argument("harvest_dir", type=Path)
    bld.add_argument("output_dir", type=Path)

    args = parser.parse_args()
    if args.cmd == "build":
        count = build_labeler_site(args.harvest_dir, args.output_dir)
        print(f"Built labeling site for {count} clips at {args.output_dir}")


if __name__ == "__main__":
    main()
