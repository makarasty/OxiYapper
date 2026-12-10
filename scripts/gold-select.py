"""Picks the record ids of the quality-reference set (R7.5) from a History folder, read only.

Usage: python -I scripts/gold-select.py <History dir> <out ids.txt>

Rule (docs/research/bench-2026-12-10-quality.md): the method of the 2026-11-30 bench, records
with status done, a text and a wav, newest first per length band (upper end excluded): 2-5 s: 17,
5-15 s: 17, 15-60 s: 16; then, to give the reference English terms to be scored on, more records of
2-60 s newest first that hold at least two words with a Latin letter in their stored text, until the
whole set holds LATIN_TARGET such words. The stored text only steers the choice of records; the
scored reference comes from the engines. Prints counts only, never a word of a recording.
"""

import json
import re
import sys
from pathlib import Path

BANDS = [(2, 5, 17), (5, 15, 17), (15, 60, 16)]
LATIN_TARGET = 130
EXTRA_MAX = 45
LATIN = re.compile(r"[A-Za-z]")
DAY = re.compile(r"\d{4}-\d{2}-\d{2}")


def records(root: Path):
    """Newest-first (id, duration ms, stored text) of finished records, as bench.rs reads them."""
    for day in sorted((d for d in root.iterdir() if d.is_dir() and DAY.fullmatch(d.name)), reverse=True):
        for meta in sorted(day.glob("*.json"), reverse=True):
            txt, wav = meta.with_suffix(".txt"), meta.with_suffix(".wav")
            try:
                m = json.loads(meta.read_text("utf-8"))
                text = txt.read_text("utf-8")
            except (OSError, ValueError):
                continue
            # A json without a length is skipped, as bench.rs skips a meta it cannot read.
            ms = m.get("duration_ms")
            if m.get("status") == "done" and isinstance(ms, int) and text.strip() and wav.is_file():
                yield f"{day.name}/{meta.stem}", ms, text


def latin_words(text: str) -> int:
    return sum(1 for w in text.split() if LATIN.search(w))


def main(root: Path, out: Path) -> None:
    allrec = list(records(root))
    chosen: dict[str, str] = {}
    for lo, hi, limit in BANDS:
        n = 0
        for rid, ms, text in allrec:
            if n >= limit:
                break
            if lo * 1000 <= ms < hi * 1000 and rid not in chosen:
                chosen[rid] = text
                n += 1
    base = len(chosen)
    total = sum(latin_words(t) for t in chosen.values())
    extra = 0
    for rid, ms, text in allrec:
        if total >= LATIN_TARGET or extra >= EXTRA_MAX:
            break
        if rid not in chosen and 2000 <= ms < 60000 and latin_words(text) >= 2:
            chosen[rid] = text
            total += latin_words(text)
            extra += 1
    out.write_text("".join(f"{rid}\n" for rid in chosen), "utf-8")
    print(f"band records {base}, latin-word extras {extra}, ids {len(chosen)}, "
          f"stored latin words {total}, wrote {out}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(Path(sys.argv[1]), Path(sys.argv[2]))
