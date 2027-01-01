//! Runs library functions of a mapped image on private data (CODEC-PROOF-1).
//!
//! Compiled code differs between builds of one library, its behavior does not.
//! Recognition therefore finds candidates by what every build keeps, such as
//! messages and tables, and proves each one by running it here against the
//! native implementation. The interpreter works on copies of the image's pages,
//! so a wrong candidate can change nothing the guest sees.
use adv_cpu::{
    CpuState, EXEC, Memory, PAGE_SIZE, READ, WRITE,
    interpreter::{Interpreter, Step},
};
use iced_x86::{Decoder, DecoderOptions, FlowControl, OpKind};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

/// Copies guest bytes, or reports that some are unreadable.
pub(super) type Read<'a> = dyn FnMut(u32, &mut [u8]) -> bool + 'a;

const STACK: u32 = 0x1_0000;
/// Where unbound imports lead; no mapping contains it.
const IMPORTS: u32 = 0xdeb0_0000;
/// What [`Sandbox::call`] leaves in fresh heap memory.
pub(super) const FRESH: u8 = 0xa5;
/// Unmapped, so that running past a return stops.
const GUARD: u32 = 0x1000;
/// Fills whatever a call was not told to pass; no mapping contains it.
const POISON: u32 = 0xdead_0000;

/// An imported function's address slot and name.
pub(super) type Import = (u32, &'static str);

/// The imports a library may call in a sandbox: allocators, and what
/// compilers take from their runtime.
const KNOWN: [&str; 20] = [
    "HeapAlloc",
    "HeapFree",
    "HeapCreate",
    "GetProcessHeap",
    "VirtualAlloc",
    "EnterCriticalSection",
    "LeaveCriticalSection",
    "InitializeCriticalSection",
    "InitializeCriticalSectionAndSpinCount",
    "malloc",
    "calloc",
    "free",
    "_aligned_malloc",
    "_aligned_free",
    "abs",
    "memset",
    "memcpy",
    "memmove",
    "memcmp",
    "GetLastError",
];

/// The address slots of every known import. Until the loader binds a slot, it
/// holds the offset of a hint and the name, also where a program's launcher
/// binds them itself and the image's own import table lacks them.
pub(super) fn imports(image: Range<u32>, read: &mut Read<'_>) -> Vec<Import> {
    let names = KNOWN.map(|name| [name.as_bytes(), &[0]].concat());
    let needles: Vec<_> = names.iter().map(Vec::as_slice).collect();
    let mut offsets = BTreeMap::new();
    for (places, name) in find(image.clone(), &needles, read).into_iter().zip(KNOWN) {
        // Two bytes of hint come first.
        offsets.extend(
            places
                .iter()
                .map(|at| (at.wrapping_sub(image.start + 2), name)),
        );
    }
    let (Some((&low, _)), Some((&high, _))) = (offsets.first_key_value(), offsets.last_key_value())
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    chunks(image.clone(), 0, read, &mut |start, bytes| {
        for (n, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let word = u32::from_le_bytes(*word);
            if (low..=high).contains(&word)
                && let Some(&name) = offsets.get(&word)
            {
                found.push((start + n as u32 * 4, name));
            }
        }
    });
    // A number in code can equal an offset. Slots come in tables.
    found.retain(|&(slot, _)| {
        [slot.wrapping_sub(4), slot.wrapping_add(4)]
            .into_iter()
            .all(|next| in_import_table(&image, next, read))
    });
    found
}

/// Whether `at` holds what an import table can: an end, an ordinal or the
/// offset of a hint and a name.
fn in_import_table(image: &Range<u32>, at: u32, read: &mut Read<'_>) -> bool {
    let mut word = [0; 4];
    if !read(at, &mut word) {
        return false;
    }
    let word = u32::from_le_bytes(word);
    let mut named = [0; 3];
    matches!(word, 0 | 0x8000_0000..=0x8000_ffff)
        || word < image.end - image.start
            && read(image.start + word, &mut named)
            && matches!(named[2], b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'?' | b'@')
}

/// A deterministic source of test data.
pub(super) struct Random(pub u32);
impl Random {
    pub(super) fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
    pub(super) fn below(&mut self, limit: u32) -> u32 {
        ((u64::from(self.next()) * u64::from(limit)) >> 32) as u32
    }
    pub(super) fn between(&mut self, low: u32, high: u32) -> u32 {
        low + self.below(high - low + 1)
    }
}

/// The work one image may take, in instructions. It bounds how long a worker
/// keeps an image, and the guest a call that waits for it.
pub(super) struct Fuel<'a> {
    left: Cell<u64>,
    /// Set once nobody wants the result.
    cancelled: &'a AtomicBool,
}
impl<'a> Fuel<'a> {
    /// What a call or a copy of 64 KB takes at least.
    const STEP: u64 = 4096;

    pub(super) fn new(instructions: u64, cancelled: &'a AtomicBool) -> Self {
        Self {
            left: Cell::new(instructions),
            cancelled,
        }
    }

    /// Whether there was enough left.
    fn burn(&self, instructions: u64) -> bool {
        let left = self.left().checked_sub(instructions);
        self.left.set(left.unwrap_or(0));
        left.is_some()
    }

    pub(super) fn left(&self) -> u64 {
        if self.cancelled.load(Ordering::Relaxed) {
            return 0;
        }
        self.left.get()
    }
}

/// What a sandbox held at [`Sandbox::save`].
pub(super) struct Saved {
    pages: BTreeMap<u32, Vec<u8>>,
    data: Vec<u8>,
    heap: Range<u32>,
    blocks: BTreeMap<u32, u32>,
}

/// An argument's place at a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Stack(u8),
    Eax,
    Ecx,
    Edx,
}

pub(super) struct Sandbox<'a> {
    memory: Memory,
    interpreter: Interpreter,
    read: &'a mut Read<'a>,
    image: Range<u32>,
    /// The first byte of the caller's data, after a guard page.
    data: u32,
    stack: u32,
    imports: &'a [Import],
    fuel: &'a Fuel<'a>,
    /// Free memory for the image's allocations, and the live ones.
    heap: Range<u32>,
    blocks: BTreeMap<u32, u32>,
    /// The copied pages of the image.
    loaded: BTreeSet<u32>,
}

impl<'a> Sandbox<'a> {
    /// A sandbox over the image at `image` with `data` bytes of its own, the
    /// last `heap` of which serve the allocations of imported functions.
    pub(super) fn new(
        image: Range<u32>,
        data: u32,
        heap: u32,
        imports: &'a [Import],
        fuel: &'a Fuel<'a>,
        read: &'a mut Read<'a>,
    ) -> Result<Self, String> {
        let end = image.end.next_multiple_of(PAGE_SIZE as u32);
        let data_len = data.next_multiple_of(PAGE_SIZE as u32);
        let size = (end - image.start)
            .checked_add(data_len + STACK + 3 * GUARD)
            .filter(|&size| image.start.checked_add(size).is_some())
            .ok_or("no room for a codec sandbox")?;
        let mut memory = Memory::reserve(image.start, size as usize)?;
        let data = end + GUARD;
        let stack = data + data_len + GUARD;
        memory.map(data, data_len as usize, READ | WRITE)?;
        memory.map(stack, STACK as usize, READ | WRITE)?;
        Ok(Self {
            memory,
            interpreter: Interpreter::new(),
            read,
            image: image.start..end,
            data,
            stack,
            imports,
            fuel,
            heap: data + data_len - heap..data + data_len,
            blocks: BTreeMap::new(),
            loaded: BTreeSet::new(),
        })
    }

    /// Everything a call can change, to undo calls with [`Sandbox::restore`].
    pub(super) fn save(&self) -> Result<Saved, String> {
        let pages = self.loaded.iter().map(|&page| {
            let bytes = self.memory.read(page, PAGE_SIZE)?;
            Ok((page, bytes.to_vec()))
        });
        Ok(Saved {
            pages: pages.collect::<Result<_, String>>()?,
            data: self
                .bytes(self.data, (self.heap.start - self.data) as usize)?
                .to_vec(),
            heap: self.heap.clone(),
            blocks: self.blocks.clone(),
        })
    }

    pub(super) fn restore(&mut self, saved: &Saved) -> Result<(), String> {
        let copied = saved.data.len() + saved.pages.len() * PAGE_SIZE;
        if !self.fuel.burn(copied as u64 / 16) {
            return Err("codec recognition takes too long".into());
        }
        for &page in &self.loaded {
            match saved.pages.get(&page) {
                Some(bytes) if self.memory.matches(page, bytes) => {}
                Some(bytes) => self.memory.write(page, bytes)?,
                // The next access copies it again.
                None => self.memory.unmap(page, PAGE_SIZE)?,
            }
        }
        self.loaded = saved.pages.keys().copied().collect();
        self.memory.write(self.data, &saved.data)?;
        self.heap = saved.heap.clone();
        self.blocks.clone_from(&saved.blocks);
        Ok(())
    }

    /// The live allocations: address and length.
    pub(super) fn blocks(&self) -> &BTreeMap<u32, u32> {
        &self.blocks
    }

    pub(super) fn allocate(&mut self, len: u32, zero: bool) -> Option<u32> {
        let at = self.heap.start.checked_next_multiple_of(16)?;
        let end = at.checked_add(len.max(1))?;
        if end > self.heap.end {
            return None;
        }
        self.heap.start = end;
        let fill = if zero { 0 } else { FRESH };
        self.write(at, &vec![fill; len as usize]).ok()?;
        self.blocks.insert(at, len);
        Some(at)
    }

    /// Runs the import at `address` for the image: what allocators need.
    fn import(&mut self, state: &mut CpuState) -> Option<()> {
        let index = state.eip.checked_sub(IMPORTS)? / 16;
        let name = self.imports.get(index as usize)?.1;
        let frame = self.memory.read(state.regs[4], 20).ok()?;
        let word = |n: usize| u32::from_le_bytes(frame[n * 4..n * 4 + 4].try_into().unwrap());
        let (back, a) = (word(0), [word(1), word(2), word(3), word(4)]);
        // The result and, for functions that pop them, how many arguments.
        let (result, popped) = match name {
            "HeapAlloc" => (self.allocate(a[2], a[1] & 8 != 0)?, 3),
            "VirtualAlloc" => (self.allocate(a[1], true)?, 4),
            "malloc" => (self.allocate(a[0], false)?, 0),
            "calloc" => (self.allocate(a[0].checked_mul(a[1])?, true)?, 0),
            "_aligned_malloc" if a[1] <= 16 => (self.allocate(a[0], false)?, 0),
            "HeapFree" => (self.blocks.remove(&a[2]).is_some().into(), 3),
            "free" | "_aligned_free" => {
                self.blocks.remove(&a[0]);
                (0, 0)
            }
            "GetLastError" => (0, 0),
            "HeapCreate" => (1, 3),
            "GetProcessHeap" => (1, 0),
            "EnterCriticalSection" | "LeaveCriticalSection" | "InitializeCriticalSection" => (0, 1),
            "InitializeCriticalSectionAndSpinCount" => (1, 2),
            "abs" => (a[0].cast_signed().unsigned_abs(), 0),
            "memset" => {
                self.memory.fill(a[0], &[a[1] as u8], a[2] as usize).ok()?;
                (a[0], 0)
            }
            "memcmp" => {
                let bytes = |at| self.memory.read(at, a[2] as usize).ok();
                (bytes(a[0])?.cmp(bytes(a[1])?) as i32 as u32, 0)
            }
            "memcpy" | "memmove" => {
                let bytes = self.memory.read(a[1], a[2] as usize).ok()?.to_vec();
                self.write(a[0], &bytes).ok()?;
                (a[0], 0)
            }
            _ => return None,
        };
        state.regs[0] = result;
        state.regs[4] += 4 + 4 * popped;
        state.eip = back;
        Some(())
    }

    pub(super) fn data(&self) -> u32 {
        self.data
    }

    pub(super) fn write(&mut self, address: u32, bytes: &[u8]) -> Result<(), String> {
        self.memory.write(address, bytes)
    }

    pub(super) fn bytes(&self, address: u32, len: usize) -> Result<&[u8], String> {
        self.memory.read(address, len)
    }

    /// Changes the sandbox's copy of the image.
    pub(super) fn replace(&mut self, address: u32, bytes: &[u8]) {
        self.load(address);
        // An address outside the image has no copy to change.
        let _ = self.memory.write(address, bytes);
    }

    /// The image's own bytes at `address`.
    pub(super) fn image(&mut self, address: u32, len: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; len];
        (self.read)(address, &mut bytes).then_some(bytes)
    }

    /// Copies the image page holding `address`; false if there is none to copy.
    fn load(&mut self, address: u32) -> bool {
        let page = address & !(PAGE_SIZE as u32 - 1);
        if !self.image.contains(&address) || self.memory.accessible(page, 1, READ) {
            return false;
        }
        let mut bytes = [0; PAGE_SIZE];
        if !(self.read)(page, &mut bytes) {
            return false;
        }
        for (index, (slot, _)) in self.imports.iter().enumerate() {
            if let Some(at) = slot
                .checked_sub(page)
                .filter(|&at| at <= PAGE_SIZE as u32 - 4)
            {
                let target = IMPORTS + index as u32 * 16;
                bytes[at as usize..at as usize + 4].copy_from_slice(&target.to_le_bytes());
            }
        }
        self.loaded.insert(page);
        self.memory
            .map(page, PAGE_SIZE, READ | WRITE | EXEC)
            .and_then(|()| self.memory.write(page, &bytes))
            .is_ok()
    }

    /// Calls `entry` and returns EAX if it came back within `budget`
    /// instructions, popping nothing and keeping the registers every x86
    /// convention keeps.
    pub(super) fn call(
        &mut self,
        entry: u32,
        arguments: &[(Place, u32)],
        budget: u32,
    ) -> Option<u32> {
        let done = self.stack - GUARD;
        let top = self.stack + STACK - 0x100;
        // The thread block's exception list, stack bounds and own address.
        let block = top + 0x80;
        for (at, value) in [(0, !0), (4, top), (8, self.stack), (0x18, block)] {
            self.write(block + at, &u32::to_le_bytes(value)).ok()?;
        }
        let mut state = CpuState {
            eip: entry,
            fs_base: block,
            regs: std::array::from_fn(|n| POISON + n as u32 * 0x100),
            ..CpuState::default()
        };
        state.regs[4] = top;
        let mut words = [POISON; 16];
        words[0] = done;
        for &(place, value) in arguments {
            match place {
                Place::Stack(n) => words[1 + usize::from(n)] = value,
                Place::Eax => state.regs[0] = value,
                Place::Ecx => state.regs[1] = value,
                Place::Edx => state.regs[2] = value,
            }
        }
        let frame: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.write(top, &frame).ok()?;
        let kept = [3, 5, 6, 7].map(|n| state.regs[n]);
        if !self.fuel.burn(Fuel::STEP) {
            return None;
        }
        // A loop can run to its limit before the interpreter returns.
        let mut left = u64::from(budget).min(self.fuel.left()) as u32;
        while state.eip != done {
            if left == 0 {
                return None;
            }
            let (execution, _) =
                self.interpreter
                    .run_block(&mut state, &mut self.memory, left, done, None);
            let units = execution.units.max(1);
            if !self.fuel.burn(units.into()) {
                return None;
            }
            left = left.saturating_sub(units);
            match execution.step {
                Step::Executed | Step::SpinBackedge => {}
                Step::FetchFault { pc, .. } if pc >= IMPORTS => self.import(&mut state)?,
                Step::FetchFault { address, .. }
                | Step::ReadFault { address, .. }
                | Step::WriteFault { address, .. } => {
                    if !self.load(address) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        (state.regs[4] == top + 4 && kept == [3, 5, 6, 7].map(|n| state.regs[n]))
            .then_some(state.regs[0])
    }
}

/// Every address in `image` where one of `needles` starts.
pub(super) fn find(image: Range<u32>, needles: &[&[u8]], read: &mut Read<'_>) -> Vec<Vec<u32>> {
    let longest = needles.iter().map(|needle| needle.len()).max().unwrap_or(0);
    let finders: Vec<_> = needles.iter().map(memchr::memmem::Finder::new).collect();
    let mut found = vec![Vec::new(); needles.len()];
    chunks(image, longest, read, &mut |base, bytes| {
        for (finder, found) in finders.iter().zip(&mut found) {
            found.extend(
                finder
                    .find_iter(bytes)
                    .filter(|&at| at < CHUNK)
                    .map(|at| base + at as u32),
            );
        }
    });
    found
}

const CHUNK: usize = 1 << 20;

/// Visits `image` in chunks that reach `overlap` bytes into the next one,
/// with zeros for what is unreadable.
fn chunks(
    image: Range<u32>,
    overlap: usize,
    read: &mut Read<'_>,
    visit: &mut dyn FnMut(u32, &[u8]),
) {
    let size = (image.end - image.start) as usize;
    let mut bytes = Vec::new();
    for start in (0..size).step_by(CHUNK) {
        let len = (CHUNK + overlap).min(size - start);
        bytes.clear();
        bytes.resize(len, 0);
        let base = image.start + start as u32;
        if !read(base, &mut bytes) {
            for (n, page) in bytes.chunks_mut(PAGE_SIZE).enumerate() {
                if !read(base + (n * PAGE_SIZE) as u32, page) {
                    page.fill(0);
                }
            }
        }
        visit(base, &bytes);
    }
}

/// The target of the direct call or jump `code` at `address`.
fn branch_target(address: u32, code: &[u8]) -> u32 {
    let offset = u32::from_le_bytes(code[1..5].try_into().unwrap());
    address.wrapping_add(5).wrapping_add(offset)
}

/// Executable bytes of an image, for finding functions.
pub(super) struct Code {
    ranges: Vec<(u32, Vec<u8>)>,
}

impl Code {
    pub(super) fn read(ranges: impl Iterator<Item = Range<u32>>, read: &mut Read<'_>) -> Self {
        Self {
            ranges: ranges
                .filter_map(|range| {
                    let mut bytes = vec![0; (range.end - range.start) as usize];
                    read(range.start, &mut bytes).then_some((range.start, bytes))
                })
                .collect(),
        }
    }

    /// The code from `address` on.
    pub(super) fn at(&self, address: u32) -> Option<&[u8]> {
        self.ranges.iter().find_map(|(start, bytes)| {
            bytes
                .get(address.checked_sub(*start)? as usize..)
                .filter(|bytes| !bytes.is_empty())
        })
    }

    /// Addresses in the code of every absolute reference to one of `targets`.
    pub(super) fn references(&self, targets: &[u32]) -> Vec<u32> {
        let targets: BTreeSet<_> = targets.iter().copied().collect();
        let (Some(&low), Some(&high)) = (targets.first(), targets.last()) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (start, bytes) in &self.ranges {
            for (at, word) in bytes.windows(4).enumerate() {
                let word = u32::from_le_bytes(word.try_into().unwrap());
                if (low..=high).contains(&word) && targets.contains(&word) {
                    found.push(start + at as u32);
                }
            }
        }
        found
    }

    /// Every called or exported function within `reach` bytes of one of `places`.
    pub(super) fn called_near(&self, places: &[u32], exports: &[u32], reach: u32) -> BTreeSet<u32> {
        let places: BTreeSet<_> = places.iter().copied().collect();
        let mut found = BTreeSet::new();
        let mut add = |target: u32| {
            let near = target.saturating_sub(reach - 1)..=target.saturating_add(reach - 1);
            if places.range(near).next().is_some() {
                found.insert(target);
            }
        };
        for &export in exports {
            self.entry(export).into_iter().for_each(&mut add);
        }
        self.calls(&mut add);
        found
    }

    /// Called functions up to `reach` bytes before each of `places`, nearest
    /// first: those that may contain it. At most `limit` for each.
    pub(super) fn entries_before(&self, places: &[u32], reach: u32, limit: usize) -> Vec<Vec<u32>> {
        let mut targets = BTreeSet::new();
        self.calls(&mut |target| {
            targets.insert(target);
        });
        places
            .iter()
            .map(|&place| {
                let before = targets.range(place.saturating_sub(reach - 1)..=place);
                before.rev().take(limit).copied().collect()
            })
            .collect()
    }

    /// Visits the target of everything that reads as a direct call.
    fn calls(&self, visit: &mut dyn FnMut(u32)) {
        for (start, bytes) in &self.ranges {
            for (at, code) in bytes.windows(5).enumerate() {
                if code[0] == 0xe8
                    && let Some(entry) = self.entry(branch_target(start + at as u32, code))
                {
                    visit(entry);
                }
            }
        }
    }

    /// Where a call of `target` arrives: incremental linking calls through a
    /// table of jumps.
    fn entry(&self, target: u32) -> Option<u32> {
        let code = self.at(target)?;
        Some(if code.len() >= 5 && code[0] == 0xe9 {
            branch_target(target, code)
        } else {
            target
        })
    }

    /// The bytes from `entry` to the last instruction its branches reach.
    pub(super) fn body(&self, entry: u32, limit: u32) -> Option<&[u8]> {
        let code = self.at(entry)?;
        let code = &code[..code.len().min(limit as usize)];
        let mut decoder = Decoder::with_ip(32, code, entry.into(), DecoderOptions::NONE);
        let mut lengths = BTreeMap::new();
        let mut pending = vec![entry];
        while let Some(mut address) = pending.pop() {
            while !lengths.contains_key(&address) {
                let offset = address.checked_sub(entry)? as usize;
                decoder.set_position(offset).ok()?;
                decoder.set_ip(address.into());
                let instruction = decoder.decode();
                if instruction.is_invalid() {
                    return None;
                }
                lengths.insert(address, instruction.len() as u32);
                let flow = instruction.flow_control();
                if matches!(
                    flow,
                    FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch
                ) && instruction.op0_kind() == OpKind::NearBranch32
                {
                    pending.push(instruction.near_branch32());
                }
                if matches!(
                    flow,
                    FlowControl::UnconditionalBranch
                        | FlowControl::IndirectBranch
                        | FlowControl::Return
                        | FlowControl::Interrupt
                        | FlowControl::Exception
                ) {
                    break;
                }
                address = instruction.next_ip32();
            }
        }
        let (&last, &len) = lengths.last_key_value()?;
        code.get(..(last + len - entry) as usize)
    }
}
