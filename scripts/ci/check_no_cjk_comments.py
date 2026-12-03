#!/usr/bin/env python3
"""Anti-regression gate: no Chinese (CJK) text in Rust/Python/shell comments.

Scans tracked source files; text inside string literals is NOT flagged —
Chinese user-facing copy (seat briefs, tray menu, logs, UI) is allowed by
design; comments must be English.

A comment containing `i18n-allow` is exempt (rare, reviewed by hand).
Exit code 1 when any CJK comment text is found.

Usage: scripts/ci/check_no_cjk_comments.py [--count-only]
"""
from __future__ import annotations

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cjk_comment_lexer import cjk_comment_spans, line_of_offset  # noqa: E402

# The report prints the offending CJK text; on Windows the console codec is
# cp1252 and printing it raises UnicodeEncodeError, turning a clean gate
# failure into a traceback. Never let encoding mask the real verdict.
for _stream in (sys.stdout, sys.stderr):
    _stream.reconfigure(encoding="utf-8", errors="replace")

EXTS = ("*.rs", "*.py", "*.sh")


def main() -> int:
    count_only = "--count-only" in sys.argv[1:]
    out = subprocess.run(
        ["git", "ls-files", *EXTS], capture_output=True, text=True, check=True
    )
    files = [p for p in out.stdout.splitlines() if p]
    total = 0
    per_file: dict[str, int] = {}
    for path in files:
        try:
            src = Path(path).read_text(encoding="utf-8", errors="replace")
        except OSError as e:
            print(f"error: cannot read {path}: {e}", file=sys.stderr)
            total += 1
            continue
        for start, _end, kind in cjk_comment_spans(path, src):
            total += 1
            per_file[path] = per_file.get(path, 0) + 1
            if not count_only:
                text = src[start:].split("\n", 1)[0]
                print(f"{path}:{line_of_offset(src, start)}: CJK in {kind}: {text.strip()[:120]}")
    if total:
        if count_only:
            for path, n in sorted(per_file.items(), key=lambda kv: -kv[1]):
                print(f"{n:4d} {path}")
        print(f"\ni18n gate: {total} CJK comment occurrence(s) in {len(per_file)} file(s) — comments must be English.")
        return 1
    print("i18n gate: OK (no CJK in comments)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
