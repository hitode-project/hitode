use super::*;
use crate::text_records::{DrawnGlyph, Effect, Map, MovedPixels, Overwrite, Resource};

fn plane(bits: u32, stride: i32) -> Plane {
    Plane {
        bits,
        stride,
        bpp: 32,
        origin: [0, 0],
        size: [stride.abs() / 4, 64],
    }
}

/// A line of `text` at `(x, 20)` on `plane`, each glyph 10 wide with ink
/// rows 8..20, and a space without ink.
fn line(sequence: u64, plane: Plane, x: i32, text: &str) -> TextRecord {
    let glyphs = text
        .chars()
        .enumerate()
        .map(|(i, c)| {
            let left = x + 10 * i as i32;
            DrawnGlyph {
                code: Code::Unicode(u32::from(c)),
                origin: [left, 20],
                ink: if c == ' ' {
                    [left, 20, left, 20]
                } else {
                    [left + 1, 8, left + 9, 20]
                },
            }
        })
        .collect();
    TextRecord::Line(DrawnLine {
        sequence,
        thread: 1,
        caller: 0,
        dc: 1,
        plane: Some(plane),
        font: 0,
        face: String::new(),
        height: -16,
        clip: None,
        glyphs,
    })
}

fn moved(
    kind: MoveKind,
    destination: Store,
    rect: [i32; 4],
    source: Store,
    map: Map,
) -> TextRecord {
    TextRecord::Move(MovedPixels {
        sequence: 0,
        thread: 1,
        kind,
        destination,
        rect,
        source,
        map: Some(map),
    })
}

fn overwrite(store: Store, rect: [i32; 4]) -> TextRecord {
    TextRecord::Overwrite(Overwrite {
        sequence: 0,
        thread: 1,
        store,
        rect,
        effect: Effect::Cleared,
    })
}

/// The text of each run `rect` of `store` holds, and whether it is complete.
fn shown(evidence: &Evidence, store: Store, rect: [i32; 4]) -> Vec<(String, bool, [i64; 2])> {
    evidence
        .runs(store, rect)
        .into_iter()
        .map(|run| {
            let text = run
                .glyphs
                .iter()
                .map(|(_, code)| match code {
                    Code::Unicode(c) => char::from_u32(*c).unwrap(),
                    _ => '?',
                })
                .collect();
            (text, run.complete, run.at)
        })
        .collect()
}

const ALL: [i32; 4] = [0, 0, 1000, 1000];

// spec: WINE-UNIX-8 WINE-UNIX-12
#[test]
fn a_drawn_line_is_shown_where_it_was_drawn() {
    let dib = Store::Memory(plane(0x10000, 1024));
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, plane(0x10000, 1024), 4, "A B"));
    assert_eq!(shown(&evidence, dib, ALL), [("A B".into(), true, [4, 20])]);
    let clipped = &evidence.runs(dib, [6, 0, 100, 100])[0];
    assert_eq!(
        clipped.statement.as_deref(),
        Some(&[Code::Unicode(65), Code::Unicode(32), Code::Unicode(66)][..])
    );
    assert_eq!(
        clipped.glyphs.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
        [1, 2]
    );
    // A query that cuts the first glyph holds only the rest.
    assert_eq!(
        shown(&evidence, dib, [6, 0, 100, 100]),
        [(" B".into(), false, [4, 20])]
    );
    // A query holding only the space shows nothing.
    assert_eq!(shown(&evidence, dib, [14, 0, 24, 100]), []);
}

// spec: WINE-UNIX-8
#[test]
fn copies_carry_whole_glyphs_and_replace_what_they_cover() {
    let dib = plane(0x10000, 1024);
    let window = Store::Memory(plane(0x80000, 800));
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, dib, 0, "AB"));
    evidence.follow(&line(2, plane(0x80000, 800), 100, "Z"));
    // BitBlt of dib (0, 0)..(15, 30) to the window at (50, 5): the copy cuts B.
    let map = Map::offset(-50, -5);
    let copy = moved(
        MoveKind::Copy,
        window,
        [50, 5, 65, 35],
        Store::Memory(dib),
        map,
    );
    evidence.follow(&copy);
    assert_eq!(
        shown(&evidence, window, ALL),
        [("Z".into(), true, [100, 20]), ("A".into(), false, [50, 25])]
    );
    // A second copy of the whole line over Z replaces it.
    let map = Map::offset(-100, -5);
    let copy = moved(
        MoveKind::Copy,
        window,
        [100, 5, 130, 35],
        Store::Memory(dib),
        map,
    );
    evidence.follow(&copy);
    assert_eq!(
        shown(&evidence, window, ALL),
        [
            ("A".into(), false, [50, 25]),
            ("AB".into(), true, [100, 25])
        ]
    );
    // The source still holds its line.
    assert_eq!(shown(&evidence, Store::Memory(dib), ALL)[0].0, "AB");
}

// spec: WINE-UNIX-8
#[test]
fn overwrites_remove_the_glyphs_they_touch() {
    let dib = Store::Memory(plane(0x10000, 1024));
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, plane(0x10000, 1024), 0, "ABC"));
    evidence.follow(&overwrite(dib, [12, 15, 13, 16]));
    assert_eq!(shown(&evidence, dib, ALL), [("AC".into(), false, [0, 20])]);
    // An overwrite that touches no ink keeps every glyph.
    evidence.follow(&overwrite(dib, [0, 0, 100, 8]));
    assert_eq!(shown(&evidence, dib, ALL).len(), 1);
}

// spec: WINE-UNIX-8
#[test]
fn bottom_up_rows_map_to_the_same_pixels() {
    // A bottom-up DIB names its last row first: device row y sits 1024
    // bytes before row y - 1.
    let up = Plane {
        bits: 0x10000 + 1024 * 63,
        ..plane(0x10000, -1024)
    };
    // The same bytes as a top-down plane: device row y is row 63 - y.
    let down = Store::Memory(plane(0x10000, 1024));
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, up, 0, "A"));
    // The ink rows 8..20 of the bottom-up plane are rows 44..56 top-down.
    assert_eq!(shown(&evidence, down, [0, 44, 100, 56]).len(), 1);
    assert_eq!(shown(&evidence, down, [0, 45, 100, 56]), []);
    // A copy out of the bottom-up plane keeps the glyph's orientation.
    let window = Store::Memory(plane(0x80000, 800));
    let copy = moved(
        MoveKind::Copy,
        window,
        [0, 0, 40, 40],
        Store::Memory(up),
        Map::offset(0, 0),
    );
    evidence.follow(&copy);
    assert_eq!(shown(&evidence, window, ALL), [("A".into(), true, [0, 20])]);
    assert_eq!(shown(&evidence, window, [0, 8, 40, 20]).len(), 1);
}

// spec: WINE-UNIX-8
#[test]
fn device_moves_scale_glyphs_and_draws_add_to_their_target() {
    let dib = plane(0x10000, 1024);
    let texture = Store::Resource(Resource {
        allocation: (1, 0),
        subresource: 0,
    });
    let target = Store::Resource(Resource {
        allocation: (2, 0),
        subresource: 0,
    });
    let window = Store::Window(7);
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, dib, 0, "AB"));
    evidence.follow(&line(2, plane(0x20000, 1024), 0, "C"));
    let upload = moved(
        MoveKind::Upload,
        texture,
        [0, 0, 64, 32],
        Store::Memory(dib),
        Map::offset(0, 0),
    );
    evidence.follow(&upload);
    let other = moved(
        MoveKind::Upload,
        Store::Resource(Resource {
            allocation: (3, 0),
            subresource: 0,
        }),
        [0, 0, 64, 32],
        Store::Memory(plane(0x20000, 1024)),
        Map::offset(0, 0),
    );
    evidence.follow(&other);
    // Draw the first texture at twice its size, then the second beside it.
    let double = Map {
        scale: [0.5, 0.5],
        offset: [0.0, 0.0],
    };
    evidence.follow(&moved(
        MoveKind::Draw,
        target,
        [0, 0, 128, 64],
        texture,
        double,
    ));
    let beside = Map::offset(-200, 0);
    let second = Store::Resource(Resource {
        allocation: (3, 0),
        subresource: 0,
    });
    evidence.follow(&moved(
        MoveKind::Draw,
        target,
        [200, 0, 264, 32],
        second,
        beside,
    ));
    let present = moved(
        MoveKind::Present,
        window,
        [0, 0, 640, 480],
        target,
        Map::offset(0, 0),
    );
    evidence.follow(&present);
    assert_eq!(
        shown(&evidence, window, ALL),
        [("C".into(), true, [200, 20]), ("AB".into(), true, [0, 40])]
    );
    let runs = evidence.runs(window, ALL);
    assert_eq!(
        runs[1].glyphs,
        [(0, Code::Unicode(65)), (1, Code::Unicode(66))]
    );
    // A clear of the target leaves the window as it was presented.
    evidence.follow(&overwrite(target, [0, 0, 640, 480]));
    assert_eq!(shown(&evidence, window, ALL).len(), 2);
    assert_eq!(shown(&evidence, target, ALL), []);
}

// spec: WINE-UNIX-8
#[test]
fn clipped_glyphs_and_dropped_records_are_not_shown() {
    let dib = plane(0x10000, 1024);
    let mut clipped = line(1, dib, 0, "ABC");
    if let TextRecord::Line(line) = &mut clipped {
        line.clip = Some([0, 0, 15, 100]);
    }
    let mut evidence = Evidence::default();
    evidence.follow(&clipped);
    assert_eq!(
        shown(&evidence, Store::Memory(dib), ALL),
        [("A".into(), false, [0, 20])]
    );
    evidence.take(&TextBatch {
        records: vec![line(2, plane(0x20000, 1024), 0, "D")],
        dropped: 1,
    });
    assert_eq!(shown(&evidence, Store::Memory(dib), ALL), []);
    assert_eq!(
        shown(&evidence, Store::Memory(plane(0x20000, 1024)), ALL).len(),
        1
    );
}

// spec: WINE-UNIX-8
#[test]
fn planes_over_the_same_bytes_share_cells() {
    // Rows start 1000 bytes into a 1024-byte pitch, so a lock of the
    // rectangle at (8, 2) starts 32 bytes later: 8 bytes into the next row.
    let dib = Plane {
        bits: 0x10000 + 1000,
        ..plane(0x10000, 1024)
    };
    let lock = Plane {
        bits: dib.bits + 2 * 1024 + 32,
        size: [16, 30],
        ..dib
    };
    let mut evidence = Evidence::default();
    evidence.follow(&line(1, dib, 0, "AB"));
    // B's ink, columns 11..19 and rows 8..20, is the lock's 3..11 and 6..18.
    // The line's origin is left of the lock, so in its rows it is the end
    // of the row above.
    assert_eq!(
        shown(&evidence, Store::Memory(lock), [0, 0, 16, 30]),
        [("B".into(), false, [248, 17])]
    );
    // A 16-bit view of the same bytes sees the glyphs at twice the columns.
    let wide = Plane { bpp: 16, ..dib };
    assert_eq!(
        shown(&evidence, Store::Memory(wide), [0, 0, 40, 30]),
        [("AB".into(), true, [0, 20])]
    );
    evidence.follow(&overwrite(Store::Memory(lock), [3, 6, 4, 7]));
    assert_eq!(
        shown(&evidence, Store::Memory(dib), ALL),
        [("A".into(), false, [0, 20])]
    );
}
