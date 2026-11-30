//! Learn layout at a character map lookup or a glyph buffer read.

use super::text_lines::{Assembly, Ruby};
use adv_cpu::backend::{Guest, GuestExt, Prot, Reg};
use adv_cpu::memory::{ReadObservation, WriteStop};
use adv_machine::probes::{BufferObserver, ReadObserver, WriteObserver};
use adv_machine::{CtxId, Env, Ext};
use iced_x86::{Code, Decoder, DecoderOptions, OpKind, Register};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const WATCH_LIMIT: usize = 16;
const STOP_LIMIT: u32 = 32;
const STACK_BYTES: usize = 256;
const TEXT_BYTES: usize = 256;
const FIELD_WATCH: u64 = 1 << 63;
const SCAN_BYTES: u32 = 32 * 1024 * 1024;
const PAGE_BYTES: usize = adv_cpu::memory::PAGE_SIZE;

#[derive(Default)]
pub(super) struct Learning {
    watched: Vec<Watched>,
    next_watch: u64,
    ready: Vec<LayoutCapture>,
    writes: BTreeMap<u64, WriteTarget>,
    exhausted: u64,
    scanned_bytes: Option<u32>,
    buffer_sites: BTreeSet<u32>,
    learned: Vec<Site>,
    extent: [u32; 2],
    setter_streams: BTreeMap<u32, u32>,
    bindings: BTreeMap<u32, (u32, BoundSite)>,
    wake: Option<adv_sync::WakeEvent>,
    lines: BTreeMap<(u32, u32), Assembly>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum GlyphCode {
    Unicode(u32),
    Index { font: u32, glyph: u32 },
    Mapped(Rc<[u32]>),
}

impl GlyphCode {
    fn contains(&self, code: u32) -> bool {
        match self {
            Self::Unicode(known) => *known == code,
            Self::Index { .. } => false,
            Self::Mapped(known) => known.contains(&code),
        }
    }
}

enum Source {
    Cmap {
        bytes: Vec<u8>,
        copied: Option<ObservationCount>,
    },
    Glyph {
        code: GlyphCode,
        copied: Option<ObservationCount>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ObservationCount {
    stops: u32,
    faults: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextField {
    address: u32,
    cursor: u32,
    terminator: u32,
    advances: u32,
    faults: u32,
}

impl TextField {
    fn new(address: u32, pointer: u32, text: &str) -> Self {
        Self {
            address,
            cursor: pointer,
            terminator: pointer.saturating_add(text.encode_utf16().count() as u32 * 2),
            advances: 0,
            faults: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteTarget {
    Field {
        field: TextField,
        stream_site: u32,
        anchor: u32,
    },
    Queue {
        address: u32,
        len: u32,
        code: GlyphCode,
        anchor: u32,
        reads: ObservationCount,
    },
    Buffer {
        address: u32,
        len: u32,
        anchor: u32,
        copy_fault: Option<bool>,
    },
}

impl WriteTarget {
    fn span(&self) -> (u32, u32) {
        match self {
            Self::Field { field, .. } => (field.address, 4),
            Self::Queue { address, len, .. } | Self::Buffer { address, len, .. } => {
                (*address, *len)
            }
        }
    }
}

struct Watched {
    id: u64,
    address: u32,
    len: u32,
    source: Source,
    anchor: u32,
    stops: u32,
    faults: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutSource {
    Cmap,
    CmapCopy,
    Glyph,
    GlyphCopy,
    TextChange,
    Queue,
    Buffer,
    BufferCopy,
}

/// Text and its call frame at the lookup that exposed the layout.
#[derive(Debug, PartialEq, Eq)]
pub struct LayoutCapture {
    pub sequence: u64,
    pub thread: CtxId,
    pub caller: u32,
    pub entry: u32,
    pub text_slot: u32,
    pub position: Option<[i32; 4]>,
    position_slot: Option<u32>,
    pub(super) stream_site: u32,
    anchor: u32,
    pub text: String,
    pub ruby: Vec<Ruby>,
    pub source: LayoutSource,
    pub learning_stops: u32,
    pub learning_faults: u32,
}

pub(super) struct Site {
    pub pc: u32,
    pub text_slot: u32,
    pub position_slot: Option<u32>,
    pub stream_site: u32,
    pub anchor: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BoundSite {
    pub stream: u32,
    pub anchor: Option<u32>,
}

pub(super) fn bound(ext: &mut Ext, sites: impl Iterator<Item = (u32, u32, BoundSite)>) {
    if let Some(learning) = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    {
        learning.bindings = sites.map(|(id, pc, site)| (id, (pc, site))).collect();
    }
}

pub(super) fn retire(ext: &mut Ext) {
    let Some(records) = super::text_records::records(ext) else {
        return;
    };
    let stale: Vec<_> = records
        .pending()
        .filter_map(|record| match record {
            super::text_records::TextRecord::Stale(stale) => Some(stale.probe),
            _ => None,
        })
        .collect();
    drop(records);
    if let Some(learning) = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    {
        for id in stale {
            learning.bindings.remove(&id);
        }
    }
}

pub(super) fn enable(
    ext: &mut Ext,
    cpu: &mut dyn Guest,
    wake: &adv_sync::WakeEvent,
    extent: [u32; 2],
    enabled: bool,
) {
    ext.set_text_learning(enabled);
    if enabled {
        ext.get_or_default::<Option<Learning>>()
            .get_or_insert_with(|| Learning {
                wake: Some(wake.clone()),
                extent,
                ..Learning::default()
            });
        ext.insert(ReadObserver(observe));
        ext.insert(WriteObserver(observe_write));
        ext.insert(adv_nt::file::ReadObserver(file_read));
        ext.insert(BufferObserver(buffer_exposed));
    } else if let Some(learning) = ext.remove::<Option<Learning>>().flatten() {
        for watch in learning.watched {
            cpu.unwatch_reads(watch.id);
        }
        for watch in learning.writes.into_keys() {
            cpu.unwatch_writes(watch);
        }
        ext.remove::<ReadObserver>();
        ext.remove::<WriteObserver>();
        ext.remove::<adv_nt::file::ReadObserver>();
        ext.remove::<BufferObserver>();
    }
}

pub(super) fn exhausted(ext: &Ext) -> u64 {
    ext.try_get::<Option<Learning>>()
        .and_then(Option::as_ref)
        .map_or(0, |learning| learning.exhausted)
}

fn host_anchor(env: &Env<'_>) -> u32 {
    use adv_nt::identity::Images;
    use iced_x86::FlowControl;

    let caller = env.caller();
    let Some(images) = env.ext.try_get::<Images>() else {
        return caller;
    };
    let guest_call = |at| {
        images
            .containing(at)
            .is_some_and(|image| !image.is_distribution())
            && env.cpu.accessible(at, 1, Prot::EXEC)
    };
    if guest_call(caller) {
        return caller;
    }
    let (words, len) = stack_words(env.cpu, env.cpu.reg(Reg::Esp));
    words[..len]
        .iter()
        .copied()
        .find(|&next| {
            guest_call(next)
                && (2..=7u32).any(|length| {
                    let Some(at) = next.checked_sub(length) else {
                        return false;
                    };
                    let mut bytes = [0; 7];
                    let bytes = &mut bytes[..length as usize];
                    if env.cpu.peek(at, bytes) != bytes.len() {
                        return false;
                    }
                    let call =
                        Decoder::with_ip(32, bytes, u64::from(at), DecoderOptions::NONE).decode();
                    call.next_ip() == u64::from(next)
                        && matches!(
                            call.flow_control(),
                            FlowControl::Call | FlowControl::IndirectCall
                        )
                })
        })
        .unwrap_or(caller)
}

fn file_read(env: &mut Env<'_>, address: u32, len: u32) {
    let mut signature = [0; 4];
    if len < 4 || env.cpu.peek(address, &mut signature) != 4 || !sfnt(&signature) {
        return;
    }
    let anchor = host_anchor(env);
    if env
        .ext
        .get::<Option<Learning>>()
        .as_ref()
        .is_some_and(|learning| learning.bound_anchor(anchor))
    {
        return;
    }
    let Some((offset, bytes)) = read_cmap(len, false, |offset, out| {
        address
            .checked_add(offset)
            .is_some_and(|at| env.cpu.peek(at, out) == out.len())
    }) else {
        return;
    };
    let learning = env
        .ext
        .get_mut::<Option<Learning>>()
        .as_mut()
        .expect("enabled text observation");
    learning.watch(
        env.cpu,
        address + offset,
        bytes.len() as u32,
        Source::Cmap {
            bytes,
            copied: None,
        },
        anchor,
    );
}

fn buffer_exposed(env: &mut Env<'_>, address: u32, len: u32) {
    // The pinned D3DX font API already supplies the complete string.
    if env
        .ext
        .try_get::<adv_nt::identity::Images>()
        .and_then(|images| images.containing(env.caller()))
        .filter(|image| image.name.starts_with("d3dx9_"))
        .is_some_and(|image| {
            let Some(table) = image.table() else {
                return false;
            };
            let (words, len) = stack_words(env.cpu, env.cpu.reg(Reg::Esp));
            words[..len].iter().any(|pc| {
                pc.checked_sub(image.base)
                    .and_then(|rva| table.at(rva))
                    .is_some_and(|symbol| {
                        matches!(
                            symbol.name.as_ref(),
                            "ID3DXFontImpl_DrawTextA" | "ID3DXFontImpl_DrawTextW"
                        )
                    })
            })
        })
    {
        return;
    }
    let caller = host_anchor(env);
    let learning = env
        .ext
        .get_mut::<Option<Learning>>()
        .as_mut()
        .expect("enabled text observation");
    if learning.bound_anchor(caller) || !learning.buffer_sites.insert(caller) {
        return;
    }
    if learning.watched.is_empty() {
        learning.scan(env.cpu, caller);
    }
    learning.watch_write(
        env.cpu,
        WriteTarget::Buffer {
            address,
            len,
            anchor: caller,
            copy_fault: None,
        },
    );
}

fn read_cmap(
    len: u32,
    all_checksums: bool,
    mut read: impl FnMut(u32, &mut [u8]) -> bool,
) -> Option<(u32, Vec<u8>)> {
    if len < 12 {
        return None;
    }
    let mut header = [0; 12];
    if !read(0, &mut header) || !sfnt(&header) {
        return None;
    }
    let count = u16::from_be_bytes([header[4], header[5]]);
    let directory_len = 12 + u32::from(count) * 16;
    if directory_len > len {
        return None;
    }
    let mut directory = vec![0; directory_len as usize];
    if !read(0, &mut directory) {
        return None;
    }
    let (offset, table_len, sum) = cmap_entry(&directory, len as usize)?;
    let mut table = vec![0; table_len];
    if !read(offset, &mut table) || !cmap_sum(&table, sum) {
        return None;
    }
    if all_checksums {
        for record in directory[12..].as_chunks::<16>().0 {
            if &record[..4] == b"cmap" {
                continue;
            }
            let start = be32(record, 8)?;
            let size = be32(record, 12)?;
            let mut actual = 0u32;
            let mut bytes = [0; PAGE_BYTES];
            for at in (0..size).step_by(PAGE_BYTES) {
                let length = (size - at).min(PAGE_BYTES as u32) as usize;
                if !read(start + at, &mut bytes[..length]) {
                    return None;
                }
                if at == 0 && &record[..4] == b"head" {
                    bytes.get_mut(8..12)?.fill(0);
                }
                actual = actual.wrapping_add(checksum(&bytes[..length]));
            }
            if actual != be32(record, 4)? {
                return None;
            }
        }
    }
    Some((offset, table))
}

pub(super) fn take(ext: &mut Ext) -> Vec<LayoutCapture> {
    let Some(learning) = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    else {
        return Vec::new();
    };
    let ready = std::mem::take(&mut learning.ready);
    if ready.is_empty() {
        return ready;
    }
    let visible: Vec<String> = {
        let records = super::text_records::records(ext);
        ready
            .iter()
            .enumerate()
            .map(|(index, capture)| {
                let next = ready.get(index + 1).map_or(u64::MAX, |next| next.sequence);
                records
                    .as_ref()
                    .into_iter()
                    .flat_map(|records| records.pending())
                    .filter_map(|record| {
                        let super::text_records::TextRecord::Line(line) = record else {
                            return None;
                        };
                        (line.thread == capture.thread
                            && (capture.sequence..next).contains(&line.sequence))
                        .then_some(line)
                    })
                    .flat_map(|line| {
                        line.glyphs.iter().filter_map(|glyph| match glyph.code {
                            super::text_records::Code::Unicode(scalar) => char::from_u32(scalar),
                            _ => None,
                        })
                    })
                    .collect()
            })
            .collect()
    };
    let learning = ext.get_mut::<Option<Learning>>().as_mut().unwrap();
    ready
        .into_iter()
        .zip(visible)
        .filter_map(|(mut capture, visible)| {
            let assembly = learning
                .lines
                .entry((capture.caller, capture.entry))
                .or_default();
            let sentence = assembly.submit(
                &capture.text,
                (!visible.is_empty()).then_some(visible.as_str()),
                capture.sequence,
            )?;
            capture.text = sentence.text;
            capture.ruby = sentence.ruby;
            Some(capture)
        })
        .collect()
}

pub(super) fn take_sites(ext: &mut Ext) -> Vec<Site> {
    ext.try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        .map_or_else(Vec::new, |learning| std::mem::take(&mut learning.learned))
}

pub(super) fn stream_site(ext: &Ext, setter: u32) -> u32 {
    ext.try_get::<Option<Learning>>()
        .and_then(Option::as_ref)
        .and_then(|learning| {
            learning
                .bindings
                .values()
                .find_map(|(pc, site)| (*pc == setter).then_some(site.stream))
                .or_else(|| learning.setter_streams.get(&setter).copied())
        })
        .unwrap_or(setter)
}

pub(super) fn font_ready(env: &mut Env<'_>, address: u32, bytes: &[u8]) {
    adv_machine::text_audit_entry!("AddFontMemResourceEx");
    if !env.ext.text_learning() {
        return;
    }
    let anchor = host_anchor(env);
    if let Some(learning) = env
        .ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        && !learning.bound_anchor(anchor)
    {
        learning.arm(env.cpu, address, bytes, anchor);
    }
}

pub(super) fn glyph_ready(env: &mut Env<'_>, address: u32, len: u32, code: GlyphCode) {
    if !env.ext.text_learning() {
        return;
    }
    let anchor = host_anchor(env);
    if let Some(learning) = env
        .ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    {
        if learning.bound_anchor(anchor) {
            return;
        }
        learning.watch(
            env.cpu,
            address,
            len,
            Source::Glyph { code, copied: None },
            anchor,
        );
    }
}

impl Learning {
    fn bound_anchor(&self, anchor: u32) -> bool {
        self.bindings
            .values()
            .any(|(_, site)| site.anchor == Some(anchor))
    }

    fn scan(&mut self, cpu: &mut dyn Guest, anchor: u32) {
        if self.scanned_bytes.is_some() {
            return;
        }
        let mut remaining = SCAN_BYTES;
        let mut next = 0;
        let mut page = [0; PAGE_BYTES];
        while remaining >= PAGE_BYTES as u32 && self.watched.len() < WATCH_LIMIT {
            let Some(at) = cpu.next_private_page(next, 1 << 32) else {
                break;
            };
            let Some(after) = at.checked_add(PAGE_BYTES as u32) else {
                break;
            };
            next = after;
            remaining -= PAGE_BYTES as u32;
            if cpu.peek(at, &mut page) != PAGE_BYTES {
                continue;
            }
            for (offset, _) in page
                .windows(4)
                .enumerate()
                .filter(|(_, prefix)| sfnt(prefix))
            {
                let address = at + offset as u32;
                let limit = remaining.min(u32::MAX - address);
                let candidate = read_cmap(limit, true, |offset, bytes| {
                    let count = bytes.len() as u32;
                    let Some(budget) = remaining.checked_sub(count) else {
                        return false;
                    };
                    remaining = budget;
                    cpu.peek(address + offset, bytes) == bytes.len()
                });
                if let Some((offset, bytes)) = candidate {
                    self.watch(
                        cpu,
                        address + offset,
                        bytes.len() as u32,
                        Source::Cmap {
                            bytes,
                            copied: None,
                        },
                        anchor,
                    );
                }
            }
        }
        self.scanned_bytes = Some(SCAN_BYTES - remaining);
    }

    fn arm(&mut self, cpu: &mut dyn Guest, address: u32, bytes: &[u8], anchor: u32) {
        let Some((offset, bytes)) = cmap(bytes) else {
            return;
        };
        let Some(map) = address.checked_add(offset) else {
            return;
        };
        self.watch(
            cpu,
            map,
            bytes.len() as u32,
            Source::Cmap {
                bytes: bytes.to_vec(),
                copied: None,
            },
            anchor,
        );
    }

    fn watch(&mut self, cpu: &mut dyn Guest, address: u32, len: u32, source: Source, anchor: u32) {
        if let Some(index) = self
            .watched
            .iter()
            .position(|watch| watch.address == address)
        {
            let old = self.watched.swap_remove(index);
            cpu.unwatch_reads(old.id);
        }
        if self.watched.len() == WATCH_LIMIT {
            return;
        }
        self.next_watch += 1;
        let id = self.next_watch;
        if cpu.watch_reads(id, address, len) {
            self.watched.push(Watched {
                id,
                address,
                len,
                source,
                anchor,
                stops: 0,
                faults: 0,
            });
        }
    }

    fn read(
        &mut self,
        cpu: &mut dyn Guest,
        thread: CtxId,
        read: ReadObservation,
    ) -> Option<LayoutCapture> {
        let index = self
            .watched
            .iter()
            .position(|watch| watch.id == read.watch)?;
        let watch = &mut self.watched[index];
        let anchor = watch.anchor;
        watch.stops += 1;
        watch.faults += u32::from(read.fault);
        let captured = read
            .matched
            .then(|| layout(cpu, thread, watch, read, self.extent))
            .flatten();
        let copy = if read.matched && captured.is_none() {
            let copied = Some(ObservationCount {
                stops: watch.stops,
                faults: watch.faults,
            });
            match &watch.source {
                Source::Cmap {
                    bytes,
                    copied: None,
                } => copied_to(cpu, watch, read).map(|(to, len)| {
                    (
                        to,
                        len,
                        Source::Cmap {
                            bytes: bytes.clone(),
                            copied,
                        },
                    )
                }),
                Source::Glyph { code, copied: None } => {
                    copied_to(cpu, watch, read).map(|(to, len)| {
                        (
                            to,
                            len,
                            Source::Glyph {
                                code: code.clone(),
                                copied,
                            },
                        )
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        let queue = if read.matched
            && captured.is_none()
            && let Source::Glyph {
                code,
                copied: Some(copy),
            } = &watch.source
        {
            Some(WriteTarget::Queue {
                address: watch.address,
                len: watch.len,
                code: code.clone(),
                anchor,
                reads: ObservationCount {
                    stops: copy.stops + watch.stops,
                    faults: copy.faults + watch.faults,
                },
            })
        } else {
            None
        };
        if captured.is_some() || copy.is_some() || queue.is_some() || watch.stops == STOP_LIMIT {
            if captured.is_none() && copy.is_none() && queue.is_none() {
                self.exhausted += 1;
            }
            cpu.unwatch_reads(watch.id);
            self.watched.swap_remove(index);
        }
        if let Some((to, len, source)) = copy {
            self.watch(cpu, to, len, source, anchor);
        }
        if let Some(queue) = queue {
            self.watch_write(cpu, queue);
        }
        captured.map(|(capture, field)| {
            if let Some(field) = field {
                self.watch_write(
                    cpu,
                    WriteTarget::Field {
                        field,
                        stream_site: capture.stream_site,
                        anchor,
                    },
                );
            } else {
                self.remember(Site {
                    pc: capture.caller - 5,
                    text_slot: capture.text_slot - 4,
                    position_slot: capture.position_slot.map(|slot| slot - 4),
                    stream_site: capture.stream_site,
                    anchor,
                });
            }
            capture
        })
    }

    fn remember(&mut self, site: Site) {
        self.learned.push(site);
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }

    fn watch_write(&mut self, cpu: &mut dyn Guest, target: WriteTarget) {
        self.writes.retain(|id, _| cpu.write_watch_active(*id));
        let span = target.span();
        if self.writes.len() == WATCH_LIMIT
            || self.writes.values().any(|known| known.span() == span)
        {
            return;
        }
        self.next_watch += 1;
        let id = FIELD_WATCH | self.next_watch;
        if cpu.watch_write_context(id, span.0, span.1) {
            self.writes.insert(id, target);
        }
    }

    fn write(
        &mut self,
        cpu: &mut dyn Guest,
        thread: CtxId,
        write: WriteStop,
        inputs: [u32; 8],
    ) -> Option<LayoutCapture> {
        let mut target = self.writes.remove(&write.watch)?;
        let mut advances = 0;
        let mut advance_faults = 0;
        if let WriteTarget::Field { field, .. } = &mut target {
            if write.address != field.address || write.len != 4 {
                return None;
            }
            let pointer = cpu.read_u32(field.address).ok()?;
            if (field.cursor < pointer && pointer <= field.terminator)
                && (pointer - field.cursor).is_multiple_of(2)
            {
                field.cursor = pointer;
                field.advances += 1;
                field.faults += u32::from(write.fault);
                self.watch_write(cpu, target);
                return None;
            }
            advances = field.advances;
            advance_faults = field.faults;
        }
        let copy_fault = match target {
            WriteTarget::Buffer { copy_fault, .. } => copy_fault,
            _ => None,
        };
        let reads = match target {
            WriteTarget::Queue { reads, .. } => reads,
            _ => ObservationCount::default(),
        };
        let (source, pointer, codes, stream_site, anchor) = match target {
            WriteTarget::Field {
                ref field,
                stream_site,
                anchor,
            } => (
                LayoutSource::TextChange,
                Some(cpu.read_u32(field.address).ok()?),
                None,
                stream_site,
                anchor,
            ),
            WriteTarget::Queue {
                ref code, anchor, ..
            } => (LayoutSource::Queue, None, Some(code), write.writer, anchor),
            WriteTarget::Buffer { anchor, .. } => (
                if copy_fault.is_some() {
                    LayoutSource::BufferCopy
                } else {
                    LayoutSource::Buffer
                },
                None,
                None,
                write.writer,
                anchor,
            ),
        };
        let (words, len) = stack_words(cpu, inputs[4]);
        for (slot, &caller) in words[..len].iter().enumerate() {
            let Some(entry) = direct_call(cpu, caller) else {
                continue;
            };
            if write
                .writer
                .checked_sub(entry)
                .is_none_or(|distance| distance >= 4096)
            {
                continue;
            }
            let arguments = &words[slot + 1..len.min(slot + 9)];
            let live = [
                inputs[0], inputs[1], inputs[2], inputs[3], inputs[6], inputs[7],
            ];
            for (arg, &candidate) in arguments.iter().enumerate() {
                if pointer.is_some_and(|ptr| ptr != candidate) {
                    continue;
                }
                let Some(text) = text_at(cpu, candidate, |offset, unit| {
                    pointer.is_some()
                        || (inputs.contains(&candidate.wrapping_add(offset))
                            && codes.map_or_else(
                                || japanese(u32::from(unit)) && inputs.contains(&u32::from(unit)),
                                |code| code.contains(u32::from(unit)),
                            ))
                }) else {
                    continue;
                };
                let position = position(cpu, arguments, &live, candidate, self.extent);
                let stream_site =
                    if matches!(source, LayoutSource::Buffer | LayoutSource::BufferCopy) {
                        if let Some(field) = object_field(cpu, candidate, inputs[4], &live) {
                            self.watch_write(
                                cpu,
                                WriteTarget::Field {
                                    field: TextField::new(field, candidate, &text),
                                    stream_site: caller,
                                    anchor,
                                },
                            );
                        } else {
                            self.remember(Site {
                                pc: caller - 5,
                                text_slot: arg as u32 * 4,
                                position_slot: position.map(|(arg, _)| arg as u32 * 4),
                                stream_site: caller,
                                anchor,
                            });
                        }
                        caller
                    } else {
                        stream_site
                    };
                if source == LayoutSource::TextChange {
                    self.setter_streams.insert(write.writer, stream_site);
                }
                return Some(LayoutCapture {
                    sequence: 0,
                    thread,
                    caller,
                    entry: write.writer,
                    text_slot: (slot + arg + 1) as u32 * 4,
                    position: position.map(|(_, rect)| rect),
                    position_slot: position.map(|(arg, _)| (slot + arg + 1) as u32 * 4),
                    stream_site,
                    anchor,
                    text,
                    ruby: Vec::new(),
                    source,
                    learning_stops: 1 + advances + reads.stops + u32::from(copy_fault.is_some()),
                    learning_faults: u32::from(write.fault)
                        + advance_faults
                        + reads.faults
                        + u32::from(copy_fault == Some(true)),
                });
            }
        }
        if let WriteTarget::Buffer {
            address,
            len,
            copy_fault: None,
            ..
        } = target
            && write.address == inputs[7]
            && let Some(moved) = movs_length(cpu, write.writer, inputs[1], write.len)
            && let Some(offset) = write.address.checked_sub(address)
        {
            let source = inputs[6];
            let used = moved.min(len - offset);
            if (source
                .checked_add(used)
                .is_some_and(|end| end <= write.address)
                || write
                    .address
                    .checked_add(used)
                    .is_some_and(|end| end <= source))
                && cpu.accessible(source, used, Prot::RW)
            {
                self.watch_write(
                    cpu,
                    WriteTarget::Buffer {
                        address: source,
                        len: used,
                        anchor,
                        copy_fault: Some(write.fault),
                    },
                );
            }
        }
        None
    }
}

fn copied_to(cpu: &dyn Guest, watch: &Watched, read: ReadObservation) -> Option<(u32, u32)> {
    if read.address != watch.address {
        return None;
    }
    let moved = movs_length(cpu, cpu.reg(Reg::Eip), cpu.reg(Reg::Ecx), read.len)?;
    let to = cpu.reg(Reg::Edi);
    if moved >= watch.len
        && (to.checked_add(moved)? <= read.address || read.address.checked_add(moved)? <= to)
        && cpu.accessible(to, moved, Prot::RW)
        && cpu.accessible(read.address, moved, Prot::READ)
    {
        return Some((to, moved));
    }
    None
}

fn movs_length(cpu: &dyn Guest, pc: u32, count: u32, unit: u32) -> Option<u32> {
    if cpu.reg(Reg::Eflags) & (1 << 10) != 0 {
        return None;
    }
    let mut bytes = [0; 15];
    let len = cpu.peek(pc, &mut bytes);
    let instruction =
        Decoder::with_ip(32, &bytes[..len], u64::from(pc), DecoderOptions::NONE).decode();
    if !matches!(
        instruction.code(),
        Code::Movsb_m8_m8 | Code::Movsw_m16_m16 | Code::Movsd_m32_m32
    ) || !matches!(instruction.segment_prefix(), Register::None | Register::DS)
        || instruction.op0_kind() != OpKind::MemoryESEDI
    {
        return None;
    }
    unit.checked_mul(if instruction.has_rep_prefix() {
        count
    } else {
        1
    })
}

fn observe(cpu: &mut dyn Guest, ext: &mut Ext, thread: CtxId, read: ReadObservation) {
    let index = ext
        .try_get::<Option<Learning>>()
        .and_then(Option::as_ref)
        .filter(|_| read.matched)
        .and_then(|learning| {
            let at = learning.watched.iter().position(|w| w.id == read.watch)?;
            let Source::Glyph {
                code: GlyphCode::Index { font, glyph },
                copied,
            } = learning.watched[at].source
            else {
                return None;
            };
            Some((at, font, glyph, copied))
        });
    if let Some((at, font, glyph, copied)) = index {
        let codes = super::fonts::glyph_characters(ext, font, glyph);
        let learning = ext.get_mut::<Option<Learning>>().as_mut().unwrap();
        if codes.is_empty() {
            cpu.unwatch_reads(read.watch);
            learning.watched.swap_remove(at);
            return;
        }
        learning.watched[at].source = Source::Glyph {
            code: GlyphCode::Mapped(codes.into()),
            copied,
        };
    }
    let captured = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        .and_then(|learning| learning.read(cpu, thread, read));
    record_capture(ext, captured);
}

fn observe_write(
    cpu: &mut dyn Guest,
    ext: &mut Ext,
    thread: CtxId,
    write: WriteStop,
    inputs: [u32; 8],
) {
    let captured = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        .and_then(|learning| learning.write(cpu, thread, write, inputs));
    record_capture(ext, captured);
}

fn record_capture(ext: &mut Ext, captured: Option<LayoutCapture>) {
    if let Some(mut captured) = captured {
        if let Some(mut records) = super::text_records::records(ext) {
            captured.sequence = records.sequence();
        }
        let learning = ext.get_mut::<Option<Learning>>().as_mut().unwrap();
        if matches!(
            captured.source,
            LayoutSource::TextChange | LayoutSource::Queue
        ) {
            learning.remember(Site {
                pc: captured.entry,
                text_slot: captured.text_slot,
                position_slot: captured.position_slot,
                stream_site: captured.stream_site,
                anchor: captured.anchor,
            });
        }
        learning.ready.push(captured);
    }
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn sfnt(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some(b"\0\x01\0\0" | b"OTTO" | b"true"))
}

fn cmap_entry(directory: &[u8], len: usize) -> Option<(u32, usize, u32)> {
    if !sfnt(directory) {
        return None;
    }
    let count = usize::from(be16(directory, 4)?);
    let end = 12 + count * 16;
    let mut cmap = None;
    for record in directory.get(12..end)?.as_chunks::<16>().0 {
        let start = be32(record, 8)?;
        let size = be32(record, 12)?;
        if (start as usize) < end || start.checked_add(size)? as usize > len {
            return None;
        }
        if &record[..4] == b"cmap" && size as usize <= adv_device::text::MAX_FONT_RESOURCE_BYTES {
            cmap = Some((start, size as usize, be32(record, 4)?));
        }
    }
    cmap
}

fn cmap(font: &[u8]) -> Option<(u32, &[u8])> {
    let (at, size, sum) = cmap_entry(font, font.len())?;
    let table = &font[at as usize..at as usize + size];
    cmap_sum(table, sum).then_some((at, table))
}

fn cmap_sum(table: &[u8], sum: u32) -> bool {
    be16(table, 0) == Some(0) && sum == checksum(table)
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

fn coordinates(bytes: &[u8], at: usize, code: u32) -> Option<()> {
    let count = usize::from(be16(bytes, 2)?);
    let directory = bytes.get(4..4 + count * 8)?;
    for record in directory.as_chunks::<8>().0 {
        let start = be32(record, 4)? as usize;
        let Some(table) = bytes.get(start..) else {
            continue;
        };
        let Some(offset) = at.checked_sub(start) else {
            continue;
        };
        let matches = match be16(table, 0) {
            Some(4) => segment(table, offset, code).unwrap_or(false),
            Some(12) => group(table, offset, code).unwrap_or(false),
            _ => false,
        };
        if matches {
            return Some(());
        }
    }
    None
}

fn segment(table: &[u8], offset: usize, code: u32) -> Option<bool> {
    let code = u16::try_from(code).ok()?;
    let table = table.get(..usize::from(be16(table, 2)?))?;
    let count = usize::from(be16(table, 6)? / 2);
    let end = 14;
    let start = end + count * 2 + 2;
    let delta = start + count * 2;
    let ranges = delta + count * 2;
    for index in (0..count).map(|index| index * 2) {
        let high = be16(table, end + index)?;
        if code > high {
            continue;
        }
        let low = be16(table, start + index)?;
        if code < low {
            return Some(false);
        }
        if [end, start, delta, ranges]
            .iter()
            .any(|at| (*at + index..*at + index + 2).contains(&offset))
        {
            return Some(true);
        }
        let glyphs = usize::from(be16(table, ranges + index)?);
        let glyph = ranges + index + glyphs + usize::from(code - low) * 2;
        return Some(glyphs != 0 && (glyph..glyph + 2).contains(&offset));
    }
    Some(false)
}

fn group(table: &[u8], offset: usize, code: u32) -> Option<bool> {
    let table = table.get(..be32(table, 4)? as usize)?;
    let at = 16 + offset.checked_sub(16)? / 12 * 12;
    let index = (at - 16) / 12;
    if index >= be32(table, 12)? as usize {
        return Some(false);
    }
    Some((be32(table, at)?..=be32(table, at + 4)?).contains(&code))
}

fn layout(
    cpu: &dyn Guest,
    thread: CtxId,
    watch: &Watched,
    read: ReadObservation,
    extent: [u32; 2],
) -> Option<(LayoutCapture, Option<TextField>)> {
    let regs = [Reg::Eax, Reg::Ecx, Reg::Edx, Reg::Ebx, Reg::Esi, Reg::Edi].map(|reg| cpu.reg(reg));
    let (codes, source) = match &watch.source {
        Source::Cmap { bytes, copied } => {
            let offset = read.address.checked_sub(watch.address)? as usize;
            let codes = regs.map(|code| {
                (japanese(code) && coordinates(bytes, offset, code).is_some()).then_some(code)
            });
            if codes.iter().all(Option::is_none) {
                return None;
            }
            (
                codes,
                if copied.is_some() {
                    LayoutSource::CmapCopy
                } else {
                    LayoutSource::Cmap
                },
            )
        }
        Source::Glyph { copied, .. } => (
            [None; 6],
            if copied.is_some() {
                LayoutSource::GlyphCopy
            } else {
                LayoutSource::Glyph
            },
        ),
    };
    let copied = match &watch.source {
        Source::Glyph { copied, .. } | Source::Cmap { copied, .. } => copied.unwrap_or_default(),
    };
    let matches = |unit| match &watch.source {
        Source::Glyph { code, .. } => code.contains(unit),
        Source::Cmap { .. } => codes.contains(&Some(unit)),
    };
    let stack = cpu.reg(Reg::Esp);
    let (words, len) = stack_words(cpu, stack);
    let pc = cpu.reg(Reg::Eip);
    for (slot, &caller) in words[..len].iter().enumerate() {
        let Some(entry) = direct_call(cpu, caller) else {
            continue;
        };
        if pc
            .checked_sub(entry)
            .is_none_or(|distance| distance >= 4096)
        {
            continue;
        }
        let arguments = &words[slot + 1..len.min(slot + 9)];
        for (arg, &ptr) in arguments.iter().enumerate() {
            if let Some(text) = text_at(cpu, ptr, |offset, unit| {
                matches(u32::from(unit)) && regs.contains(&ptr.wrapping_add(offset))
            }) {
                let position = position(cpu, arguments, &regs, ptr, extent);
                let field = object_field(cpu, ptr, stack, &regs)
                    .map(|address| TextField::new(address, ptr, &text));
                let captured = LayoutCapture {
                    sequence: 0,
                    thread,
                    caller,
                    entry,
                    text_slot: (arg as u32 + 1) * 4,
                    position: position.map(|(_, rect)| rect),
                    position_slot: position.map(|(arg, _)| (arg + 1) as u32 * 4),
                    stream_site: caller,
                    anchor: watch.anchor,
                    text,
                    ruby: Vec::new(),
                    source,
                    learning_stops: watch.stops + copied.stops,
                    learning_faults: watch.faults + copied.faults,
                };
                return Some((captured, field));
            }
        }
    }
    None
}

fn position(
    cpu: &dyn Guest,
    arguments: &[u32],
    registers: &[u32; 6],
    text: u32,
    extent: [u32; 2],
) -> Option<(usize, [i32; 4])> {
    let mut candidates = arguments.iter().enumerate().filter_map(|(slot, &pointer)| {
        if pointer == text || !registers.contains(&pointer) {
            return None;
        }
        let rect = super::text_records::peek_position(pointer, |at, bytes| cpu.peek(at, bytes))?;
        (rect[0] >= 0 && rect[1] >= 0 && rect[2] as u32 <= extent[0] && rect[3] as u32 <= extent[1])
            .then_some((slot, rect))
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn stack_words(cpu: &dyn Guest, stack: u32) -> ([u32; STACK_BYTES / 4], usize) {
    let mut bytes = [0; STACK_BYTES];
    let len = cpu.peek(stack, &mut bytes) / 4;
    let words = bytes.as_chunks::<4>().0;
    (
        std::array::from_fn(|index| u32::from_le_bytes(words[index])),
        len,
    )
}

fn object_field(cpu: &dyn Guest, ptr: u32, stack: u32, regs: &[u32; 6]) -> Option<u32> {
    let mut found = None;
    for &object in regs {
        if object == ptr
            || object.wrapping_sub(stack) < STACK_BYTES as u32
            || !object.is_multiple_of(4)
        {
            continue;
        }
        let mut bytes = [0; 32];
        let len = cpu.peek(object, &mut bytes);
        for (offset, &word) in bytes[..len].as_chunks::<4>().0.iter().enumerate() {
            if u32::from_le_bytes(word) != ptr {
                continue;
            }
            let field = object.checked_add(offset as u32 * 4)?;
            if found.is_some_and(|old| old != field) {
                return None;
            }
            if cpu.accessible(field, 4, Prot::RW) {
                found = Some(field);
            }
        }
    }
    found
}

fn direct_call(cpu: &dyn Guest, next: u32) -> Option<u32> {
    let at = next.checked_sub(5)?;
    let mut insn = [0; 5];
    if cpu.peek(at, &mut insn) != insn.len()
        || insn[0] != 0xe8
        || !cpu.accessible(at, 5, Prot::EXEC)
    {
        return None;
    }
    let entry = next.wrapping_add(u32::from_le_bytes(insn[1..].try_into().ok()?));
    cpu.accessible(entry, 1, Prot::EXEC).then_some(entry)
}

fn text_at(cpu: &dyn Guest, ptr: u32, element: impl Fn(u32, u16) -> bool) -> Option<String> {
    let mut bytes = [0; TEXT_BYTES];
    let len = cpu.peek(ptr, &mut bytes);
    let mut utf16 = [0; TEXT_BYTES / 2];
    let (mut end, mut matched) = (None, false);
    for (index, &unit) in bytes[..len].as_chunks::<2>().0.iter().enumerate() {
        let unit = u16::from_le_bytes(unit);
        if unit == 0 {
            end = Some(index);
            break;
        }
        utf16[index] = unit;
        matched |= element(index as u32 * 2, unit);
    }
    if !matched {
        return None;
    }
    if let Some(end) = end {
        String::from_utf16(&utf16[..end]).ok()
    } else {
        super::text_records::peek_line(ptr, |at, bytes| cpu.peek(at, bytes))
    }
}

fn japanese(code: u32) -> bool {
    matches!(code, 0x3000..=0x30ff | 0x3400..=0x9fff | 0xff66..=0xff9f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_machine::{Clock, HostFn, Machine, Resolver, layout::PARK_ADDR};

    struct Empty;

    impl Resolver for Empty {
        fn provides(&self, _: &str) -> bool {
            false
        }

        fn host_fn(&self, _: &str, _: &str) -> Option<HostFn> {
            None
        }
    }

    fn machine(native: bool) -> Machine<adv_cpu::Cpu> {
        Machine::new(
            adv_cpu::Cpu::new(PARK_ADDR, native).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap()
    }

    // spec: WINE-UNIX-8
    #[test]
    fn resident_font_discovery_checks_all_tables_in_one_bounded_scan() {
        let mut machine = machine(false);
        let cpu = &mut machine.cpu;
        let data = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
        let font =
            include_bytes!("../../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");
        let address = data + 128;
        let changed = data + 2048;
        let (offset, _) = cmap(font).unwrap();
        cpu.write(address, font).unwrap();
        cpu.write(changed, font).unwrap();
        let record = font[12..]
            .as_chunks::<16>()
            .0
            .iter()
            .find(|entry| &entry[..4] == b"name")
            .unwrap();
        let name = be32(record, 8).unwrap();
        cpu.write(changed + name, &[0x80]).unwrap();

        let mut learning = Learning::default();
        learning.scan(cpu, 0);
        assert_eq!(learning.watched.len(), 1);
        assert_eq!(learning.watched[0].address, address + offset);
        let scanned = learning.scanned_bytes.unwrap();
        assert!((PAGE_BYTES as u32..=SCAN_BYTES).contains(&scanned));
        cpu.write(changed, font).unwrap();
        learning.scan(cpu, 0);
        assert_eq!(learning.scanned_bytes, Some(scanned));
        assert_eq!(learning.watched.len(), 1);
    }

    // spec: WINE-UNIX-8
    #[test]
    fn a_cmap_stop_recovers_the_complete_line_and_its_call_slot() {
        let mut machine = machine(false);
        let cpu = &mut machine.cpu;
        let data = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
        let code = machine.sys.vm.alloc(cpu, 4096, Prot::RWX).unwrap();
        let font =
            include_bytes!("../../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");
        cpu.write(data, font).unwrap();
        let (offset, table) = cmap(font).unwrap();
        let subtable = be32(table, 8).unwrap();
        // The second endCode entry is the fixture's kana segment.
        let address = data + offset + subtable + 16;
        let mut stale = *font;
        stale[(offset + subtable + 16) as usize] ^= 1;
        assert!(cmap(&stale).is_none());

        let text = "あい。";
        let ptr = data + 2048;
        let stack = data + 3072;
        let entry = code + 64;
        let caller = code + 5;
        let mut call = [0xe8; 5];
        call[1..].copy_from_slice(&(entry - caller).to_le_bytes());
        cpu.write(code, &call).unwrap();
        cpu.write(
            ptr,
            &text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        cpu.write(
            stack,
            &[caller, ptr]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        cpu.set_reg(Reg::Eip, entry);
        cpu.set_reg(Reg::Esp, stack);
        cpu.set_reg(Reg::Esi, ptr);
        cpu.set_reg(Reg::Eax, 0x3043);
        cpu.set_reg(Reg::Edx, 0x3042);

        let mut learning = Learning::default();
        learning.arm(cpu, data, font, 0);
        let watch = learning.watched[0].id;
        let read = ReadObservation {
            watch,
            address,
            len: 2,
            fault: false,
            matched: true,
        };
        assert!(
            learning
                .read(
                    cpu,
                    7,
                    ReadObservation {
                        address: address - 2,
                        ..read
                    }
                )
                .is_none()
        );
        assert_eq!(learning.watched[0].stops, 1);
        let collateral = ReadObservation {
            address: data,
            fault: true,
            matched: false,
            ..read
        };
        assert!(learning.read(cpu, 7, collateral).is_none());
        let captured = learning.read(cpu, 7, read);
        assert!(learning.watched.is_empty());
        assert_eq!(
            captured,
            Some(LayoutCapture {
                sequence: 0,
                thread: 7,
                caller,
                entry,
                text_slot: 4,
                position: None,
                position_slot: None,
                stream_site: caller,
                anchor: 0,
                text: text.into(),
                ruby: Vec::new(),
                source: LayoutSource::Cmap,
                learning_stops: 3,
                learning_faults: 1,
            })
        );
        learning.arm(cpu, data, font, 0);
        let watch = learning.watched[0].id;
        for _ in 0..STOP_LIMIT {
            assert!(
                learning
                    .read(
                        cpu,
                        7,
                        ReadObservation {
                            watch,
                            ..collateral
                        }
                    )
                    .is_none()
            );
        }
        assert!(learning.watched.is_empty());
        assert_eq!(learning.exhausted, 1);
    }

    // spec: WINE-UNIX-8
    #[test]
    fn a_preloaded_glyph_copy_moves_the_observation_to_its_consumer() {
        let mut machine = machine(false);
        let cpu = &mut machine.cpu;
        let data = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
        let code = machine.sys.vm.alloc(cpu, 4096, Prot::RWX).unwrap();
        let destination = data + 32;
        let ptr = data + 128;
        let stack = data + 256;
        let caller = code + 5;
        let entry = code + 64;
        let mut call = [0xe8; 5];
        call[1..].copy_from_slice(&(entry - caller).to_le_bytes());
        cpu.write(code, &call).unwrap();
        cpu.write(entry, &[0xf3, 0xa5]).unwrap(); // rep movsd
        cpu.set_reg(Reg::Eip, entry);
        cpu.set_reg(Reg::Esp, stack);
        cpu.set_reg(Reg::Esi, data);
        cpu.set_reg(Reg::Edi, destination);
        cpu.set_reg(Reg::Ecx, 4);

        let mut learning = Learning::default();
        learning.watch(
            cpu,
            data,
            16,
            Source::Glyph {
                code: GlyphCode::Mapped(Rc::from([0x3043, 0x3042])),
                copied: None,
            },
            0,
        );
        let read = ReadObservation {
            watch: learning.watched[0].id,
            address: data,
            len: 4,
            fault: false,
            matched: true,
        };
        assert!(learning.read(cpu, 7, read).is_none());
        assert_eq!(learning.watched.len(), 1);
        let derived = &learning.watched[0];
        assert_eq!((derived.address, derived.len), (destination, 16));
        assert_ne!(derived.id, read.watch);
        assert_eq!(
            cpu.executor_mut().run(entry + 2, 16).unwrap(),
            adv_cpu::RunOutcome::ReachedStop
        );

        let text = "あい。";
        cpu.write(
            ptr,
            &text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        cpu.write(
            stack,
            &[caller, ptr]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        cpu.set_reg(Reg::Esi, ptr);
        let read = ReadObservation {
            watch: derived.id,
            address: destination,
            len: 4,
            fault: false,
            matched: true,
        };
        let capture = learning.read(cpu, 7, read).unwrap();
        assert_eq!(
            (capture.source, capture.text.as_str()),
            (LayoutSource::GlyphCopy, text)
        );
        assert!(learning.watched.is_empty());
    }

    // spec: EXEC-WATCH-2 WINE-UNIX-8
    #[test]
    fn the_text_object_write_exposes_the_change_instruction_and_stack_slot() {
        use adv_cpu::backend::{Backend, Exit, TrapAction, TrapHandler};

        struct Owner<'a> {
            learning: &'a mut Learning,
            capture: Option<LayoutCapture>,
        }

        impl TrapHandler for Owner<'_> {
            fn on_trap(&mut self, _: &mut dyn Guest, vector: u8) -> TrapAction {
                panic!("unexpected trap {vector}");
            }

            fn on_write_watch(&mut self, cpu: &mut dyn Guest, write: WriteStop, inputs: [u32; 8]) {
                assert_eq!(cpu.reg(Reg::Eip), write.writer + 3);
                assert_eq!(cpu.read_u32(write.address).unwrap(), inputs[0]);
                self.capture = self.learning.write(cpu, 7, write, inputs);
            }
        }

        let mut machine = machine(true);
        let cpu = &mut machine.cpu;
        let data = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
        let code = machine.sys.vm.alloc(cpu, 4096, Prot::RWX).unwrap();
        let first = data + 1024;
        let second = data + 1536;
        let stack = data + 3072;
        let object = data + 512;
        let layout = code + 64;
        let setter = code + 128;
        let call = |cpu: &mut adv_cpu::Cpu, at: u32, entry: u32| {
            let next = at + 5;
            let mut bytes = [0xe8; 5];
            bytes[1..].copy_from_slice(&(entry - next).to_le_bytes());
            cpu.write(at, &bytes).unwrap();
            next
        };
        let caller = call(cpu, code, layout);
        let writer_caller = call(cpu, code + 16, setter);
        for (at, text) in [(first, "あい。"), (second, "いえ。")] {
            cpu.write(
                at,
                &text
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        }
        cpu.write_u32(stack, caller).unwrap();
        cpu.write_u32(stack + 4, first).unwrap();
        cpu.write_u32(object + 4, first).unwrap();
        cpu.set_reg(Reg::Esp, stack);
        cpu.set_reg(Reg::Eip, layout);
        cpu.set_reg(Reg::Esi, first);
        cpu.set_reg(Reg::Ebx, object);
        // mov [ebx+4], eax; jmp PARK_ADDR
        let mut store = vec![0x89, 0x43, 0x04, 0xe9];
        store.extend(PARK_ADDR.wrapping_sub(setter + 8).to_le_bytes());
        cpu.write(setter, &store).unwrap();
        for _ in 0..2 {
            cpu.set_reg(Reg::Eip, setter);
            cpu.set_reg(Reg::Eax, first);
            assert_eq!(
                cpu.executor_mut().run(PARK_ADDR, 16).unwrap(),
                adv_cpu::RunOutcome::ReachedStop
            );
        }
        cpu.set_reg(Reg::Eip, layout);

        let mut learning = Learning::default();
        learning.watch(
            cpu,
            data,
            16,
            Source::Glyph {
                code: GlyphCode::Unicode(0x3042),
                copied: None,
            },
            0,
        );
        let read = ReadObservation {
            watch: learning.watched[0].id,
            address: data,
            len: 4,
            fault: false,
            matched: true,
        };
        let first = learning.read(cpu, 7, read).unwrap();
        assert_eq!(first.text, "あい。");
        assert_eq!(
            learning.writes.values().cloned().collect::<Vec<_>>(),
            [WriteTarget::Field {
                field: TextField::new(object + 4, cpu.read_u32(object + 4).unwrap(), "あい。"),
                stream_site: first.stream_site,
                anchor: 0,
            }]
        );
        cpu.write_u32(stack, writer_caller).unwrap();
        cpu.write_u32(stack + 4, second).unwrap();
        cpu.set_reg(Reg::Eip, setter);
        cpu.set_reg(Reg::Eax, second);
        let mut owner = Owner {
            learning: &mut learning,
            capture: None,
        };
        assert_eq!(cpu.run(&mut owner), Exit::Parked);
        let capture = owner.capture.unwrap();
        assert_eq!(
            (
                capture.entry,
                capture.caller,
                capture.text_slot,
                capture.text.as_str()
            ),
            (setter, writer_caller, 4, "いえ。")
        );
        assert_eq!(capture.source, LayoutSource::TextChange);
        assert_eq!(capture.stream_site, first.stream_site);
        assert_eq!(
            learning.setter_streams.get(&setter),
            Some(&first.stream_site)
        );
        assert!(learning.writes.is_empty());
    }

    // spec: EXEC-WATCH-2 WINE-UNIX-8
    #[test]
    fn a_queue_read_without_text_observes_the_whole_producer_slot() {
        use adv_cpu::backend::{Backend, Exit, TrapAction, TrapHandler};

        struct Producer<'a>(&'a mut Learning, Option<LayoutCapture>);

        impl TrapHandler for Producer<'_> {
            fn on_trap(&mut self, _: &mut dyn Guest, vector: u8) -> TrapAction {
                panic!("unexpected trap {vector}");
            }

            fn on_write_watch(&mut self, cpu: &mut dyn Guest, write: WriteStop, inputs: [u32; 8]) {
                assert_eq!(write.address, inputs[3] + 12);
                self.1 = self.0.write(cpu, 7, write, inputs);
            }
        }

        let mut machine = machine(false);
        let cpu = &mut machine.cpu;
        let code = machine.sys.vm.alloc(cpu, 4096, Prot::RWX).unwrap();
        let queue = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
        let stack = queue + 512;
        let pointer = queue + 1024;

        let mut learning = Learning::default();
        learning.watch(
            cpu,
            queue,
            32,
            Source::Glyph {
                code: GlyphCode::Unicode(0x3042),
                copied: Some(ObservationCount::default()),
            },
            0,
        );
        let read = ReadObservation {
            watch: learning.watched[0].id,
            address: queue,
            len: 4,
            fault: false,
            matched: true,
        };
        assert!(learning.read(cpu, 3, read).is_none());
        assert!(learning.watched.is_empty());
        assert_eq!(
            learning
                .writes
                .values()
                .map(|target| target.span())
                .collect::<Vec<_>>(),
            [(queue, 32)]
        );

        let entry = code + 64;
        let caller = code + 5;
        let mut call = [0xe8; 5];
        call[1..].copy_from_slice(&(entry - caller).to_le_bytes());
        cpu.write(code, &call).unwrap();
        let mut store = vec![0x89, 0x43, 12, 0xe9]; // mov [ebx+12], eax; jmp PARK_ADDR
        store.extend(PARK_ADDR.wrapping_sub(entry + 8).to_le_bytes());
        cpu.write(entry, &store).unwrap();
        cpu.write(
            pointer,
            &"あい。"
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        cpu.write_u32(stack, caller).unwrap();
        cpu.write_u32(stack + 4, pointer).unwrap();
        cpu.set_reg(Reg::Eip, entry);
        cpu.set_reg(Reg::Esp, stack);
        cpu.set_reg(Reg::Eax, pointer);
        cpu.set_reg(Reg::Ebx, queue);
        let mut producer = Producer(&mut learning, None);
        assert_eq!(cpu.run(&mut producer), Exit::Parked);
        let capture = producer.1.unwrap();
        assert_eq!(capture.source, LayoutSource::Queue);
        assert_eq!(
            (
                capture.thread,
                capture.entry,
                capture.text_slot,
                capture.text.as_str()
            ),
            (7, entry, 4, "あい。")
        );
        assert!(learning.writes.is_empty());
    }

    // spec: EXEC-WATCH-2 WINE-UNIX-8
    #[test]
    fn buffer_stores_bind_the_call_site_on_both_sides_of_a_copy() {
        use adv_cpu::backend::{Backend, Exit, TrapAction, TrapHandler};

        struct Drawing<'a>(&'a mut Learning, Option<LayoutCapture>);

        impl TrapHandler for Drawing<'_> {
            fn on_trap(&mut self, _: &mut dyn Guest, vector: u8) -> TrapAction {
                panic!("unexpected trap {vector}");
            }

            fn on_write_watch(&mut self, cpu: &mut dyn Guest, write: WriteStop, inputs: [u32; 8]) {
                self.1 = self.0.write(cpu, 7, write, inputs);
            }
        }

        for copied in [false, true] {
            let mut machine = machine(false);
            let cpu = &mut machine.cpu;
            let code = machine.sys.vm.alloc(cpu, 4096, Prot::RWX).unwrap();
            let buffer = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
            let heap = machine.sys.vm.alloc(cpu, 4096, Prot::RW).unwrap();
            let stack = buffer + 512;
            let text = buffer + 1024;
            let bounds = buffer + 2048;
            let caller = code + 5;
            let entry = code + 64;
            let mut call = [0xe8; 5];
            call[1..].copy_from_slice(&(entry - caller).to_le_bytes());
            cpu.write(code, &call).unwrap();
            let mut store = vec![0x89, 0x03, 0xe9]; // mov [ebx], eax; jmp PARK_ADDR
            store.extend(PARK_ADDR.wrapping_sub(entry + 7).to_le_bytes());
            cpu.write(entry, &store).unwrap();
            cpu.write(text, &[0x42, 0x30, 0x44, 0x30, 0x02, 0x30, 0, 0])
                .unwrap();
            let rect: [i32; 4] = [4, 8, 40, 24];
            for (index, edge) in rect.into_iter().enumerate() {
                cpu.write_u32(bounds + index as u32 * 4, edge as u32)
                    .unwrap();
            }
            for (index, word) in [caller, text, bounds].into_iter().enumerate() {
                cpu.write_u32(stack + index as u32 * 4, word).unwrap();
            }
            let mut learning = Learning {
                extent: [640, 480],
                ..Learning::default()
            };
            learning.watch_write(
                cpu,
                WriteTarget::Buffer {
                    address: buffer,
                    len: 32,
                    anchor: caller,
                    copy_fault: None,
                },
            );

            if copied {
                // The producer slot reaches the owned buffer through one REP copy.
                let copy = entry + 64;
                let mut transfer = vec![0xf3, 0xa5, 0xe9];
                transfer.extend(PARK_ADDR.wrapping_sub(copy + 7).to_le_bytes());
                cpu.write(copy, &transfer).unwrap();
                for (register, value) in [
                    (Reg::Eip, copy),
                    (Reg::Esi, heap),
                    (Reg::Edi, buffer),
                    (Reg::Ecx, 8),
                ] {
                    cpu.set_reg(register, value);
                }
                let mut drawing = Drawing(&mut learning, None);
                assert_eq!(cpu.run(&mut drawing), Exit::Parked);
                assert!(drawing.1.is_none());
                assert_eq!(
                    learning
                        .writes
                        .values()
                        .map(WriteTarget::span)
                        .collect::<Vec<_>>(),
                    [(heap, 32)]
                );
            }
            for (register, value) in [
                (Reg::Eip, entry),
                (Reg::Esp, stack),
                (Reg::Eax, 0x3042),
                (Reg::Ebx, if copied { heap } else { buffer }),
                (Reg::Esi, text),
                (Reg::Edi, bounds),
            ] {
                cpu.set_reg(register, value);
            }
            let mut drawing = Drawing(&mut learning, None);
            assert_eq!(cpu.run(&mut drawing), Exit::Parked);
            let capture = drawing.1.unwrap();
            let source = if copied {
                LayoutSource::BufferCopy
            } else {
                LayoutSource::Buffer
            };
            assert_eq!(
                (capture.source, capture.text.as_str(), capture.position),
                (source, "あい。", Some(rect))
            );
            assert_eq!(
                (capture.learning_stops, capture.stream_site),
                (1 + u32::from(copied), caller)
            );
            assert!(learning.writes.is_empty());
            let writes = cpu.executor().memory().learning_writes();
            let observations = 1 + u64::from(copied);
            assert_eq!(
                (writes.opened, writes.consumed, writes.protection_switches),
                (observations, observations, observations * 2)
            );
            let [site] = learning.learned.as_slice() else {
                panic!("expected one drawing site");
            };
            assert_eq!(
                (
                    site.pc,
                    site.text_slot,
                    site.position_slot,
                    site.stream_site
                ),
                (code, 0, Some(4), caller)
            );
        }
    }
}
