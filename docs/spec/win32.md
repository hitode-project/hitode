# Win32 personality

ID prefix: WIN32

This spec covers the Win32 state the shared crates still own: image rebasing, heaps, storage, message text and font metrics. `adv-pe`, `adv-os` and `adv-device` implement them.

## Images

### WIN32-IMAGE-1 Atomic rebasing

**Rule**: Rebasing MUST validate the header and entire relocation table before modifying the image. Success MUST publish the actual ImageBase while retaining the parsed preferred base. Without relocations, absolute addresses MUST remain unchanged.
**Verification**: Test

## Shared objects

### WIN32-OBJECT-4 Large heaps

**Rule**: Heap, RTL, CRT, Global, and Local allocation MUST share storage. Large blocks MUST start zeroed without ZERO_MEMORY, retire their mapping on release, and zero an enlarged moving-realloc tail. Moving realloc MUST preserve prior bytes, and blocks up to 16 KiB MUST NOT expose bytes another size freed.
A grown arena MUST fit as many whole blocks of the requested size as the normal arena capacity allows, before rounding to the allocation granularity.
**Verification**: Test

### WIN32-OBJECT-5 Persistent storage

**Rule**: Game writes MUST use a private overlay and registry persistence. Installation-directory writes MUST reach the mapped Program Files folder directly; a launched game's own folder MUST retain overlay semantics.
**Verification**: Test

### WIN32-OBJECT-8 Overlay whiteouts

**Rule**: Deleting read-only game files MUST persist whiteouts, hiding names until rewritten. Non-Windows Win32 file renames over read-only layers MUST preserve originals and live owners, persistently hide old names, and preserve visibility on failure. Directory lookups MUST be answered from an index that only VFS-made changes invalidate, so host changes made outside the runtime during a run stay invisible.
**Verification**: Test

## Windows and input

### WIN32-USER-15 Message box text encoding

**Rule**: MessageBoxA text and caption MUST use the ANSI code page unless that reading is not ordinary text while the other of 932 and 936 is. Translation patches can leave individual strings in the original encoding.
**Verification**: Test

## Drawing and text

### WIN32-GDI-7 Monochrome coverage

**Rule**: Monochrome text MUST preserve coverage as index bits even when both palette entries contain identical RGB. Drawing MUST preserve the original palette.
**Verification**: Test

### WIN32-GDI-16 Palette text

**Rule**: Text on DIBs of 8 bits per pixel or fewer MUST be drawn from monochrome glyphs, whatever quality the font requests. Deeper DIBs MUST keep the requested antialiasing.
**Verification**: Test

Windows 11 leaves two pixel values on 4 and 8 bit DIBs for antialiased and
ClearType fonts, and blends on 16, 24 and 32 bit ones; Wine's DIB driver does
the same. Blending into a palette also cost a nearest-color search per pixel.

### WIN32-GDI-10 Selected font metrics

**Rule**: Glyph widths, ABC spacing, Unicode coverage and legacy/Point32 A/W text extents MUST share selected device fonts and validation of counted text. Windows MUST preserve native fallback and bitmap-font outcomes; portable measurements MUST use outline advances, hinted bounds, and primary-face coverage.
**Verification**: Test

`GetTextMetricsA` writes the 53 bytes through `tmCharSet` and preserves the three trailing padding bytes in `TEXTMETRICA`.

### WIN32-GDI-12 Encoded font metrics

**Rule**: ANSI widths and kerning MUST use the selected charset and device-provided default glyph. Wide outline metrics MUST preserve their own native short-buffer rules. Portable wide metrics MUST take first and last characters from the Unicode cmap, and break and default characters from OS/2 usFirstCharIndex.
**Verification**: Test

A successful `GetGlyphOutlineA/W` query for an empty glyph reports a 1×1
black box. A size query for its outline or bitmap returns zero bytes; a fetch
with a nonempty buffer fails without writing metrics or payload.

### WIN32-GDI-11 Character placement

**Rule**: Character placement MUST validate bounded output arrays and preserve partial-result behavior. ANSI placement MUST use the guest ACP and retain explicit-charset conversion. Placement arrays MUST use the same realized fonts, and the same default glyph for an unpaired surrogate, as measurement and drawing.
**Verification**: Test

### WIN32-GDI-14 Paragraph drawing

**Rule**: `DrawTextA/W` MUST handle CR, LF, CRLF, external leading, and bottom clipping while preserving the input RECT outside `DT_CALCRECT`. Wrapping, tabs, prefixes, ellipses, and alignment MUST share selected-font advances, the guest ACP, and DC clipping.
**Verification**: Test

### WIN32-GDI-15 Memory fonts

**Rule**: AddFontMemResourceEx MUST register a copy as a process-private, non-enumerable resource, report its face count, and return a distinct handle. RemoveFontMemResourceEx MUST release only that registration. Process cleanup MUST release remaining memory fonts.
**Verification**: Test

### WIN32-GDI-19 Session font resources

**Rule**: A font file added without `FR_PRIVATE` MUST be visible to every process of the session. It MUST stay visible until its last removal from any process or the session ends. A file added with `FR_PRIVATE` MUST remain private to its process and MUST take priority over a session file of the same family.
Adding and removing font files MUST resolve equivalent Win32 paths to the same registration, including repeated separators and relative components.
A process whose own resources are full when a session file is added MUST see it once it frees one.
**Verification**: Test

### WIN32-GDI-17 Vertical glyph advances

**Rule**: Text output with `ETO_PDY` MUST interpret a positive vertical advance as upward in the font's coordinates.
**Verification**: Test

### WIN32-GDI-18 Rotated text positions

**Rule**: Exact TrueType faces at angles other than multiples of 90 degrees MUST use the scaled outline bounds. Rotated text MUST round glyph origins from GDI's 28.4 grid and discard fractional pixels when updating the current position.
**Verification**: Test

Withdrawn: WIN32-IMAGE-5
