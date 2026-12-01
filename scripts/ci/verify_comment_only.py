#!/usr/bin/env python3
"""Comment-only verifier: prove that edits touched only comments, never code
or string literals.

For every changed Rust/Python/shell source file, masks comment spans in both
the base and the new version, strips ALL whitespace, and compares the
remaining byte streams. Identical streams prove the diff was confined to
comment text; string literals are compared verbatim — they must not change.

Usage:
  scripts/ci/verify_comment_only.py [<rev>...]        base rev(s) vs worktree
  scripts/ci/verify_comment_only.py --staged [<rev>]  base rev vs index (what
                                                     the next commit holds)
                                                     — use when the worktree
                                                     carries other seats' edits
Exit 0 = every changed file is comment-only. Exit 1 = print first offense.
"""
from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cjk_comment_lexer import comment_spans  # noqa: E402

EXTS = (".rs", ".py", ".sh")
_WS = re.compile(r"\s+")


def mask(path: str, src: str) -> bytes:
    """Source with every comment span removed and whitespace collapsed."""
    out, pos = [], 0
    for start, end, _kind in comment_spans(path, src):
        out.append(src[pos:start])
        pos = end
    out.append(src[pos:])
    return _WS.sub("", "".join(out)).encode("utf-8")


def _git(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["git", *args], capture_output=True, text=True)


def changed_files(rev: str, staged: bool) -> list[str]:
    what = ["--cached"] if staged else []
    names = _git("diff", *what, "--name-only", rev).stdout.splitlines()
    return [p for p in names if p and p.endswith(EXTS) and Path(p).exists()]


def new_content(path: str, staged: bool) -> str:
    if not staged:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    return _git("show", f":{path}").stdout


def main() -> int:
    args = sys.argv[1:]
    staged = "--staged" in args
    args = [a for a in args if a != "--staged"]
    revs = args or ["HEAD"]
    bad = 0
    checked = 0
    added = 0
    for rev in revs:
        for path in changed_files(rev, staged):
            head = _git("show", f"{rev}:{path}")
            if head.returncode != 0:
                added += 1  # new file — code by definition, not a candidate
                continue
            work = new_content(path, staged)
            before = mask(path, head.stdout)
            after = mask(path, work)
            checked += 1
            if before != after:
                bad += 1
                # Locate the first differing byte for the report.
                i = next(
                    (k for k, (a, b) in enumerate(zip(before, after)) if a != b),
                    min(len(before), len(after)),
                )
                print(f"NOT comment-only: {path} (vs {rev}) at masked offset {i}:")
                print(f"  before: {before[max(0, i - 40) : i + 40]!r}")
                print(f"  after:  {after[max(0, i - 40) : i + 40]!r}")
    where = "index" if staged else "worktree"
    if bad:
        print(
            f"comment-only check: FAILED ({bad} of {checked} changed source "
            f"file(s) in {where} differ outside comments)"
        )
        return 1
    note = f", {added} added file(s) skipped" if added else ""
    print(
        f"comment-only check: OK ({checked} changed source file(s) in {where} "
        f"vs {', '.join(revs)}{note})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
