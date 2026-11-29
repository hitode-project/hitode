//! Text records (WINE-UNIX-8): the lines the host font frontend draws, the
//! glyph bytes it hands the guest, and the host pixel moves that carry drawn
//! text on, kept only while a host consumer asks.
//!
//! Text extraction reads these at the points where a character turns into
//! pixels or glyph bytes and would lose its identity. A drawn line keeps its
//! characters, or glyph indices when the guest drew indices, with the device
//! origin of each on the plane it went to. A produced glyph keeps the guest
//! range its bytes went to, so later uses of those bytes can be traced back to
//! the character. A move (a DIB copy, a device upload, draw or copy, or a
//! present) is kept only when its source holds text, and then marks its
//! destination as holding text, so records follow drawn text from store to
//! store and ignore unrelated pixels. A host write that puts other pixels
//! over a store that holds text is kept as an overwrite, so the text it
//! covered is known to be gone.
//!
//! Probes (EXEC-PROBE-1) add records of guest state at known instructions:
//! each installation with its bindings, each committed execution of a probed
//! instruction, and each probe that went stale. They share the sequence and
//! the queue, so a consumer sees host records and hits in the order they
//! happened on each thread.
//!
//! The records are shared with the DIB bodies through `Services::text_state`,
//! which is null while records are off.
pub mod evidence;
mod publication;
mod startup;
mod templates;
pub use evidence::Read;
pub use publication::{EvidenceLevel, FrameText, Resolved, Root, Sample, WindowText};
pub use startup::{Counts as StartupCounts, Number as StartupNumber, StartupProbe};
pub use templates::Matching;

use crate::{Env, Ext, Sys};
use adv_cpu::{backend::GuestExt, probe};
use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    rc::Rc,
};

/// What one glyph of a drawn line stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// A Unicode scalar value as the guest gave it, which may be a lone surrogate.
    Unicode(u32),
    /// A code in the font's own encoding, such as a symbol font's.
    Encoded(u32),
    /// The guest drew a glyph index; the character is not known here.
    Index(u32),
}

/// A guest DIB as Wine's dib_info addresses it: device point `(x, y)` is the
/// pixel at `bits + (origin[1] + y) * stride + (origin[0] + x) * bpp / 8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Plane {
    pub bits: u32,
    /// Bytes from one row to the next; negative for bottom-up DIBs.
    pub stride: i32,
    pub bpp: u32,
    /// The DIB rectangle's top-left corner within the bits.
    pub origin: [i32; 2],
    /// The bits' width and height in pixels.
    pub size: [i32; 2],
}

impl Plane {
    /// The guest bytes the plane's rows occupy, as start and end.
    pub fn span(&self) -> [u32; 2] {
        let rows = i64::from(self.size[1].max(0));
        let stride = i64::from(self.stride);
        let start = i64::from(self.bits) + stride.min(0) * (rows - 1).max(0);
        let end = start + stride.abs() * rows;
        [start, end].map(|at| at.clamp(0, i64::from(u32::MAX)) as u32)
    }
}

/// A device resource's subresource, as the DirectX frontends key it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Resource {
    pub allocation: (u64, u64),
    pub subresource: u64,
}

/// Where pixels are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Store {
    /// Guest memory, as a DIB or a locked surface addresses it.
    Memory(Plane),
    /// A device resource the guest cannot address.
    Resource(Resource),
    /// A window's client area, which a swap chain presents to.
    Window(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawnGlyph {
    pub code: Code,
    /// Device coordinates of the glyph origin on the drawing surface.
    pub origin: [i32; 2],
    /// The device rectangle of the glyph's bitmap, as left, top, right,
    /// bottom; empty for a glyph without ink, such as a space.
    pub ink: [i32; 4],
}

/// One line drawn through the GDI text entry points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawnLine {
    pub sequence: u64,
    /// The drawing guest thread's ID.
    pub thread: u32,
    /// Return address at the host text call.
    pub caller: u32,
    pub dc: u32,
    /// The DIB the line was composed into; `None` for metafile, path and
    /// other drivers, which receive the run instead.
    pub plane: Option<Plane>,
    /// The session's key for the font, as `Session::glyph_characters` takes it.
    pub font: u32,
    pub face: String,
    pub height: i32,
    /// Device coordinates the line was clipped to.
    pub clip: Option<[i32; 4]>,
    pub glyphs: Vec<DrawnGlyph>,
}

/// Glyph bytes GetGlyphOutline or DirectWrite wrote into a guest buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProducedGlyph {
    pub sequence: u64,
    pub thread: u32,
    pub caller: u32,
    /// The DC GetGlyphOutline used; DirectWrite has none.
    pub dc: Option<u32>,
    /// The session's key for the font, as `Session::glyph_characters` takes it.
    pub font: u32,
    /// The requested face; for DirectWrite, the font resource's name.
    pub face: String,
    pub height: i32,
    pub code: Code,
    pub buffer: u32,
    pub len: u32,
}

/// What moved pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveKind {
    /// copy_rect: BitBlt and its relatives, with a raster operation.
    Copy,
    /// blend_rects: AlphaBlend.
    Blend,
    /// convert_to: a format conversion, as GetDIBits and SetDIBits make.
    Convert,
    /// Guest memory to a device resource.
    Upload,
    /// A device copy between resources.
    DeviceCopy,
    /// A device draw that sampled the source.
    Draw,
    /// A swap chain presented the source to a window.
    Present,
    /// A device resource to guest memory.
    Readback,
}

/// Which source pixel each destination pixel reads: the source point is
/// the destination point times `scale`, plus `offset`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Map {
    pub scale: [f64; 2],
    pub offset: [f64; 2],
}

impl Map {
    pub fn offset(x: i32, y: i32) -> Self {
        Self {
            scale: [1.0; 2],
            offset: [f64::from(x), f64::from(y)],
        }
    }
}

/// Pixels moved from a source that holds text.
#[derive(Clone, Debug, PartialEq)]
pub struct MovedPixels {
    pub sequence: u64,
    pub thread: u32,
    pub kind: MoveKind,
    pub destination: Store,
    /// The destination rectangle written, as left, top, right, bottom. A
    /// draw's is a bound that may exceed the pixels it covers.
    pub rect: [i32; 4],
    pub source: Store,
    /// `None` when the move reads the source in a way no affine map
    /// describes, such as a transformed draw.
    pub map: Option<Map>,
}

/// What a host write left in place of text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// One known color, as a fill or clear writes.
    Cleared,
    /// Pixels no record follows, such as a copy from a store without text.
    Unknown,
}

/// Pixels a host write put over a store that holds text, from no text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overwrite {
    pub sequence: u64,
    pub thread: u32,
    pub store: Store,
    /// The rectangle written, as left, top, right, bottom; it may exceed
    /// the pixels the write covered.
    pub rect: [i32; 4],
    pub effect: Effect,
}

/// Glyphs of an earlier drawn line that guest memory holds byte for byte
/// where no record put them, found when a host move read that memory.
/// This shows what the pixels are, not who wrote them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundLine {
    pub sequence: u64,
    pub thread: u32,
    pub store: Store,
    /// The drawn line whose glyph pixels these are, and its glyph count.
    pub line: u64,
    pub length: usize,
    /// Where the line's first glyph origin lies in the store.
    pub at: [i32; 2],
    pub glyphs: Vec<FoundGlyph>,
}

/// One glyph of a found line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoundGlyph {
    /// The glyph's index in its drawn line.
    pub index: usize,
    pub code: Code,
    /// Its cell in the store: the glyph's bitmap, or for a glyph without
    /// ink, which lies between found ones, its advance over the line's rows.
    pub rect: [i32; 4],
    pub blank: bool,
}

/// How a write watch ended (EXEC-WATCH-1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEnd {
    /// A committed write met it: the bytes it wrote there and the guest
    /// instruction that wrote them, `None` for a host write or a path that
    /// cannot name one.
    Wrote {
        address: u32,
        len: u32,
        writer: Option<u32>,
    },
    /// Its bytes were unmapped first.
    Unmapped,
}

/// A write watch the records placed, ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchEnded {
    pub sequence: u64,
    /// The thread that ran when it ended.
    pub thread: u32,
    pub watch: u64,
    pub end: WatchEnd,
}

/// Probes installed in place of every earlier installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbesInstalled {
    pub sequence: u64,
    /// Named by its hits; each installation has a new one.
    pub generation: u32,
    pub bindings: Vec<crate::probes::Binding>,
}

/// One committed execution of a probed instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeHit {
    pub sequence: u64,
    pub thread: u32,
    /// The installer's name for the probe.
    pub probe: u32,
    pub generation: u32,
    pub pc: u32,
    /// EAX, ECX, EDX, EBX, ESP, EBP, ESI and EDI at the probe's timing.
    pub regs: [u32; 8],
    pub spans: [Option<ProbeSpan>; probe::SPANS],
    /// The number retained by an automatic selection observation.
    pub selection: Option<(Sample, ObservedValue)>,
    /// The complete line read from a learned text slot at the commit.
    pub text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedValue {
    Number(u32),
    RevealLimit(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedRegister {
    Selector(adv_cpu::integer::Reg),
    RevealLimit(adv_cpu::integer::Reg),
}

impl ObservedRegister {
    fn read(self, registers: &[u32; 8]) -> ObservedValue {
        match self {
            Self::Selector(reg) => ObservedValue::Number(reg.read(registers)),
            Self::RevealLimit(reg) => ObservedValue::RevealLimit(reg.read(registers)),
        }
    }
}

/// Guest bytes a hit copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSpan {
    pub address: u32,
    pub bytes: Vec<u8>,
    pub end: probe::End,
}

/// A probe whose instruction or admitted code dependency went stale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleProbe {
    pub sequence: u64,
    pub thread: u32,
    pub probe: u32,
    pub generation: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TextRecord {
    Line(DrawnLine),
    Glyph(ProducedGlyph),
    Move(MovedPixels),
    Overwrite(Overwrite),
    Found(FoundLine),
    Watch(WatchEnded),
    Probes(ProbesInstalled),
    Probe(ProbeHit),
    Stale(StaleProbe),
}

impl TextRecord {
    pub fn sequence(&self) -> u64 {
        match self {
            TextRecord::Line(line) => line.sequence,
            TextRecord::Glyph(glyph) => glyph.sequence,
            TextRecord::Move(moved) => moved.sequence,
            TextRecord::Overwrite(overwrite) => overwrite.sequence,
            TextRecord::Found(found) => found.sequence,
            TextRecord::Watch(watch) => watch.sequence,
            TextRecord::Probes(installed) => installed.sequence,
            TextRecord::Probe(hit) => hit.sequence,
            TextRecord::Stale(stale) => stale.sequence,
        }
    }
}

/// Records taken since the previous take.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextBatch {
    pub records: Vec<TextRecord>,
    /// Records that did not fit before this take, so the batch is incomplete.
    pub dropped: u64,
}

/// Records held for the consumer, bounded so a consumer that stops taking
/// them costs bounded memory.
#[derive(Default)]
pub struct TextRecords {
    records: VecDeque<TextRecord>,
    next: u64,
    dropped: u64,
    holdings: Holdings,
    /// The cells the records show, with prints of guest memory cells.
    guard: evidence::Evidence,
    /// The pixels of glyphs the host composed, to find again in memory.
    templates: templates::Templates,
    /// The last line drawn into guest memory, until it is composed.
    composing: Option<DrawnLine>,
    /// For each device resource or window, the record that last wrote it.
    versions: std::collections::HashMap<Store, u64>,
    /// The last move kept into each device resource or window, with the
    /// versions of both stores after it.
    repeats: std::collections::HashMap<Store, (Repeat, u64, u64)>,
    /// The installed probes' generation; zero before the first.
    generation: u32,
    /// The last write watch named.
    watches: u64,
    publications: publication::Publications,
    delivered: VecDeque<FrameText>,
    source_requests: Vec<Sample>,
    witnesses: HashSet<u64>,
    learning_gaps: Vec<Sample>,
    learning_windows: std::collections::HashMap<u64, (u32, u32, Sample)>,
    writers: Vec<(Sample, adv_cpu::memory::WriterCode)>,
    selectors: std::collections::HashMap<u32, SelectionProbe>,
    automatic: HashSet<u32>,
    text_probes: HashSet<u32>,
    retired: HashSet<u32>,
    scopes: Option<HashSet<Sample>>,
    cancel_learning: Vec<u64>,
    startup: startup::Startup,
    attempted: std::collections::HashMap<(u32, u32), u64>,
    resolved: Vec<Resolved>,
}

/// A move between device resources or windows, as a repeat must match it.
#[derive(Clone, Copy, PartialEq)]
struct Repeat {
    kind: MoveKind,
    rect: [i32; 4],
    source: Store,
    map: Option<Map>,
}

/// The stores that have held text since records went on.
#[derive(Default)]
struct Holdings {
    /// Sorted, disjoint guest byte ranges.
    memory: Vec<[u32; 2]>,
    stores: HashSet<Store>,
}

impl Holdings {
    fn holds(&self, store: &Store) -> bool {
        match store {
            Store::Memory(plane) => {
                let [start, end] = plane.span();
                let at = self.memory.partition_point(|range| range[1] <= start);
                self.memory.get(at).is_some_and(|range| range[0] < end)
            }
            other => self.stores.contains(other),
        }
    }

    fn mark(&mut self, store: Store) {
        let Store::Memory(plane) = store else {
            self.stores.insert(store);
            return;
        };
        let [mut start, mut end] = plane.span();
        if start == end {
            return;
        }
        // Merge every range that touches the new one.
        let first = self.memory.partition_point(|range| range[1] < start);
        let last = self.memory.partition_point(|range| range[0] <= end);
        for range in &self.memory[first..last] {
            start = start.min(range[0]);
            end = end.max(range[1]);
        }
        self.memory.splice(first..last, [[start, end]]);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionProbe {
    pub sample: Sample,
    pub register: ObservedRegister,
    pub destination: Option<(adv_cpu::integer::Address, u8)>,
}

impl SelectionProbe {
    fn observe(self, regs: &[u32; 8]) -> Option<(Sample, ObservedValue)> {
        if let Some((destination, width)) = self.destination {
            let (start, len) = self.sample.bytes()?;
            let at = destination.resolve_regs(regs, 0);
            if u64::from(at) + u64::from(width) <= u64::from(start)
                || u64::from(at) >= u64::from(start) + u64::from(len)
            {
                return None;
            }
        }
        Some((self.sample, self.register.read(regs)))
    }
}

impl TextRecords {
    pub const CAPACITY: usize = 4096;

    /// The sequence number the next record carries.
    pub fn sequence(&mut self) -> u64 {
        let sequence = self.next;
        self.next += 1;
        sequence
    }

    pub fn push(&mut self, record: TextRecord) {
        if let TextRecord::Line(
            line @ DrawnLine {
                plane: Some(plane), ..
            },
        ) = &record
        {
            self.holdings.mark(Store::Memory(*plane));
            self.composing = Some(line.clone());
        }
        self.guard.follow(&record);
        let written = match &record {
            TextRecord::Move(moved) => Some(moved.destination),
            TextRecord::Overwrite(overwrite) => Some(overwrite.store),
            _ => None,
        };
        if let Some(store) = written.filter(|store| !matches!(store, Store::Memory(_))) {
            self.versions.insert(store, record.sequence());
        }
        if self.records.len() == Self::CAPACITY {
            if let Some(TextRecord::Probe(hit)) = self.records.pop_front()
                && self.automatic.contains(&hit.probe)
            {
                self.retired.insert(hit.probe);
            }
            self.dropped += 1;
            // A reader that lost records needs every move again.
            self.repeats.clear();
        }
        self.records.push_back(record);
    }

    /// Print the cells of the line just drawn on `plane` once its pixels
    /// are written; a cell whose bytes cannot be read is overwritten.
    /// Its glyphs' pixels become templates to find in memory later.
    pub fn composed(&mut self, thread: u32, plane: Plane, read: Read<'_>) -> Vec<[i32; 4]> {
        let whole = [0, 0, plane.size[0], plane.size[1]];
        for unread in self.guard.print(Store::Memory(plane), whole, &mut *read) {
            self.overwrote(thread, Store::Memory(plane), unread, Effect::Unknown);
        }
        let Some(line) = self
            .composing
            .take()
            .filter(|line| line.plane == Some(plane))
        else {
            return Vec::new();
        };
        let ambiguous = self.templates.learn(&line, plane, read);
        ambiguous
            .into_iter()
            .filter(|rect| {
                self.source_requests.iter().any(|request| {
                    request.store == Store::Memory(plane)
                        && request.rect.is_some_and(|read| {
                            rect[0] < read[2]
                                && read[0] < rect[2]
                                && rect[1] < read[3]
                                && read[1] < rect[3]
                        })
                })
            })
            .collect()
    }

    /// The work template searches have done.
    pub fn matching(&self) -> Matching {
        self.templates.matching
    }

    /// Keep a move when its source holds text; its destination then does.
    /// A move from a store without text over one with text overwrites it.
    /// `read` reads guest memory the move reads or wrote.
    #[allow(clippy::too_many_arguments)]
    pub fn moved(
        &mut self,
        thread: u32,
        kind: MoveKind,
        destination: Store,
        rect: [i32; 4],
        source: Store,
        map: Option<Map>,
        read: Option<Read<'_>>,
    ) {
        self.drew(thread, kind, destination, rect, &[(source, map)], read);
    }

    /// Keep each move from `sources` that hold text into `rect` of
    /// `destination`. When none holds text, the write overwrites whatever
    /// text the destination held there.
    ///
    /// Guest memory the move reads is checked first: each cell whose bytes
    /// changed since the host wrote them is overwritten. Then the glyphs it
    /// holds byte for byte are found there. Memory it writes is printed. A
    /// move through guest memory it cannot `read` carries no text.
    pub fn drew(
        &mut self,
        thread: u32,
        kind: MoveKind,
        destination: Store,
        rect: [i32; 4],
        sources: &[(Store, Option<Map>)],
        mut read: Option<Read<'_>>,
    ) {
        if empty(rect) {
            return;
        }
        self.publications
            .moved(kind, destination, rect, sources, self.next);
        let memory = |store: Store| matches!(store, Store::Memory(_));
        // A frame presented again from a back buffer nothing wrote since is
        // the same move again; guest memory can change unseen, so a move
        // through it is checked every time.
        let repeat = match sources {
            [(source, map)] if !memory(*source) && !memory(destination) => Some(Repeat {
                kind,
                rect,
                source: *source,
                map: *map,
            }),
            _ => None,
        };
        let version = |records: &Self, store| records.versions.get(&store).copied().unwrap_or(0);
        if let Some(repeat) = repeat
            && self.repeats.get(&destination)
                == Some(&(
                    repeat,
                    version(self, repeat.source),
                    version(self, destination),
                ))
        {
            return;
        }
        let mut moved = false;
        for &(source, map) in sources {
            if read.is_none() && memory(destination) {
                continue;
            }
            if memory(source) {
                let Some(read) = read.as_mut() else {
                    continue;
                };
                if let Some(map) = map {
                    let from = evidence::read_rect(rect, map);
                    self.read_memory(thread, source, from, &mut **read);
                }
            }
            if !self.holdings.holds(&source) {
                continue;
            }
            let sequence = self.sequence();
            self.push(TextRecord::Move(MovedPixels {
                sequence,
                thread,
                kind,
                destination,
                rect,
                source,
                map,
            }));
            moved = true;
        }
        if !moved {
            self.note_overwrite(thread, destination, rect, Effect::Unknown);
        }
        if let Some(repeat) = repeat {
            let versions = (version(self, repeat.source), version(self, destination));
            self.repeats
                .insert(destination, (repeat, versions.0, versions.1));
        }
        if !moved {
            return;
        }
        self.holdings.mark(destination);
        if let Some(read) = read {
            for unread in self.guard.print(destination, rect, read) {
                self.overwrote(thread, destination, unread, Effect::Unknown);
            }
        }
    }

    /// Before a host move reads `rect` of memory `source`: overwrite the
    /// cells whose bytes changed, then keep the glyphs found there.
    fn read_memory(&mut self, thread: u32, source: Store, rect: [i32; 4], read: Read<'_>) {
        if self.holdings.holds(&source) {
            for changed in self.guard.verify(source, rect, &mut *read) {
                self.overwrote(thread, source, changed, Effect::Unknown);
            }
        }
        if self.templates.is_empty() {
            return;
        }
        let mut proofs = Vec::new();
        let found = self
            .templates
            .find(source, rect, &mut *read, &self.guard, &mut proofs);
        if found.is_empty() && proofs.is_empty() {
            return;
        }
        for found in found {
            let sequence = self.sequence();
            self.push(TextRecord::Found(FoundLine {
                sequence,
                thread,
                store: source,
                line: found.line,
                length: found.length,
                at: found.at,
                glyphs: found.glyphs,
            }));
        }
        for proof in proofs {
            let line = self.sequence();
            self.guard.matched(source, line, proof);
        }
        self.holdings.mark(source);
        for unread in self.guard.print(source, rect, read) {
            self.overwrote(thread, source, unread, Effect::Unknown);
        }
    }

    /// Keep a host write of other pixels over `rect` of `store` when the
    /// store holds text.
    pub fn overwrote(&mut self, thread: u32, store: Store, rect: [i32; 4], effect: Effect) {
        self.publications.overwrote(store, rect, effect, self.next);
        self.note_overwrite(thread, store, rect, effect);
    }

    fn note_overwrite(&mut self, thread: u32, store: Store, rect: [i32; 4], effect: Effect) {
        if empty(rect) || !self.holdings.holds(&store) {
            return;
        }
        let sequence = self.sequence();
        self.push(TextRecord::Overwrite(Overwrite {
            sequence,
            thread,
            store,
            rect,
            effect,
        }));
    }

    /// Record probes installed in place of the earlier ones.
    pub(crate) fn installed(&mut self, bindings: Vec<crate::probes::Binding>) {
        self.generation += 1;
        let sequence = self.sequence();
        self.push(TextRecord::Probes(ProbesInstalled {
            sequence,
            generation: self.generation,
            bindings,
        }));
    }

    /// Record what an installed probe reports on `thread`.
    fn probed(&mut self, thread: u32, report: probe::Report<'_>, text: Option<String>) {
        if let probe::Report::Stale(id) = report
            && self.startup.recipes.contains_key(&id)
        {
            self.startup.refused.insert(id);
        }
        if let probe::Report::Stale(id) = report
            && self.automatic.contains(&id)
        {
            self.retired.insert(id);
        }
        let (sequence, generation) = (self.sequence(), self.generation);
        self.push(match report {
            probe::Report::Hit(hit) => TextRecord::Probe(ProbeHit {
                sequence,
                thread,
                probe: hit.probe,
                generation,
                pc: hit.pc,
                regs: hit.regs,
                text,
                selection: self
                    .selectors
                    .get(&hit.probe)
                    .and_then(|observation| observation.observe(&hit.regs)),
                spans: std::array::from_fn(|span| {
                    hit.spans[span].map(|captured| ProbeSpan {
                        address: captured.address,
                        bytes: hit.bytes(span).to_vec(),
                        end: captured.end,
                    })
                }),
            }),
            probe::Report::Stale(probe) => TextRecord::Stale(StaleProbe {
                sequence,
                thread,
                probe,
                generation,
            }),
        });
    }

    pub fn set_text_probes(&mut self, ids: impl Iterator<Item = u32>) {
        self.text_probes.clear();
        self.text_probes.extend(ids);
    }

    pub fn take(&mut self) -> TextBatch {
        TextBatch {
            records: self.records.drain(..).collect(),
            dropped: std::mem::take(&mut self.dropped),
        }
    }

    /// Records retained since the consumer's last take.
    pub fn pending(&self) -> impl Iterator<Item = &TextRecord> {
        self.records.iter()
    }

    /// Keep the versions this accepted frame could deliver.
    pub fn stage_frame(&mut self, serial: u64, roots: &[Root]) {
        self.publications
            .stage(serial, roots, &self.guard, self.next);
    }

    /// Evaluate the versions of a frame known to have reached a consumer.
    pub fn delivered_frame(&mut self, serial: u64) {
        if let Some(text) = self.publications.delivered(serial) {
            self.resolved.clear();
            self.resolved.extend(
                text.windows
                    .iter()
                    .flat_map(|window| &window.resolved)
                    .copied(),
            );
            let gaps = text.windows.iter().flat_map(|window| &window.gaps).copied();
            let unresolved: HashSet<_> = gaps.clone().collect();
            self.resolved
                .retain(|known| !unresolved.contains(&known.sample));
            self.cancel_learning.clear();
            self.cancel_learning.extend(
                self.learning_windows
                    .iter()
                    .filter(|(_, (_, _, sample))| !unresolved.contains(sample))
                    .map(|(&watch, _)| watch),
            );
            self.learning_gaps.clear();
            self.scopes = Some(
                unresolved
                    .into_iter()
                    .chain(self.resolved.iter().map(|known| known.sample))
                    .collect(),
            );
            self.learning_gaps.extend(gaps);
            self.source_requests.clear();
            self.source_requests.extend(
                text.windows
                    .iter()
                    .filter(|window| {
                        window.runs.iter().any(|run| {
                            run.levels
                                .iter()
                                .zip(&run.candidates)
                                .any(|(&level, codes)| {
                                    level == EvidenceLevel::Content && codes.len() > 1
                                })
                        })
                    })
                    .flat_map(|window| window.gaps.iter())
                    .filter(|gap| matches!(gap.store, Store::Memory(_)))
                    .copied(),
            );
            if self.delivered.len() == 128 {
                self.delivered.pop_front();
            }
            self.delivered.push_back(text);
        }
    }

    /// Attach startup observations to the source versions that reached a consumer.
    pub fn reconcile_startup(&mut self, serial: u64, cpu: &mut dyn adv_cpu::backend::Guest) {
        if self.startup.recipes.is_empty() {
            return;
        }
        let Some(frame) = self
            .delivered
            .back_mut()
            .filter(|frame| frame.serial == serial)
        else {
            return;
        };
        let pending: Vec<_> = frame
            .windows
            .iter()
            .flat_map(|window| &window.gaps)
            .map(|&sample| (sample, true))
            .chain(self.resolved.iter().map(|known| (known.sample, false)))
            .filter_map(|(sample, gap)| {
                Some((
                    sample,
                    self.publications.source_cut(sample, frame.cut)?,
                    gap,
                ))
            })
            .collect();
        let numbers = self.startup.reconcile(&pending, cpu);
        for window in &mut frame.windows {
            window.numbers.extend(
                numbers
                    .iter()
                    .filter(|number| window.gaps.contains(&number.source))
                    .copied(),
            );
        }
        self.learning_gaps
            .retain(|gap| !numbers.iter().any(|number| number.source == *gap));
    }

    pub fn set_startup_probes(
        &mut self,
        probes: impl Iterator<Item = (u32, StartupProbe)>,
        cpu: &mut dyn adv_cpu::backend::Guest,
    ) {
        self.startup.set_probes(probes, cpu);
    }

    pub fn take_startup_results(&mut self) -> (Vec<(u32, Sample)>, HashSet<u32>) {
        (
            std::mem::take(&mut self.startup.joined),
            std::mem::take(&mut self.startup.refused),
        )
    }

    pub fn startup_counts(&self) -> StartupCounts {
        self.startup.counts
    }

    pub fn take_delivered_frames(&mut self) -> Vec<FrameText> {
        self.delivered.drain(..).collect()
    }

    /// Take the immutable code for the windows consumed by named writers.
    pub fn take_writers(&mut self) -> Vec<(Sample, adv_cpu::memory::WriterCode)> {
        std::mem::take(&mut self.writers)
    }

    /// Set the source and register of each admitted automatic observation.
    pub fn set_selectors(
        &mut self,
        selectors: impl Iterator<Item = (u32, Option<SelectionProbe>)>,
    ) {
        self.automatic.clear();
        self.selectors.clear();
        for (id, selector) in selectors {
            self.automatic.insert(id);
            if let Some(selector) = selector {
                self.selectors.insert(id, selector);
            }
        }
    }

    /// Source versions encountered at the latest delivery.
    pub fn take_scopes(&mut self) -> Option<HashSet<Sample>> {
        self.scopes.take()
    }

    /// Observations whose code or execution evidence was lost.
    pub fn take_retired_observations(&mut self) -> HashSet<u32> {
        std::mem::take(&mut self.retired)
    }

    /// Source footprints for which the latest consumer obtained host evidence.
    pub fn take_resolved_sources(&mut self) -> Vec<Resolved> {
        std::mem::take(&mut self.resolved)
    }
}

fn empty(rect: [i32; 4]) -> bool {
    rect[0] >= rect[2] || rect[1] >= rect[3]
}

/// The shared store while records are on.
#[derive(Default)]
pub struct TextServices(Option<Rc<Shared>>);

/// The records, shared by the bodies and each run's probe sink.
#[derive(Default)]
struct Shared(RefCell<TextRecords>);

impl std::ops::Deref for Shared {
    type Target = RefCell<TextRecords>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn services(_: &Sys, ext: &Ext, services: &mut adv_cpu::body::Services) {
    services.text_state = ext
        .try_get::<TextServices>()
        .and_then(|text| text.0.as_ref())
        .map_or(std::ptr::null(), |store| Rc::as_ptr(store).cast());
}

/// Turn records on or off. Turning them on again keeps pending records;
/// turning them off discards them.
pub fn set(sys: &mut Sys, ext: &mut Ext, enabled: bool) {
    sys.add_body_services(services);
    let text = &mut ext.get_or_default::<TextServices>().0;
    if !enabled {
        *text = None;
    } else if text.is_none() {
        *text = Some(Default::default());
    }
}

/// Records since the previous take; empty while records are off.
pub fn take(ext: &mut Ext) -> TextBatch {
    ext.try_get::<TextServices>()
        .and_then(|text| text.0.as_ref())
        .map(|store| store.borrow_mut().take())
        .unwrap_or_default()
}

/// The store, while records are on.
pub fn records(ext: &Ext) -> Option<std::cell::RefMut<'_, TextRecords>> {
    ext.try_get::<TextServices>()?
        .0
        .as_ref()
        .map(|store| store.borrow_mut())
}

/// Where a run on the current context publishes probe hits: these records,
/// while they are on and probes are installed. The run holds the store, so
/// records turned off during it only stop taking what it publishes.
pub(crate) fn probe_sink(sys: &Sys, ext: &Ext) -> Option<probe::Sink> {
    if !crate::probes::installed(ext) {
        return None;
    }
    let store = ext.try_get::<TextServices>()?.0.as_ref()?;
    Some(probe::Sink {
        to: store.clone(),
        thread: sys.contexts.get(sys.current as usize).map_or(0, |c| c.tid),
    })
}

impl probe::Publish for Shared {
    fn publish(&self, thread: u32, report: probe::Report<'_>) -> bool {
        let Ok(mut records) = self.try_borrow_mut() else {
            return false;
        };
        records.probed(thread, report, None);
        true
    }

    fn committed(
        &self,
        thread: u32,
        hit: &probe::Hit,
        memory: &mut adv_cpu::memory::Memory,
    ) -> bool {
        let Ok(mut records) = self.try_borrow_mut() else {
            return false;
        };
        let next = records.next;
        let TextRecords {
            startup, watches, ..
        } = &mut *records;
        startup.captured(hit, next, watches, memory);
        let text = records
            .text_probes
            .contains(&hit.probe)
            .then(|| probe_line(memory, hit))
            .flatten();
        records.probed(thread, probe::Report::Hit(hit), text);
        true
    }
}

fn probe_line(memory: &adv_cpu::memory::Memory, hit: &probe::Hit) -> Option<String> {
    let pointer = u32::from_le_bytes(hit.bytes(0).try_into().ok()?);
    let mut bytes = [0; probe::SPAN_BYTES];
    let (len, _) = memory.peek(pointer, &mut bytes);
    let units = bytes[..len].as_chunks::<2>().0;
    let end = units.iter().position(|&unit| unit == [0; 2])?;
    let units = units[..end].iter().map(|&unit| u16::from_le_bytes(unit));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

/// The calling guest thread's ID, from its TEB client ID.
pub fn thread(env: &Env<'_>) -> u32 {
    let teb = env.sys.contexts[env.context as usize].teb;
    env.cpu.read_u32(teb + 0x24).unwrap_or(0)
}

/// Watch `len` guest bytes at `address` until a write meets them, while
/// records are on (EXEC-WATCH-1). Its end becomes a [`WatchEnded`] record.
/// `None` when the bytes cannot be watched.
pub fn watch_writes(env: &mut Env<'_>, address: u32, len: u32) -> Option<u64> {
    let watch = {
        let mut records = records(env.ext)?;
        records.watches += 1;
        records.watches
    };
    env.cpu.watch_writes(watch, address, len).then_some(watch)
}

/// Observe the lifetime of ambiguous host glyphs requested by a consumer.
pub fn witness_sources(env: &mut Env<'_>, plane: Plane, glyphs: &[[i32; 4]]) {
    for &rect in glyphs {
        let Some((address, len)) = evidence::byte_span(plane, rect) else {
            continue;
        };
        if let Some(watch) = watch_writes(env, address, len)
            && let Some(mut records) = records(env.ext)
        {
            records.witnesses.insert(watch);
            records.guard.witness(plane, rect, watch);
        }
    }
}

/// Release source witnesses before discarding the records.
pub fn cancel_source_witnesses(ext: &Ext, cpu: &mut dyn adv_cpu::backend::Guest) {
    if let Some(mut records) = records(ext) {
        records.startup.recipes.clear();
        records.startup.release(cpu);
        for watch in records.witnesses.drain() {
            cpu.unwatch_writes(watch);
        }
        for (watch, _) in records.learning_windows.drain() {
            cpu.unwatch_writes(watch);
        }
    }
}

/// Begin learning at the backing of a delivered unresolved field.
pub fn learn_writes(ext: &Ext, cpu: &mut dyn adv_cpu::backend::Guest) {
    let Some(mut records) = records(ext) else {
        return;
    };
    for watch in std::mem::take(&mut records.cancel_learning) {
        if records.learning_windows.remove(&watch).is_some() {
            cpu.unwatch_writes(watch);
        }
    }
    for gap in std::mem::take(&mut records.learning_gaps) {
        let Some((address, len)) = gap.bytes() else {
            continue;
        };
        let key = (address, len);
        if records
            .attempted
            .get(&key)
            .is_some_and(|&latest| gap.version <= latest)
        {
            continue;
        }
        if records.attempted.len() == TextRecords::CAPACITY && !records.attempted.contains_key(&key)
        {
            continue;
        }
        if records
            .learning_windows
            .values()
            .any(|&(at, width, _)| (at, width) == (address, len))
        {
            continue;
        }
        records.attempted.insert(key, gap.version);
        records.watches += 1;
        let watch = records.watches;
        if cpu.watch_learning_writes(watch, address, len, Vec::new()) {
            records.learning_windows.insert(watch, (address, len, gap));
        }
    }
}

/// Keep the write watches that ended since the last call, as ended by the
/// thread that runs on `sys`; the owner calls this whenever it regains
/// control from guest code and before handlers record anything.
pub(crate) fn took_writes(sys: &Sys, ext: &Ext, cpu: &mut dyn adv_cpu::backend::Guest) {
    let events = cpu.take_write_events();
    if events.is_empty() {
        return;
    }
    let Some(mut records) = records(ext) else {
        return;
    };
    let thread = sys.contexts.get(sys.current as usize).map_or(0, |c| c.tid);
    for event in events {
        let (watch, end) = match event {
            adv_cpu::memory::WriteEvent::Wrote {
                watch,
                address,
                len,
                writer,
            } => (
                watch,
                WatchEnd::Wrote {
                    address,
                    len,
                    writer,
                },
            ),
            adv_cpu::memory::WriteEvent::Ended { watch } => (watch, WatchEnd::Unmapped),
        };
        records.startup.ended(watch);
        if records.witnesses.remove(&watch) {
            records.guard.end_witness(watch);
        }
        if let Some((_, _, gap)) = records.learning_windows.remove(&watch)
            && let Some(code) = cpu.take_writer_code(watch)
        {
            records.writers.push((gap, code));
        }
        let sequence = records.sequence();
        records.push(TextRecord::Watch(WatchEnded {
            sequence,
            thread,
            watch,
            end,
        }));
    }
}

/// Note pixels a host handler moved, while records are on.
pub fn moved(
    env: &Env<'_>,
    kind: MoveKind,
    destination: Store,
    rect: [i32; 4],
    source: Store,
    map: Option<Map>,
) {
    if let Some(mut records) = records(env.ext) {
        let mut read = |at, bytes: &mut [u8]| env.cpu.read(at, bytes).is_ok();
        let thread = thread(env);
        records.moved(
            thread,
            kind,
            destination,
            rect,
            source,
            map,
            Some(&mut read),
        );
    }
}

/// Note pixels a host handler wrote over a store, while records are on.
pub fn overwrote(env: &Env<'_>, store: Store, rect: [i32; 4], effect: Effect) {
    if let Some(mut records) = records(env.ext) {
        records.overwrote(thread(env), store, rect, effect);
    }
}

/// The records a DIB body with `services` notes into, while they are on.
fn body_records(services: &adv_cpu::body::Services) -> Option<std::cell::RefMut<'_, TextRecords>> {
    let pointer = services.text_state.cast::<Shared>();
    if pointer.is_null() {
        return None;
    }
    // SAFETY: `set` keeps this allocation in the extension while the pointer
    // is published, and body services are captured afresh for each entry.
    let store = unsafe { &*pointer };
    store.try_borrow_mut().ok()
}

/// Note a copy a DIB body completed; `services` are the body's, and `read`
/// reads the memory it read and wrote.
pub fn copied(
    services: adv_cpu::body::Services,
    kind: MoveKind,
    destination: Plane,
    rect: [i32; 4],
    source: Plane,
    offset: [i32; 2],
    read: Read<'_>,
) {
    if let Some(mut store) = body_records(&services) {
        store.moved(
            services.thread,
            kind,
            Store::Memory(destination),
            rect,
            Store::Memory(source),
            Some(Map::offset(offset[0], offset[1])),
            Some(read),
        );
    }
}

/// Note rectangles a DIB body filled; `services` are the body's.
pub fn filled(
    services: adv_cpu::body::Services,
    destination: Plane,
    rects: &[[i32; 4]],
    effect: Effect,
) {
    if let Some(mut store) = body_records(&services) {
        for &rect in rects {
            store.overwrote(services.thread, Store::Memory(destination), rect, effect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane(bits: u32) -> Plane {
        Plane {
            bits,
            stride: 64,
            bpp: 32,
            origin: [0, 0],
            size: [16, 16],
        }
    }

    // spec: WINE-UNIX-8
    #[test]
    fn records_beyond_capacity_are_counted_as_dropped() {
        let mut records = TextRecords::default();
        for _ in 0..TextRecords::CAPACITY + 2 {
            let sequence = records.sequence();
            records.push(TextRecord::Glyph(ProducedGlyph {
                sequence,
                thread: 1,
                caller: 0,
                dc: Some(2),
                font: 0,
                face: String::new(),
                height: 0,
                code: Code::Unicode(65),
                buffer: 0,
                len: 1,
            }));
        }
        let batch = records.take();
        assert_eq!(
            (batch.records.len(), batch.dropped),
            (TextRecords::CAPACITY, 2)
        );
        assert_eq!(batch.records[0].sequence(), 2);
        assert_eq!(records.take(), TextBatch::default());
    }

    // spec: WINE-UNIX-8
    #[test]
    fn moves_are_kept_only_from_stores_that_hold_text() {
        let mut records = TextRecords::default();
        let mut read = |_, bytes: &mut [u8]| {
            bytes.fill(0);
            true
        };
        let rect = [0, 0, 4, 4];
        let memory = |bits| Store::Memory(plane(bits));
        let texture = Store::Resource(Resource {
            allocation: (1, 2),
            subresource: 0,
        });
        let map = Some(Map::offset(1, 2));
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x2000),
            rect,
            memory(0x1000),
            map,
            Some(&mut read),
        );
        let sequence = records.sequence();
        records.push(TextRecord::Line(DrawnLine {
            sequence,
            thread: 7,
            caller: 0,
            dc: 1,
            plane: Some(plane(0x1000)),
            font: 0,
            face: String::new(),
            height: 0,
            clip: None,
            glyphs: Vec::new(),
        }));
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x2000),
            [0, 0, 0, 4],
            memory(0x1000),
            map,
            Some(&mut read),
        );
        // A plane inside the text's bytes holds text, one past them does not.
        let inner = Store::Memory(Plane {
            size: [4, 4],
            ..plane(0x1100)
        });
        records.moved(
            7,
            MoveKind::Upload,
            texture,
            rect,
            inner,
            None,
            Some(&mut read),
        );
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x5000),
            rect,
            memory(0x1400),
            map,
            Some(&mut read),
        );
        records.moved(
            7,
            MoveKind::Present,
            Store::Window(9),
            rect,
            texture,
            map,
            Some(&mut read),
        );
        let kept: Vec<_> = records
            .take()
            .records
            .into_iter()
            .filter_map(|record| match record {
                TextRecord::Move(moved) => Some((moved.kind, moved.source, moved.destination)),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            [
                (MoveKind::Upload, inner, texture),
                (MoveKind::Present, texture, Store::Window(9)),
            ]
        );
    }

    // spec: WINE-UNIX-13
    #[test]
    fn losing_an_automatic_observation_retires_its_dependency() {
        let mut records = TextRecords::default();
        records.set_selectors([(3, None), (4, None)].into_iter());
        let sequence = records.sequence();
        records.push(TextRecord::Probe(ProbeHit {
            sequence,
            thread: 1,
            probe: 3,
            generation: 1,
            pc: 0,
            regs: [0; 8],
            spans: [None, None],
            selection: None,
            text: None,
        }));
        for _ in 0..TextRecords::CAPACITY {
            records.installed(Vec::new());
        }
        assert_eq!(records.take_retired_observations(), HashSet::from([3]));
        assert!(records.take_retired_observations().is_empty());
        assert_eq!(records.take().dropped, 1);
    }

    // spec: WINE-UNIX-13
    #[test]
    fn exhausted_gaps_wait_for_a_new_version_and_selection_stays_in_its_footprint() {
        use adv_cpu::backend::{Guest, Prot};
        let mut ext = Ext::default();
        ext.insert(TextServices(Some(Default::default())));
        let mut cpu = adv_cpu::Cpu::new(0x1000, false).unwrap();
        let address = 0x400000;
        cpu.map(address, 4096, Prot::RW).unwrap();
        let sample = Sample {
            store: Store::Memory(Plane {
                bits: address,
                bpp: 32,
                stride: 16,
                origin: [0, 0],
                size: [4, 1],
            }),
            version: 1,
            rect: Some([0, 0, 4, 1]),
        };
        let queue = |sample| records(&ext).unwrap().learning_gaps.push(sample);
        queue(sample);
        queue(sample);
        learn_writes(&ext, &mut cpu);
        let stats = cpu.executor().memory().learning_writes();
        assert_eq!(
            (stats.opened, stats.consumed, stats.protection_switches),
            (1, 0, 1)
        );
        cpu.write(address, &[1]).unwrap();
        let watch = match cpu.take_write_events().as_slice() {
            [adv_cpu::memory::WriteEvent::Wrote { watch, .. }] => *watch,
            events => panic!("{events:?}"),
        };
        records(&ext)
            .unwrap()
            .learning_windows
            .remove(&watch)
            .unwrap();

        let stats = cpu.executor().memory().learning_writes();
        let probes = cpu.executor().probe_counts();
        assert_eq!(
            (stats.opened, stats.consumed, stats.protection_switches),
            (1, 1, 2)
        );
        for _ in 0..4 {
            queue(sample);
            learn_writes(&ext, &mut cpu);
        }
        assert_eq!(cpu.executor().memory().learning_writes(), stats);
        assert_eq!(cpu.executor().probe_counts().published, probes.published);
        assert_eq!(cpu.executor().probe_counts().bytes, probes.bytes);
        assert!(cpu.take_write_events().is_empty());
        queue(Sample {
            version: 2,
            ..sample
        });
        learn_writes(&ext, &mut cpu);
        assert_eq!(cpu.executor().memory().learning_writes().opened, 2);

        let register = adv_cpu::integer::Reg {
            index: 0,
            width: 4,
            shift: 0,
        };
        let observation = SelectionProbe {
            sample,
            register: ObservedRegister::Selector(register),
            destination: Some((
                adv_cpu::integer::Address {
                    base: Some(adv_cpu::integer::Reg {
                        index: 1,
                        ..register
                    }),
                    index: None,
                    scale: 1,
                    displacement: 0,
                    word: false,
                    fs: false,
                },
                4,
            )),
        };
        let mut regs = [0; 8];
        regs[0] = 7;
        regs[1] = address;
        assert_eq!(
            observation.observe(&regs),
            Some((sample, ObservedValue::Number(7)))
        );
        regs[1] = address + 16;
        assert_eq!(observation.observe(&regs), None);
    }

    fn line(records: &mut TextRecords, plane: Plane) {
        let sequence = records.sequence();
        records.push(TextRecord::Line(DrawnLine {
            sequence,
            thread: 7,
            caller: 0,
            dc: 1,
            plane: Some(plane),
            font: 0,
            face: String::new(),
            height: 0,
            clip: None,
            glyphs: Vec::new(),
        }));
    }

    // spec: WINE-UNIX-8
    #[test]
    fn writes_without_text_over_text_are_overwrites() {
        let mut records = TextRecords::default();
        let mut read = |_, bytes: &mut [u8]| {
            bytes.fill(0);
            true
        };
        let rect = [0, 0, 4, 4];
        let memory = |bits| Store::Memory(plane(bits));
        let texture = |n| {
            Store::Resource(Resource {
                allocation: (n, 0),
                subresource: 0,
            })
        };
        // Nothing holds text yet: no write is kept.
        records.overwrote(7, memory(0x1000), rect, Effect::Cleared);
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x1000),
            rect,
            memory(0x5000),
            None,
            Some(&mut read),
        );
        line(&mut records, plane(0x1000));
        records.moved(
            7,
            MoveKind::Upload,
            texture(1),
            rect,
            memory(0x1000),
            None,
            Some(&mut read),
        );
        records.overwrote(7, memory(0x1000), [0, 0, 0, 4], Effect::Cleared);
        records.overwrote(7, memory(0x1000), rect, Effect::Cleared);
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x1000),
            rect,
            memory(0x5000),
            None,
            Some(&mut read),
        );
        // A draw keeps each source that holds text; one with none overwrites.
        let sources = [(texture(2), None), (texture(1), None)];
        records.drew(7, MoveKind::Draw, texture(3), rect, &sources, None);
        records.drew(
            7,
            MoveKind::Draw,
            texture(3),
            rect,
            &[(texture(2), None)],
            None,
        );
        records.drew(7, MoveKind::Draw, texture(3), rect, &[], None);
        records.drew(7, MoveKind::Draw, texture(4), rect, &[], None);
        let kept: Vec<_> = records
            .take()
            .records
            .into_iter()
            .filter_map(|record| match record {
                TextRecord::Move(moved) => Some((moved.destination, Some(moved.source), None)),
                TextRecord::Overwrite(o) => Some((o.store, None, Some(o.effect))),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            [
                (texture(1), Some(memory(0x1000)), None),
                (memory(0x1000), None, Some(Effect::Cleared)),
                (memory(0x1000), None, Some(Effect::Unknown)),
                (texture(3), Some(texture(1)), None),
                (texture(3), None, Some(Effect::Unknown)),
                (texture(3), None, Some(Effect::Unknown)),
            ]
        );
    }

    // spec: WINE-UNIX-8
    #[test]
    fn moves_overwrite_memory_cells_the_guest_changed() {
        let memory = std::cell::RefCell::new(vec![0u8; 0x10000]);
        let mut read = |at: u32, bytes: &mut [u8]| {
            let at = at as usize - 0x10000;
            let memory = memory.borrow();
            match memory.get(at..at + bytes.len()) {
                Some(held) => {
                    bytes.copy_from_slice(held);
                    true
                }
                None => false,
            }
        };
        let dib = plane(0x10000);
        let window = Plane {
            bits: 0x14000,
            ..plane(0x14000)
        };
        let glyph = |c: char, x: i32| DrawnGlyph {
            code: Code::Unicode(u32::from(c)),
            origin: [x, 10],
            ink: [x, 2, x + 4, 10],
        };
        let mut records = TextRecords::default();
        let sequence = records.sequence();
        records.push(TextRecord::Line(DrawnLine {
            sequence,
            thread: 7,
            caller: 0,
            dc: 1,
            plane: Some(dib),
            font: 0,
            face: String::new(),
            height: 0,
            clip: None,
            glyphs: vec![glyph('A', 0), glyph('B', 8)],
        }));
        records.composed(7, dib, &mut read);
        // The guest writes one byte of B's pixels: row 5, column 9.
        memory.borrow_mut()[5 * 64 + 9 * 4] = 1;
        let whole = [0, 0, 16, 16];
        let map = Some(Map::offset(0, 0));
        let (from, to) = (Store::Memory(dib), Store::Memory(window));
        records.moved(7, MoveKind::Copy, to, whole, from, map, Some(&mut read));
        // A move it cannot read through carries no text.
        let texture = Store::Resource(Resource {
            allocation: (1, 0),
            subresource: 0,
        });
        records.moved(7, MoveKind::Upload, texture, whole, from, map, None);
        let batch = records.take();
        let mut evidence = evidence::Evidence::default();
        evidence.take(&batch);
        let shown = |store| -> Vec<Vec<usize>> {
            let runs = evidence.runs(store, whole);
            runs.iter()
                .map(|run| run.glyphs.iter().map(|glyph| glyph.0).collect())
                .collect()
        };
        assert_eq!(shown(to), [[0]]);
        assert_eq!(shown(from), [[0]]);
        assert_eq!(shown(texture), Vec::<Vec<usize>>::new());
        let overwrites: Vec<_> = batch
            .records
            .iter()
            .filter_map(|record| match record {
                TextRecord::Overwrite(o) => Some((o.store, o.rect)),
                _ => None,
            })
            .collect();
        // The texture never held text, so its upload leaves no overwrite.
        assert_eq!(overwrites, [(from, [8, 2, 12, 10])]);
    }

    /// Guest memory from 0x10000, read as a move reads it.
    fn guest(memory: &std::cell::RefCell<Vec<u8>>) -> impl FnMut(u32, &mut [u8]) -> bool + '_ {
        move |at: u32, bytes: &mut [u8]| {
            let at = at as usize - 0x10000;
            match memory.borrow().get(at..at + bytes.len()) {
                Some(held) => {
                    bytes.copy_from_slice(held);
                    true
                }
                None => false,
            }
        }
    }

    /// Paint `ink` of a top-down 32-bit `plane` with a pattern of `seed`.
    fn paint(memory: &std::cell::RefCell<Vec<u8>>, plane: Plane, ink: [i32; 4], seed: u8) {
        let mut memory = memory.borrow_mut();
        for y in ink[1]..ink[3] {
            for x in ink[0]..ink[2] {
                let at = plane.bits as usize - 0x10000 + (y * plane.stride + x * 4) as usize;
                let shade = ((x - ink[0]) * 16 + (y - ink[1])) as u8;
                memory[at..at + 4].copy_from_slice(&[seed, shade, 0x80, 0]);
            }
        }
    }

    fn drawn(records: &mut TextRecords, plane: Plane, glyphs: &[(char, i32, [i32; 4])]) -> u64 {
        let sequence = records.sequence();
        let glyphs = glyphs
            .iter()
            .map(|&(c, x, ink)| DrawnGlyph {
                code: Code::Unicode(u32::from(c)),
                origin: [x, 10],
                ink,
            })
            .collect();
        records.push(TextRecord::Line(DrawnLine {
            sequence,
            thread: 7,
            caller: 0,
            dc: 1,
            plane: Some(plane),
            font: 0,
            face: String::new(),
            height: 0,
            clip: None,
            glyphs,
        }));
        sequence
    }

    // spec: WINE-UNIX-8
    #[test]
    fn glyphs_the_guest_copied_are_found_where_the_host_reads_them() {
        let memory = std::cell::RefCell::new(vec![0u8; 0x10000]);
        let dib = Plane {
            bits: 0x10000,
            stride: 256,
            bpp: 32,
            origin: [0, 0],
            size: [64, 16],
        };
        let frame = Plane {
            bits: 0x18000,
            stride: 512,
            size: [128, 16],
            ..dib
        };
        let mut records = TextRecords::default();
        let (a, b, a2) = ([0, 2, 6, 10], [10, 2, 16, 10], [20, 2, 26, 10]);
        let glyphs = [
            ('A', 0, a),
            (' ', 8, [8, 10, 8, 10]),
            ('B', 10, b),
            ('A', 20, a2),
        ];
        let line = drawn(&mut records, dib, &glyphs);
        for (ink, seed) in [(a, 1), (b, 2), (a2, 1)] {
            paint(&memory, dib, ink, seed);
        }
        records.composed(7, dib, &mut guest(&memory));
        // The guest copies the line's pixels 40 pixels into its frame.
        {
            let mut memory = memory.borrow_mut();
            for y in 0..16 {
                let row = memory[y * 256..y * 256 + 128].to_vec();
                memory[0x8000 + y * 512 + 160..][..128].copy_from_slice(&row);
            }
        }
        let texture = Store::Resource(Resource {
            allocation: (1, 0),
            subresource: 0,
        });
        let whole = [0, 0, 128, 16];
        let upload = |records: &mut TextRecords| {
            let map = Some(Map::offset(0, 0));
            let read = &mut guest(&memory);
            records.moved(
                7,
                MoveKind::Upload,
                texture,
                whole,
                Store::Memory(frame),
                map,
                Some(read),
            );
        };
        upload(&mut records);
        let batch = records.take();
        let found: Vec<_> = batch
            .records
            .iter()
            .filter_map(|record| match record {
                TextRecord::Found(found) => Some(found.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(found.len(), 1, "{:?}", batch.records);
        let shifted = |r: [i32; 4]| [r[0] + 40, r[1], r[2] + 40, r[3]];
        assert_eq!(
            (found[0].line, found[0].length, found[0].at),
            (line, 4, [40, 10])
        );
        let glyphs: Vec<_> = found[0]
            .glyphs
            .iter()
            .map(|glyph| (glyph.index, glyph.rect, glyph.blank))
            .collect();
        assert_eq!(
            glyphs,
            [
                (0, shifted(a), false),
                (1, [48, 2, 50, 10], true),
                (2, shifted(b), false),
                (3, shifted(a2), false)
            ]
        );
        let mut evidence = evidence::Evidence::default();
        evidence.take(&batch);
        let shown = |evidence: &evidence::Evidence| -> Vec<(Vec<usize>, bool)> {
            let runs = evidence.runs(texture, whole);
            runs.iter()
                .map(|run| (run.glyphs.iter().map(|g| g.0).collect(), run.complete))
                .collect()
        };
        assert_eq!(shown(&evidence), [(vec![0, 1, 2, 3], true)]);
        // The same bytes are not searched again.
        upload(&mut records);
        let matching = records.matching();
        assert_eq!((matching.searches, matching.unchanged), (1, 1));
        assert_eq!((matching.matches, matching.ambiguous), (3, 0));
        // A guest write over B overwrites it; the glyphs still held are
        // not found again.
        memory.borrow_mut()[0x8000 + 5 * 512 + 52 * 4] ^= 0xff;
        upload(&mut records);
        let batch = records.take();
        evidence.take(&batch);
        assert!(
            !batch
                .records
                .iter()
                .any(|r| matches!(r, TextRecord::Found(_))),
            "{:?}",
            batch.records
        );
        assert_eq!(shown(&evidence), [(vec![0, 1, 3], false)]);
        assert_eq!(records.matching().searches, 2);
    }

    // spec: WINE-UNIX-8 WINE-UNIX-10
    #[test]
    fn images_two_codes_share_or_without_differing_pixels_are_not_found() {
        let memory = std::cell::RefCell::new(vec![0u8; 0x10000]);
        let dib = Plane {
            bits: 0x10000,
            stride: 256,
            bpp: 32,
            origin: [0, 0],
            size: [64, 16],
        };
        let mut records = TextRecords::default();
        let (c, d, e) = ([0, 2, 6, 10], [10, 2, 16, 10], [20, 2, 26, 10]);
        drawn(
            &mut records,
            dib,
            &[('C', 0, c), ('D', 10, d), ('E', 20, e)],
        );
        // C and D look alike; E is one solid color.
        paint(&memory, dib, c, 3);
        paint(&memory, dib, d, 3);
        {
            let mut memory = memory.borrow_mut();
            for y in 2..10 {
                for x in 20..26 {
                    memory[y * 256 + x * 4..][..4].copy_from_slice(&[9, 9, 9, 0]);
                }
            }
        }
        records.composed(7, dib, &mut guest(&memory));
        let other = Plane {
            bits: 0x18000,
            ..dib
        };
        {
            let mut memory = memory.borrow_mut();
            let copy = memory[..0x1000].to_vec();
            memory[0x8000..0x9000].copy_from_slice(&copy);
        }
        let texture = Store::Resource(Resource {
            allocation: (1, 0),
            subresource: 0,
        });
        let map = Some(Map::offset(0, 0));
        let read = &mut guest(&memory);
        records.moved(
            7,
            MoveKind::Upload,
            texture,
            [0, 0, 64, 16],
            Store::Memory(other),
            map,
            Some(read),
        );
        let batch = records.take();
        assert!(
            !batch
                .records
                .iter()
                .any(|r| matches!(r, TextRecord::Found(_))),
            "{:?}",
            batch.records
        );
        let matching = records.matching();
        assert_eq!((matching.matches, matching.ambiguous), (2, 2));
        let root = Root {
            window: 1,
            store: texture,
            rect: c,
        };
        records.stage_frame(1, &[root]);
        assert!(records.take_delivered_frames().is_empty());
        records.delivered_frame(1);
        let frames = records.take_delivered_frames();
        let field = &frames[0].windows[0].runs[0];
        assert_eq!(field.levels, [EvidenceLevel::Content]);
        assert_eq!(
            field.candidates,
            [vec![Code::Unicode(67), Code::Unicode(68)]]
        );
        assert_eq!(records.matching(), matching);

        // The delivered ambiguous glyph asks for a witness on its next composition.
        drawn(&mut records, other, &[('C', 0, c)]);
        assert_eq!(records.composed(7, other, &mut guest(&memory)), [c]);
        let (address, len) = evidence::byte_span(other, c).unwrap();
        let mut observed = adv_cpu::memory::Memory::new(other.bits, 4096).unwrap();
        observed
            .protect(
                other.bits,
                4096,
                adv_cpu::memory::READ | adv_cpu::memory::WRITE,
            )
            .unwrap();
        let pixels = memory.borrow();
        let relative = (address - dib.bits) as usize;
        observed
            .write(address, &pixels[relative..][..len as usize])
            .unwrap();
        let initial_epoch = observed.epoch;
        assert!(observed.watch_writes(1, address, len as usize));
        assert_eq!(observed.epoch - initial_epoch, 1);
        records.guard.witness(other, c, 1);
        let present = |records: &mut TextRecords, serial| {
            records.moved(
                7,
                MoveKind::Upload,
                texture,
                c,
                Store::Memory(other),
                map,
                Some(&mut guest(&memory)),
            );
            records.stage_frame(serial, &[root]);
            records.delivered_frame(serial);
            records
                .take_delivered_frames()
                .remove(0)
                .windows
                .remove(0)
                .runs
                .remove(0)
        };
        let proven = present(&mut records, 2);
        assert_eq!(proven.levels, [EvidenceLevel::Source]);
        assert!(observed.take_write_events().is_empty());
        assert_eq!(observed.epoch - initial_epoch, 1);

        // Writing back the same byte consumes source evidence.
        observed.write(address, &pixels[relative..][..1]).unwrap();
        let events = observed.take_write_events();
        assert_eq!(observed.epoch - initial_epoch, 2);
        assert!(matches!(
            events.as_slice(),
            [adv_cpu::memory::WriteEvent::Wrote {
                watch: 1,
                len: 1,
                ..
            }]
        ));
        records.guard.end_witness(1);
        let content = present(&mut records, 3);
        assert_eq!(content.levels, [EvidenceLevel::Content]);
        assert_eq!(content.candidates, field.candidates);
    }

    // spec: WINE-UNIX-8
    #[test]
    fn device_moves_repeated_over_unchanged_stores_are_kept_once() {
        let mut records = TextRecords::default();
        let mut read = |_, bytes: &mut [u8]| {
            bytes.fill(0);
            true
        };
        let resource = |n| {
            Store::Resource(Resource {
                allocation: (n, 0),
                subresource: 0,
            })
        };
        let (back, window) = (resource(1), Store::Window(9));
        let rect = [0, 0, 4, 4];
        let map = Some(Map::offset(0, 0));
        line(&mut records, plane(0x1000));
        let upload = |records: &mut TextRecords, read: &mut dyn FnMut(u32, &mut [u8]) -> bool| {
            records.moved(
                7,
                MoveKind::Upload,
                back,
                rect,
                Store::Memory(plane(0x1000)),
                map,
                Some(read),
            );
        };
        let present = |records: &mut TextRecords| {
            records.moved(7, MoveKind::Present, window, rect, back, map, None);
        };
        upload(&mut records, &mut read);
        present(&mut records);
        present(&mut records);
        // An upload is checked every time; the frame it writes is new.
        upload(&mut records, &mut read);
        present(&mut records);
        present(&mut records);
        // A present of another buffer, then the first again, are new frames.
        records.moved(7, MoveKind::Present, window, rect, resource(2), map, None);
        records.moved(7, MoveKind::Present, window, rect, resource(2), map, None);
        present(&mut records);
        let kinds: Vec<_> = records
            .take()
            .records
            .into_iter()
            .filter_map(|record| match record {
                TextRecord::Move(moved) => Some(moved.kind),
                TextRecord::Overwrite(_) => Some(MoveKind::Copy),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                MoveKind::Upload,
                MoveKind::Present,
                MoveKind::Upload,
                MoveKind::Present,
                // The other buffer holds no text: it overwrites the window once.
                MoveKind::Copy,
                MoveKind::Present,
            ]
        );
    }

    #[test]
    fn plane_spans_cover_bottom_up_rows() {
        let up = Plane {
            stride: -64,
            ..plane(0x1000 + 64 * 15)
        };
        assert_eq!(up.span(), [0x1000, 0x1400]);
        assert_eq!(plane(0x1000).span(), [0x1000, 0x1400]);
    }

    #[test]
    fn marked_memory_merges_touching_ranges() {
        let mut holdings = Holdings::default();
        for bits in [0x3000, 0x1000, 0x1400] {
            holdings.mark(Store::Memory(plane(bits)));
        }
        assert_eq!(holdings.memory, [[0x1000, 0x1800], [0x3000, 0x3400]]);
    }
}
