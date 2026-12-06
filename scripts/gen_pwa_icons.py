#!/usr/bin/env python3
"""FLEET-MOBILE-001 phase 2: render the board's PWA icons.

One source of truth: the pulse glyph already shipped as the inline favicon
(dashboard/index.html) — the same viewBox re-rendered at PWA sizes, so the
home-screen icon, the tab glyph and the tray gear stay one brand. Icons land
in crates/scheduler/src/assets/pwa/ where pwa.rs include_bytes!-es them.
Requires rsvg-convert (same dependency assets/tray/gen_frames.py has).
"""
import hashlib
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "crates/scheduler/src/assets/pwa"
SIZES = {"icon-192.png": 192, "icon-512.png": 512, "apple-touch-icon.png": 180}

# The favicon's exact glyph, unchanged: dark panel, blue pulse.
SVG = (
    "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'>"
    "<rect width='16' height='16' rx='3' fill='#161b22'/>"
    "<path d='M3 8h2l2-3 2 6 2-3h2' stroke='#4c8dff' fill='none' stroke-width='1.5'/>"
    "</svg>"
)


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    tmp = OUT / "_glyph.svg"
    tmp.write_text(SVG, encoding="utf-8")
    try:
        for name, size in SIZES.items():
            png = OUT / name
            subprocess.run(
                ["rsvg-convert", "-w", str(size), "-h", str(size), "-o", str(png), str(tmp)],
                check=True,
            )
            digest = hashlib.sha256(png.read_bytes()).hexdigest()
            print(f"{name} {size}x{size} {png.stat().st_size}B sha256={digest[:16]}...")
    finally:
        tmp.unlink()


if __name__ == "__main__":
    main()
