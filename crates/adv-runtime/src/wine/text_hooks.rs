//! Learn layout at a character map lookup or a glyph buffer read.

use adv_cpu::backend::{Guest, Prot, Reg};
use adv_cpu::memory::ReadObservation;
use adv_machine::{CtxId, Env, Ext, probes::ReadObserver};
use iced_x86::{Code, Decoder, DecoderOptions, OpKind, Register};

const WATCH_LIMIT: usize = 16;
const STOP_LIMIT: u32 = 32;
const STACK_BYTES: usize = 256;
const TEXT_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct Learning {
    watched: Vec<Watched>,
    next_watch: u64,
    ready: Vec<LayoutCapture>,
}

enum Source {
    Cmap(Vec<u8>),
    Glyph { code: u32, copied: bool },
}

struct Watched {
    id: u64,
    address: u32,
    len: u32,
    source: Source,
    stops: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutSource {
    Cmap,
    Glyph,
    GlyphCopy,
}

/// Text and its call frame at the lookup that exposed the layout.
#[derive(Debug, PartialEq, Eq)]
pub struct LayoutCapture {
    pub sequence: u64,
    pub thread: CtxId,
    pub caller: u32,
    pub entry: u32,
    pub text_slot: u32,
    pub text: String,
    pub source: LayoutSource,
}

pub(super) fn enable(ext: &mut Ext, cpu: &mut dyn Guest, enabled: bool) {
    let learning = ext.get_or_default::<Option<Learning>>();
    if enabled {
        learning.get_or_insert_with(Learning::default);
        ext.insert(ReadObserver(observe));
    } else if let Some(learning) = learning.take() {
        for watch in learning.watched {
            cpu.unwatch_reads(watch.id);
        }
    }
}

pub(super) fn take(ext: &mut Ext) -> Vec<LayoutCapture> {
    ext.try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        .map_or_else(Vec::new, |learning| std::mem::take(&mut learning.ready))
}

pub(super) fn font_ready(env: &mut Env<'_>, address: u32, bytes: &[u8]) {
    if let Some(learning) = env
        .ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    {
        learning.arm(env.cpu, address, bytes);
    }
}

pub(super) fn glyph_ready(env: &mut Env<'_>, address: u32, len: u32, code: u32) {
    if let Some(learning) = env
        .ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
    {
        learning.watch(
            env.cpu,
            address,
            len,
            Source::Glyph {
                code,
                copied: false,
            },
        );
    }
}

impl Learning {
    fn arm(&mut self, cpu: &mut dyn Guest, address: u32, bytes: &[u8]) {
        let Some((offset, bytes)) = cmap(bytes) else {
            return;
        };
        let Some(map) = address.checked_add(offset) else {
            return;
        };
        self.watch(cpu, map, bytes.len() as u32, Source::Cmap(bytes.to_vec()));
    }

    fn watch(&mut self, cpu: &mut dyn Guest, address: u32, len: u32, source: Source) {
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
                stops: 0,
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
        watch.stops += 1;
        let captured = layout(cpu, thread, watch, read);
        let copy = if captured.is_none()
            && let Source::Glyph {
                code,
                copied: false,
            } = watch.source
        {
            copied_to(cpu, watch, read).map(|to| (to, watch.len, code))
        } else {
            None
        };
        if captured.is_some() || copy.is_some() || watch.stops == STOP_LIMIT {
            cpu.unwatch_reads(watch.id);
            self.watched.swap_remove(index);
        }
        if let Some((to, len, code)) = copy {
            self.watch(cpu, to, len, Source::Glyph { code, copied: true });
        }
        captured
    }
}

fn copied_to(cpu: &dyn Guest, watch: &Watched, read: ReadObservation) -> Option<u32> {
    if read.address != watch.address || cpu.reg(Reg::Eflags) & (1 << 10) != 0 {
        return None;
    }
    let pc = cpu.reg(Reg::Eip);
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
    let count = if instruction.has_rep_prefix() {
        cpu.reg(Reg::Ecx)
    } else {
        1
    };
    let moved = read.len.checked_mul(count)?;
    let to = cpu.reg(Reg::Edi);
    if moved >= watch.len
        && (to.checked_add(moved)? <= read.address || read.address.checked_add(moved)? <= to)
        && cpu.accessible(to, moved, Prot::RW)
        && cpu.accessible(read.address, moved, Prot::READ)
    {
        return Some(to);
    }
    None
}

fn observe(cpu: &mut dyn Guest, ext: &mut Ext, thread: CtxId, read: ReadObservation) {
    let captured = ext
        .try_get_mut::<Option<Learning>>()
        .and_then(Option::as_mut)
        .and_then(|learning| learning.read(cpu, thread, read));
    if let Some(mut captured) = captured {
        if let Some(mut records) = super::text_records::records(ext) {
            captured.sequence = records.sequence();
        }
        let learning = ext.get_mut::<Option<Learning>>().as_mut().unwrap();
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

fn cmap(font: &[u8]) -> Option<(u32, &[u8])> {
    if !matches!(font.get(..4)?, b"\0\x01\0\0" | b"OTTO" | b"true") {
        return None;
    }
    let count = usize::from(be16(font, 4)?);
    let directory = font.get(12..12 + count * 16)?;
    let record = directory
        .as_chunks::<16>()
        .0
        .iter()
        .find(|entry| &entry[..4] == b"cmap")?;
    let sum = be32(record, 4)?;
    let at = be32(record, 8)?;
    let end = at.checked_add(be32(record, 12)?)?;
    let table = font.get(at as usize..end as usize)?;
    let actual = table.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    });
    (be16(table, 0)? == 0 && sum == actual).then_some((at, table))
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
) -> Option<LayoutCapture> {
    let regs = [Reg::Eax, Reg::Ecx, Reg::Edx, Reg::Ebx, Reg::Esi, Reg::Edi].map(|reg| cpu.reg(reg));
    let (codes, source) = match &watch.source {
        Source::Cmap(bytes) => {
            let offset = read.address.checked_sub(watch.address)? as usize;
            (
                regs.map(|code| {
                    (japanese(code) && coordinates(bytes, offset, code).is_some()).then_some(code)
                }),
                LayoutSource::Cmap,
            )
        }
        Source::Glyph { code, copied } => (
            [Some(*code), None, None, None, None, None],
            if *copied {
                LayoutSource::GlyphCopy
            } else {
                LayoutSource::Glyph
            },
        ),
    };
    if codes.iter().all(Option::is_none) {
        return None;
    }
    let mut stack = [0; STACK_BYTES];
    let len = cpu.peek(cpu.reg(Reg::Esp), &mut stack) / 4;
    let mut words = [0; STACK_BYTES / 4];
    for (word, &bytes) in words.iter_mut().zip(stack.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(bytes);
    }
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
        for (arg, &ptr) in words[slot + 1..len].iter().take(8).enumerate() {
            if let Some(text) = read_line(cpu, ptr, &codes, &regs) {
                return Some(LayoutCapture {
                    sequence: 0,
                    thread,
                    caller,
                    entry,
                    text_slot: (arg as u32 + 1) * 4,
                    text,
                    source,
                });
            }
        }
    }
    None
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

fn read_line(
    cpu: &dyn Guest,
    ptr: u32,
    codes: &[Option<u32>; 6],
    regs: &[u32; 6],
) -> Option<String> {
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
        if codes.contains(&Some(u32::from(unit)))
            && regs.contains(&ptr.checked_add(index as u32 * 2)?)
        {
            matched = true;
        }
    }
    if !matched {
        return None;
    }
    let text = String::from_utf16(&utf16[..end?]).ok()?;
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\r' | '\n' | '\t'))
        .then_some(text)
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

    fn machine() -> Machine<adv_cpu::Cpu> {
        Machine::new(
            adv_cpu::Cpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap()
    }

    // spec: WINE-UNIX-8
    #[test]
    fn a_cmap_stop_recovers_the_complete_line_and_its_call_slot() {
        let mut machine = machine();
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
        learning.arm(cpu, data, font);
        let watch = learning.watched[0].id;
        let read = ReadObservation {
            watch,
            address,
            len: 2,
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
                text: text.into(),
                source: LayoutSource::Cmap,
            })
        );
    }

    // spec: WINE-UNIX-8
    #[test]
    fn a_preloaded_glyph_copy_moves_the_observation_to_its_consumer() {
        let mut machine = machine();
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
                code: 0x3042,
                copied: false,
            },
        );
        let read = ReadObservation {
            watch: learning.watched[0].id,
            address: data,
            len: 4,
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
        };
        let capture = learning.read(cpu, 7, read).unwrap();
        assert_eq!(
            (capture.source, capture.text.as_str()),
            (LayoutSource::GlyphCopy, text)
        );
        assert!(learning.watched.is_empty());
    }
}
