"""Generate the TrueType font for the authored text extraction probe."""

from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen


def rectangle(left, bottom, right, top):
    pen = TTGlyphPen(None)
    pen.moveTo((left, bottom))
    pen.lineTo((left, top))
    pen.lineTo((right, top))
    pen.lineTo((right, bottom))
    pen.closePath()
    return pen.glyph()


family = "ADV Text Engine Fixture"
glyphs = {".notdef": TTGlyphPen(None).glyph(), "stop": rectangle(20, 0, 36, 16)}
cmap = {0x3002: "stop"}
for index, unit in enumerate(range(0x3042, 0x3049)):
    name = f"tile{index}"
    cmap[unit] = name
    glyphs[name] = rectangle(4, 8, 28 + index * 4, 52)

builder = FontBuilder(64, isTTF=True)
builder.setupGlyphOrder(list(glyphs))
builder.setupCharacterMap(cmap)
builder.setupGlyf(glyphs)
builder.setupHorizontalMetrics({name: (64, glyph.xMin if name != ".notdef" else 0)
                               for name, glyph in glyphs.items()})
builder.setupHorizontalHeader(ascent=64, descent=0)
builder.setupNameTable({"familyName": family, "styleName": "Regular",
                        "psName": "ADVTextEngineFixture-Regular"})
builder.setupOS2(sTypoAscender=64, sTypoDescender=0, usWinAscent=64, usWinDescent=0)
builder.setupPost()
builder.setupHead(created=0xE7300000, modified=0xE7300000)
builder.font.recalcTimestamp = False
root = Path(__file__).resolve().parents[2]
builder.save(root / "crates/adv-runtime/tests/fixtures/text-engine.ttf")
