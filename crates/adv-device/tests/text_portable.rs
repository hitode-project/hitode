//! Real portable font geometry/raster/ownership checks. The authored fixtures
//! keep the test independent of fonts installed on a developer's host.

use adv_device::{
    surface::{PixelFormat, Rect, Snapshot, SurfaceMemory, Surfaces},
    text::*,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

const SINGLE: &[u8] = include_bytes!("fixtures/font-resource.ttf");
const COLLECTION: &[u8] = include_bytes!("fixtures/font-resource.ttc");
/// The single fixture renamed: typographic family "ADV Resource Fixture",
/// legacy family "ADV Resource Fixture Medium" and "测试字体 Medium" in zh-CN,
/// with a taller Windows cell so selection is observable.
const LEGACY: &[u8] = include_bytes!("fixtures/font-resource-legacy.ttf");

#[test]
// spec: WIN32-GDI-10
fn selected_face_spacing_defaults_and_unicode_coverage_share_the_font() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(SINGLE, true).unwrap();
    let request = font("ADV Resource Fixture");
    let coverage = text.unicode_ranges(&request).unwrap();
    assert_eq!(
        coverage.glyphs,
        coverage
            .ranges
            .iter()
            .map(|&(_, count)| u32::from(count))
            .sum::<u32>()
    );
    assert!(
        coverage
            .ranges
            .iter()
            .any(|&(first, count)| u32::from(first) <= 65
                && 65 < u32::from(first) + u32::from(count))
    );
    let index = text.resolved_character(&request, 65).unwrap().glyph_index;
    let indices = [index as u16, 0, 65535];
    let widths = text
        .glyph_widths(&request, u32::MAX, 3, Some(&indices))
        .unwrap();
    let abc = text
        .glyph_abc_widths(&request, u32::MAX, 3, Some(&indices))
        .unwrap();
    for (width, abc) in widths.iter().zip(&abc) {
        assert_eq!(*width, abc.left + abc.ink as i32 + abc.right);
    }
    assert_eq!(widths[1], widths[2]);
    assert_eq!(abc[1], abc[2]);
    assert!(text.glyph_widths(&request, 0, 0, None).unwrap().is_empty());
    assert!(text.glyph_abc_widths(&request, 0, 0, None).is_err());
    assert!(text.glyph_widths(&request, 0, 2, Some(&indices)).is_err());
}

#[test]
fn extended_enumeration_filters_declared_repertoires_and_keeps_real_signatures() {
    let mut declared = SINGLE.to_vec();
    // The authored fixture's OS/2 v3 table starts at 400. Declare two code
    // pages in this in-memory variant; discovery must use the metadata rather
    // than guessing repertoire from an English family name.
    let codepages = 1u32 | (1 << 17);
    declared[478..482].copy_from_slice(&codepages.to_be_bytes());
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&declared, true).unwrap();
    let entries = installed(
        text.enumerate(None, FontEnumeration::FamiliesEx(Encoding::Automatic))
            .unwrap(),
    );
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].font.encoding, Encoding::Latin);
    assert_eq!(entries[1].font.encoding, Encoding::Japanese);
    for (encoding, script) in [
        (Encoding::Latin, "Western"),
        (Encoding::Japanese, "Japanese"),
    ] {
        let entries = text
            .enumerate(
                Some("ADV Resource Fixture"),
                FontEnumeration::FamiliesEx(encoding),
            )
            .unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.font.encoding, encoding);
        assert_eq!(entry.metrics.encoding, encoding);
        assert_eq!(entry.script, script);
        assert_eq!(entry.signature.unwrap().codepages[0], codepages);
        assert_eq!(entry.font.face, "ADV Resource Fixture");
        assert!(
            entry
                .design
                .as_ref()
                .is_some_and(|design| design.em_units == 1000)
        );
    }
    assert!(
        text.enumerate(
            None,
            FontEnumeration::FamiliesEx(Encoding::SimplifiedChinese)
        )
        .unwrap()
        .is_empty()
    );
    // spec: DEV-FONT-4
    // A missing family enumerates as the face that draws it, under its name.
    let missing = text
        .enumerate(
            Some("missing authored font"),
            FontEnumeration::FamiliesEx(Encoding::Japanese),
        )
        .unwrap();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].font.face, "missing authored font");
    assert_eq!(missing[0].font.encoding, Encoding::Japanese);
    assert!(missing[0].substitute);
    assert!(entries.iter().all(|entry| !entry.substitute));
    // Legacy discovery remains a single physical face, independent of its
    // repertoire declarations.
    assert_eq!(
        installed(text.enumerate(None, FontEnumeration::Families).unwrap()).len(),
        1
    );
}

#[test]
// spec: DEV-FONT-3
fn legacy_family_names_select_and_enumerate_like_gdi() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(SINGLE, true).unwrap();
    // Repeated enumerations are served from a cache that resource changes drop.
    let before = installed(text.enumerate(None, FontEnumeration::Families).unwrap()).len();
    text.add_file_resource(LEGACY, true).unwrap();
    let after = installed(text.enumerate(None, FontEnumeration::Families).unwrap()).len();
    assert_eq!((before, after), (1, 2));
    for name in ["测试字体 Medium", "adv resource fixture medium"] {
        let metrics = text.metrics(&font(name)).unwrap();
        assert_eq!((metrics.height, metrics.ascent), (48, 40), "{name}");
        let entries = text
            .enumerate(Some(name), FontEnumeration::Families)
            .unwrap();
        assert_eq!(entries.len(), 1, "{name}");
        let reported = if name.is_ascii() {
            "ADV Resource Fixture Medium"
        } else {
            name
        };
        assert_eq!(entries[0].font.face, reported);
    }
    let all: BTreeSet<_> = installed(text.enumerate(None, FontEnumeration::Families).unwrap())
        .into_iter()
        .map(|entry| entry.font.face)
        .collect();
    assert_eq!(
        all,
        BTreeSet::from([
            "ADV Resource Fixture".to_owned(),
            "ADV Resource Fixture Medium".to_owned()
        ])
    ); // A Chinese guest sees the Simplified Chinese name; the fixture without one stays English.
    text.set_language("zh-Hans");
    let all: BTreeSet<_> = installed(text.enumerate(None, FontEnumeration::Families).unwrap())
        .into_iter()
        .map(|entry| entry.font.face)
        .collect();
    assert_eq!(
        all,
        BTreeSet::from([
            "ADV Resource Fixture".to_owned(),
            "测试字体 Medium".to_owned()
        ])
    );
}

/// `font` with its OS/2 weight class set to `weight`.
fn weighted(font: &[u8], weight: u16) -> Vec<u8> {
    let mut font = font.to_vec();
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let record = (0..tables)
        .map(|i| 12 + 16 * i)
        .find(|&at| &font[at..at + 4] == b"OS/2")
        .expect("fixture has an OS/2 table");
    let os2 = u32::from_be_bytes(font[record + 8..record + 12].try_into().unwrap()) as usize;
    font[os2 + 4..os2 + 6].copy_from_slice(&weight.to_be_bytes());
    font
}

#[test]
// spec: DEV-FONT-3
fn named_enumeration_lists_the_regular_face_first() {
    let mut text = Text::with_font_directories(&[]);
    // A bold file that sorts first, as "Tahoma Bold.ttf" precedes "Tahoma.ttf".
    text.add_file_resource(&weighted(SINGLE, 700), true)
        .unwrap();
    text.add_file_resource(&weighted(SINGLE, 400), true)
        .unwrap();
    let entries = text
        .enumerate(Some("ADV Resource Fixture"), FontEnumeration::Families)
        .unwrap();
    let weights: Vec<_> = entries.iter().map(|entry| entry.font.weight).collect();
    assert_eq!(weights, [400, 700]);
}

/// `font` declaring the OS/2 ulCodePageRange1 `bits`.
fn declaring(font: &[u8], bits: u32) -> Vec<u8> {
    let mut font = font.to_vec();
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let record = (0..tables)
        .map(|i| 12 + 16 * i)
        .find(|&at| &font[at..at + 4] == b"OS/2")
        .expect("fixture has an OS/2 table");
    let os2 = u32::from_be_bytes(font[record + 8..record + 12].try_into().unwrap()) as usize;
    assert!(u16::from_be_bytes([font[os2], font[os2 + 1]]) >= 1);
    font[os2 + 78..os2 + 82].copy_from_slice(&bits.to_be_bytes());
    font
}

#[test]
// spec: DEV-FONT-5
fn legacy_family_enumeration_reports_one_declared_charset() {
    let mut text = Text::with_font_directories(&[]);
    let western_and_japanese = 1 | 1 << 17;
    text.add_file_resource(&declaring(SINGLE, western_and_japanese), true)
        .unwrap();
    // Legacy callers filter on lfCharSet before offering a family.
    for (ansi, expected) in [
        (Encoding::Japanese, Encoding::Japanese),
        (Encoding::SimplifiedChinese, Encoding::Latin),
    ] {
        text.set_ansi_encoding(ansi);
        let families = installed(text.enumerate(None, FontEnumeration::Families).unwrap());
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].font.encoding, expected);
        assert_eq!(families[0].metrics.encoding, expected);
    }
}

#[test]
// spec: DEV-FONT-3
fn extended_enumeration_lists_charsets_in_windows_order() {
    let mut text = Text::with_font_directories(&[]);
    // Western, Japanese, Simplified Chinese, Macintosh and OEM.
    let bits = 1 | 1 << 17 | 1 << 18 | 1 << 29 | 1 << 30;
    text.add_file_resource(&declaring(SINGLE, bits), true)
        .unwrap();
    text.set_ansi_encoding(Encoding::SimplifiedChinese);
    let encodings: Vec<_> = text
        .enumerate(
            Some("ADV Resource Fixture"),
            FontEnumeration::FamiliesEx(Encoding::Automatic),
        )
        .unwrap()
        .into_iter()
        .map(|entry| entry.font.encoding)
        .collect();
    assert_eq!(
        encodings,
        [
            Encoding::SimplifiedChinese,
            Encoding::Latin,
            Encoding::Japanese
        ]
    );
    // A default request realizes the code page's charset the face declares.
    let mut request = font("ADV Resource Fixture");
    request.encoding = Encoding::Automatic;
    assert_eq!(
        text.metrics(&request).unwrap().encoding,
        Encoding::SimplifiedChinese
    );
    request.encoding = Encoding::MacRoman;
    assert_eq!(
        text.metrics(&request).unwrap().encoding,
        Encoding::SimplifiedChinese
    );
}

#[test]
// spec: DEV-FONT-3
fn enumeration_skips_faces_it_cannot_measure() {
    let table = |bytes: &[u8], tag: &[u8]| {
        let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        (0..count)
            .map(|i| 12 + i * 16)
            .find(|&at| &bytes[at..at + 4] == tag)
            .map(|at| u32::from_be_bytes(bytes[at + 8..at + 12].try_into().unwrap()) as usize)
            .unwrap()
    };
    // Zero typographic, Windows and horizontal-header extents leave no cell.
    let mut broken = LEGACY.to_vec();
    let (os2, hhea) = (table(&broken, b"OS/2"), table(&broken, b"hhea"));
    broken[os2 + 68..os2 + 72].fill(0);
    broken[os2 + 74..os2 + 78].fill(0);
    broken[hhea + 4..hhea + 8].fill(0);
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&broken, true).unwrap();
    text.add_file_resource(SINGLE, true).unwrap();
    let entries = installed(text.enumerate(None, FontEnumeration::Families).unwrap());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].font.face, "ADV Resource Fixture");
}

#[test]
// spec: DEV-FONT-5
fn full_enumeration_reports_each_family_once() {
    let mut text = Text::with_font_directories(&[]);
    for bytes in [SINGLE, LEGACY, SINGLE, LEGACY] {
        text.add_file_resource(bytes, true).unwrap();
    }
    for mode in [FontEnumeration::Families, FontEnumeration::Faces] {
        let faces: Vec<_> = installed(text.enumerate(None, mode).unwrap())
            .into_iter()
            .map(|entry| entry.font.face)
            .collect();
        assert_eq!(faces.len(), 2, "{faces:?}");
    }
    // A named family still reports every face that provides it.
    assert_eq!(
        text.enumerate(
            Some("ADV Resource Fixture Medium"),
            FontEnumeration::Families
        )
        .unwrap()
        .len(),
        2
    );
}

/// The host faces of a full enumeration, without the Windows standard
/// families it reports through substitutes.
fn installed(entries: Vec<EnumeratedFont>) -> Vec<EnumeratedFont> {
    entries
        .into_iter()
        .filter(|entry| !entry.substitute)
        .collect()
}

#[test]
// spec: DEV-FONT-4
fn full_enumeration_reports_missing_windows_families_through_their_substitutes() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(SINGLE, true).unwrap();
    let entries = text.enumerate(None, FontEnumeration::Families).unwrap();
    let missing: Vec<_> = entries.iter().filter(|entry| entry.substitute).collect();
    for name in ["MS UI Gothic", "MS Gothic", "SimSun", "Arial"] {
        assert!(
            missing.iter().any(|entry| entry.font.face == name),
            "{name} missing from {:?}",
            entries.iter().map(|e| &e.font.face).collect::<Vec<_>>()
        );
    }
    assert!(
        missing
            .iter()
            .all(|entry| entry.full_name == entries[0].full_name)
    );
    text.set_language("ja-JP");
    let localized: Vec<_> = text
        .enumerate(None, FontEnumeration::Families)
        .unwrap()
        .into_iter()
        .map(|entry| entry.font.face)
        .collect();
    assert!(localized.iter().any(|face| face == "ＭＳ ゴシック"));
    assert!(localized.iter().any(|face| face == "MS UI Gothic"));
    assert!(!localized.iter().any(|face| face == "MS Gothic"));
}

fn font(face: &str) -> FontRequest {
    FontRequest {
        default: None,
        face: face.into(),
        height: -40,
        width: 0,
        baseline_angle: 0,
        glyph_angle: 0,
        weight: 400,
        italic: false,
        underline: false,
        strikeout: false,
        encoding: Encoding::Latin,
        precision: Precision::Default,
        clipping: Clipping {
            precision: ClipPrecision::Default,
            transform_rotation: false,
            force_outline: false,
            disable_association: false,
            embedded: false,
        },
        quality: Quality::Antialiased,
        pitch: Pitch::Default,
        family: Family::Default,
    }
}
fn glyph(character: Character, format: GlyphFormat) -> GlyphRequest {
    GlyphRequest {
        character,
        format,
        hinted: false,
        transform: Transform::IDENTITY,
    }
}
fn loaded() -> (Text, FontRequest) {
    let mut text = Text::with_font_directories(&[]);
    text.add_resource(SINGLE).unwrap();
    (text, font("ADV Resource Fixture"))
}

#[test]
// spec: WIN32-GDI-12
fn wide_metric_characters_follow_the_cmap_and_os2_first_character() {
    // The fixture maps U+0020 and U+0041..U+0042; OS/2 usFirstCharIndex
    // (offset 464) is 0x20. Native GDI takes break from that index, with
    // 0 and 1 shifted by two and values above 0xFF replaced by space.
    for (os2_first, characters) in [
        (0x20u16, [0x20, 0x42, 0x1f, 0x20]),
        (0x01, [0x20, 0x42, 0x02, 0x03]),
        (0x3000, [0x20, 0x42, 0x1f, 0x20]),
    ] {
        let mut bytes = SINGLE.to_vec();
        bytes[464..466].copy_from_slice(&os2_first.to_be_bytes());
        let mut text = Text::with_font_directories(&[]);
        text.add_resource(&bytes).unwrap();
        let request = font("ADV Resource Fixture");
        let (metrics, wide) = text.unicode_metrics(&request).unwrap();
        assert_eq!(wide, characters, "usFirstCharIndex {os2_first:#x}");
        assert_eq!(metrics.height, text.metrics(&request).unwrap().height);
    }
}

#[test]
fn outline_metrics_scale_the_design_tables_to_the_selected_em() {
    let (mut text, mut font) = loaded();
    // The fixture: 1000 units per em, typographic and hhea 800/-200, box
    // (50, 0)-(700, 700), smallest size 3 ppem, an upright caret.
    let m = text.outline_metrics(&font).unwrap();
    assert_eq!(m.em_units, 1000);
    assert_eq!((m.ascent, m.descent, m.line_gap), (32, -8, 0));
    assert_eq!((m.mac_ascent, m.mac_descent, m.mac_line_gap), (32, -8, 0));
    assert_eq!(
        (m.bounds.left, m.bounds.top, m.bounds.right, m.bounds.bottom),
        (2, 28, 28, 0)
    );
    assert_eq!((m.caret_rise, m.caret_run, m.italic_angle), (1, 0, 0));
    assert_eq!((m.minimum_ppem, m.selection, m.embedding), (3, 0, 0));
    assert_eq!(m.text.height, text.metrics(&font).unwrap().height);
    assert_eq!(
        m.names,
        [
            "ADV Resource Fixture",
            "ADV Resource Fixture Regular",
            "Regular",
            "ADV Resource Fixture-authored-20261004",
        ]
    );
    // Simulated styles show in the selection flags.
    font.italic = true;
    font.underline = true;
    font.weight = 700;
    assert_eq!(text.outline_metrics(&font).unwrap().selection, 0x23);
}

#[test]
fn authored_outline_gray_levels_mono_packing_and_transforms_are_real() {
    let (mut text, font) = loaded();
    let b = Character::Unicode(u32::from(b'B'));
    let metrics = text.glyph(&font, glyph(b, GlyphFormat::Metrics)).unwrap();
    assert_eq!(
        metrics.metrics,
        GlyphMetrics {
            width: 10,
            height: 28,
            origin_x: 4,
            origin_y: 28,
            advance_x: 20,
            advance_y: 0,
        }
    );
    assert_eq!(metrics.data, GlyphData::None);
    assert_eq!(metrics.required_bytes, 20);
    for (format, max) in [
        (GlyphFormat::Gray2, 4),
        (GlyphFormat::Gray4, 16),
        (GlyphFormat::Gray8, 64),
    ] {
        let request = glyph(b, format);
        let result = text.glyph(&font, request).unwrap();
        assert_eq!(result.metrics, metrics.metrics);
        let GlyphData::Bitmap(bytes) = &result.data else {
            panic!("missing raster");
        };
        assert_eq!(bytes.len(), 12 * 28, "DWORD-aligned byte rows");
        for row in bytes.as_chunks::<12>().0 {
            assert!(row[..10].iter().all(|&n| n == max));
            assert_eq!(row[10..], [0, 0]);
        }
        assert!(Arc::ptr_eq(&result, &text.glyph(&font, request).unwrap()));
    }
    let mono = text
        .glyph(&font, glyph(b, GlyphFormat::Monochrome))
        .unwrap();
    let GlyphData::Bitmap(bytes) = &mono.data else {
        panic!("missing monochrome raster");
    };
    assert_eq!(bytes.len(), 4 * 28);
    assert!(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .all(|&row| row == [0xff, 0xc0, 0, 0])
    );
    for format in [GlyphFormat::QuadraticOutline, GlyphFormat::CubicOutline] {
        let result = text.glyph(&font, glyph(b, format)).unwrap();
        let GlyphData::Outline(contours) = &result.data else {
            panic!("missing outline");
        };
        assert_eq!(contours.len(), 1);
        assert!(contours[0].curves.len() >= 3);
        assert!(result.required_bytes >= 16 + 3 * 12);
    }
    let transformed = text
        .glyph(
            &font,
            GlyphRequest {
                transform: Transform {
                    xx: 2 * 65536,
                    ..Transform::IDENTITY
                },
                ..glyph(b, GlyphFormat::Gray8)
            },
        )
        .unwrap();
    assert_eq!(transformed.metrics.width, 20);
    assert_eq!(transformed.metrics.origin_x, 8);
    assert_eq!(transformed.metrics.advance_x, 40);
    let a = text
        .glyph(&font, glyph(Character::Unicode(65), GlyphFormat::Gray8))
        .unwrap();
    let GlyphData::Bitmap(bytes) = &a.data else {
        panic!("missing A raster");
    };
    assert!(
        bytes.iter().any(|&n| n > 0 && n < 64),
        "triangle must contain antialias coverage"
    );
}

#[test]
// spec: DEV-FONT-1
fn em_cell_sizing_counted_encoding_and_font_width_use_one_selected_font() {
    let (mut text, mut font) = loaded();
    let metrics = text.metrics(&font).unwrap();
    assert_eq!(
        (metrics.height, metrics.ascent, metrics.descent),
        (40, 32, 8)
    );
    let encoded = text.extent(&font, TextInput::Encoded(b"AB")).unwrap();
    let unicode = text.extent(&font, TextInput::Unicode(&[65, 66])).unwrap();
    assert_eq!(encoded, unicode);
    assert_eq!(
        encoded,
        TextExtent {
            width: 52,
            height: 40
        }
    );
    assert_eq!(
        text.extent(&font, TextInput::Encoded(&[])).unwrap(),
        TextExtent::default()
    );
    assert_eq!(
        text.extent(&font, TextInput::Unicode(&[])).unwrap(),
        TextExtent::default()
    );
    assert_eq!(
        text.extent(&font, TextInput::Unicode(&[65, 0, 66]))
            .unwrap(),
        TextExtent {
            width: 76,
            height: 40
        }
    );
    assert_eq!(
        text.extent(&font, TextInput::Encoded(&[65, 0, 66]))
            .unwrap(),
        TextExtent {
            width: 76,
            height: 40
        }
    );
    let nul = text
        .glyph(&font, glyph(Character::Unicode(0), GlyphFormat::Gray8))
        .unwrap();
    let index = text
        .glyph(&font, glyph(Character::GlyphIndex(0), GlyphFormat::Gray8))
        .unwrap();
    assert_eq!(nul.metrics, index.metrics);
    assert_eq!(nul.data, index.data);
    let a = text
        .glyph(&font, glyph(Character::Encoded(65), GlyphFormat::Gray8))
        .unwrap();
    for code in [0x01000041, 0x00123441, 0xffff3441] {
        let high_bits = text
            .glyph(&font, glyph(Character::Encoded(code), GlyphFormat::Gray8))
            .unwrap();
        assert_eq!(high_bits.metrics, a.metrics);
        assert_eq!(
            high_bits.data, a.data,
            "ANSI SBCS glyph selects only the low byte"
        );
    }
    let mut fixed_font = font.clone();
    fixed_font.pitch = Pitch::Fixed;
    assert_eq!(
        text.glyph(
            &fixed_font,
            glyph(Character::Unicode(0), GlyphFormat::Gray8)
        )
        .unwrap()
        .metrics
        .advance_x,
        text.glyph(
            &fixed_font,
            glyph(Character::GlyphIndex(0), GlyphFormat::Gray8)
        )
        .unwrap()
        .metrics
        .advance_x
    );
    font.height = 20;
    assert_eq!(
        text.metrics(&font).unwrap().height,
        20,
        "positive height is cell height"
    );
    assert_eq!(
        text.extent(&font, TextInput::Encoded(b"AB")).unwrap().width,
        26
    );
    font.height = -20;
    assert_eq!(
        text.metrics(&font).unwrap().height,
        20,
        "fixture em equals its cell"
    );
    let space = text
        .glyph(&font, glyph(Character::Unicode(32), GlyphFormat::Gray8))
        .unwrap();
    assert_eq!(space.metrics.advance_x, 6);
    assert_eq!(space.required_bytes, 0);
    assert_eq!(space.data, GlyphData::Bitmap(Vec::new()));
    let space_metrics = text
        .glyph(&font, glyph(Character::Unicode(32), GlyphFormat::Metrics))
        .unwrap();
    assert_eq!(space_metrics.required_bytes, 20);
    assert_eq!(space_metrics.data, GlyphData::None);
    let default = text
        .glyph(&font, glyph(Character::Unicode(0), GlyphFormat::Metrics))
        .unwrap()
        .metrics
        .advance_x;
    assert_eq!(
        text.extent(&font, TextInput::Unicode(&[0xdc00, 32, 0xd800]))
            .unwrap()
            .width,
        2 * i32::from(default) + 6,
        "an unpaired surrogate is a character with the default glyph"
    );
    for flags in [0, 2, 0x10] {
        let units = [0xdc00, 65, 0xd800];
        let placed = text
            .placement(
                &font,
                TextInput::Unicode(&units),
                i32::MAX,
                flags,
                Some(PlacementBuffers {
                    text: Some(vec![0; 3]),
                    encoded_text: None,
                    order: Some(vec![9; 3]),
                    advances: Some(vec![0; 3]),
                    caret: None,
                    classes: None,
                    glyphs: Some(vec![9; 3]),
                    capacity: 3,
                    max_fit: 0,
                }),
                1252,
            )
            .unwrap()
            .buffers
            .unwrap();
        assert_eq!(placed.text.unwrap(), units, "flags {flags:#x}");
        assert_eq!(placed.order.unwrap(), [0, 1, 2]);
        let glyphs = placed.glyphs.unwrap();
        assert_eq!([glyphs[0], glyphs[2]], [0, 0]);
        let advances = placed.advances.unwrap();
        assert_eq!([advances[0], advances[2]], [i32::from(default); 2]);
    }
    font.encoding = Encoding::Japanese;
    assert!(
        text.extent(&font, TextInput::Encoded(&[0x82])).is_err(),
        "incomplete DBCS is an error"
    );
}

#[test]
fn non_symmetric_matrix_and_rotated_cell_advances_follow_the_glyph_contract() {
    let (mut text, font) = loaded();
    let query = glyph(Character::Unicode(66), GlyphFormat::Gray8);
    for (transform, expected) in [
        (
            Transform {
                xy: 65536,
                ..Transform::IDENTITY
            },
            GlyphMetrics {
                width: 10,
                height: 38,
                origin_x: 4,
                origin_y: 42,
                advance_x: 20,
                advance_y: -20,
            },
        ),
        (
            Transform {
                yx: 65536,
                ..Transform::IDENTITY
            },
            GlyphMetrics {
                width: 38,
                height: 28,
                origin_x: 4,
                origin_y: 28,
                advance_x: 20,
                advance_y: 0,
            },
        ),
        (
            Transform {
                xx: 0,
                xy: 65536,
                yx: -65536,
                yy: 0,
            },
            GlyphMetrics {
                width: 28,
                height: 10,
                origin_x: -28,
                origin_y: 14,
                advance_x: 0,
                advance_y: -20,
            },
        ),
    ] {
        let actual = text
            .glyph(&font, GlyphRequest { transform, ..query })
            .unwrap();
        assert_eq!(actual.metrics, expected);
        assert!(matches!(&actual.data, GlyphData::Bitmap(bytes) if bytes.iter().any(|&n| n != 0)));
    }
}

#[test]
fn coverage_budget_includes_unpacked_monochrome_raster_storage() {
    let (mut text, mut font) = loaded();
    font.height = -16384;
    // Packed monochrome alone fits under 16 MiB, but its rasterizer's full
    // coverage buffer does not. Reject before allocating that intermediate.
    assert!(matches!(
        text.glyph(&font, glyph(Character::Unicode(66), GlyphFormat::Monochrome)),
        Err(TextError::Glyph(message)) if message.contains("allocation limit")
    ));
}

#[test]
fn missing_unicode_and_invalid_dbcs_glyphs_use_visible_default_outlines() {
    let (mut text, mut request) = loaded();
    let index = text
        .glyph(
            &request,
            glyph(Character::GlyphIndex(0), GlyphFormat::Gray8),
        )
        .unwrap();
    for code in [0x0378, 0xffff, u32::from(b'?')] {
        let missing = text
            .glyph(
                &request,
                glyph(Character::Unicode(code), GlyphFormat::Gray8),
            )
            .unwrap();
        assert_eq!(missing.metrics, index.metrics);
        assert_eq!(missing.data, index.data);
        assert!(
            missing.required_bytes > 0,
            "missing coverage is a visible default glyph"
        );
    }
    assert!(
        text.glyph(
            &request,
            glyph(Character::Unicode(0x110000), GlyphFormat::Gray8)
        )
        .is_err()
    );
    request.encoding = Encoding::SimplifiedChinese;
    for code in [0xb6ff, 0x00ffb6ff, 0x817f] {
        let invalid = text
            .glyph(
                &request,
                glyph(Character::Encoded(code), GlyphFormat::Gray8),
            )
            .unwrap();
        assert_eq!(invalid.metrics, index.metrics);
        assert_eq!(
            invalid.data, index.data,
            "invalid ANSI glyph resolves '?' then the fixture's default"
        );
    }
    assert!(
        text.extent(&request, TextInput::Encoded(&[0xb6, 0xff]))
            .is_err(),
        "counted runs keep strict decoding"
    );
    request.encoding = Encoding::Reserved(99);
    assert!(
        text.glyph(&request, glyph(Character::Encoded(65), GlyphFormat::Gray8))
            .is_err()
    );

    // This authored SFNT has OS/2 v3 at byte 400; usDefaultChar is its
    // documented byte 90 field. Change only that test resource's default to A.
    let mut explicit_default = SINGLE.to_vec();
    assert_eq!(&explicit_default[400..402], &[0, 3]);
    assert_eq!(&explicit_default[490..492], &[0, 0]);
    explicit_default[490..492].copy_from_slice(&65u16.to_be_bytes());
    let mut text = Text::with_font_directories(&[]);
    text.add_resource(&explicit_default).unwrap();
    let mut request = font("ADV Resource Fixture");
    request.pitch = Pitch::Fixed;
    let missing = text
        .glyph(
            &request,
            glyph(Character::Unicode(0x0378), GlyphFormat::Gray8),
        )
        .unwrap();
    let named_default = text
        .glyph(
            &request,
            glyph(Character::GlyphIndex(2), GlyphFormat::Gray8),
        )
        .unwrap();
    assert_eq!(
        missing.metrics, named_default.metrics,
        "OS/2 default metadata selects the real glyph advance"
    );
    assert_eq!(missing.data, named_default.data);
}

#[test]
fn hidden_resources_still_render_and_leave_other_font_owners_unchanged() {
    let mut text = Text::with_font_directories(&[]);
    let mut other = Text::with_font_directories(&[]);
    let request = font("ADV Collection Two");
    let (id, count) = text.add_file_resource(COLLECTION, false).unwrap();
    assert_eq!(count, 2);
    assert!(
        text.enumerate(None, FontEnumeration::Families)
            .unwrap()
            .is_empty()
    );
    assert!(
        text.enumerate(Some("ADV Collection Two"), FontEnumeration::Families)
            .unwrap()
            .is_empty()
    );
    let held = text
        .glyph(&request, glyph(Character::Unicode(66), GlyphFormat::Gray8))
        .unwrap();
    assert_eq!(held.metrics.advance_x, 36);
    assert!(other.metrics(&request).is_err());
    for bad in [&[][..], &[0x5a; 128][..]] {
        assert!(text.add_file_resource(bad, false).is_err());
    }
    assert!(Arc::ptr_eq(
        &held,
        &text
            .glyph(&request, glyph(Character::Unicode(66), GlyphFormat::Gray8))
            .unwrap()
    ));
    assert!(text.remove_resource(id).unwrap());
    assert_eq!(text.resource_stats(), (0, 0));
    assert!(text.metrics(&request).is_err());
    assert_eq!(held.metrics.advance_x, 36);
}

#[test]
fn resources_enumerate_match_invalidate_and_keep_immutable_glyphs_alive() {
    let mut text = Text::with_font_directories(&[]);
    let request = font("ADV Collection Two");
    assert!(text.metrics(&request).is_err());
    let (id, count) = text.add_file_resource(COLLECTION, true).unwrap();
    assert_eq!(count, 2);
    assert_eq!(text.resource_stats(), (1, COLLECTION.len()));
    let list = installed(text.enumerate(None, FontEnumeration::Families).unwrap());
    assert_eq!(list.len(), 2);
    assert!(
        list.iter()
            .all(|f| f.kind == FontKind::TrueType && f.design.as_ref().unwrap().em_units == 1000)
    );
    let filtered = text
        .enumerate(Some("adv collection two"), FontEnumeration::Families)
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].full_name, "ADV Collection Two Regular");
    let query = glyph(Character::Unicode(66), GlyphFormat::Gray8);
    let held = text.glyph(&request, query).unwrap();
    assert_eq!(held.metrics.advance_x, 36);
    for bad in [&[][..], &[0x5a; 128][..]] {
        assert!(text.add_resource(bad).is_err());
    }
    assert_eq!(text.resource_stats(), (1, COLLECTION.len()));
    assert!(
        Arc::ptr_eq(&held, &text.glyph(&request, query).unwrap()),
        "failed registration preserves owners"
    );
    assert!(text.remove_resource(id).unwrap());
    assert_eq!(text.stats().fonts, 0);
    assert_eq!(text.stats().glyphs, 0);
    assert_eq!(text.resource_stats(), (0, 0));
    assert!(!text.remove_resource(id).unwrap());
    assert!(text.metrics(&request).is_err());
    assert_eq!(held.metrics.advance_x, 36);
    assert!(matches!(&held.data, GlyphData::Bitmap(bytes) if bytes.iter().any(|&n| n != 0)));
}

#[test]
fn explicit_directories_discover_fixture_faces_without_host_font_dependencies() {
    let directory = FixtureDirectory::new();
    let mut text = Text::with_font_directories(std::slice::from_ref(&directory.0));
    let discovered = installed(text.enumerate(None, FontEnumeration::Families).unwrap());
    assert_eq!(discovered.len(), 3);
    let request = font("ADV Resource Fixture");
    let query = glyph(Character::Unicode(66), GlyphFormat::Gray8);
    let before = text.glyph(&request, query).unwrap();
    let (id, _) = text.add_resource(SINGLE).unwrap();
    let loaded = text.glyph(&request, query).unwrap();
    assert!(!Arc::ptr_eq(&before, &loaded));
    assert_eq!(before.data, loaded.data);
    text.remove_resource(id).unwrap();
    let restored = text.glyph(&request, query).unwrap();
    assert_eq!(restored.metrics, before.metrics);
    assert_eq!(restored.data, before.data);
}

// spec: DEV-FONT-6
#[test]
fn windows_fonts_fill_only_families_the_host_lacks() {
    let host = FixtureDirectory::new();
    let windows = FixtureDirectory::new();
    // The same family with a taller cell, and a family the host lacks.
    std::fs::write(windows.0.join("single.ttf"), LEGACY).unwrap();
    std::fs::write(
        windows.0.join("collection.ttc"),
        include_bytes!("fixtures/font-resource-japanese.ttf"),
    )
    .unwrap();
    let mut plain = Text::with_font_directories(std::slice::from_ref(&host.0));
    let mut layered =
        Text::with_font_directories(std::slice::from_ref(&host.0)).with_windows_fonts(&windows.0);
    let request = font("ADV Resource Fixture");
    assert_eq!(
        layered.metrics(&request).unwrap(),
        plain.metrics(&request).unwrap()
    );
    let names = |text: &Text| {
        installed(text.enumerate(None, FontEnumeration::Families).unwrap())
            .into_iter()
            .map(|entry| entry.font.face)
            .collect::<BTreeSet<_>>()
    };
    let added: Vec<_> = names(&layered)
        .difference(&names(&plain))
        .cloned()
        .collect();
    assert_eq!(added, ["ADV Japanese Fixture"]);
    let japanese = font("ADV Japanese Fixture");
    assert!(
        plain
            .resolved_character(&japanese, 0x3042)
            .unwrap()
            .default_glyph
    );
    assert!(
        !layered
            .resolved_character(&japanese, 0x3042)
            .unwrap()
            .default_glyph
    );
}

// spec: DEV-FONT-12
#[test]
fn installed_files_outrank_host_faces_and_precede_the_windows_layer() {
    let host = FixtureDirectory::new();
    let windows = FixtureDirectory::new();
    let files = FixtureDirectory::new();
    // The host's family in a heavier regular design, a family only the
    // Windows layer also has, a file that is not a font and one that does
    // not exist.
    let variant_bytes = weighted(SINGLE, 500);
    let variant = files.0.join("variant.ttf");
    let japanese = files.0.join("japanese.ttf");
    let broken = files.0.join("broken.ttf");
    std::fs::write(&variant, &variant_bytes).unwrap();
    std::fs::write(
        &japanese,
        include_bytes!("fixtures/font-resource-japanese.ttf"),
    )
    .unwrap();
    std::fs::write(&broken, &SINGLE[..SINGLE.len() / 2]).unwrap();
    // A Windows copy that differs only in a code page it declares.
    std::fs::write(
        windows.0.join("japanese.ttf"),
        recoded(include_bytes!("fixtures/font-resource-japanese.ttf")),
    )
    .unwrap();
    let mut layered = Text::with_font_directories(std::slice::from_ref(&host.0))
        .with_windows_fonts(&windows.0)
        .with_installed_fonts(&[
            (variant.clone(), 0),
            (broken, 0),
            (files.0.join("missing.ttf"), 1),
            (japanese, 2),
        ]);
    let mut plain = Text::with_font_directories(std::slice::from_ref(&host.0));
    let request = font("ADV Resource Fixture");
    let selected = |text: &mut Text, face: &str| {
        text.font_file(&font(face))
            .unwrap()
            .data
            .as_ref()
            .as_ref()
            .to_vec()
    };
    // The installed face draws its family despite the requested weight.
    assert_eq!(
        selected(&mut layered, "ADV Resource Fixture"),
        variant_bytes
    );
    // Installed files do not use the guest resource budget.
    assert_eq!(layered.resource_stats(), (0, 0));
    // Enumeration reports each family once, as the face that draws it.
    let entries = installed(layered.enumerate(None, FontEnumeration::Families).unwrap());
    let weights = |face: &str| -> Vec<i32> {
        entries
            .iter()
            .filter(|entry| entry.font.face == face)
            .map(|entry| entry.font.weight)
            .collect()
    };
    assert_eq!(weights("ADV Resource Fixture"), [500]);
    assert_eq!(weights("ADV Japanese Fixture").len(), 1);
    // The installed Japanese face draws, not the Windows layer's copy.
    assert_eq!(
        selected(&mut layered, "ADV Japanese Fixture"),
        include_bytes!("fixtures/font-resource-japanese.ttf")
    );
    // Fallback for a family no layer has stays the host's.
    assert_eq!(
        selected(&mut layered, "Missing Family"),
        selected(&mut plain, "Missing Family")
    );
    // A process's resources still outrank installed files.
    layered.add_file_resource(SINGLE, true).unwrap();
    assert_eq!(
        layered.font_file(&request).unwrap().data.as_ref().as_ref(),
        SINGLE
    );
    // A replaced file is read again.
    std::fs::write(&variant, SINGLE).unwrap();
    let mut replaced = Text::with_font_directories(&[]).with_installed_fonts(&[(variant, 0)]);
    assert_eq!(selected(&mut replaced, "ADV Resource Fixture"), SINGLE);
}
// spec: DEV-FONT-12
#[test]
fn installed_layers_rank_by_source_before_weight_and_stand_in_for_no_family() {
    let host = FixtureDirectory::new();
    let files = FixtureDirectory::new();
    let write = |name: &str, bytes: Vec<u8>| {
        let path = files.0.join(name);
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    };
    let (imported, imported_bytes) = write("imported.ttf", weighted(SINGLE, 500));
    let (bold, bold_bytes) = write("bold.ttf", weighted(SINGLE, 700));
    let (unrelated, _) = write(
        "unrelated.ttf",
        weighted(include_bytes!("fixtures/font-resource-japanese.ttf"), 700),
    );
    let text = |installed: &[(PathBuf, u8)]| {
        Text::with_font_directories(std::slice::from_ref(&host.0)).with_installed_fonts(installed)
    };
    let selected = |text: &mut Text, request: &FontRequest| {
        text.font_file(request)
            .unwrap()
            .data
            .as_ref()
            .as_ref()
            .to_vec()
    };
    let weights = |text: &mut Text| -> Vec<i32> {
        installed(text.enumerate(None, FontEnumeration::Families).unwrap())
            .into_iter()
            .filter(|entry| entry.font.face == "ADV Resource Fixture")
            .map(|entry| entry.font.weight)
            .collect()
    };
    let bold_request = FontRequest {
        weight: 700,
        ..font("ADV Resource Fixture")
    };
    // An imported regular face outranks a bold one on drive C:, even for
    // bold text, and enumeration reports the face that draws.
    let mut layered = text(&[(imported, 0), (bold.clone(), 2), (unrelated.clone(), 2)]);
    assert_eq!(selected(&mut layered, &bold_request), imported_bytes);
    assert_eq!(weights(&mut layered), [500]);
    // A bold installed face outranks the host's regular one, for drawing
    // and enumeration alike.
    let mut drive = text(&[(bold, 2)]);
    assert_eq!(
        selected(&mut drive, &font("ADV Resource Fixture")),
        bold_bytes
    );
    assert_eq!(weights(&mut drive), [700]);
    // A bold file of another family leaves bold fallback as the host's.
    let missing = FontRequest {
        weight: 700,
        ..font("Missing Family")
    };
    let mut plain = text(&[]);
    let mut other = text(&[(unrelated, 2)]);
    assert_eq!(
        selected(&mut other, &missing),
        selected(&mut plain, &missing)
    );
}

// spec: WINE-SES-8
#[test]
fn a_family_override_applies_once() {
    let host = FixtureDirectory::new();
    let mut text = Text::with_font_directories(std::slice::from_ref(&host.0));
    let selected = |text: &mut Text, face: &str| {
        text.font_file(&font(face))
            .unwrap()
            .data
            .as_ref()
            .as_ref()
            .to_vec()
    };
    let second = selected(&mut text, "ADV Collection Two");
    assert_ne!(second, SINGLE);
    text.set_overrides(Overrides {
        families: [
            (
                "Requested Family".to_owned(),
                "ADV Resource Fixture".to_owned(),
            ),
            (
                "ADV Resource Fixture".to_owned(),
                "ADV Collection Two".to_owned(),
            ),
        ]
        .into(),
        antialiased: None,
    });
    // Font creation already turned a request for the second entry's family
    // into its target; the first entry's target is not replaced again.
    assert_eq!(selected(&mut text, "Requested Family"), SINGLE);
    assert_eq!(selected(&mut text, "ADV Resource Fixture"), SINGLE);
}

/// `font` declaring one more or one fewer code page.
fn recoded(font: &[u8]) -> Vec<u8> {
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let record = (0..tables)
        .map(|i| 12 + 16 * i)
        .find(|&at| &font[at..at + 4] == b"OS/2")
        .unwrap();
    let os2 = u32::from_be_bytes(font[record + 8..record + 12].try_into().unwrap()) as usize;
    let bits = u32::from_be_bytes(font[os2 + 78..os2 + 82].try_into().unwrap());
    declaring(font, bits ^ (1 << 4))
}

// spec: WIN32-GDI-19
#[test]
fn own_resources_outrank_the_sessions_whatever_the_order() {
    let request = font("ADV Resource Fixture");
    let mut single = Text::with_font_directories(&[]);
    single.add_file_resource(SINGLE, true).unwrap();
    let expected = single.metrics(&request).unwrap();
    let shared: FontData = Arc::new(LEGACY.to_vec());
    let mut before = Text::with_font_directories(&[]);
    before
        .add_shared_file_resource(Arc::clone(&shared), true)
        .unwrap();
    before.add_file_resource(SINGLE, true).unwrap();
    let mut after = Text::with_font_directories(&[]);
    after.add_file_resource(SINGLE, true).unwrap();
    let (id, faces) = after
        .add_shared_file_resource(Arc::clone(&shared), true)
        .unwrap();
    assert_eq!(faces, 1);
    assert_eq!(before.metrics(&request).unwrap(), expected);
    assert_eq!(after.metrics(&request).unwrap(), expected);
    // Shared data is not copied, and removal drops only that registration.
    assert_eq!(Arc::strong_count(&shared), 3);
    assert!(after.remove_resource(id).unwrap());
    assert_eq!(after.metrics(&request).unwrap(), expected);
}

// spec: DEV-FONT-1, WINE-SES-8
#[test]
fn explicit_choices_match_family_names_as_gdi_does() {
    let mut chosen = Text::with_font_directories(&[]);
    chosen.add_file_resource(LEGACY, true).unwrap();
    chosen
        .add_file_resource(include_bytes!("fixtures/font-resource-japanese.ttf"), true)
        .unwrap();
    let mut families = BTreeMap::new();
    families.insert(
        "ＭＳ ゴシック".to_owned(),
        "ADV Resource Fixture".to_owned(),
    );
    chosen.set_overrides(Overrides {
        families,
        antialiased: None,
    });
    let target = chosen.metrics(&font("ADV Resource Fixture")).unwrap();
    // Fullwidth Latin letters fold case too.
    assert_eq!(chosen.metrics(&font("ｍｓ ゴシック")).unwrap(), target);
    assert_eq!(
        chosen.metrics(&font("@ＭＳ ゴシック")).unwrap(),
        chosen.metrics(&font("@ADV Resource Fixture")).unwrap()
    );
    let listed = chosen
        .enumerate(Some("ｍｓ ゴシック"), FontEnumeration::Families)
        .unwrap();
    assert!(!listed.is_empty());
    assert!(
        listed
            .iter()
            .all(|entry| entry.substitute && entry.font.face == "ｍｓ ゴシック")
    );
    assert_eq!(
        Overrides::target(&chosen_index(), "@ｍｓ ゴシック").as_deref(),
        Some("@ADV Resource Fixture")
    );
}
fn chosen_index() -> BTreeMap<String, String> {
    Overrides {
        families: [(
            "ＭＳ ゴシック".to_owned(),
            "ADV Resource Fixture".to_owned(),
        )]
        .into(),
        antialiased: None,
    }
    .index()
}

// spec: DEV-FONT-7
#[test]
fn synthetic_bold_widens_one_pixel_to_the_right_at_every_size() {
    let directory = FixtureDirectory::new();
    std::fs::write(
        directory.0.join("japanese.ttf"),
        include_bytes!("fixtures/font-resource-japanese.ttf"),
    )
    .unwrap();
    let mut text = Text::with_font_directories(std::slice::from_ref(&directory.0));
    // Windows 11 26H2, this font, GGO_GRAY8_BITMAP: at every height bold
    // adds one pixel to the box width, cell advance, average and maximum
    // width; height and both origins stay.
    for height in [-12, -26, -48, -96] {
        let mut regular = font("ADV Japanese Fixture");
        regular.height = height;
        let bold = FontRequest {
            weight: 700,
            ..regular.clone()
        };
        let (r, b) = (
            text.metrics(&regular).unwrap(),
            text.metrics(&bold).unwrap(),
        );
        assert_eq!((b.height, b.ascent), (r.height, r.ascent), "{height}");
        assert_eq!(
            (b.average_width, b.maximum_width),
            (r.average_width + 1, r.maximum_width + 1),
            "{height}"
        );
        for code in [u32::from(b'A'), u32::from(b'B'), 0x3042] {
            let character = Character::Unicode(code);
            let r = text
                .glyph(&regular, glyph(character, GlyphFormat::Gray8))
                .unwrap()
                .metrics;
            let g = text
                .glyph(&bold, glyph(character, GlyphFormat::Gray8))
                .unwrap()
                .metrics;
            assert_eq!(
                (g.height, g.origin_x, g.origin_y, g.advance_x),
                (r.height, r.origin_x, r.origin_y, r.advance_x + 1),
                "{height} {code:#x}"
            );
            assert!((1..=2).contains(&(g.width - r.width)), "{height} {code:#x}");
            assert!(g.origin_y <= b.ascent, "{height} {code:#x}");
        }
    }
}

// spec: DEV-FONT-8
#[test]
fn upright_glyph_boxes_stay_inside_the_font_cell() {
    let directory = FixtureDirectory::new();
    // The Japanese fixture with winAscent 600 below its 700-unit glyph tops
    // and B moved 300 units down, past winDescent 200.
    std::fs::write(
        directory.0.join("clipped.ttf"),
        include_bytes!("fixtures/font-resource-clipped.ttf"),
    )
    .unwrap();
    let mut text = Text::with_font_directories(std::slice::from_ref(&directory.0));
    // Windows 11 26H2, GGO_GRAY8_BITMAP: (tmHeight, tmAscent), then A and B
    // as (gmptGlyphOrigin.y, gmBlackBoxY).
    for (height, cell, a, b) in [
        (-12, (9, 7), (7, 7), (5, 7)),
        (-26, (21, 16), (16, 16), (11, 16)),
        (-48, (39, 29), (29, 29), (20, 30)),
        (-96, (77, 58), (58, 58), (39, 58)),
    ] {
        let mut request = font("ADV Clipped Fixture");
        request.height = height;
        let metrics = text.metrics(&request).unwrap();
        assert_eq!((metrics.height, metrics.ascent), cell, "{height}");
        for (code, expected) in [(b'A', a), (b'B', b)] {
            let character = Character::Unicode(u32::from(code));
            let g = text
                .glyph(&request, glyph(character, GlyphFormat::Gray8))
                .unwrap()
                .metrics;
            assert_eq!((g.origin_y, g.height as i32), expected, "{height} {code}");
            assert!(g.origin_y <= metrics.ascent);
            assert!(g.origin_y - g.height as i32 >= -metrics.descent);
        }
    }
}

// spec: DEV-FONT-9
#[test]
fn substituted_cjk_baseline_comes_from_the_selected_face() {
    let mut bytes = include_bytes!("fixtures/font-resource-japanese.ttf").to_vec();
    // OS/2 at 400: add Windows padding around the fixture's 800/200 em box.
    bytes[474..476].copy_from_slice(&1060u16.to_be_bytes());
    bytes[476..478].copy_from_slice(&340u16.to_be_bytes());
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&bytes, true).unwrap();
    let mut direct = font("ADV Japanese Fixture");
    direct.encoding = Encoding::Japanese;
    direct.height = -16;
    direct.quality = Quality::Monochrome;
    let metrics = text.metrics(&direct).unwrap();
    assert_eq!(
        (metrics.height, metrics.ascent, metrics.descent),
        (22, 17, 5)
    );
    let paint = |text: &mut Text, request: &FontRequest, height: u32| {
        let pitch = 32 * 4;
        let mut pixels = vec![0; (pitch * height) as usize];
        text.paint(
            request,
            Paint {
                input: TextInput::Unicode(&[0x3042]),
                origin: Point { x: 0, y: 0 },
                horizontal: Horizontal::Left,
                vertical: Vertical::Top,
                foreground: [255; 3],
                background: [0; 3],
                opaque_background: false,
                clip: None,
                fill: None,
            },
            Pixels {
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: 32,
                    h: height,
                },
                pitch,
                format: PixelFormat::Bgra32,
                bytes: &mut pixels,
            },
        )
        .unwrap();
        pixels
    };
    let direct_pixels = paint(&mut text, &direct, 32);
    let crop = 32 * 16 * 4;
    assert!(direct_pixels[crop..].iter().any(|&b| b != 0));
    for face in ["Missing Japanese Face", "ＭＳ ゴシック"] {
        let mut request = FontRequest {
            face: face.into(),
            ..direct.clone()
        };
        let resolved = text.resolved_character(&request, 0x3042).unwrap();
        assert_eq!(resolved.family, direct.face);
        for height in [-16, 16] {
            request.height = height;
            let m = text.metrics(&request).unwrap();
            assert_eq!((m.height, m.ascent, m.descent), (16, 13, 3));
            let whole = paint(&mut text, &request, 32);
            assert!(whole[..crop].iter().any(|&b| b != 0));
            assert!(whole[crop..].iter().all(|&b| b == 0));
            assert_eq!(paint(&mut text, &request, 16), whole[..crop]);
        }
        let enumerated = text
            .enumerate(Some(face), FontEnumeration::Families)
            .unwrap();
        assert_eq!(
            (enumerated[0].metrics.height, enumerated[0].metrics.ascent),
            (16, 13)
        );
    }

    text.set_overrides(Overrides {
        families: [("Missing Japanese Face".into(), direct.face.clone())].into(),
        antialiased: None,
    });
    let request = FontRequest {
        face: "Missing Japanese Face".into(),
        ..direct
    };
    assert_eq!(text.metrics(&request).unwrap(), metrics);
    assert_eq!(paint(&mut text, &request, 32), direct_pixels);
}

// spec: WIN32-GDI-18
#[test]
fn rotated_truetype_cells_follow_glyph_orientation() {
    let (mut text, mut request) = loaded();
    request.height = -24;
    for (orientation, expected) in [
        (0, (24, 19, 5, 0)),
        (250, (19, 18, 1, -5)),
        (900, (26, 20, 6, 2)),
        (1800, (24, 19, 5, 0)),
    ] {
        request.glyph_angle = orientation;
        let m = text.metrics(&request).unwrap();
        assert_eq!(
            (m.height, m.ascent, m.descent, m.internal_leading),
            expected
        );
    }
}

/// Tests may execute on another host than the compiler (notably Android).
/// Materialize the authored input on that host and retire only our own files.
struct FixtureDirectory(PathBuf);
impl FixtureDirectory {
    fn new() -> Self {
        // Parallel tests can read the same clock value; the counter keeps
        // their directories apart.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("adv-fonts-{}-{stamp}-{next}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let directory = Self(path);
        std::fs::write(directory.0.join("single.ttf"), SINGLE).unwrap();
        std::fs::write(directory.0.join("collection.ttc"), COLLECTION).unwrap();
        directory
    }
}
impl Drop for FixtureDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture_profile() -> serde_json::Value {
    json!({
        "version": 1,
        "faces": [{
            "id": "two", "path": "collection.ttc",
            "sha256": format!("{:x}", Sha256::digest(COLLECTION)),
            "index": 1, "family": "ADV Collection Two"
        }],
        "rules": [
            {"face": "ADV Resource Fixture", "faces": ["two"]},
            {"face": "Reference", "faces": ["two"]},
            {"default": "interface", "faces": ["two"]}
        ]
    })
}
fn write_profile(directory: &FixtureDirectory, value: &serde_json::Value) -> PathBuf {
    let path = directory.0.join("profile.json");
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    path
}

#[test]
fn strict_profile_pins_collection_faces_rules_sizes_and_guest_precedence() {
    let directory = FixtureDirectory::new();
    let path = write_profile(&directory, &fixture_profile());
    let mut text = Text::with_font_profile(&path).unwrap();
    let faces = text.enumerate(None, FontEnumeration::Families).unwrap();
    assert_eq!(
        faces.len(),
        1,
        "unlisted TTC faces and directory fonts stay isolated"
    );
    assert_eq!(faces[0].font.face, "ADV Collection Two");
    let mut request = font("Reference");
    request.height = 22;
    let resolved = text.resolved_character(&request, 66).unwrap();
    assert_eq!(resolved.family, "ADV Collection Two");
    assert_eq!(resolved.face_index, 1);
    assert_eq!(resolved.sha256, format!("{:x}", Sha256::digest(COLLECTION)));
    assert_eq!(resolved.font_bytes, COLLECTION.len());
    assert_eq!(resolved.em_pixels, 22.0);
    assert_eq!(resolved.cell_pixels, 22);
    assert_eq!(resolved.backend, "portable/skrifa+zeno");
    assert!(!resolved.default_glyph);
    assert_eq!(
        resolved.profile_sha256,
        Some(format!(
            "{:x}",
            Sha256::digest(std::fs::read(&path).unwrap())
        ))
    );
    assert!(
        text.metrics(&font("ADV Collection Two")).is_err(),
        "even loaded families require a declared request rule"
    );
    assert!(text.metrics(&font("missing requested family")).is_err());
    request.default = Some(DefaultFont::Interface);
    assert_eq!(text.resolved_character(&request, 66).unwrap(), resolved);
    request.default = Some(DefaultFont::Console);
    assert!(
        text.metrics(&request).is_err(),
        "default selectors are explicit"
    );

    let request = font("ADV Resource Fixture");
    let before = text.resolved_character(&request, 66).unwrap();
    assert_eq!(before.family, "ADV Collection Two");
    let (id, _) = text.add_resource(SINGLE).unwrap();
    let guest = text.resolved_character(&request, 66).unwrap();
    assert_eq!(guest.family, "ADV Resource Fixture");
    assert_eq!(guest.source, "guest resource");
    assert_eq!(guest.sha256, format!("{:x}", Sha256::digest(SINGLE)));
    assert_eq!(guest.face_index, 0);
    assert!(text.remove_resource(id).unwrap());
    assert_eq!(text.resolved_character(&request, 66).unwrap(), before);

    // Missing coverage keeps the GDI default-glyph contract, while the
    // reference API makes it possible to require coverage for a specific run.
    let missing = text.resolved_character(&request, 0x0378).unwrap();
    assert!(missing.default_glyph);
    assert_eq!(missing.family, "ADV Collection Two");
    assert_eq!(missing.glyph_index, 0);
}

#[test]
fn strict_profile_owns_verified_bytes_across_file_changes_and_cache_invalidation() {
    let directory = FixtureDirectory::new();
    let path = write_profile(&directory, &fixture_profile());
    let mut text = Text::with_font_profile(&path).unwrap();
    std::fs::write(directory.0.join("collection.ttc"), SINGLE).unwrap();
    let request = font("Reference");
    let query = glyph(Character::Unicode(66), GlyphFormat::Gray8);
    let before = text.glyph(&request, query).unwrap();
    assert_eq!(before.metrics.advance_x, 36);
    let (id, _) = text.add_resource(SINGLE).unwrap();
    text.remove_resource(id).unwrap();
    let restored = text.glyph(&request, query).unwrap();
    assert_eq!(restored.metrics, before.metrics);
    assert_eq!(restored.data, before.data);
    let result = Text::with_font_profile(&path);
    assert!(
        matches!(result, Err(TextError::Font(message)) if message.contains("SHA-256 mismatch"))
    );
}

#[test]
fn strict_profile_rejects_missing_or_changed_fonts_and_invalid_replacement_rules() {
    let directory = FixtureDirectory::new();
    for (field, value, error) in [
        ("path", json!("missing.ttf"), "missing.ttf"),
        ("sha256", json!("0".repeat(64)), "SHA-256 mismatch"),
        ("index", json!(99), "collection index"),
        ("family", json!("Wrong family"), "family"),
    ] {
        let mut profile = fixture_profile();
        profile["faces"][0][field] = value;
        let path = write_profile(&directory, &profile);
        assert!(
            matches!(Text::with_font_profile(&path), Err(TextError::Font(message)) if message.contains(error)),
            "bad {field} must fail"
        );
    }
    for (value, error) in [
        (
            json!({"face":"Reference", "faces":["not-listed"]}),
            "not declared",
        ),
        (
            json!({"face":"Reference", "default":"interface", "faces":["two"]}),
            "exactly one",
        ),
        (json!({"face":"Reference", "faces":[]}), "ordered faces"),
        (
            json!({"face":"Reference", "faces":["two"], "typo":true}),
            "unknown",
        ),
    ] {
        let mut profile = fixture_profile();
        profile["rules"] = json!([value]);
        let path = write_profile(&directory, &profile);
        assert!(
            matches!(Text::with_font_profile(&path), Err(TextError::Font(message)) if message.contains(error))
        );
    }
}

#[test]
fn clipping_background_alignment_and_pixel_formats_preserve_storage() {
    let (mut text, request) = loaded();
    for format in [
        PixelFormat::Bgra32,
        PixelFormat::Bgr24,
        PixelFormat::Rgb565,
        PixelFormat::Rgb555,
    ] {
        let pitch = (64 * format.bytes() + 3) & !3;
        let mut bytes = vec![0; pitch as usize * 48 + 16];
        bytes[pitch as usize * 48..].fill(0xcd);
        let paint = Paint {
            input: TextInput::Unicode(&[65, 66]),
            origin: Point { x: 60, y: 36 },
            horizontal: Horizontal::Right,
            vertical: Vertical::Baseline,
            foreground: [255, 255, 255],
            background: [30, 80, 150],
            opaque_background: true,
            clip: Some(TextBox {
                left: 14,
                top: 8,
                right: 56,
                bottom: 36,
            }),
            fill: None,
        };
        text.paint(
            &request,
            paint,
            Pixels {
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 48,
                },
                pitch,
                format,
                bytes: &mut bytes,
            },
        )
        .unwrap();
        let n = format.bytes() as usize;
        assert!(bytes[..pitch as usize * 48].iter().any(|&b| b != 0));
        for y in 0..48 {
            for x in 0..64 {
                let at = y * pitch as usize + x * n;
                if !(14..56).contains(&x) || !(8..36).contains(&y) {
                    assert!(
                        bytes[at..at + n].iter().all(|&b| b == 0),
                        "clip exterior changed at {x},{y}"
                    );
                }
            }
        }
        assert_eq!(&bytes[pitch as usize * 48..], &[0xcd; 16]);
    }
    let mut bytes = [0x22; 64 * 48 * 4];
    let before = bytes;
    let paint = Paint {
        input: TextInput::Unicode(&[0x0627]),
        origin: Point { x: 0, y: 0 },
        horizontal: Horizontal::Left,
        vertical: Vertical::Top,
        foreground: [255; 3],
        background: [0; 3],
        opaque_background: true,
        clip: None,
        fill: Some(TextBox {
            left: 0,
            top: 0,
            right: 64,
            bottom: 48,
        }),
    };
    assert!(
        text.paint(
            &request,
            paint,
            Pixels {
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 48
                },
                pitch: 256,
                format: PixelFormat::Bgra32,
                bytes: &mut bytes
            }
        )
        .is_ok()
    );
    assert!(
        bytes
            .chunks(4)
            .all(|pixel| pixel[..3] == [0; 3] || pixel[..3] == [255; 3]),
        "an unshaped run fills its whole background and inks the glyph"
    );
    assert_ne!(bytes, before);
}

struct Memory(Vec<u8>);
impl SurfaceMemory for Memory {
    fn read(&self, at: u32, length: usize) -> Result<Cow<'_, [u8]>, String> {
        Ok(Cow::Borrowed(&self.0[at as usize..at as usize + length]))
    }
    fn write(&mut self, at: u32, data: &[u8]) -> Result<(), String> {
        self.0[at as usize..at as usize + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn writable(&self, at: u32, length: usize) -> Result<(), String> {
        if at as usize + length <= self.0.len() {
            Ok(())
        } else {
            Err("out of memory".into())
        }
    }
    fn copy(&mut self, source: u32, destination: u32, length: usize) -> Result<(), String> {
        self.0.copy_within(
            source as usize..source as usize + length,
            destination as usize,
        );
        Ok(())
    }
}
#[test]
fn indexed_surface_text_preserves_coverage_and_reuses_scratch_and_glyphs() {
    let (mut text, request) = loaded();
    let mut memory = Memory(vec![0; 65536]);
    let mut store = Surfaces::new(64, 48, 16, 60000, Snapshot::default()).unwrap();
    let id = store
        .create(64, 48, true, PixelFormat::Indexed8, &mut memory)
        .unwrap();
    let palette: [[u8; 4]; 256] = std::array::from_fn(|i| [i as u8, i as u8, i as u8, 0]);
    store.set_palette(id, 0, &palette, &memory).unwrap();
    let paint = Paint {
        input: TextInput::Encoded(b"AB"),
        origin: Point { x: 0, y: 0 },
        horizontal: Horizontal::Left,
        vertical: Vertical::Top,
        foreground: [255; 3],
        background: [0; 3],
        opaque_background: false,
        clip: None,
        fill: None,
    };
    assert!(
        store
            .draw_text(id, &mut memory, &mut text, &request, paint)
            .unwrap()
    );
    let surface = store.get(id).unwrap();
    let mut intermediate = false;
    for y in 0..48 {
        for x in 0..64 {
            let coverage = memory.0[surface.row(x, y) as usize];
            intermediate |= coverage > 0 && coverage < 255;
        }
    }
    assert!(intermediate);
    let growths = store.stats.text_scratch_growths;
    let hits = text.stats().hits;
    store
        .draw_text(id, &mut memory, &mut text, &request, paint)
        .unwrap();
    assert_eq!(store.stats.text_scratch_growths, growths);
    assert!(text.stats().hits >= hits + 2);
}

#[test]
fn installed_japanese_fonts_produce_nonempty_unicode_and_dbcs_glyphs_when_available() {
    let mut text = Text::default();
    let mut request = font("MS Gothic");
    request.height = -24;
    request.encoding = Encoding::Japanese;
    if text.metrics(&request).is_err() {
        return;
    }
    let unicode: Vec<_> = "日本語".encode_utf16().collect();
    let Ok(extent) = text.extent(&request, TextInput::Unicode(&unicode)) else {
        eprintln!("host has no Japanese font coverage; deterministic fixture tests still apply");
        return;
    };
    let dbcs = [0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea];
    assert_eq!(
        text.extent(&request, TextInput::Encoded(&dbcs)).unwrap(),
        extent
    );
    for c in "日本語".chars() {
        let result = text
            .glyph(
                &request,
                glyph(Character::Unicode(u32::from(c)), GlyphFormat::Gray8),
            )
            .unwrap();
        assert!(result.metrics.advance_x > 0);
        assert!(matches!(&result.data, GlyphData::Bitmap(bytes) if bytes.iter().any(|&n| n != 0)));
    }
}

#[test]
fn installed_chinese_dbcs_glyphs_ignore_upper_word_when_available() {
    let mut text = Text::default();
    let mut request = font("黑体");
    request.height = 22;
    request.encoding = Encoding::SimplifiedChinese;
    if text.metrics(&request).is_err() {
        return;
    }
    let query = glyph(Character::Encoded(0xa1ad), GlyphFormat::Gray8);
    let Ok(low_word) = text.glyph(&request, query) else {
        eprintln!("host has no Chinese font coverage; deterministic fixture tests still apply");
        return;
    };
    let unicode = text
        .glyph(
            &request,
            GlyphRequest {
                character: Character::Unicode(0x2026),
                ..query
            },
        )
        .unwrap();
    assert_eq!(low_word.metrics, unicode.metrics);
    assert_eq!(
        low_word.data, unicode.data,
        "CP936 A1AD decodes to horizontal ellipsis"
    );
    for code in [0x00ada1ad, 0x0001a1ad, 0x7fffa1ad, 0xdeada1ad, 0xffffa1ad] {
        let high_word = text
            .glyph(
                &request,
                GlyphRequest {
                    character: Character::Encoded(code),
                    ..query
                },
            )
            .unwrap();
        assert_eq!(low_word.metrics, high_word.metrics);
        assert_eq!(low_word.data, high_word.data);
    }
    let question = text
        .glyph(
            &request,
            GlyphRequest {
                character: Character::Unicode(u32::from(b'?')),
                ..query
            },
        )
        .unwrap();
    for code in [0xb6ff, 0x00ffb6ff, 0x817f] {
        let invalid = text
            .glyph(
                &request,
                GlyphRequest {
                    character: Character::Encoded(code),
                    ..query
                },
            )
            .unwrap();
        assert_eq!(invalid.metrics, question.metrics);
        assert_eq!(
            invalid.data, question.data,
            "GDI substitutes '?' for invalid packed DBCS glyphs"
        );
    }
}

// spec: DEV-FONT-1
#[test]
fn explicit_host_substitution_updates_metrics_and_cached_glyphs() {
    let (mut text, request) = loaded();
    text.add_file_resource(COLLECTION, false).unwrap();
    let query = glyph(Character::Unicode(66), GlyphFormat::Gray8);
    let before = text.glyph(&request, query).unwrap();
    assert_eq!(before.metrics.advance_x, 20);
    text.set_overrides(Overrides {
        families: [(request.face.clone(), "ADV Collection Two".into())].into(),
        antialiased: Some(false),
    });
    assert_eq!(
        text.resolved_character(&request, 66).unwrap().family,
        "ADV Collection Two"
    );
    let after = text.glyph(&request, query).unwrap();
    assert_eq!(after.metrics.advance_x, 36);
    assert_eq!(
        text.extent(&request, TextInput::Unicode(&[66]))
            .unwrap()
            .width,
        36
    );
    assert!(!Arc::ptr_eq(&before, &after));
    text.set_overrides(Overrides::default());
    let restored = text.glyph(&request, query).unwrap();
    assert_eq!(restored.metrics, before.metrics);
    assert_eq!(restored.data, before.data);
}

// spec: DEV-FONT-1
#[test]
fn host_smoothing_changes_paint_without_changing_outline_requests() {
    let (mut text, mut request) = loaded();
    request.quality = Quality::Monochrome;
    let mut images = Vec::new();
    for smooth in [false, true] {
        text.set_overrides(Overrides {
            antialiased: Some(smooth),
            ..Overrides::default()
        });
        let mut bytes = vec![0; 64 * 48 * 4];
        text.paint(
            &request,
            Paint {
                input: TextInput::Unicode(&[65]),
                origin: Point { x: 4, y: 40 },
                horizontal: Horizontal::Left,
                vertical: Vertical::Baseline,
                foreground: [255; 3],
                background: [0; 3],
                opaque_background: false,
                clip: None,
                fill: None,
            },
            Pixels {
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 48,
                },
                pitch: 256,
                format: PixelFormat::Bgra32,
                bytes: &mut bytes,
            },
        )
        .unwrap();
        let partial = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] > 0 && pixel[0] < 255);
        assert_eq!(partial, smooth);
        images.push(
            text.glyph(
                &request,
                glyph(Character::Unicode(65), GlyphFormat::Monochrome),
            )
            .unwrap()
            .data
            .clone(),
        );
    }
    assert_eq!(images[0], images[1]);
}

// spec: DEV-FONT-1 DEV-FONT-8 DEV-FONT-9
#[test]
#[cfg(target_vendor = "apple")]
fn apple_hvgl_outlines_render_without_drift_and_support_all_formats() {
    #[cfg(target_os = "ios")]
    let mut text = Text::default();
    #[cfg(target_os = "macos")]
    let mut text = {
        let dir = std::path::Path::new(
            "/System/Library/PrivateFrameworks/FontServices.framework/Resources/Reserved",
        );
        if !dir.join("PingFangUI.ttc").is_file() {
            return;
        }
        Text::with_font_directories(&[dir.to_path_buf()])
    };

    let mut request = font("PingFang SC");
    request.encoding = Encoding::SimplifiedChinese;
    request.height = -24;

    // Exact match uses the face's Windows cell (1060 + 340 at 1000 upem -> 33 px).
    let metrics = text.metrics(&request).unwrap();
    assert_eq!(metrics.height, 33);

    // Automatic CJK substitution (e.g. SimSun -> PingFang SC) uses the one-em
    // typographic box (DEV-FONT-9).
    let mut sub = request.clone();
    sub.face = "SimSun".into();
    let sub_metrics = text.metrics(&sub).unwrap();
    assert_eq!(sub_metrics.height, 24);
    assert_eq!(
        text.resolved_character(&sub, 0x4E2D).unwrap().family,
        "PingFang SC"
    );

    // Space glyph has no outline contours and must still succeed cleanly.
    let space = text
        .glyph(
            &request,
            glyph(Character::Unicode(0x0020), GlyphFormat::Gray8),
        )
        .unwrap();
    assert_eq!(space.metrics.width, 0);
    assert_eq!(space.metrics.height, 0);
    assert!(space.metrics.advance_x > 0);

    // Non-empty CJK and Latin glyphs must render crisp bitmaps and valid outlines.
    for code in [0x4E2Du32, 0x56FD, 0x6C38, 0x0041, 0x0067, 0x3002] {
        let gray = text
            .glyph(
                &request,
                glyph(Character::Unicode(code), GlyphFormat::Gray8),
            )
            .unwrap();
        assert!(gray.metrics.width > 0 && gray.metrics.height > 0);
        assert!(gray.metrics.origin_y <= metrics.ascent);
        assert!(gray.metrics.origin_y - gray.metrics.height as i32 >= -metrics.descent);
        assert!(matches!(&gray.data, GlyphData::Bitmap(bytes) if bytes.iter().any(|&b| b != 0)));

        let mono = text
            .glyph(
                &request,
                glyph(Character::Unicode(code), GlyphFormat::Monochrome),
            )
            .unwrap();
        assert_eq!(mono.metrics, gray.metrics);
        assert!(matches!(&mono.data, GlyphData::Bitmap(bytes) if bytes.iter().any(|&b| b != 0)));

        for format in [GlyphFormat::QuadraticOutline, GlyphFormat::CubicOutline] {
            let outline = text
                .glyph(&request, glyph(Character::Unicode(code), format))
                .unwrap();
            assert_eq!(outline.metrics, gray.metrics);
            assert!(matches!(
                &outline.data,
                GlyphData::Outline(contours) if !contours.is_empty()
            ));
        }
    }

    // Variable weight axis (`wght`) must produce heavier coverage for bold.
    let regular = text
        .glyph(
            &request,
            glyph(Character::Unicode(0x4E2D), GlyphFormat::Gray8),
        )
        .unwrap();
    let mut bold_request = request.clone();
    bold_request.weight = 700;
    let bold = text
        .glyph(
            &bold_request,
            glyph(Character::Unicode(0x4E2D), GlyphFormat::Gray8),
        )
        .unwrap();
    let sum = |g: &Glyph| match &g.data {
        GlyphData::Bitmap(b) => b.iter().map(|&v| u64::from(v)).sum::<u64>(),
        _ => 0,
    };
    assert!(
        sum(&bold) > sum(&regular),
        "expected bold wght to carry more ink than regular"
    );

    // Synthetic italic and explicit width scaling must render cleanly without drift.
    let mut styled = request.clone();
    styled.italic = true;
    styled.width = 16;
    let styled_glyph = text
        .glyph(
            &styled,
            glyph(Character::Unicode(0x4E2D), GlyphFormat::Gray8),
        )
        .unwrap();
    assert!(styled_glyph.metrics.width > 0 && styled_glyph.metrics.height > 0);
    assert!(styled_glyph.metrics.advance_x > regular.metrics.advance_x);

    // Vertical `@PingFang SC` rotation and GSUB vertical punctuation must work cleanly
    // inside the horizontal cell, while ASCII stays upright with horizontal advance.
    let mut vertical = request.clone();
    vertical.face = "@PingFang SC".into();
    let v_metrics = text.metrics(&vertical).unwrap();
    for code in [0x3002u32, 0xFF0C, 0x82E5, 0x662F, 0x8FD8] {
        let g = text
            .glyph(
                &vertical,
                glyph(Character::Unicode(code), GlyphFormat::Gray8),
            )
            .unwrap();
        assert!(g.metrics.width > 0 && g.metrics.height > 0);
        assert!(
            g.metrics.origin_x >= 0,
            "U+{code:04X} origin_x={} drifted negative",
            g.metrics.origin_x
        );
        assert!(
            g.metrics.origin_y <= v_metrics.ascent,
            "U+{code:04X} origin_y={} above ascent {}",
            g.metrics.origin_y,
            v_metrics.ascent
        );
    }
    let h_ascii = text
        .glyph(
            &request,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8),
        )
        .unwrap();
    let v_ascii = text
        .glyph(
            &vertical,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8),
        )
        .unwrap();
    assert_eq!(v_ascii.metrics, h_ascii.metrics);

    // Paint a full mixed run and confirm pixels land inside the expected row range.
    let mut canvas = vec![0u8; 128 * 32 * 4];
    text.paint(
        &request,
        Paint {
            input: TextInput::Unicode(&[0x4E2D, 0x56FD, 0x0041, 0x0067]),
            origin: Point { x: 4, y: 28 },
            horizontal: Horizontal::Left,
            vertical: Vertical::Baseline,
            foreground: [255, 255, 255],
            background: [0, 0, 0],
            opaque_background: false,
            clip: None,
            fill: None,
        },
        Pixels {
            bounds: Rect {
                x: 0,
                y: 0,
                w: 128,
                h: 32,
            },
            pitch: 128 * 4,
            format: PixelFormat::Bgra32,
            bytes: &mut canvas,
        },
    )
    .unwrap();
    assert!(canvas.iter().any(|&b| b != 0));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_pingfang_hvgl_matches_cff_metrics_and_origins() {
    let hvgl_dir = std::path::Path::new(
        "/System/Library/PrivateFrameworks/FontServices.framework/Resources/Reserved",
    );
    if !hvgl_dir.join("PingFangUI.ttc").is_file() {
        return;
    }
    let mut cff_text = Text::default();
    let mut hvgl_text = Text::with_font_directories(&[hvgl_dir.to_path_buf()]);
    let mut request = font("PingFang SC");
    request.encoding = Encoding::SimplifiedChinese;
    request.height = -24;

    if cff_text
        .resolved_character(&request, 0x4E2D)
        .unwrap()
        .family
        != "PingFang SC"
    {
        return;
    }
    for code in [0x4E2Du32, 0x56FD, 0x6C38, 0x0041, 0x0067, 0x3002] {
        let a = cff_text
            .glyph(
                &request,
                glyph(Character::Unicode(code), GlyphFormat::Gray8),
            )
            .unwrap();
        let b = hvgl_text
            .glyph(
                &request,
                glyph(Character::Unicode(code), GlyphFormat::Gray8),
            )
            .unwrap();
        assert_eq!(
            a.metrics.advance_x, b.metrics.advance_x,
            "advance_x U+{code:04X}"
        );
        assert_eq!(
            a.metrics.advance_y, b.metrics.advance_y,
            "advance_y U+{code:04X}"
        );
        assert!(
            (a.metrics.origin_x - b.metrics.origin_x).abs() <= 1,
            "origin_x drift U+{code:04X}: cff={} hvgl={}",
            a.metrics.origin_x,
            b.metrics.origin_x
        );
        assert!(
            (a.metrics.origin_y - b.metrics.origin_y).abs() <= 1,
            "origin_y drift U+{code:04X}: cff={} hvgl={}",
            a.metrics.origin_y,
            b.metrics.origin_y
        );
        assert!(
            (a.metrics.width as i32 - b.metrics.width as i32).abs() <= 1,
            "width drift U+{code:04X}: cff={} hvgl={}",
            a.metrics.width,
            b.metrics.width
        );
        assert!(
            (a.metrics.height as i32 - b.metrics.height as i32).abs() <= 1,
            "height drift U+{code:04X}: cff={} hvgl={}",
            a.metrics.height,
            b.metrics.height
        );
    }
}

// spec: DEV-FONT-10
#[test]
fn vertical_faces_place_rotated_glyphs_inside_the_cell_and_keep_ascii_upright() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(include_bytes!("fixtures/font-resource-japanese.ttf"), true)
        .unwrap();
    text.add_file_resource(
        include_bytes!("fixtures/font-resource-japanese-cff.otf"),
        true,
    )
    .unwrap();

    for (family, ascent, descent) in [
        ("ADV Japanese Fixture", 26, 6),
        ("ADV Japanese CFF Fixture", 28, 4),
    ] {
        let mut horizontal = font(family);
        horizontal.encoding = Encoding::Japanese;
        horizontal.height = -32;
        let mut vertical = horizontal.clone();
        vertical.face = format!("@{family}");

        let h_kana = text
            .glyph(
                &horizontal,
                glyph(Character::Unicode(0x3042), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics;
        let v_kana = text
            .glyph(
                &vertical,
                glyph(Character::Unicode(0x3042), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics;
        assert_eq!(v_kana.width, h_kana.height, "{family}: rotated width");
        assert_eq!(v_kana.height, h_kana.width, "{family}: rotated height");
        assert!(
            v_kana.origin_x >= 0,
            "{family}: origin_x={} must stay inside positive horizontal cell",
            v_kana.origin_x
        );
        assert!(
            v_kana.origin_y <= ascent,
            "{family}: origin_y={} above ascent {ascent}",
            v_kana.origin_y
        );
        assert!(
            v_kana.origin_y - v_kana.height as i32 >= -descent,
            "{family}: bottom below -descent"
        );
        let [h_lone, v_lone] = [&horizontal, &vertical].map(|request| {
            text.glyph(
                request,
                glyph(Character::Unicode(0xd840), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics
        });
        assert_eq!(v_lone, h_lone, "{family}: an unpaired surrogate is upright");
        // Expected Windows translation: x' = -y + typo_ascent, y' = x - typo_descent.
        assert!((v_kana.origin_x - (ascent - h_kana.origin_y)).abs() <= 1);
        assert!((v_kana.origin_y - (h_kana.origin_x + h_kana.width as i32 - descent)).abs() <= 1);

        // Orientation 2700 cancels the +90° @-face rotation back to upright,
        // translating the origin by (-descent, -ascent) just as Windows GDI does.
        let mut vertical_270 = vertical.clone();
        vertical_270.baseline_angle = 2700;
        vertical_270.glyph_angle = 2700;
        let v_kana_270 = text
            .glyph(
                &vertical_270,
                glyph(Character::Unicode(0x3042), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics;
        assert_eq!(
            v_kana_270.width, h_kana.width,
            "{family}: 270° upright width"
        );
        assert_eq!(
            v_kana_270.height, h_kana.height,
            "{family}: 270° upright height"
        );
        assert!(
            (v_kana_270.origin_x - (h_kana.origin_x - descent)).abs() <= 1,
            "{family}: 270° origin_x={}",
            v_kana_270.origin_x
        );
        assert!(
            (v_kana_270.origin_y - (h_kana.origin_y - ascent)).abs() <= 1,
            "{family}: 270° origin_y={}",
            v_kana_270.origin_y
        );
        assert_eq!(v_kana_270.advance_x, 0);
        assert_eq!(v_kana_270.advance_y, h_kana.advance_x);

        // Scaling MAT2 scales the vertical-origin translation along with the outline.
        let scaled = text
            .glyph(
                &vertical,
                GlyphRequest {
                    character: Character::Unicode(0x3042),
                    format: GlyphFormat::Gray8,
                    hinted: true,
                    transform: Transform {
                        xx: 2 << 16,
                        xy: 0,
                        yx: 0,
                        yy: 2 << 16,
                    },
                },
            )
            .unwrap()
            .metrics;
        assert!((scaled.origin_x - v_kana.origin_x * 2).abs() <= 2);
        assert!((scaled.origin_y - v_kana.origin_y * 2).abs() <= 2);

        // ASCII stays unrotated and keeps its horizontal advance in `@`-faces.
        for code in [0x0041u32, 0x0020] {
            let h_ascii = text
                .glyph(
                    &horizontal,
                    glyph(Character::Unicode(code), GlyphFormat::Gray8),
                )
                .unwrap()
                .metrics;
            let v_ascii = text
                .glyph(
                    &vertical,
                    glyph(Character::Unicode(code), GlyphFormat::Gray8),
                )
                .unwrap()
                .metrics;
            assert_eq!(
                v_ascii, h_ascii,
                "{family}: ASCII U+{code:04X} must not rotate"
            );
        }
    }
}

/// Patch `OS/2.xAvgCharWidth` and `hmtx` advance for `glyph_index` in a TTF fixture.
fn with_metrics(font: &[u8], x_avg: i16, glyph_advances: &[(usize, u16)]) -> Vec<u8> {
    let mut font = font.to_vec();
    let table_offset = |bytes: &[u8], tag: &[u8]| {
        let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        (0..count)
            .map(|i| 12 + i * 16)
            .find(|&at| &bytes[at..at + 4] == tag)
            .map(|at| u32::from_be_bytes(bytes[at + 8..at + 12].try_into().unwrap()) as usize)
            .unwrap()
    };
    let os2 = table_offset(&font, b"OS/2");
    font[os2 + 2..os2 + 4].copy_from_slice(&x_avg.to_be_bytes());
    let hmtx = table_offset(&font, b"hmtx");
    for &(glyph_index, advance) in glyph_advances {
        let at = hmtx + glyph_index * 4;
        font[at..at + 2].copy_from_slice(&advance.to_be_bytes());
    }
    font
}

// spec: DEV-FONT-11 DEV-FONT-7 DEV-FONT-10
#[test]
fn duospace_cjk_substitutes_fit_halfwidth_and_fullwidth_cells() {
    let japanese = include_bytes!("fixtures/font-resource-japanese.ttf");
    // Give the fixture an em-wide xAvgCharWidth (like Noto CJK / Heiti SC),
    // keep 'A' (glyph 2) wide at 0.8 em, and narrow 'B' (glyph 3) to 0.3 em.
    let fixture = with_metrics(
        &declaring(japanese, 1 | (1 << 17) | (1 << 18)),
        1000,
        &[(3, 300)],
    );
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&fixture, true).unwrap();
    // Simulate a Wine session catalog mapping missing Windows families to the host CJK face.
    text.set_font_replacements(&FontReplacements {
        files: Vec::new(),
        families: vec![
            (
                vec!["SimSun".into(), "宋体".into()],
                vec!["ADV Japanese Fixture".into()],
            ),
            (
                vec!["MS Gothic".into(), "ＭＳ ゴシック".into()],
                vec!["ADV Japanese Fixture".into()],
            ),
        ],
    });

    let mut exact = font("ADV Japanese Fixture");
    exact.height = -24;
    exact.encoding = Encoding::SimplifiedChinese;
    let exact_a = text
        .glyph(
            &exact,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8),
        )
        .unwrap()
        .metrics;
    let exact_b = text
        .glyph(
            &exact,
            glyph(Character::Unicode(0x0042), GlyphFormat::Gray8),
        )
        .unwrap()
        .metrics;
    assert_eq!(exact_a.advance_x, 19);
    assert_eq!(exact_b.advance_x, 7);

    // Exact match with FIXED_PITCH and missing proportional CJK keep their natural advances.
    let mut exact_fixed = exact.clone();
    exact_fixed.pitch = Pitch::Fixed;
    assert_eq!(
        text.glyph(
            &exact_fixed,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8)
        )
        .unwrap()
        .metrics
        .advance_x,
        19
    );
    let mut missing_prop = exact.clone();
    missing_prop.face = "MS PGothic".into();
    missing_prop.pitch = Pitch::Fixed;
    assert_eq!(
        text.glyph(
            &missing_prop,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8)
        )
        .unwrap()
        .metrics
        .advance_x,
        19
    );

    // Automatic substitutes for 1:2 Windows CJK families use 0.5 em / 1.0 em advances
    // and fit wide outlines inside the halfwidth cell while centering narrow ones.
    for (face, encoding) in [
        ("SimSun", Encoding::SimplifiedChinese),
        ("宋体", Encoding::SimplifiedChinese),
        ("SimHei", Encoding::SimplifiedChinese),
        ("黑体", Encoding::SimplifiedChinese),
        ("MS Gothic", Encoding::Japanese),
        ("ＭＳ ゴシック", Encoding::Japanese),
    ] {
        let mut req = font(face);
        req.height = -24;
        req.encoding = encoding;
        let metrics = text.metrics(&req).unwrap();
        assert_eq!(metrics.average_width, 12, "{face}");
        assert_eq!(metrics.maximum_width, 24, "{face}");
        assert!(!metrics.variable_pitch, "{face}");

        let a = text
            .glyph(&req, glyph(Character::Unicode(0x0041), GlyphFormat::Gray8))
            .unwrap()
            .metrics;
        assert_eq!(a.advance_x, 12, "{face}: 'A' halfwidth advance");
        assert!(a.origin_x >= 0, "{face}: 'A' origin_x={}", a.origin_x);
        assert!(
            a.origin_x + a.width as i32 <= 12,
            "{face}: 'A' right edge {} exceeds 12",
            a.origin_x + a.width as i32
        );
        assert!(
            a.width < exact_a.width,
            "{face}: wide 'A' outline must condense"
        );
        let abc = text
            .character_abc_widths(&req, &[Character::Unicode(0x0041)])
            .unwrap();
        assert!(abc[0].left >= 0 && abc[0].right >= 0, "{face}: {abc:?}");
        assert_eq!(abc[0].left + abc[0].ink as i32 + abc[0].right, 12);

        let b = text
            .glyph(&req, glyph(Character::Unicode(0x0042), GlyphFormat::Gray8))
            .unwrap()
            .metrics;
        assert_eq!(b.advance_x, 12, "{face}: 'B' halfwidth advance");
        assert_eq!(
            b.width, exact_b.width,
            "{face}: narrow 'B' must not stretch"
        );
        assert!(
            b.origin_x > exact_b.origin_x && b.origin_x + b.width as i32 <= 12,
            "{face}: narrow 'B' must center inside [0, 12], got origin={} width={}",
            b.origin_x,
            b.width
        );

        let kana = text
            .glyph(&req, glyph(Character::Unicode(0x3042), GlyphFormat::Gray8))
            .unwrap()
            .metrics;
        assert_eq!(kana.advance_x, 24, "{face}: fullwidth advance");
        assert!(kana.origin_x >= 0 && kana.origin_x + kana.width as i32 <= 24);
    }

    // Explicit lfWidth = em/2 keeps xscale = 1.0 even when substitute xAvgCharWidth == 1.0 em.
    let mut half_width = font("宋体");
    half_width.height = -24;
    half_width.width = 12;
    half_width.encoding = Encoding::SimplifiedChinese;
    assert_eq!(text.metrics(&half_width).unwrap().average_width, 12);
    assert_eq!(
        text.extent(&half_width, TextInput::Unicode(&[0x0041, 0x3042]))
            .unwrap()
            .width,
        36
    );

    // Synthetic bold widens the fitted halfwidth cell by 1 px to the right (DEV-FONT-7).
    let mut bold = font("宋体");
    bold.height = -24;
    bold.weight = 700;
    bold.encoding = Encoding::SimplifiedChinese;
    let bold_metrics = text.metrics(&bold).unwrap();
    assert_eq!(
        (bold_metrics.average_width, bold_metrics.maximum_width),
        (13, 25)
    );
    let bold_a = text
        .glyph(&bold, glyph(Character::Unicode(0x0041), GlyphFormat::Gray8))
        .unwrap()
        .metrics;
    assert_eq!(bold_a.advance_x, 13);
    assert!(bold_a.origin_x >= 0 && bold_a.origin_x + bold_a.width as i32 <= 13);

    // Vertical `@宋体` keeps ASCII upright and fitted into the halfwidth cell (DEV-FONT-10).
    let mut vertical = font("@宋体");
    vertical.height = -24;
    vertical.encoding = Encoding::SimplifiedChinese;
    let v_a = text
        .glyph(
            &vertical,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8),
        )
        .unwrap()
        .metrics;
    assert_eq!(v_a.advance_x, 12);
    assert!(v_a.origin_x >= 0 && v_a.origin_x + v_a.width as i32 <= 12);

    // Explicit host override keeps the chosen face's natural advances and outlines.
    text.set_overrides(Overrides {
        families: BTreeMap::from([("宋体".into(), "ADV Japanese Fixture".into())]),
        antialiased: None,
    });
    let mut overridden = font("宋体");
    overridden.height = -24;
    overridden.encoding = Encoding::SimplifiedChinese;
    assert_eq!(
        text.glyph(
            &overridden,
            glyph(Character::Unicode(0x0041), GlyphFormat::Gray8)
        )
        .unwrap()
        .metrics,
        exact_a
    );
}

// spec: DEV-FONT-11
#[cfg(target_os = "macos")]
#[test]
fn duospace_cjk_substitutes_preserve_fullwidth_punctuation_and_fit_wide_latin() {
    let mut text = Text::default();
    let mut req = font("宋体");
    req.height = -24;
    req.encoding = Encoding::SimplifiedChinese;
    if text.resolved_character(&req, 0x6C49).map_or(true, |r| {
        r.family.eq_ignore_ascii_case("SimSun") || r.family == "宋体"
    }) {
        return;
    }
    let metrics = text.metrics(&req).unwrap();
    assert_eq!(metrics.average_width, 12);
    assert!(!metrics.variable_pitch);

    for ch in [' ', 'i', 'l', 'a', 'e', '0', 'A', 'M', 'W', '(', ')'] {
        let g = text
            .glyph(
                &req,
                glyph(Character::Unicode(u32::from(ch)), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics;
        assert_eq!(g.advance_x, 12, "ASCII {ch:?} advance");
        assert!(
            g.origin_x >= 0 && g.origin_x + g.width as i32 <= 12,
            "ASCII {ch:?} box [{}, {}] exceeds [0, 12]",
            g.origin_x,
            g.origin_x + g.width as i32
        );
    }
    for ch in ['汉', '。', '—', '…', '“', '※', '○', '♪'] {
        let g = text
            .glyph(
                &req,
                glyph(Character::Unicode(u32::from(ch)), GlyphFormat::Gray8),
            )
            .unwrap()
            .metrics;
        assert_eq!(g.advance_x, 24, "CJK {ch:?} advance");
        assert!(
            g.origin_x >= 0 && g.origin_x + g.width as i32 <= 24,
            "CJK {ch:?} box [{}, {}] exceeds [0, 24]",
            g.origin_x,
            g.origin_x + g.width as i32
        );
    }
}

// spec: DEV-FONT-4 DEV-FONT-11
#[test]
fn extended_enumeration_keeps_named_substitutes_without_os2_codepage_bits() {
    // A font whose OS/2 ulCodePageRange1 is zero still backs named missing
    // families under explicit charsets, and backs full-enumeration Windows
    // families whose charset its cmap covers.
    let latin_no_cp = declaring(SINGLE, 0);
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&latin_no_cp, true).unwrap();

    let named = text
        .enumerate(
            Some("宋体"),
            FontEnumeration::FamiliesEx(Encoding::SimplifiedChinese),
        )
        .unwrap();
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].font.face, "宋体");
    assert_eq!(named[0].font.encoding, Encoding::SimplifiedChinese);
    assert_eq!(named[0].script, "Chinese GB2312");
    assert_eq!(named[0].font.pitch, Pitch::Fixed);
    assert_eq!(named[0].metrics.average_width, 8);
    assert!(!named[0].metrics.variable_pitch);
    assert!(named[0].substitute);

    // Full enumeration does not fabricate CJK families when no face maps CJK.
    assert!(
        text.enumerate(
            None,
            FontEnumeration::FamiliesEx(Encoding::SimplifiedChinese),
        )
        .unwrap()
        .is_empty()
    );

    // When a face maps Japanese ('あ') even without OS/2 bits, full enumeration
    // lists missing standard Japanese Windows families through it.
    let jp_no_cp = declaring(include_bytes!("fixtures/font-resource-japanese.ttf"), 0);
    let mut jp_text = Text::with_font_directories(&[]);
    jp_text.add_file_resource(&jp_no_cp, true).unwrap();
    let full_jp = jp_text
        .enumerate(None, FontEnumeration::FamiliesEx(Encoding::Japanese))
        .unwrap();
    assert!(
        full_jp
            .iter()
            .any(|row| row.substitute && row.font.face == "MS Gothic")
    );
}

/// Remove a single SFNT table directory entry from a standalone TrueType font.
fn strip_table(bytes: &[u8], tag: &[u8; 4]) -> Vec<u8> {
    let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let kept: Vec<&[u8; 16]> = bytes[12..12 + count * 16]
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|entry| &entry[..4] != tag)
        .collect();
    assert_eq!(kept.len() + 1, count, "table {tag:?} must exist in fixture");
    let new_count = kept.len() as u16;
    let power: u16 = 1 << new_count.ilog2();
    let mut out = bytes[..12].to_vec();
    out[4..6].copy_from_slice(&new_count.to_be_bytes());
    out[6..8].copy_from_slice(&(power * 16).to_be_bytes());
    out[8..10].copy_from_slice(&(power.ilog2() as u16).to_be_bytes());
    out[10..12].copy_from_slice(&(new_count * 16 - power * 16).to_be_bytes());
    out.resize(12 + kept.len() * 16, 0);
    for (index, entry) in kept.into_iter().enumerate() {
        let offset = u32::from_be_bytes(entry[8..12].try_into().unwrap()) as usize;
        let length = u32::from_be_bytes(entry[12..16].try_into().unwrap()) as usize;
        let start = out.len() as u32;
        let slot = &mut out[12 + index * 16..12 + (index + 1) * 16];
        slot.copy_from_slice(entry);
        slot[8..12].copy_from_slice(&start.to_be_bytes());
        out.extend_from_slice(&bytes[offset..offset + length]);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

// spec: WIN32-GDI-12
#[test]
fn outline_metrics_and_signature_fall_back_when_os2_is_missing() {
    let without_os2 = strip_table(SINGLE, b"OS/2");
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(&without_os2, true).unwrap();

    let mut request = font("ADV Resource Fixture");
    let m = text.outline_metrics(&request).unwrap();
    assert_eq!(m.em_units, 1000);
    assert_eq!((m.ascent, m.descent, m.line_gap), (32, -8, 0));
    assert_eq!((m.mac_ascent, m.mac_descent, m.mac_line_gap), (32, -8, 0));
    assert_eq!(m.panose, [0; 10]);
    assert_eq!(m.selection, 0x40);
    assert_eq!(m.embedding, 0);
    assert_eq!((m.cap_height, m.x_height), (0, 0));
    assert_eq!((m.strikeout_size, m.strikeout_position), (0, 0));
    assert_eq!(m.subscript_size, Point { x: 0, y: 0 });
    assert_eq!(m.superscript_size, Point { x: 0, y: 0 });

    let (_, wide) = text.unicode_metrics(&request).unwrap();
    assert_eq!(wide, [0x20, 0x42, 0x1f, 0x20]);
    assert_eq!(text.signature(&request).unwrap(), FontSignature::default());
    assert_eq!(text.language_info(&request).unwrap(), 0);

    // Simulated styles still apply when OS/2 is absent.
    request.italic = true;
    request.underline = true;
    request.weight = 700;
    assert_eq!(text.outline_metrics(&request).unwrap().selection, 0x63);

    // Full enumeration lists the face and its request resolves back to working outline metrics.
    let enumerated = text
        .enumerate(None, FontEnumeration::FamiliesEx(Encoding::Automatic))
        .unwrap();
    assert!(
        enumerated
            .iter()
            .any(|entry| entry.font.face == "ADV Resource Fixture")
    );
    for entry in enumerated {
        let mut req = entry.font;
        req.height = -24;
        assert!(text.outline_metrics(&req).is_ok());
        assert!(text.unicode_metrics(&req).is_ok());
        assert!(text.signature(&req).is_ok());
    }
}

// spec: WIN32-GDI-12
#[test]
#[cfg(target_os = "macos")]
fn enumerated_macos_system_fonts_provide_outline_and_unicode_metrics() {
    let mut text = Text::default();
    text.set_language("zh-Hans");
    let enumerated = text
        .enumerate(None, FontEnumeration::FamiliesEx(Encoding::Automatic))
        .unwrap();
    assert!(!enumerated.is_empty());
    let mut checked_faces = BTreeSet::new();
    for entry in enumerated {
        if !checked_faces.insert(entry.font.face.clone()) {
            continue;
        }
        let mut req = entry.font;
        req.height = -24;
        text.outline_metrics(&req)
            .unwrap_or_else(|err| panic!("outline_metrics failed for {:?}: {err}", req.face));
        text.unicode_metrics(&req)
            .unwrap_or_else(|err| panic!("unicode_metrics failed for {:?}: {err}", req.face));
        text.signature(&req)
            .unwrap_or_else(|err| panic!("signature failed for {:?}: {err}", req.face));
    }
}

// spec: DEV-FONT-4
#[test]
fn catalog_substitute_without_requested_cjk_glyph_keeps_regional_fallback() {
    let japanese: &[u8] = include_bytes!("fixtures/font-resource-japanese.ttf");
    for fonts in [[japanese, SINGLE], [SINGLE, japanese]] {
        let mut text = Text::with_font_directories(&[]);
        for bytes in fonts {
            text.add_file_resource(bytes, true).unwrap();
        }
        text.set_font_replacements(&FontReplacements {
            files: Vec::new(),
            families: vec![(vec!["SimSun".into()], vec!["ADV Resource Fixture".into()])],
        });
        let mut request = font("SimSun");
        assert_eq!(
            text.resolved_character(&request, 65).unwrap().family,
            "ADV Resource Fixture"
        );
        request.encoding = Encoding::Japanese;
        assert_eq!(
            text.resolved_character(&request, 65).unwrap().family,
            "ADV Japanese Fixture"
        );
        let rows = text
            .enumerate(None, FontEnumeration::FamiliesEx(Encoding::Japanese))
            .unwrap();
        assert!(
            rows.iter()
                .any(|row| row.substitute && row.font.face == "SimSun")
        );
    }
}

// spec: DEV-FONT-4, DEV-FONT-1
#[test]
fn automatic_replacements_preserve_requested_logical_face_name() {
    let japanese = include_bytes!("fixtures/font-resource-japanese.ttf");
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(japanese, true).unwrap();
    text.add_file_resource(SINGLE, true).unwrap();
    text.set_font_replacements(&FontReplacements {
        files: Vec::new(),
        families: vec![(
            vec!["MS Gothic".into(), "ＭＳ ゴシック".into()],
            vec!["ADV Japanese Fixture".into()],
        )],
    });

    for requested in ["MS Gothic", "ＭＳ ゴシック", "@ＭＳ ゴシック"] {
        let mut req = font(requested);
        req.height = -24;
        req.encoding = Encoding::Japanese;
        assert_eq!(text.logical_font(&req).unwrap().face, requested);
        assert_eq!(
            text.resolved_character(&req, 0x3042).unwrap().family,
            "ADV Japanese Fixture"
        );
    }

    let mut default_req = font("");
    default_req.default = Some(DefaultFont::System);
    default_req.height = 0;
    assert!(!text.logical_font(&default_req).unwrap().face.is_empty());

    // Explicit host overrides still replace the logical face name.
    text.set_overrides(Overrides {
        families: [("ＭＳ ゴシック".into(), "ADV Resource Fixture".into())].into(),
        antialiased: None,
    });
    let mut overridden = font("ＭＳ ゴシック");
    overridden.height = -24;
    overridden.encoding = Encoding::Japanese;
    assert_eq!(
        text.logical_font(&overridden).unwrap().face,
        "ADV Resource Fixture"
    );
}

// spec: DEV-FONT-4
#[test]
fn thin_requests_for_missing_windows_families_select_the_regular_substitute() {
    let host = FixtureDirectory::new();
    for weight in [100, 400] {
        std::fs::write(
            host.0.join(format!("weight-{weight}.ttf")),
            weighted(SINGLE, weight),
        )
        .unwrap();
    }
    let mut text = Text::with_font_directories(std::slice::from_ref(&host.0));
    let mut selected = |face: &str, weight| {
        let request = FontRequest {
            weight,
            ..font(face)
        };
        text.metrics(&request).unwrap().weight
    };
    for face in ["Microsoft YaHei", "微软雅黑", "@SimHei", "ＭＳ ゴシック"] {
        assert_eq!(selected(face, 100), 400, "{face}");
    }
    // Families the host has, and families Windows lacks, keep the request.
    assert_eq!(selected("ADV Resource Fixture", 100), 100);
    assert_eq!(selected("Absent Family", 100), 100);

    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("ＭＳ ゴシック");
    let (name, _, _) = encoding_rs::GBK.decode(&bytes);
    let request = FontRequest {
        weight: 100,
        encoding: Encoding::SimplifiedChinese,
        ..font(&name)
    };
    text.set_ansi_encoding(Encoding::SimplifiedChinese);
    assert_eq!(text.metrics(&request).unwrap().weight, 400);
    assert_eq!(text.logical_font(&request).unwrap().face, name);
}

// spec: DEV-FONT-4
#[test]
fn outline_metrics_name_the_family_enumeration_listed() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(SINGLE, true).unwrap();
    text.set_font_replacements(&FontReplacements {
        files: Vec::new(),
        families: vec![(vec!["Segoe UI".into()], vec!["ADV Resource Fixture".into()])],
    });
    // A catalog substitute, a generic one and an installed family.
    for requested in ["Segoe UI", "Absent Family", "ADV Resource Fixture"] {
        let listed = text
            .enumerate(
                Some(requested),
                FontEnumeration::FamiliesEx(Encoding::Automatic),
            )
            .unwrap();
        assert_eq!(listed[0].font.face, requested);
        let names = text.outline_metrics(&font(requested)).unwrap().names;
        assert_eq!(names[0], requested);
        assert_eq!(names[1], listed[0].full_name);
    }
    let vertical = text.outline_metrics(&font("@Segoe UI")).unwrap();
    assert_eq!(vertical.names[0], "@Segoe UI");
    for alias in ["MS Shell Dlg", "Helv", "Arial CYR"] {
        assert_eq!(
            text.outline_metrics(&font(alias)).unwrap().names[0],
            "ADV Resource Fixture"
        );
    }
}

// spec: DEV-FONT-3, DEV-FONT-4
#[test]
fn outline_metrics_name_an_installed_family_as_enumeration_does() {
    let mut text = Text::with_font_directories(&[]);
    text.add_file_resource(LEGACY, true).unwrap();
    for language in ["ja-JP", "zh-Hans"] {
        text.set_language(language);
        // Either language's legacy name, the typographic one and a vertical face.
        for requested in [
            "ADV Resource Fixture Medium",
            "测试字体 Medium",
            "ADV Resource Fixture",
            "@测试字体 Medium",
        ] {
            let listed = text
                .enumerate(Some(requested), FontEnumeration::Families)
                .unwrap();
            assert_eq!(listed[0].font.face, requested);
            let names = text.outline_metrics(&font(requested)).unwrap().names;
            assert_eq!(names[0], requested);
        }
    }
    // An alias reports the real family in the guest UI language.
    let alias = text.outline_metrics(&font("MS Shell Dlg")).unwrap();
    assert_eq!(alias.names[0], "测试字体 Medium");
}

// spec: DEV-FONT-13
#[test]
fn families_nothing_provides_are_reported_without_bitmap_or_catalog_families() {
    let host = FixtureDirectory::new();
    let mut text = Text::with_font_directories(std::slice::from_ref(&host.0));
    text.set_font_replacements(&FontReplacements {
        files: Vec::new(),
        families: vec![(
            vec!["MS Gothic".into()],
            vec!["ADV Resource Fixture".into()],
        )],
    });
    let mut overrides = Overrides::default();
    overrides
        .families
        .insert("Chosen Face".into(), "Absent Target".into());
    text.set_overrides(overrides);
    for face in [
        "ADV Resource Fixture",
        "MS Gothic",
        "System",
        "Commercial Face",
        "@Commercial Face",
        "Chosen Face",
        "",
    ] {
        text.metrics(&font(face)).unwrap();
    }
    assert_eq!(
        text.unresolved_families().iter().collect::<Vec<_>>(),
        ["Absent Target", "Commercial Face"]
    );
}
