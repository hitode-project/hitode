"""Generate the authored text probe's 64 by 8 BGRA glyph atlas."""

from pathlib import Path


GLYPHS = (
    (0x10, 0x7C, 0x10, 0x3C, 0x54, 0x54, 0x28),  # U+3042
    (0x48, 0x48, 0x48, 0x44, 0x44, 0x24, 0x18),  # U+3044
    (0x30, 0x00, 0x38, 0x44, 0x04, 0x08, 0x30),  # U+3046
    (0x30, 0x00, 0x7C, 0x08, 0x18, 0x28, 0x44),  # U+3048
    (0x00, 0x00, 0x00, 0x00, 0x18, 0x24, 0x18),  # U+3002
)


def main():
    atlas = bytearray()
    for y in range(8):
        for x in range(64):
            cell, column = divmod(x, 8)
            ink = cell < len(GLYPHS) and y < 7 and GLYPHS[cell][y] & (128 >> column)
            value = 255 if ink else 0
            atlas.extend((value, value, value, 255))
    root = Path(__file__).resolve().parents[2]
    (root / "crates/adv-runtime/tests/fixtures/text-atlas.bgra").write_bytes(atlas)


if __name__ == "__main__":
    main()
