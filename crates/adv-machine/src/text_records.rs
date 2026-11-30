//! Host text, drawing transfers and committed guest probes (WINE-UNIX-8).

#[cfg(feature = "text-audit")]
pub mod audit;
pub mod geometry;
use crate::{Env, Ext, Sys};
use adv_cpu::{backend::GuestExt, probe};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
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

/// Original text shared by the lines of one host call.
#[derive(Debug, PartialEq, Eq)]
pub struct Submission {
    pub sequence: u64,
    pub text: String,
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
    pub submission: Option<Rc<Submission>>,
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
    /// The complete line read from a learned text slot at the commit.
    pub text: Option<String>,
    pub position: Option<[i32; 4]>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlKind {
    WindowText,
    MessageBox,
    D3dxFont,
    DirectWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextProbeKind {
    Setter,
    Control {
        kind: ControlKind,
        wide: bool,
        image: (u32, u32),
        layout: Option<TextLayout>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextLayout {
    /// Offset of the text pointer and the following unit count.
    pub text: u32,
    /// Offset of the layout width and the following height in DIPs.
    pub extent: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlText {
    Wide(String),
    Ansi(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub sequence: u64,
    pub kind: ControlKind,
    pub caller: u32,
    pub window: u32,
    pub position: Option<[i32; 4]>,
    pub text: ControlText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playback {
    Start { looping: bool },
    Stop { interrupted: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum TextRecord {
    Line(DrawnLine),
    Glyph(ProducedGlyph),
    Move(MovedPixels),
    Overwrite(Overwrite),
    Watch(WatchEnded),
    Probes(ProbesInstalled),
    Probe(ProbeHit),
    Stale(StaleProbe),
    Control(Control),
    Playback {
        sequence: u64,
        source: u64,
        event: Playback,
    },
}

impl TextRecord {
    pub fn sequence(&self) -> u64 {
        match self {
            TextRecord::Line(line) => line.sequence,
            TextRecord::Glyph(glyph) => glyph.sequence,
            TextRecord::Move(moved) => moved.sequence,
            TextRecord::Overwrite(overwrite) => overwrite.sequence,
            TextRecord::Watch(watch) => watch.sequence,
            TextRecord::Probes(installed) => installed.sequence,
            TextRecord::Probe(hit) => hit.sequence,
            TextRecord::Stale(stale) => stale.sequence,
            TextRecord::Control(control) => control.sequence,
            TextRecord::Playback { sequence, .. } => *sequence,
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
    /// For each device resource or window, the record that last wrote it.
    versions: std::collections::HashMap<Store, u64>,
    /// The last move kept into each device resource or window, with the
    /// versions of both stores after it.
    repeats: std::collections::HashMap<Store, (Repeat, u64, u64)>,
    /// The installed probes' generation; zero before the first.
    generation: u32,
    /// The last write watch named.
    watches: u64,
    text_probes: HashMap<u32, TextProbeKind>,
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

impl TextRecords {
    pub const CAPACITY: usize = 4096;

    /// The sequence number the next record carries.
    pub fn sequence(&mut self) -> u64 {
        let sequence = self.next;
        self.next += 1;
        sequence
    }

    pub fn push(&mut self, record: TextRecord) {
        if let TextRecord::Line(line) = &record
            && let Some(plane) = line.plane
        {
            self.holdings.mark(Store::Memory(plane));
        }
        let written = match &record {
            TextRecord::Move(moved) => Some(moved.destination),
            TextRecord::Overwrite(overwrite) => Some(overwrite.store),
            _ => None,
        };
        if let Some(store) = written.filter(|store| !matches!(store, Store::Memory(_))) {
            self.versions.insert(store, record.sequence());
        }
        if self.records.len() == Self::CAPACITY {
            self.records.pop_front();
            self.dropped += 1;
            // A reader that lost records needs every move again.
            self.repeats.clear();
        }
        self.records.push_back(record);
    }

    /// Keep a move when its source holds text; its destination then does.
    /// A move from a store without text over one with text overwrites it.
    pub fn moved(
        &mut self,
        thread: u32,
        kind: MoveKind,
        destination: Store,
        rect: [i32; 4],
        source: Store,
        map: Option<Map>,
    ) {
        self.drew(thread, kind, destination, rect, &[(source, map)]);
    }

    /// Keep each move from `sources` that hold text into `rect` of
    /// `destination`. When none holds text, the write overwrites whatever
    /// text the destination held there.
    pub fn drew(
        &mut self,
        thread: u32,
        kind: MoveKind,
        destination: Store,
        rect: [i32; 4],
        sources: &[(Store, Option<Map>)],
    ) {
        if empty(rect) {
            return;
        }
        let memory = |store: Store| matches!(store, Store::Memory(_));
        // A frame presented again from a back buffer nothing wrote since is
        // the same move again; guest memory can change unseen, so a move
        // through it is recorded every time.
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
            self.overwrote(thread, destination, rect, Effect::Unknown);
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
    }

    /// Keep a host write of other pixels over `rect` of `store` when the
    /// store holds text.
    pub fn overwrote(&mut self, thread: u32, store: Store, rect: [i32; 4], effect: Effect) {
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
    fn probed(
        &mut self,
        thread: u32,
        report: probe::Report<'_>,
        text: Option<String>,
        position: Option<[i32; 4]>,
    ) {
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
                position,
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

    pub fn set_text_probes(&mut self, ids: impl Iterator<Item = (u32, TextProbeKind)>) {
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
    ext.set_text_recording(enabled);
    if enabled {
        sys.add_body_services(services);
        ext.get_or_default::<TextServices>()
            .0
            .get_or_insert_with(Default::default);
    } else if ext.remove::<TextServices>().is_some() {
        let hook: fn(&Sys, &Ext, &mut adv_cpu::body::Services) = services;
        sys.body_services
            .retain(|existing| !std::ptr::fn_addr_eq(*existing, hook));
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
    if !ext.text_recording() {
        return None;
    }
    let store = ext.try_get::<TextServices>()?.0.as_ref()?;
    crate::text_audit_lock!();
    Some(store.borrow_mut())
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
        records.probed(thread, report, None, None);
        true
    }

    fn committed(&self, thread: u32, hit: &probe::Hit, memory: &adv_cpu::memory::Memory) -> bool {
        let Ok(mut records) = self.try_borrow_mut() else {
            return false;
        };
        let kind = records.text_probes.get(&hit.probe).copied();
        if let Some(TextProbeKind::Control {
            kind,
            wide,
            image,
            layout,
        }) = kind
        {
            crate::text_audit_entry!(match kind {
                ControlKind::WindowText => "SetWindowText",
                ControlKind::MessageBox => "MessageBox",
                ControlKind::D3dxFont => "D3DX Font DrawText",
                ControlKind::DirectWrite => "DirectWrite TextLayout Draw",
            });
            crate::text_audit_lock!();
            let words = hit.bytes(0).as_chunks::<4>().0;
            let Some(&caller) = words.first() else {
                return true;
            };
            let caller = u32::from_le_bytes(caller);
            // An ANSI wrapper can call the wide API in the same module.
            if caller.wrapping_sub(image.0) < image.1 {
                return true;
            }
            let read = |address, bytes: &mut [u8]| memory.peek(address, bytes).0;
            let (window, position, pointer, count) = if let Some(layout) = layout {
                let &[_, object, _, _, x, y] = words else {
                    return true;
                };
                let object = u32::from_le_bytes(object);
                let pair = |offset| {
                    let mut bytes = [0; 8];
                    (read(object.checked_add(offset)?, &mut bytes) == bytes.len()).then(|| {
                        [
                            bytes[..4].try_into().unwrap(),
                            bytes[4..].try_into().unwrap(),
                        ]
                        .map(u32::from_le_bytes)
                    })
                };
                let Some([pointer, count]) = pair(layout.text) else {
                    return true;
                };
                let position = pair(layout.extent).and_then(|extent| {
                    let [x, y] = [x, y].map(f32::from_le_bytes);
                    let [width, height] = extent.map(f32::from_bits);
                    let edges = [x, y, x + width, y + height];
                    edges
                        .iter()
                        .all(|edge| edge.is_finite())
                        .then(|| {
                            [
                                edges[0].floor(),
                                edges[1].floor(),
                                edges[2].ceil(),
                                edges[3].ceil(),
                            ]
                            .map(|edge| edge as i32)
                        })
                        .filter(|rect| !empty(*rect))
                });
                (0, position, pointer, Some(count))
            } else if kind == ControlKind::D3dxFont {
                let &[_, _, _, pointer, count, position, flags] = words else {
                    return true;
                };
                let [pointer, count, position, flags] =
                    [pointer, count, position, flags].map(u32::from_le_bytes);
                const DT_CALCRECT: u32 = 0x400;
                if flags & DT_CALCRECT != 0 || (count as i32) < -1 {
                    return true;
                }
                (
                    0,
                    peek_position(position, read),
                    pointer,
                    (count != u32::MAX).then_some(count),
                )
            } else {
                let &[_, window, pointer] = words else {
                    return true;
                };
                (
                    u32::from_le_bytes(window),
                    None,
                    u32::from_le_bytes(pointer),
                    None,
                )
            };
            let text = if wide {
                peek_utf16(pointer, count, read).map(ControlText::Wide)
            } else {
                peek_ansi(pointer, count, read).map(ControlText::Ansi)
            };
            if let Some(text) = text {
                let sequence = records.sequence();
                records.push(TextRecord::Control(Control {
                    sequence,
                    kind,
                    caller,
                    window,
                    position,
                    text,
                }));
            }
            return true;
        }
        let (text, position) = if kind == Some(TextProbeKind::Setter) {
            let read = |at, bytes: &mut [u8]| memory.peek(at, bytes).0;
            let text = probe_pointer(hit, 0).and_then(|pointer| peek_line(pointer, read));
            let position = probe_pointer(hit, 1).and_then(|pointer| peek_position(pointer, read));
            (text, position)
        } else {
            (None, None)
        };
        records.probed(thread, probe::Report::Hit(hit), text, position);
        true
    }
}

fn peek_ansi(
    pointer: u32,
    count: Option<u32>,
    mut peek: impl FnMut(u32, &mut [u8]) -> usize,
) -> Option<Vec<u8>> {
    let bound = 1024 * 1024;
    let mut text = Vec::new();
    for offset in 0..count.unwrap_or(bound).min(bound) {
        let mut byte = [0];
        if peek(pointer.checked_add(offset)?, &mut byte) != 1 {
            return None;
        }
        if byte[0] == 0 {
            return Some(text);
        }
        text.push(byte[0]);
    }
    count.is_some_and(|count| count <= bound).then_some(text)
}

fn probe_pointer(hit: &probe::Hit, span: usize) -> Option<u32> {
    Some(u32::from_le_bytes(hit.bytes(span).try_into().ok()?))
}

/// Peek an ordered rectangle of four little-endian guest coordinates.
pub fn peek_position(pointer: u32, peek: impl FnOnce(u32, &mut [u8]) -> usize) -> Option<[i32; 4]> {
    let mut bytes = [0; 16];
    if peek(pointer, &mut bytes) != bytes.len() {
        return None;
    }
    let rect =
        std::array::from_fn(|i| i32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()));
    (!empty(rect)).then_some(rect)
}

/// Peek a complete UTF-16 string without affecting guest memory state.
pub fn peek_line(pointer: u32, peek: impl FnMut(u32, &mut [u8]) -> usize) -> Option<String> {
    peek_utf16(pointer, None, peek)
}

fn peek_utf16(
    pointer: u32,
    count: Option<u32>,
    mut peek: impl FnMut(u32, &mut [u8]) -> usize,
) -> Option<String> {
    const MAX_UNITS: u32 = 512 * 1024;
    let limit = count.unwrap_or(MAX_UNITS).min(MAX_UNITS);
    let mut read = 0;
    let mut ended = false;
    let units = (0..limit).map_while(|offset| {
        let mut bytes = [0; 2];
        if peek(pointer.checked_add(offset * 2)?, &mut bytes) != bytes.len() {
            return None;
        }
        let unit = u16::from_le_bytes(bytes);
        if unit == 0 {
            ended = true;
            return None;
        }
        read += 1;
        Some(unit)
    });
    let text = char::decode_utf16(units).collect::<Result<String, _>>();
    if ended || count == Some(read) {
        text.ok()
    } else {
        None
    }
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
        let sequence = records.sequence();
        records.push(TextRecord::Watch(WatchEnded {
            sequence,
            thread,
            watch,
            end,
        }));
    }
}

/// Keep the full text when a host call positions or shapes several glyph runs.
pub fn submission(ext: &Ext, text: impl FnOnce() -> String) -> Option<Rc<Submission>> {
    let mut records = records(ext)?;
    Some(Rc::new(Submission {
        sequence: records.sequence(),
        text: text(),
    }))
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
        records.moved(thread(env), kind, destination, rect, source, map);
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

/// Note a copy a DIB body completed.
pub fn copied(
    services: adv_cpu::body::Services,
    kind: MoveKind,
    destination: Plane,
    rect: [i32; 4],
    source: Plane,
    offset: [i32; 2],
) {
    if let Some(mut store) = body_records(&services) {
        store.moved(
            services.thread,
            kind,
            Store::Memory(destination),
            rect,
            Store::Memory(source),
            Some(Map::offset(offset[0], offset[1])),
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

    // spec: WINE-UNIX-8
    #[test]
    fn complete_text_reads_only_to_its_count_or_terminator() {
        let mut consumed = 0;
        let result = peek_line(0, |address, out| {
            let bytes = b"A\0B\0\0\0trailing bytes";
            let at = address as usize;
            consumed += out.len();
            out.copy_from_slice(&bytes[at..at + out.len()]);
            out.len()
        });
        assert_eq!(result.as_deref(), Some("AB"));
        assert_eq!(consumed, 6);
        assert_eq!(
            peek_utf16(u32::MAX - 1, Some(1), |address, out| {
                assert_eq!(address, u32::MAX - 1);
                out.copy_from_slice(b"A\0");
                out.len()
            })
            .as_deref(),
            Some("A")
        );
        assert_eq!(
            peek_ansi(u32::MAX, Some(1), |address, out| {
                assert_eq!(address, u32::MAX);
                out[0] = b'A';
                out.len()
            })
            .as_deref(),
            Some(b"A".as_slice())
        );
    }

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
        let rect = [0, 0, 4, 4];
        let memory = |bits| Store::Memory(plane(bits));
        let texture = Store::Resource(Resource {
            allocation: (1, 2),
            subresource: 0,
        });
        let map = Some(Map::offset(1, 2));
        records.moved(7, MoveKind::Copy, memory(0x2000), rect, memory(0x1000), map);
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
            submission: None,
        }));
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x2000),
            [0, 0, 0, 4],
            memory(0x1000),
            map,
        );
        // A plane inside the text's bytes holds text, one past them does not.
        let inner = Store::Memory(Plane {
            size: [4, 4],
            ..plane(0x1100)
        });
        records.moved(7, MoveKind::Upload, texture, rect, inner, None);
        records.moved(7, MoveKind::Copy, memory(0x5000), rect, memory(0x1400), map);
        records.moved(7, MoveKind::Present, Store::Window(9), rect, texture, map);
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
            submission: None,
        }));
    }

    // spec: WINE-UNIX-8
    #[test]
    fn writes_without_text_over_text_are_overwrites() {
        let mut records = TextRecords::default();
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
        );
        line(&mut records, plane(0x1000));
        records.moved(7, MoveKind::Upload, texture(1), rect, memory(0x1000), None);
        records.overwrote(7, memory(0x1000), [0, 0, 0, 4], Effect::Cleared);
        records.overwrote(7, memory(0x1000), rect, Effect::Cleared);
        records.moved(
            7,
            MoveKind::Copy,
            memory(0x1000),
            rect,
            memory(0x5000),
            None,
        );
        // A draw keeps each source that holds text; one with none overwrites.
        let sources = [(texture(2), None), (texture(1), None)];
        records.drew(7, MoveKind::Draw, texture(3), rect, &sources);
        records.drew(7, MoveKind::Draw, texture(3), rect, &[(texture(2), None)]);
        records.drew(7, MoveKind::Draw, texture(3), rect, &[]);
        records.drew(7, MoveKind::Draw, texture(4), rect, &[]);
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
    fn device_moves_repeated_over_unchanged_stores_are_kept_once() {
        let mut records = TextRecords::default();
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
        let upload = |records: &mut TextRecords| {
            records.moved(
                7,
                MoveKind::Upload,
                back,
                rect,
                Store::Memory(plane(0x1000)),
                map,
            );
        };
        let present = |records: &mut TextRecords| {
            records.moved(7, MoveKind::Present, window, rect, back, map);
        };
        upload(&mut records);
        present(&mut records);
        present(&mut records);
        // An upload is checked every time; the frame it writes is new.
        upload(&mut records);
        present(&mut records);
        present(&mut records);
        // A present of another buffer, then the first again, are new frames.
        records.moved(7, MoveKind::Present, window, rect, resource(2), map);
        records.moved(7, MoveKind::Present, window, rect, resource(2), map);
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
