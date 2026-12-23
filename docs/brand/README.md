# LinqR logo

The inner circle sets the cap height: its top and bottom tangents meet the painted edges of the NTR capitals L and R, while the dot of the i and the tail of the q stay in their natural positions.

![The 18-unit mark has a 12-unit inner diameter. The gap to the wordmark is 2.25 units.](construction.svg)

| Background | Full logo | Symbol |
| --- | --- | --- |
| Light | [Cyan and black](linqr-light.svg) | [Cyan and black](linqr-mark-light.svg) |
| Dark | [Cyan and white](linqr-dark.svg) | [Cyan and white](linqr-mark-dark.svg) |

All four SVGs have transparent backgrounds, use paths instead of text elements (requiring no installed fonts), and keep `#00B4FF` for the cyan accent with `#000000` on light backgrounds and `#FFFFFF` on dark ones.

## Constructing the symbol

Work in an 18 x 18 square with the origin at the top left and y increasing downward. Both circles share center `(9, 9)` with radii 9 and 6, giving 3-unit bands.

1. Draw the cyan L with a vertical arm from `x = 0` to `3` and a horizontal arm from `y = 15` to `18`, joined to the lower-left quarter of the ring.
2. Keep the upper-right arc of the ring where `x ≥ 4` and `y ≤ 14`, leaving a 1-unit gap along each arm of the L.
3. Each cut lies 5 units from the center. For radius `r`, the endpoints are `(4, 9 − √(r² − 25))` and `(9 + √(r² − 25), 14)`. Trace the outer arc clockwise and the inner arc counterclockwise.

## Setting the wordmark

Use NTR Regular 1.0.5. Both capital outlines are 576 font units tall (L runs from 0 to 576 and R from −4 to 572); raising R by 4 font units aligns both capitals between `y = 3` and `y = 15`.

The wordmark uses a uniform round-joined outline to match the reference weight. One grid unit equals 668 SVG drawing units and one font unit equals 13 drawing units. The stroke adds 528 drawing units to the total height and stem width, producing these proportions:

| Measurement | Calculation | Grid units |
| --- | --- | ---: |
| Capital height | `(576 × 13 + 528) / 668` | 12 |
| Capital stem | `(75 × 13 + 528) / 668` | 2.25 |
| Symbol to wordmark | One capital stem | 2.25 |

Measured between visible glyph edges, the gaps for L-i, i-n, n-q, and q-R are 1, 1.25, 1.25, and 1.125 units respectively.

## Rebuilding

Run these commands from the repository root with Python and the original `NTR-Regular.ttf` (kept outside the repository). The [generator](generate.py) writes the four logo assets and the construction diagram:

```sh
python -m pip install fonttools==4.69.1
python -B docs/brand/generate.py /path/to/NTR-Regular.ttf
```

NTR Regular 1.0.5 has SHA-256 `ffef161b4662c0eaf8b913373d3b3a3aea0f3ecabd57068100807822d622b70d`. See the [font copyright notice and SIL Open Font License](OFL.txt). The generated LinqR SVG marks and generator script are licensed alongside the repository under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE).
