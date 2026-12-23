"""Build the transparent LinqR SVGs from NTR Regular with fontTools."""
import argparse
from hashlib import sha256
from math import ceil, sqrt
from pathlib import Path

from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

HERE = Path(__file__).resolve().parent
NTR_SHA256 = "ffef161b4662c0eaf8b913373d3b3a3aea0f3ecabd57068100807822d622b70d"
CYAN = "#00B4FF"

# One grid unit is 668 drawing units. One NTR unit is 13 drawing units.
# A 576-unit capital and a 75-unit stem become exactly 12 and 2.25 grid units.
UNIT = 668
SCALE = 13
WEIGHT = 12 * UNIT - 576 * SCALE
STEM = 75 * SCALE + WEIGHT
GAPS = (STEM, UNIT, UNIT * 5 // 4, UNIT * 5 // 4, UNIT * 9 / 8)


def symbol(ink):
    # The ring meets x=4 and y=14, each five units from the common center.
    outer = sqrt(9**2 - 5**2)
    inner = sqrt(6**2 - 5**2)
    return (
        f'  <path fill="{CYAN}" d="M0 0H3V9A6 6 0 0 0 9 15H18V18H9A9 9 0 0 1 0 9Z"/>\n'
        f'  <path fill="{ink}" d="M4 {9-outer:.12f}A9 9 0 0 1 {9+outer:.12f} 14'
        f'H{9+inner:.12f}A6 6 0 1 0 4 {9-inner:.12f}Z"/>'
    )


def lettering(font):
    glyphs = font.getGlyphSet()
    cmap = font.getBestCmap()
    paths = []
    right = 18 * UNIT
    baseline = 15 * UNIT - WEIGHT // 2
    max_y = 0
    for char, gap in zip("LinqR", GAPS):
        glyph = glyphs[cmap[ord(char)]]
        bounds = BoundsPen(glyphs)
        glyph.draw(bounds)
        left, bottom, max_x, top = bounds.bounds
        x = right + gap + WEIGHT // 2 - left * SCALE
        y = baseline
        if char in "LR":
            # L and R have equal ink heights but different overshoots.
            y += bottom * SCALE
            assert (top - bottom) * SCALE + WEIGHT == 12 * UNIT
        max_y = max(max_y, y - bottom * SCALE + WEIGHT // 2)
        pen = SVGPathPen(glyphs, ntos=lambda v: f"{v:.12g}")
        glyph.draw(TransformPen(pen, (SCALE, 0, 0, -SCALE, x, y)))
        paths.append(f'    <path d="{pen.getCommands()}"/>')
        right = x + max_x * SCALE + WEIGHT // 2
    return paths, ceil(right), ceil(max_y)


def write_svg(name, width, height, body, title="LinqR"):
    svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" '
        f'role="img" aria-label="{title}">\n'
        f'  <title>{title}</title>\n'
        f'{body}\n</svg>\n'
    )
    (HERE / name).write_text(svg, encoding="utf-8", newline="\n")


def construction(body):
    # 16 px per grid unit. The two blue guides are tangent to the inner circle.
    return f"""  <defs>
    <pattern id="grid" patternUnits="userSpaceOnUse" width="16" height="16">
      <path d="M16 0H0V16" stroke="#D2DBE3" stroke-width="1" fill="none"/>
    </pattern>
  </defs>
  <rect width="1200" height="448" fill="#FFFFFF"/>
  <g transform="translate(96 80)">
    <rect width="288" height="288" fill="url(#grid)"/>
    <g transform="scale({16 / UNIT})">
{body}
    </g>
    <g fill="none" stroke="#63778A" stroke-width="1">
      <circle cx="144" cy="144" r="144"/>
      <circle cx="144" cy="144" r="96"/>
      <path d="M138 144h12M144 138v12M0 0v-40M288 0v-40M0 -30H288"/>
      <path d="M288 288v36M324 254v70M288 313h36"/>
      <path d="M64 -8V128M160 224h136" stroke-dasharray="4 4"/>
    </g>
    <path d="M-20 48H1040M-20 240H1040M1028 48V240" fill="none" stroke="#007FB8" stroke-width="1.5"/>
    <g font-family="sans-serif" font-size="18" text-anchor="middle">
      <text x="144" y="-42" fill="#374D60">18</text>
      <text x="306" y="340" fill="#374D60">2.25</text>
      <text x="1054" y="150" fill="#007FB8">12</text>
    </g>
  </g>"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("font", type=Path, help="Path to NTR-Regular.ttf")
    args = parser.parse_args()
    if sha256(args.font.read_bytes()).hexdigest() != NTR_SHA256:
        parser.error("Expected NTR Regular 1.0.5. See README.md for the font fingerprint.")
    with TTFont(args.font) as font:
        paths, width, height = lettering(font)
    for theme, ink in (("light", "#000000"), ("dark", "#FFFFFF")):
        mark = symbol(ink)
        write_svg(f"linqr-mark-{theme}.svg", 18, 18, mark)
        body = "\n".join([
            f'  <g transform="scale({UNIT})">',
            *("  " + line for line in mark.splitlines()),
            "  </g>",
            f'  <g fill="{ink}" stroke="{ink}" stroke-width="{WEIGHT}" stroke-linejoin="round">',
            *paths,
            "  </g>",
        ])
        write_svg(f"linqr-{theme}.svg", width, height, body)
        if theme == "light":
            write_svg("construction.svg", 1200, 448, construction(body), "LinqR logo construction")


if __name__ == "__main__":
    main()
