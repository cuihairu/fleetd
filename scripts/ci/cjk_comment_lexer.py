#!/usr/bin/env python3
"""Comment-span lexers for the i18n gate and the comment-only verifier.

The scanner yields every comment span of a source file (line and block
comments, Python comments) while skipping string and char literals, so text
inside literals is never mistaken for a comment. Rust raw strings, byte
strings, char literals and lifetimes are handled; shell and Python are
lexed with their respective `#` rule and string forms.

Shared definitions:
- has_cjk: CJK unified ideographs + ext A + compat ideographs
- ALLOW_MARK ("i18n-allow"): a comment carrying it is exempt (reviewed by hand)
"""
from __future__ import annotations

import re

_CJK_RE = re.compile("[㐀-䶿一-鿿豈-﫿]")
ALLOW_MARK = "i18n-allow"

# Rust: raw string prefix r, br, r#"..."# (1..=n hashes); identifiers never
# end right before the quote, so `r"` after an identifier char is not a string.
_RAW_START = re.compile(r'(?:b?r)(#*)"')
_CHAR = re.compile(r"'(?:\\u\{[0-9a-fA-F]{1,6}\}|\\.|[^\\'])'")


def has_cjk(text: str) -> bool:
    return bool(_CJK_RE.search(text))


def line_of_offset(src: str, off: int) -> int:
    return src.count("\n", 0, off) + 1


def _skip_quoted(src: str, i: int, quote: str) -> int:
    """i sits on the opening quote; return the index just past the closer."""
    j = i + 1
    n = len(src)
    while j < n:
        c = src[j]
        if c == "\\":
            j += 2
            continue
        if c == quote:
            return j + 1
        j += 1
    return n


def _ident_char(c: str) -> bool:
    return c.isalnum() or c == "_"


def _rust_spans(src: str) -> list[tuple[int, int, str]]:
    spans: list[tuple[int, int, str]] = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c == "/" and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j == -1 else j
            spans.append((i, j, "comment"))
            i = j
        elif c == "/" and src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            spans.append((i, j, "comment"))
            i = j
        elif c in "br" and (i == 0 or not _ident_char(src[i - 1])):
            m = _RAW_START.match(src, i)
            if m:
                closer = '"' + m.group(1)
                j = src.find(closer, m.end())
                j = n if j == -1 else j + len(closer)
                i = j
            elif src.startswith('b"', i):
                i = _skip_quoted(src, i + 1, '"')
            elif src.startswith("b'", i):
                m2 = _CHAR.match(src, i + 1)
                i = m2.end() if m2 else i + 2
            else:
                i += 1
        elif c == '"':
            i = _skip_quoted(src, i, '"')
        elif c == "'":
            m = _CHAR.match(src, i)
            if m:
                i = m.end()  # char literal
            else:
                i += 1  # lifetime ('a, 'static) — not a literal
        else:
            i += 1
    return spans


def _py_spans(src: str) -> list[tuple[int, int, str]]:
    spans: list[tuple[int, int, str]] = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c == "#":
            j = src.find("\n", i)
            j = n if j == -1 else j
            spans.append((i, j, "comment"))
            i = j
        elif src.startswith('"""', i) or src.startswith("'''", i):
            q = src[i : i + 3]
            j = src.find(q, i + 3)
            j = n if j == -1 else j + 3
            spans.append((i, j, "docstring"))
            i = j
        elif c in "\"'":
            i = _skip_quoted(src, i, c)
        else:
            i += 1
    return spans


def _sh_spans(src: str) -> list[tuple[int, int, str]]:
    spans: list[tuple[int, int, str]] = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c == "#" and (i == 0 or src[i - 1] in " \t\n;&|("):
            j = src.find("\n", i)
            j = n if j == -1 else j
            spans.append((i, j, "comment"))
            i = j
        elif c in "\"'":
            i = _skip_quoted(src, i, c)
        else:
            i += 1
    return spans


_LEXERS = {"rs": _rust_spans, "py": _py_spans, "sh": _sh_spans}


def comment_spans(path: str, src: str) -> list[tuple[int, int, str]]:
    """Comment/docstring spans of `src`; unknown extensions yield none."""
    ext = path.rsplit(".", 1)[-1].lower() if "." in path else ""
    lexer = _LEXERS.get(ext)
    return lexer(src) if lexer else []


def cjk_comment_spans(path: str, src: str) -> list[tuple[int, int, str]]:
    return [
        (s, e, k)
        for s, e, k in comment_spans(path, src)
        if has_cjk(src[s:e]) and ALLOW_MARK not in src[s:e]
    ]
