"""Export harvested dictation clips to a Markdown labeling sheet and parse edits back."""

from __future__ import annotations

import argparse
import json
import os
import re
from pathlib import Path

_CLIP_ID_RE = re.compile(r"^[A-Za-z0-9_-]+$")
_SHEET_LINE_RE = re.compile(r"^- \[([A-Za-z0-9_-]+)\]\s+(.*)$")
_EMPH_SPAN_RE = re.compile(r"\*{1,2}([^*\n]+?)\*{1,2}")


def _write_private_text(path: Path, text: str) -> None:
    if path.is_symlink():
        raise ValueError(f"Refusing to write through symlink: {path}")
    parent = path.parent
    if parent.is_symlink():
        raise ValueError(f"Refusing to write inside symlinked directory: {parent}")
    parent.mkdir(parents=True, exist_ok=True)
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags, 0o600)
    with os.fdopen(fd, "wb") as handle:
        handle.write(text.encode("utf-8"))


def extract_emphasis_labels(labeled_text: str) -> tuple[list[str], bool]:
    """Extract emphasized words (preserving order) and trailing question flag."""
    stressed: list[str] = []
    for match in _EMPH_SPAN_RE.finditer(labeled_text):
        for token in match.group(1).split():
            cleaned = token.strip("*`.,!?;:\"'")
            if cleaned:
                stressed.append(cleaned)
    is_question = labeled_text.rstrip().endswith("?")
    return stressed, is_question


def export_labeling_sheet(harvest_dir: Path, sheet_path: Path) -> int:
    """Write a concise Markdown sheet of captured dictations for manual `*emphasis*` edits."""
    if harvest_dir.is_symlink():
        raise ValueError(f"Refusing to read symlinked harvest directory: {harvest_dir}")
    lines = [
        "# Dictation Prosody Labeling Sheet",
        "",
        "Edit only the text after `[clip_id]` to keep/add `*word*` on genuinely emphasized",
        "words and `?` on rising questions. Delete a line to exclude that clip.",
        "",
    ]
    count = 0
    for meta_path in sorted(harvest_dir.glob("*.json")):
        clip_id = meta_path.stem
        if not _CLIP_ID_RE.fullmatch(clip_id):
            continue
        wav_path = harvest_dir / f"{clip_id}.wav"
        if not wav_path.is_file() or wav_path.is_symlink() or meta_path.is_symlink():
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        text = " ".join(str(meta.get("text") or meta.get("raw_text") or "").split())
        if not text:
            continue
        lines.append(f"- [{clip_id}] {text}")
        count += 1
    _write_private_text(sheet_path, "\n".join(lines) + "\n")
    return count


def parse_labeling_sheet(
    sheet_path: Path, harvest_dir: Path, manifest_path: Path
) -> int:
    """Convert an edited Markdown sheet + harvest dir into a JSONL training manifest."""
    if sheet_path.is_symlink() or harvest_dir.is_symlink():
        raise ValueError("Refusing to read through symlinked sheet or harvest path")
    records: list[str] = []
    for raw_line in sheet_path.read_text(encoding="utf-8").splitlines():
        match = _SHEET_LINE_RE.match(raw_line.strip())
        if match is None:
            continue
        clip_id, labeled_text = match.group(1), match.group(2).strip()
        if not _CLIP_ID_RE.fullmatch(clip_id):
            continue
        wav_path = harvest_dir / f"{clip_id}.wav"
        meta_path = harvest_dir / f"{clip_id}.json"
        if (
            not wav_path.is_file()
            or not meta_path.is_file()
            or wav_path.is_symlink()
            or meta_path.is_symlink()
            or not labeled_text
        ):
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        stressed, is_question = extract_emphasis_labels(labeled_text)
        record = {
            "clip_id": clip_id,
            "audio_path": str(wav_path),
            "raw_text": meta.get("raw_text", ""),
            "labeled_text": labeled_text,
            "stressed_words": stressed,
            "is_question": is_question,
            "style": meta.get("style"),
            "app_name": meta.get("app_name"),
        }
        records.append(json.dumps(record, ensure_ascii=False))
    _write_private_text(
        manifest_path, ("\n".join(records) + "\n") if records else ""
    )
    return len(records)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    exp = sub.add_parser("export", help="Export harvest directory to a Markdown sheet")
    exp.add_argument("harvest_dir", type=Path)
    exp.add_argument("sheet_path", type=Path)

    prs = sub.add_parser(
        "parse", help="Parse edited Markdown sheet into JSONL manifest"
    )
    prs.add_argument("sheet_path", type=Path)
    prs.add_argument("harvest_dir", type=Path)
    prs.add_argument("manifest_path", type=Path)

    args = parser.parse_args()
    if args.cmd == "export":
        n = export_labeling_sheet(args.harvest_dir, args.sheet_path)
        print(f"Exported {n} clips to {args.sheet_path}")
    else:
        n = parse_labeling_sheet(args.sheet_path, args.harvest_dir, args.manifest_path)
        print(f"Wrote {n} labeled clips to {args.manifest_path}")


if __name__ == "__main__":
    main()
