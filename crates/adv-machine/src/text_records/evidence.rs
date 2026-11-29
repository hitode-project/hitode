//! Which drawn glyphs each store shows, followed from text records
//! (WINE-UNIX-8): the host's own evidence for text extraction.
//!
//! A drawn line puts a cell for each of its glyphs on its plane. A move
//! carries the cells its source rectangle holds whole into the destination;
//! a copy replaces what the destination held there, a draw or blend adds to
//! it. An overwrite removes every cell it touches. A cell is only ever kept
//! whole: one that a write or a clip cuts is dropped, so what remains is
//! text the records show to be there, never a guess.
//!
//! Guest memory cells are kept by the bits they cover, as rows of one pitch,
//! so every DIB or locked surface over the same bytes with that pitch shares
//! them, whatever its origin, orientation or depth. Records the store
//! dropped leave the evidence unknown, so [`Evidence::take`] then forgets
//! every cell.
//!
//! The guest can rewrite its own memory without a record. The records keep
//! the same evidence with a print of each memory cell's bytes, check the
//! prints whenever a host move reads them, and record an overwrite of each
//! cell whose bytes changed before the move carries it.
use super::{
    Code, DrawnLine, EvidenceLevel, FoundLine, Map, MoveKind, Plane, Store, TextBatch, TextRecord,
};
use std::{collections::HashMap, rc::Rc};

/// Reads guest bytes at an address into a buffer, or fails.
pub type Read<'a> = &'a mut dyn FnMut(u32, &mut [u8]) -> bool;

/// Where cells live: guest memory with one row pitch in bytes, a device
/// resource, or a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Space {
    Memory(u32),
    Resource(super::Resource),
    Window(u32),
}

/// Pixels of a space. In memory, `rows` rows of `width` bits each, the
/// lowest row starting at bit address `start`, one pitch apart; elsewhere
/// a rectangle as left, top, right, bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Area {
    Bits { start: i64, width: i64, rows: i64 },
    Rect([i64; 4]),
}

/// One glyph of a drawn line where a store holds it.
#[derive(Clone, Debug, PartialEq)]
struct Cell {
    /// The drawn line's sequence and the glyph's index in it.
    line: u64,
    index: usize,
    code: Code,
    level: EvidenceLevel,
    candidates: Vec<Code>,
    witness: Option<u64>,
    /// A glyph without ink, kept for the spacing it gives its line.
    blank: bool,
    ink: Area,
    /// Where the line's first glyph origin is in this space, which tells
    /// copies of one line apart.
    anchor: Area,
    print: Option<Print>,
}

#[derive(Clone, Debug, PartialEq)]
enum Print {
    Hash(u64),
    Pixels(Rc<[u8]>),
}

/// The glyphs of one drawn line a store holds at one place, in line order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// The drawn line's sequence.
    pub line: u64,
    /// Each held glyph's index in the line and its code.
    pub glyphs: Vec<(usize, Code)>,
    /// The evidence for each glyph, in the same order as `glyphs`.
    pub levels: Vec<EvidenceLevel>,
    /// Every matching code for each glyph with content evidence.
    pub candidates: Vec<Vec<Code>>,
    /// The submitted line when source evidence ties it to the visible cells.
    pub statement: Option<Rc<[Code]>>,
    /// Whether the store holds every glyph of the line.
    pub complete: bool,
    /// The line's first glyph origin, in the device coordinates of the
    /// query. In memory, a point left of a plane's rows is the end of the
    /// row above, as the bytes lie.
    pub at: [i64; 2],
    /// Bounds of the mapped ink in the query's device coordinates.
    pub rect: [i64; 4],
}

/// The cells each store holds.
#[derive(Default)]
pub struct Evidence {
    cells: HashMap<Space, Vec<Cell>>,
    /// The glyph count of each drawn line that still has cells, and how
    /// many cells it has.
    lines: HashMap<u64, Line>,
    pixel_bytes: usize,
}

struct Line {
    length: usize,
    cells: usize,
    statement: Option<Rc<[Code]>>,
}

impl Evidence {
    /// Follow `batch`. A batch after dropped records starts from nothing.
    pub fn take(&mut self, batch: &TextBatch) {
        if batch.dropped != 0 {
            *self = Self::default();
        }
        for record in &batch.records {
            self.follow(record);
        }
    }

    pub fn follow(&mut self, record: &TextRecord) {
        match record {
            TextRecord::Line(line) => self.drawn(line),
            TextRecord::Move(moved) => self.moved(
                moved.kind,
                moved.destination,
                moved.rect,
                moved.source,
                moved.map,
            ),
            TextRecord::Overwrite(overwrite) => {
                let (space, area) = area(overwrite.store, overwrite.rect);
                self.remove(space, |cell| overlaps(space, cell.ink, area));
            }
            TextRecord::Found(found) => self.found(found),
            _ => {}
        }
    }

    /// The windows that hold cells, as presents name them.
    pub fn windows(&self) -> Vec<u32> {
        let mut windows: Vec<u32> = self
            .cells
            .keys()
            .filter_map(|space| match space {
                Space::Window(hwnd) => Some(*hwnd),
                _ => None,
            })
            .collect();
        windows.sort_unstable();
        windows
    }

    /// The runs `rect` of `store` holds whole, in reading order. A plane's
    /// rectangle ends at its size.
    pub fn runs(&self, store: Store, rect: [i32; 4]) -> Vec<Run> {
        let rect = match store {
            Store::Memory(plane) => [
                rect[0].max(0),
                rect[1].max(0),
                rect[2].min(plane.size[0]),
                rect[3].min(plane.size[1]),
            ],
            _ => rect,
        };
        let (space, query) = area(store, rect);
        let Some(cells) = self.cells.get(&space) else {
            return Vec::new();
        };
        let mut runs: Vec<(u64, Area, Vec<&Cell>)> = Vec::new();
        for cell in cells.iter().filter(|cell| inside(space, cell.ink, query)) {
            match runs
                .iter_mut()
                .find(|(line, anchor, _)| *line == cell.line && *anchor == cell.anchor)
            {
                Some((_, _, held)) => held.push(cell),
                None => runs.push((cell.line, cell.anchor, vec![cell])),
            }
        }
        let mut runs: Vec<Run> = runs
            .into_iter()
            .filter(|(_, _, held)| held.iter().any(|cell| !cell.blank))
            .map(|(line, anchor, mut held)| {
                held.sort_by_key(|cell| cell.index);
                let at = device(store, anchor);
                let rect = held
                    .iter()
                    .filter(|cell| !cell.blank)
                    .map(|cell| device(store, cell.ink))
                    .reduce(|a, b| {
                        [
                            a[0].min(b[0]),
                            a[1].min(b[1]),
                            a[2].max(b[2]),
                            a[3].max(b[3]),
                        ]
                    })
                    .unwrap();
                let described = self.lines.get(&line);
                let statement = described.and_then(|line| {
                    held.iter()
                        .all(|cell| cell.level == EvidenceLevel::Source)
                        .then(|| line.statement.clone())
                        .flatten()
                });
                Run {
                    line,
                    complete: described.is_some_and(|line| held.len() == line.length),
                    glyphs: held.iter().map(|cell| (cell.index, cell.code)).collect(),
                    levels: held.iter().map(|cell| cell.level).collect(),
                    candidates: held.iter().map(|cell| cell.candidates.clone()).collect(),
                    statement,
                    at: [at[0], at[1]],
                    rect,
                }
            })
            .collect();
        runs.sort_by_key(|run| (run.at[1], run.at[0], run.line));
        runs
    }

    fn drawn(&mut self, line: &DrawnLine) {
        let Some(plane) = line.plane else {
            return;
        };
        let store = Store::Memory(plane);
        let [x, y] = line.glyphs.first().map_or([0, 0], |glyph| glyph.origin);
        let anchor = area(store, [x, y, x + 1, y + 1]).1;
        let mut cells = Vec::with_capacity(line.glyphs.len());
        for (index, (glyph, (ink, blank))) in line.glyphs.iter().zip(cells_of(line)).enumerate() {
            // A glyph the clip cuts is not shown whole.
            if line.clip.is_some_and(|clip| {
                ink[0] < clip[0] || ink[1] < clip[1] || ink[2] > clip[2] || ink[3] > clip[3]
            }) {
                continue;
            }
            cells.push(Cell {
                line: line.sequence,
                index,
                code: glyph.code,
                level: if matches!(glyph.code, Code::Unicode(_)) {
                    EvidenceLevel::Source
                } else {
                    EvidenceLevel::Prediction
                },
                candidates: Vec::new(),
                witness: None,
                blank,
                ink: area(store, ink).1,
                anchor,
                print: None,
            });
        }
        let space = space(store);
        // A glyph drawn over another covers it.
        self.remove(space, |old| {
            cells.iter().any(|new| overlaps(space, old.ink, new.ink))
        });
        if !cells.is_empty() {
            let statement = line
                .glyphs
                .iter()
                .all(|glyph| matches!(glyph.code, Code::Unicode(_)))
                .then(|| line.glyphs.iter().map(|glyph| glyph.code).collect());
            self.lines.insert(
                line.sequence,
                Line {
                    length: line.glyphs.len(),
                    cells: 0,
                    statement,
                },
            );
            self.add(space, cells);
        }
    }

    fn found(&mut self, found: &FoundLine) {
        let [x, y] = found.at;
        let anchor = area(found.store, [x, y, x + 1, y + 1]).1;
        let cells: Vec<Cell> = found
            .glyphs
            .iter()
            .map(|glyph| Cell {
                line: found.line,
                index: glyph.index,
                code: glyph.code,
                level: if glyph.blank {
                    EvidenceLevel::Prediction
                } else {
                    EvidenceLevel::Content
                },
                candidates: Vec::new(),
                witness: None,
                blank: glyph.blank,
                ink: area(found.store, glyph.rect).1,
                anchor,
                print: None,
            })
            .collect();
        self.lines.entry(found.line).or_insert(Line {
            length: found.length,
            cells: 0,
            statement: None,
        });
        self.add(space(found.store), cells);
    }

    pub(super) fn matched(
        &mut self,
        store: Store,
        line: u64,
        matched: super::templates::PixelMatch,
    ) {
        let (space, ink) = area(store, matched.rect);
        let cell = self.cells.get_mut(&space).and_then(|cells| {
            cells
                .iter_mut()
                .find(|cell| cell.ink == ink && matched.codes.contains(&cell.code))
        });
        let old = cell.as_ref().map_or(0, |cell| retained(&cell.print));
        let bytes = self.pixel_bytes - old + matched.pixels.len();
        if bytes > PIXEL_LIMIT {
            return;
        }
        self.pixel_bytes = bytes;
        let print = Some(Print::Pixels(matched.pixels));
        if let Some(cell) = cell {
            cell.print = print;
            if cell.witness.is_none() {
                cell.level = EvidenceLevel::Content;
            }
            cell.candidates = matched.codes;
            return;
        }
        self.lines.insert(
            line,
            Line {
                length: 1,
                cells: 0,
                statement: None,
            },
        );
        self.add(
            space,
            vec![Cell {
                line,
                index: 0,
                code: matched.codes[0],
                candidates: matched.codes,
                witness: None,
                level: EvidenceLevel::Content,
                blank: false,
                ink,
                anchor: ink,
                print,
            }],
        );
    }

    pub(super) fn witness(&mut self, plane: Plane, rect: [i32; 4], watch: u64) {
        let (space, ink) = area(Store::Memory(plane), rect);
        if let Some(cell) = self
            .cells
            .get_mut(&space)
            .into_iter()
            .flatten()
            .find(|cell| cell.ink == ink)
        {
            cell.witness = Some(watch);
        }
    }

    pub(super) fn end_witness(&mut self, watch: u64) {
        for cell in self
            .cells
            .values_mut()
            .flatten()
            .filter(|cell| cell.witness == Some(watch))
        {
            cell.witness = None;
            cell.level = if cell.candidates.is_empty() {
                EvidenceLevel::Prediction
            } else {
                EvidenceLevel::Content
            };
        }
    }

    /// Whether `store` holds a cell of `code` exactly over `rect`.
    pub(super) fn has(&self, store: Store, rect: [i32; 4], code: Code) -> bool {
        let (space, ink) = area(store, rect);
        self.cells.get(&space).is_some_and(|cells| {
            cells
                .iter()
                .any(|cell| cell.code == code && cell.ink == ink)
        })
    }

    fn moved(
        &mut self,
        kind: MoveKind,
        destination: Store,
        rect: [i32; 4],
        source: Store,
        map: Option<Map>,
    ) {
        let (target, written) = area(destination, rect);
        // A copy replaces what it covers; a draw or a blend adds to it.
        let replaces = !matches!(kind, MoveKind::Draw | MoveKind::Blend);
        let mut carried = Vec::new();
        if let Some(map) = map
            && map.scale[0] > 0.0
            && map.scale[1] > 0.0
        {
            let (from, read) = area(source, read_rect(rect, map));
            for cell in self.cells.get(&from).into_iter().flatten() {
                if !inside(from, cell.ink, read) {
                    continue;
                }
                let ink = carry(source, destination, cell.ink, map);
                if inside(target, ink, written) {
                    let anchor = carry(source, destination, cell.anchor, map);
                    let unproven = kind == MoveKind::Draw
                        || (matches!(source, Store::Memory(_))
                            && cell.level != EvidenceLevel::Content
                            && cell.witness.is_none());
                    let mut cell = cell.clone();
                    cell.ink = ink;
                    cell.anchor = anchor;
                    cell.print = None;
                    cell.witness = None;
                    if unproven {
                        cell.level = EvidenceLevel::Prediction;
                        cell.candidates.clear();
                    }
                    carried.push(cell);
                }
            }
        }
        if replaces {
            self.remove(target, |cell| overlaps(target, cell.ink, written));
        } else {
            self.remove(target, |old| {
                carried.iter().any(|new| overlaps(target, old.ink, new.ink))
            });
        }
        self.add(target, carried);
    }

    /// The rectangles, in `store`'s device coordinates, of each cell that
    /// `rect` of memory `store` holds whole whose bytes no longer match its
    /// print, or that has none.
    pub(super) fn verify(&self, store: Store, rect: [i32; 4], read: Read<'_>) -> Vec<[i32; 4]> {
        let (Space::Memory(pitch), query) = area(store, rect) else {
            return Vec::new();
        };
        let mut changed = Vec::new();
        let mut bytes = Vec::new();
        for cell in self.cells.get(&Space::Memory(pitch)).into_iter().flatten() {
            if inside(Space::Memory(pitch), cell.ink, query)
                && cell.print.as_ref().is_none_or(|print| {
                    let exact = matches!(print, Print::Pixels(_));
                    fingerprint(pitch, cell.ink, exact, &mut bytes, read).as_ref() != Some(print)
                })
            {
                changed.push(device(store, cell.ink).map(|v| v as i32));
            }
        }
        changed
    }

    /// Print each cell `rect` of memory `store` meets that has no print.
    /// The rectangles, in `store`'s device coordinates, of those whose
    /// bytes could not be read.
    pub(super) fn print(&mut self, store: Store, rect: [i32; 4], read: Read<'_>) -> Vec<[i32; 4]> {
        let (Space::Memory(pitch), written) = area(store, rect) else {
            return Vec::new();
        };
        let mut unread = Vec::new();
        let mut bytes = Vec::new();
        for cell in self
            .cells
            .get_mut(&Space::Memory(pitch))
            .into_iter()
            .flatten()
        {
            if cell.print.is_none() && overlaps(Space::Memory(pitch), cell.ink, written) {
                let exact = cell.level == EvidenceLevel::Content;
                cell.print = fingerprint(pitch, cell.ink, exact, &mut bytes, read);
                let retained = retained(&cell.print);
                if self.pixel_bytes + retained > PIXEL_LIMIT {
                    cell.level = EvidenceLevel::Prediction;
                    cell.candidates.clear();
                    cell.print = None;
                } else {
                    self.pixel_bytes += retained;
                }
                if cell.print.is_none() {
                    unread.push(device(store, cell.ink).map(|v| v as i32));
                }
            }
        }
        unread
    }

    fn add(&mut self, space: Space, cells: Vec<Cell>) {
        if cells.is_empty() {
            return;
        }
        for cell in &cells {
            if let Some(line) = self.lines.get_mut(&cell.line) {
                line.cells += 1;
            }
        }
        self.cells.entry(space).or_default().extend(cells);
    }

    /// Remove the cells of `space` that `gone` picks, and forget the lines
    /// no store holds any more.
    fn remove(&mut self, space: Space, gone: impl Fn(&Cell) -> bool) {
        let Some(cells) = self.cells.get_mut(&space) else {
            return;
        };
        let lines = &mut self.lines;
        cells.retain(|cell| {
            if !gone(cell) {
                return true;
            }
            self.pixel_bytes -= retained(&cell.print);
            if let Some(line) = lines.get_mut(&cell.line) {
                line.cells -= 1;
                if line.cells == 0 {
                    lines.remove(&cell.line);
                }
            }
            false
        });
        if cells.is_empty() {
            self.cells.remove(&space);
        }
    }
}

const PIXEL_LIMIT: usize = 64 << 20;

fn retained(print: &Option<Print>) -> usize {
    match print {
        Some(Print::Pixels(pixels)) => pixels.len(),
        _ => 0,
    }
}

/// Each glyph's cell on its line's surface, and whether the glyph is blank.
/// A glyph without ink spans its advance and the line's inked rows.
pub(super) fn cells_of(line: &DrawnLine) -> Vec<([i32; 4], bool)> {
    let y = line.glyphs.first().map_or(0, |glyph| glyph.origin[1]);
    let (top, bottom) = line
        .glyphs
        .iter()
        .filter(|glyph| glyph.ink[0] < glyph.ink[2])
        .fold(None, |rows: Option<(i32, i32)>, glyph| {
            let (top, bottom) = rows.unwrap_or((glyph.ink[1], glyph.ink[3]));
            Some((top.min(glyph.ink[1]), bottom.max(glyph.ink[3])))
        })
        .unwrap_or((y - 1, y));
    line.glyphs
        .iter()
        .enumerate()
        .map(|(index, glyph)| {
            if glyph.ink[0] < glyph.ink[2] {
                return (glyph.ink, false);
            }
            let next = line.glyphs.get(index + 1).map(|next| next.origin[0]);
            let right = next.filter(|&next| next > glyph.origin[0]);
            let right = right.unwrap_or(glyph.origin[0] + 1);
            ([glyph.origin[0], top, right, bottom], true)
        })
        .collect()
}

/// The bytes of certified content, or a print for predicting other cells.
fn fingerprint(
    pitch: u32,
    area: Area,
    exact: bool,
    bytes: &mut Vec<u8>,
    read: Read<'_>,
) -> Option<Print> {
    let Area::Bits { start, width, rows } = area else {
        return None;
    };
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut pixels = Vec::new();
    for row in 0..rows {
        let bit = start + row * i64::from(pitch) * 8;
        let (first, end) = (bit.div_euclid(8), (bit + width + 7).div_euclid(8));
        let at = u32::try_from(first).ok()?;
        u32::try_from(end).ok()?;
        bytes.resize((end - first) as usize, 0);
        if !read(at, bytes) {
            return None;
        }
        if exact {
            pixels.extend_from_slice(bytes);
        } else {
            for &byte in bytes.iter() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    Some(if exact {
        Print::Pixels(pixels.into())
    } else {
        Print::Hash(hash)
    })
}

fn space(store: Store) -> Space {
    match store {
        Store::Memory(plane) => Space::Memory(plane.stride.unsigned_abs()),
        Store::Resource(resource) => Space::Resource(resource),
        Store::Window(hwnd) => Space::Window(hwnd),
    }
}

/// The bit address of device point `(x, y)` of `plane`.
fn bit(plane: Plane, x: i64, y: i64) -> i64 {
    let row = i64::from(plane.origin[1]) + y;
    let column = i64::from(plane.origin[0]) + x;
    i64::from(plane.bits) * 8 + row * i64::from(plane.stride) * 8 + column * i64::from(plane.bpp)
}

pub(super) fn byte_span(plane: Plane, rect: [i32; 4]) -> Option<(u32, u32)> {
    let (_, Area::Bits { start, width, rows }) = area(Store::Memory(plane), rect) else {
        return None;
    };
    let first = start.div_euclid(8);
    let end = start + (rows - 1) * i64::from(plane.stride.unsigned_abs()) * 8 + width;
    Some((
        u32::try_from(first).ok()?,
        u32::try_from((end + 7).div_euclid(8) - first).ok()?,
    ))
}

/// The space `store` is in, and device rectangle `rect` of it there.
fn area(store: Store, rect: [i32; 4]) -> (Space, Area) {
    let [left, top, right, bottom] = rect.map(i64::from);
    let area = match store {
        Store::Memory(plane) => {
            let rows = (bottom - top).max(0);
            // Bottom-up rows run backwards in memory.
            let lowest = if plane.stride < 0 { bottom - 1 } else { top };
            Area::Bits {
                start: bit(plane, left, lowest),
                width: (right - left).max(0) * i64::from(plane.bpp),
                rows,
            }
        }
        _ => Area::Rect([left, top, right, bottom]),
    };
    (space(store), area)
}

/// The device rectangle of `store` that `area` is, the inverse of [`area`].
fn device(store: Store, area: Area) -> [i64; 4] {
    match (store, area) {
        (Store::Memory(plane), Area::Bits { start, width, rows }) => {
            let pitch = i64::from(plane.stride.unsigned_abs().max(1)) * 8;
            let offset = start - bit(plane, 0, 0);
            let (row, column) = (offset.div_euclid(pitch), offset.rem_euclid(pitch));
            let bpp = i64::from(plane.bpp.max(1));
            let left = column / bpp;
            let lowest = row * i64::from(plane.stride.signum());
            let top = if plane.stride < 0 {
                lowest - rows + 1
            } else {
                lowest
            };
            [left, top, left + width / bpp, top + rows]
        }
        (_, Area::Rect(rect)) => rect,
        // A memory area in a store that is not memory: never both.
        (_, Area::Bits { .. }) => [0; 4],
    }
}

/// The source rectangle a move reads for destination `rect`.
pub(super) fn read_rect(rect: [i32; 4], map: Map) -> [i32; 4] {
    let at = |v: i32, axis: usize| f64::from(v) * map.scale[axis] + map.offset[axis];
    [
        at(rect[0], 0).floor() as i32,
        at(rect[1], 1).floor() as i32,
        at(rect[2], 0).ceil() as i32,
        at(rect[3], 1).ceil() as i32,
    ]
}

/// A source area carried back through `map` into the destination's space.
fn carry(source: Store, destination: Store, area: Area, map: Map) -> Area {
    let rect = device(source, area);
    let back =
        |v: i64, axis: usize| ((v as f64 - map.offset[axis]) / map.scale[axis]).round() as i32;
    let rect = [
        back(rect[0], 0),
        back(rect[1], 1),
        back(rect[2], 0),
        back(rect[3], 1),
    ];
    self::area(destination, rect).1
}

fn overlaps(space: Space, a: Area, b: Area) -> bool {
    match (space, a, b) {
        (Space::Memory(pitch), Area::Bits { .. }, Area::Bits { .. }) => {
            rows_meet(i64::from(pitch) * 8, a, b)
        }
        (_, Area::Rect(a), Area::Rect(b)) => {
            a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
        }
        _ => false,
    }
}

/// Whether some row of `a` meets some row of `b`, both `pitch` bits apart.
fn rows_meet(pitch: i64, a: Area, b: Area) -> bool {
    let (
        Area::Bits {
            start: sa,
            width: wa,
            rows: ra,
        },
        Area::Bits {
            start: sb,
            width: wb,
            rows: rb,
        },
    ) = (a, b)
    else {
        return false;
    };
    if wa <= 0 || wb <= 0 || ra <= 0 || rb <= 0 {
        return false;
    }
    // Row j of b starts e = sb - sa + (j - i) pitch bits after row i of a;
    // they meet when -wb < e < wa.
    let delta = sb - sa;
    let low =
        (-wb + 1 - delta).div_euclid(pitch) + i64::from((-wb + 1 - delta).rem_euclid(pitch) != 0);
    let high = (wa - 1 - delta).div_euclid(pitch);
    low.max(-(ra - 1)) <= high.min(rb - 1)
}

fn inside(space: Space, a: Area, b: Area) -> bool {
    match (space, a, b) {
        (
            Space::Memory(pitch),
            Area::Bits {
                start: sa,
                width: wa,
                rows: ra,
            },
            Area::Bits {
                start: sb,
                width: wb,
                rows: rb,
            },
        ) => {
            let pitch = i64::from(pitch) * 8;
            // Row i of a lies in row i + k of b.
            let delta = sa - sb;
            let (k, column) = (delta.div_euclid(pitch), delta.rem_euclid(pitch));
            ra > 0 && column + wa <= wb && k >= 0 && k + ra <= rb
        }
        (_, Area::Rect(a), Area::Rect(b)) => {
            a[0] >= b[0] && a[1] >= b[1] && a[2] <= b[2] && a[3] <= b[3]
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
