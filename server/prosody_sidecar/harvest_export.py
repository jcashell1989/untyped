"""Export harvested dictation clips to a Markdown labeling sheet and parse edits back."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

_SHEET_LINE_RE = re.compile(r"^- \[([A-Za-z0-9_-]+)\]\s+(.*)$")
_EMPH_SPAN_RE = re.compile(r"\*{1,2}([^*\n]+?)\*{1,2}")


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
        if not (harvest_dir / f"{clip_id}.wav").exists():
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        text = " ".join(str(meta.get("text") or meta.get("raw_text") or "").split())
        if not text:
            continue
        lines.append(f"- [{clip_id}] {text}")
        count += 1
    sheet_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return count


def parse_labeling_sheet(
    sheet_path: Path, harvest_dir: Path, manifest_path: Path
) -> int:
    """Convert an edited Markdown sheet + harvest dir into a JSONL training manifest."""
    records: list[str] = []
    for raw_line in sheet_path.read_text(encoding="utf-8").splitlines():
        match = _SHEET_LINE_RE.match(raw_line.strip())
        if match is None:
            continue
        clip_id, labeled_text = match.group(1), match.group(2).strip()
        wav_path = harvest_dir / f"{clip_id}.wav"
        meta_path = harvest_dir / f"{clip_id}.json"
        if not wav_path.exists() or not meta_path.exists() or not labeled_text:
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
    manifest_path.write_text(
        ("\n".join(records) + "\n") if records else "", encoding="utf-8"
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
