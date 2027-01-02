//! A direct fault joins the sparse TLB path. Split operands, locked
//! stores and misses use the checked memory owner.
use super::{
    abi::{Address, BASE, EA, PTR, RUN, STACK, imm, pinned, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond, Index, Reg,
        Shift::{Lsl, Lsr},
        Size::{W, X},
        VReg,
        VSize::Q,
    },
    translate::front::amd64::{Instruction, R, addr32, gpr},
};
pub(super) use adv_cpu_core::amd64::TLB_EXTERNAL_TAG;
use adv_cpu_core::amd64::{NativeTlb, TLB_BITS};
use rustc_hash::FxHashMap;
use std::mem::offset_of;

pub(super) const FAULT_THRESHOLD: u8 = 3;
pub(super) const MAX_CHECKED_RESTORES: u8 = 4;
pub(super) const MAX_MAPPING_RESTORES: u8 = 4;
pub(super) const RESTORE_GRANULE_SHIFT: u32 = 14;

pub(super) const STUB_READ: u8 = 0;
pub(super) const STUB_WRITE_PTR: u8 = 1;
pub(super) const STUB_WRITE_LOCKED_PTR: u8 = 2;
pub(super) const STUB_WRITE_CHECKED: u8 = 3;

#[derive(Clone, Copy)]
pub(super) struct Original {
    pub rip: u64,
    pub word: u32,
    pub addr: u64,
    pub width: u32,
    pub write: bool,
}

/// A fault changes only the instruction that faulted after `FAULT_THRESHOLD`
/// soft faults. A later checked access to ordinary memory, or a mapping change
/// that re-opens the faulting page (such as clearing a 16 KiB host-granule
/// PAGE_GUARD), can restore that instruction between chains.
#[derive(Default)]
pub(super) struct Redirects {
    /// Redirected guest RIPs and their last faulting `(addr, width, write)`.
    pub known: FxHashMap<u64, (u64, u32, bool)>,
    /// Accumulated soft-fault counts per RIP before patching the hot site.
    pub fault_counts: FxHashMap<u64, u8>,
    /// Bounded count of checked-access restorations per RIP so a hot
    /// multi-thread site can recover from transient faults while a truly
    /// alternating mixed site settles on the sparse path.
    pub checked_restores: FxHashMap<u64, u8>,
    /// Bounded count of mapping-change restorations per RIP so a truly
    /// oscillating protection pattern cannot thrash.
    pub mapping_restores: FxHashMap<u64, u8>,
    pub originals: FxHashMap<usize, Original>,
    /// Secondary index of restorable (`mapping_restores < MAX_MAPPING_RESTORES`)
    /// redirected PCs grouped by 16 KiB granule (`addr >> RESTORE_GRANULE_SHIFT`).
    pub by_granule: FxHashMap<u64, Vec<usize>>,
    pub ready: Vec<(usize, u64, u32)>,
}

impl Redirects {
    fn granules(addr: u64, width: u32) -> (u64, u64) {
        let first = addr >> RESTORE_GRANULE_SHIFT;
        let last = addr.saturating_add(u64::from(width.saturating_sub(1))) >> RESTORE_GRANULE_SHIFT;
        (first, last)
    }

    fn index_pc(&mut self, pc: usize, orig: Original) {
        if self.mapping_restores.get(&orig.rip).copied().unwrap_or(0) >= MAX_MAPPING_RESTORES {
            return;
        }
        let (first, last) = Self::granules(orig.addr, orig.width);
        for g in first..=last {
            let bucket = self.by_granule.entry(g).or_default();
            if !bucket.contains(&pc) {
                bucket.push(pc);
            }
        }
    }

    fn unindex_pc(&mut self, pc: usize, orig: Original) {
        let (first, last) = Self::granules(orig.addr, orig.width);
        for g in first..=last {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = self.by_granule.entry(g)
            {
                let bucket = entry.get_mut();
                if let Some(pos) = bucket.iter().position(|&p| p == pc) {
                    bucket.swap_remove(pos);
                }
                if bucket.is_empty() {
                    entry.remove();
                }
            }
        }
    }

    pub fn insert_original(&mut self, pc: usize, orig: impl FnOnce() -> Original) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.originals.entry(pc) {
            let orig = orig();
            entry.insert(orig);
            self.index_pc(pc, orig);
        }
    }

    pub fn remove_original(&mut self, pc: usize) -> Option<Original> {
        let orig = self.originals.remove(&pc)?;
        self.unindex_pc(pc, orig);
        Some(orig)
    }

    pub fn clear_originals(&mut self) {
        self.originals.clear();
        self.by_granule.clear();
    }

    pub fn retain_originals(&mut self, mut keep: impl FnMut(usize) -> bool) {
        let mut removed = Vec::new();
        self.originals.retain(|&pc, &mut orig| {
            if keep(pc) {
                true
            } else {
                removed.push((pc, orig));
                false
            }
        });
        for (pc, orig) in removed {
            self.unindex_pc(pc, orig);
        }
    }

    pub fn reset_state(&mut self) {
        let had_saturated = self
            .mapping_restores
            .values()
            .any(|&count| count >= MAX_MAPPING_RESTORES);
        self.known.clear();
        self.fault_counts.clear();
        self.checked_restores.clear();
        self.mapping_restores.clear();
        if had_saturated && !self.originals.is_empty() {
            self.by_granule.clear();
            let items: Vec<(usize, Original)> = self
                .originals
                .iter()
                .map(|(&pc, &orig)| (pc, orig))
                .collect();
            for (pc, orig) in items {
                self.index_pc(pc, orig);
            }
        }
    }

    pub fn checked(&mut self, pc: usize, direct: impl FnOnce() -> bool) {
        if let std::collections::hash_map::Entry::Occupied(entry) = self.originals.entry(pc)
            && self
                .checked_restores
                .get(&entry.get().rip)
                .copied()
                .unwrap_or(0)
                < MAX_CHECKED_RESTORES
            && direct()
        {
            let orig = entry.remove();
            self.unindex_pc(pc, orig);
            self.ready.push((pc, orig.rip, orig.word));
        }
    }
}

/// The registers that locate an operand. While they keep their values, the
/// operands with one origin differ only by their displacements.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Origin {
    /// Whatever the instruction has put in x12.
    #[default]
    Address,
    Sum {
        base: Option<u8>,
        index: Option<(u8, u32)>,
    },
}

impl Origin {
    /// The register that is the whole origin.
    fn register(self) -> Option<Reg> {
        match self {
            Self::Sum {
                base: Some(base),
                index: None,
            } => Some(pinned(base.into())),
            _ => None,
        }
    }

    fn uses(self, registers: u16) -> bool {
        match self {
            Self::Address => true,
            Self::Sum { base, index } => base
                .into_iter()
                .chain(index.map(|(reg, _)| reg))
                .any(|reg| registers & 1 << reg != 0),
        }
    }
}

/// Where the current operand starts.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Place {
    origin: Origin,
    disp: i64,
}

impl Place {
    pub fn register(reg: u8) -> Self {
        Self {
            origin: Origin::Sum {
                base: Some(reg),
                index: None,
            },
            disp: 0,
        }
    }

    /// The address, where the instruction alone determines it.
    fn fixed(self) -> Option<u64> {
        const NONE: Origin = Origin::Sum {
            base: None,
            index: None,
        };
        (self.origin == NONE).then_some(self.disp as u64)
    }

    /// How far this operand lies above `other`, if that is known.
    fn above(self, other: Self) -> Option<i64> {
        (self.origin == other.origin).then(|| self.disp.checked_sub(other.disp))?
    }
}

/// A scratch register that holds a place since the access numbered `from`.
#[derive(Clone, Copy)]
struct Held {
    place: Place,
    from: usize,
}

/// What the scratch registers still hold from earlier accesses on the only
/// path to this point.
#[derive(Default)]
pub(super) struct Reuse {
    /// Words before this one are accounted for.
    seen: usize,
    /// x14 is the host address of a place.
    pointer: Option<Held>,
    /// x12 is the guest address of a place.
    address: Option<Held>,
    /// x6 is zero only if a place has no bit of the mask its access tested.
    guard: Option<Held>,
}

impl Reuse {
    fn retain(&mut self, keep: impl Fn(Origin) -> bool) {
        for held in [&mut self.pointer, &mut self.address, &mut self.guard] {
            *held = held.filter(|held| keep(held.place.origin));
        }
    }

    /// Move on from an instruction that wrote `registers`. Another path may
    /// join in front of the next one.
    pub fn advance(&mut self, registers: u16, joined: bool) {
        self.retain(|origin| !joined && !origin.uses(registers));
    }

    fn refresh(&mut self, words: &[u32]) {
        for &word in &words[self.seen..] {
            if writes(word, EA) {
                self.address = None;
                self.retain(|origin| origin != Origin::Address);
            }
            if writes(word, PTR) {
                self.pointer = None;
            }
            if writes(word, r(6)) {
                self.guard = None;
            }
        }
        self.seen = words.len();
    }
}

/// What a cold path has to leave in the scratch registers, because a later
/// access reads them.
#[derive(Clone, Copy, Default)]
struct Keep {
    pointer: Option<Place>,
    address: Option<Place>,
    guard: Option<Held>,
}

pub(super) struct Access {
    // A direct fault and an aperture miss join the same TLB lookup.
    soft: Label,
    lookup: Label,
    /// Sorts out a failed guard, which may be a misaligned operand.
    triage: Label,
    direct: Label,
    // A hit completes both operations. A checked miss commits only the first.
    pair: Option<(u32, Label)>,
    address: Address,
    place: Place,
    /// The bits that have to be clear in the address which x6 was tested
    /// on. A later access can add its alignment.
    mask: u64,
    /// The AND which computed x6 for this access, unless it was inherited.
    test: Option<usize>,
    inherited: bool,
    keep: Keep,
    /// What x12 held at `direct`, if the main path still reads that.
    settled: Option<Place>,
    /// The exit for an operand which has to be aligned.
    aligned: Option<Label>,
    pub next: Option<u64>,
    /// State changes still due when a store retires its own code at `next`.
    pub commit: Option<[u32; 3]>,
    /// Flags a stop at `next` still has to compute.
    pub owed: Vec<super::flags::Owed>,
    pub completed: usize,
    pub restore_flags: bool,
    pub locked: bool,
    checked: Label,
    done: Label,
    slow: Label,
    word: u32,
    bytes: u32,
    write: bool,
}

const ALIGN: u64 = 15;

/// Whether a word may write a register. Unresolved branches read as zero.
fn writes(word: u32, reg: Reg) -> bool {
    let n = reg.number();
    let memory = word & 0x0a00_0000 == 0x0800_0000;
    // Only the indexed forms of plain loads and stores change their base.
    let base = match word & 0x3a00_0000 {
        0x2800_0000 => word & 1 << 23 != 0,
        0x3800_0000 => word & 0x0120_0400 == 0x400,
        _ => true,
    };
    let pair = word & 0x3a00_0000 != 0x3800_0000;
    word & 31 == n
        || memory && (base && word >> 5 & 31 == n || pair && word >> 10 & 31 == n)
        // BLR runs code that owns every scratch register.
        || word & 0xffff_fc1f == 0xd63f_0000
}

impl Lower<'_> {
    fn crossing(&mut self, at: Reg, width: u32, miss: Label) {
        if width > 1 {
            self.a.emit_all(&[
                a::and_imm(X, r(6), at, 4095),
                a::cmp_imm(X, r(6), 4096 - width, false),
            ]);
            self.a.b_cond(Cond::Hi, miss);
        }
    }

    pub fn aperture(&mut self, miss: Label) {
        if self.window.is_some() {
            self.inside(EA, miss);
        } else {
            self.a.b(miss);
        }
    }

    /// Leave the bits of `mask` that `at` has set in x6. The aperture starts
    /// at a host page, so the offset keeps the alignment.
    fn test(&mut self, at: Reg, delta: u32, mask: u64) -> usize {
        let base = self.window.map_or(0, |w| w.base);
        let mut from = at;
        if mask > ALIGN && base != 0 {
            imm(&mut self.a, r(6), base + u64::from(delta));
            self.a.emit(a::sub(X, r(6), at, r(6), Lsl, 0));
            from = r(6);
        } else if delta != 0 {
            self.a.emit(a::sub_imm(X, r(6), at, delta, false));
            from = r(6);
        }
        self.a.emit(a::and_imm(X, r(6), from, mask));
        self.a.offset() / 4 - 1
    }

    pub(super) fn above(&self) -> u64 {
        self.window.map_or(0, |w| !(w.width as u64 - 1))
    }

    /// Branch to `miss` unless `at` lies in the aperture.
    pub fn inside(&mut self, at: Reg, miss: Label) {
        let above = self.above();
        self.test(at, 0, above);
        self.a.cbz(X, true, r(6), miss);
    }

    /// Locate an operand from the registers of its instruction alone.
    pub fn place(&self, i: &Instruction) -> Place {
        let (base, index) = (i.memory_base(), i.memory_index());
        let disp = i.memory_displacement64() as i64;
        let number = |reg: R| gpr(reg).index as u8;
        if matches!(i.memory_segment(), R::FS | R::GS) {
            return Place::default();
        }
        if addr32(i) {
            // A dword register that holds the whole address serves as it is.
            let whole = base.is_gpr32()
                && index == R::None
                && disp == 0
                && self.zero_upper & 1 << number(base) != 0;
            return if whole {
                Place::register(number(base))
            } else {
                Place::default()
            };
        }
        let base = base.is_gpr64().then(|| number(base));
        let scale = i.memory_index_scale().trailing_zeros();
        let index = index.is_gpr64().then(|| (number(index), scale));
        Place {
            origin: Origin::Sum { base, index },
            disp,
        }
    }

    /// Locate the operand of the next access, which computes its address as
    /// far as it has to. Use `address` where the code reads x12 itself.
    pub fn operand(&mut self, i: &Instruction) {
        self.place = self.place(i);
        if self.place.origin == Origin::Address {
            self.address(i);
        }
    }

    /// Compute the address of a place in x12 or x14.
    fn locate(&mut self, to: Reg, place: Place) {
        let Origin::Sum { base, index } = place.origin else {
            if to != EA {
                self.a.emit(a::mov(X, to, EA));
            }
            return;
        };
        let by = place.disp.unsigned_abs();
        let step = if place.disp < 0 {
            a::sub_imm
        } else {
            a::add_imm
        };
        let mut at = base.map_or(Reg::ZR, |reg| pinned(reg.into()));
        if base.is_some() && by < 1 << 24 {
            for (part, high) in [(by >> 12, true), (by & 4095, false)] {
                if part != 0 {
                    self.a.emit(step(X, to, at, part as u32, high));
                    at = to;
                }
            }
        } else if by != 0 {
            imm(&mut self.a, to, place.disp as u64);
            if base.is_some() {
                self.a.emit(a::add(X, to, to, at, Lsl, 0));
            }
            at = to;
        }
        if let Some((reg, shift)) = index {
            self.a
                .emit(a::add(X, to, at, pinned(reg.into()), Lsl, shift));
        } else if at != to {
            self.a.emit(a::mov(X, to, at));
        }
    }

    fn refresh(&mut self) {
        self.reuse.refresh(self.a.words());
    }

    /// Put the address of a place in x12 for this and later accesses.
    fn hold_address(&mut self, place: Place) {
        self.refresh();
        self.locate(EA, place);
        self.reuse.seen = self.a.words().len();
        self.reuse.address = Some(Held {
            place,
            from: self.accesses.len(),
        });
    }

    /// Let the cold paths since `from` restore what this access reads.
    fn mark(&mut self, from: usize, set: impl Fn(&mut Keep)) {
        for access in &mut self.accesses[from..] {
            set(&mut access.keep);
        }
    }

    /// The place x12 holds, if it has the same origin as this one.
    fn held(&self, place: Place) -> Option<Held> {
        let held = self.reuse.address?;
        place.above(held.place).map(|_| held)
    }

    fn read_address(&mut self, held: Held) {
        self.mark(held.from, |keep| keep.address = Some(held.place));
    }

    /// Whether the trailing guard covers an operand `by` above an address
    /// in the aperture.
    fn near(&self, by: i64, bytes: u32) -> bool {
        let slack = self.window.map_or(0, |w| w.guard_end - w.width) as i64;
        by == 0 || by > 0 && by <= slack - i64::from(bytes)
    }

    /// Where to start from if no register holds a near address. This is the
    /// operand, unless a lower start costs no more and serves its neighbors.
    fn start(&self, place: Place, word: u32) -> Place {
        let Origin::Sum { base, index } = place.origin else {
            return place;
        };
        let far = place.disp.unsigned_abs() >= 4096 && place.disp & 4095 != 0;
        let disp = if base.is_some() && far && place.disp.unsigned_abs() < 1 << 23 {
            place.disp & !4095
        } else if index.is_some() {
            0
        } else {
            return place;
        };
        if offset(word, place.disp - disp).is_some() {
            Place { disp, ..place }
        } else {
            place
        }
    }

    /// Leave the test of `mask` for this operand in x6.
    fn check(&mut self, access: &mut Access, mask: u64) {
        let (place, bytes) = (access.place, access.bytes);
        self.refresh();
        access.mask = mask;
        access.inherited = self.inherit(place, bytes, mask);
        if access.inherited {
            return;
        }
        let align = (mask & ALIGN) as i64;
        let serves = |l: &Self, from: Place| {
            place
                .above(from)
                .is_some_and(|by| by & align == 0 && (mask <= ALIGN || l.near(by, bytes)))
        };
        let whole = Place { disp: 0, ..place };
        let (at, from) = if let Some(reg) = place.origin.register()
            && serves(self, whole)
        {
            (reg, whole)
        } else if let Some(held) = self.held(place).filter(|held| serves(self, held.place)) {
            self.read_address(held);
            (EA, held.place)
        } else {
            let start = self.start(place, access.word);
            let start = if serves(self, start) { start } else { place };
            self.hold_address(start);
            (EA, start)
        };
        access.test = Some(self.test(at, 0, mask));
        self.reuse.guard = Some(Held {
            place: from,
            from: self.accesses.len(),
        });
    }

    /// Whether x6 already answers for `mask` of this operand.
    fn inherit(&mut self, place: Place, bytes: u32, mask: u64) -> bool {
        let Some(guard) = self.reuse.guard else {
            return false;
        };
        let (Some(by), align) = (place.above(guard.place), mask & ALIGN) else {
            return false;
        };
        let owner = &self.accesses[guard.from];
        let inside = mask <= ALIGN || owner.mask > ALIGN && self.near(by, bytes);
        if !inside || by & align as i64 != 0 {
            return false;
        }
        if owner.mask & align != align {
            // A load of at least this size can answer for the store as well.
            let Some(test) = owner
                .test
                .filter(|_| owner.mask & ALIGN == 0 && u64::from(owner.bytes) > align)
            else {
                return false;
            };
            let word = self.a.words()[test];
            let mask = owner.mask | align;
            self.a.words_mut()[test] = a::and_imm(X, r(6), r((word >> 5 & 31) as u8), mask);
            self.accesses[guard.from].mask = mask;
        }
        self.mark(guard.from, |keep| keep.guard = Some(guard));
        true
    }

    /// The host access to a place, which computes what no register holds.
    fn reach(&mut self, access: &mut Access) -> u32 {
        let (place, word) = (access.place, access.word);
        self.refresh();
        let near = |from: Place| offset(word, place.above(from)?);
        if let Some(held) = self.reuse.pointer
            && let Some(word) = near(held.place)
        {
            self.mark(held.from, |keep| keep.pointer = Some(held.place));
            access.address = Address::Offset(place.disp - held.place.disp);
            return word;
        }
        let whole = Place { disp: 0, ..place };
        let register = place.origin.register();
        let held = self.held(place);
        // A register with the exact address needs no host address at all.
        let exact = held.is_some_and(|held| held.place == place) && indexed(word, EA).is_some();
        let (at, from) = if let Some(reg) = register.filter(|_| !exact && near(whole).is_some()) {
            (reg, whole)
        } else if let Some(held) = held.filter(|held| near(held.place).is_some()) {
            self.read_address(held);
            access.settled = Some(held.place);
            (EA, held.place)
        } else {
            let start = self.start(place, word);
            self.hold_address(start);
            (EA, start)
        };
        if from == place
            && let Some(word) = indexed(word, at)
        {
            access.address = Address::Indexed(at);
            return word;
        }
        self.a.emit(a::add(X, PTR, BASE, at, Lsl, 0));
        self.reuse.seen = self.a.words().len();
        self.reuse.pointer = Some(Held {
            place: from,
            from: self.accesses.len(),
        });
        access.address = Address::Offset(place.disp - from.disp);
        near(from).unwrap()
    }

    // Split pairs and TLB misses commit just the first guest access, then
    // dispatch the second RIP with its own permission and fuel boundary.
    pub fn pair_access(&mut self, word: u32, first: Reg, write: bool, done: Label) {
        let checked = self.a.label();
        self.crossing(EA, 16, checked);
        self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        self.access(word, 16);
        let soft = self.a.label();
        let site = self.sites.last_mut().unwrap();
        site.write = write;
        site.checked = Some(soft);
        site.tlb_rip = Some(self.rip);
        let paired = self.a.label();
        self.a.bind(paired);
        let single = if write { a::str } else { a::ldr };
        let access = self.entry(single(X, first, PTR, 0), 8, write, Address::Pointer);
        self.accesses.push(Access {
            soft,
            pair: Some((word, paired)),
            checked,
            done,
            ..access
        });
    }

    fn entry(&mut self, word: u32, bytes: u32, write: bool, address: Address) -> Access {
        Access {
            soft: self.a.label(),
            lookup: self.a.label(),
            triage: self.a.label(),
            direct: self.a.label(),
            pair: None,
            address,
            place: Place::default(),
            mask: 0,
            test: None,
            inherited: false,
            keep: Keep::default(),
            settled: None,
            aligned: None,
            next: None,
            commit: None,
            owed: vec![],
            completed: 0,
            restore_flags: false,
            locked: false,
            checked: self.a.label(),
            done: self.a.label(),
            slow: self.slow,
            word,
            bytes,
            write,
        }
    }

    pub fn transfer(&mut self, word: u32, bytes: u32, write: bool, proven: bool) {
        self.guarded(word, bytes, write, proven, None);
    }

    /// Access 16 bytes which have to be aligned. Otherwise stop at `slow`.
    pub fn transfer_aligned(&mut self, word: u32, write: bool, proven: bool) {
        self.guarded(word, 16, write, proven, Some(self.slow));
    }

    fn guarded(
        &mut self,
        word: u32,
        bytes: u32,
        write: bool,
        proven: bool,
        aligned: Option<Label>,
    ) {
        let place = std::mem::take(&mut self.place);
        if place.origin.register() == Some(super::abi::RSP) && self.frame_access(word, bytes, write)
        {
            return;
        }
        let mut access = self.entry(word, bytes, write, Address::Pointer);
        access.place = place;
        access.aligned = aligned;
        self.refresh();
        if place.origin == Origin::Address && self.held(place).is_none() {
            self.reuse.address = Some(Held {
                place,
                from: self.accesses.len(),
            });
        }
        let open = proven || self.elide;
        let split = write
            && bytes > 1
            && aligned.is_none()
            && !place
                .fixed()
                .is_some_and(|at| at % 4096 + u64::from(bytes) <= 4096)
            && !self
                .stack_offset
                .is_some_and(|d| bytes <= 8 && d % i64::from(bytes) == 0);
        // An aligned store stays in its page. One test serves both checks.
        // Sixteen bytes are often misaligned, so look at the page itself.
        let wide = split && bytes > 8;
        let mut mask = 0;
        if self.window.is_some() && (aligned.is_some() || split && !wide) {
            mask = u64::from(bytes) - 1;
        }
        if !open {
            mask |= self.above();
        }
        if !open && self.window.is_none() {
            if let Some(slow) = aligned {
                self.hold_address(place);
                self.test(EA, 0, ALIGN);
                self.a.cbz(X, true, r(6), slow);
            }
            self.a.b(access.lookup);
        } else if mask != 0 {
            self.check(&mut access, mask);
            self.a.cbz(X, true, r(6), access.triage);
            self.reuse.seen = self.a.words().len();
        }
        if wide {
            let at = self.exact(place);
            self.crossing(at, bytes, access.lookup);
        }
        self.a.bind(access.direct);
        let word = self.reach(&mut access);
        self.access(word, bytes);
        self.publish(access);
    }

    /// The register that holds the whole address of this operand.
    fn exact(&mut self, place: Place) -> Reg {
        if let Some(reg) = place.origin.register().filter(|_| place.disp == 0) {
            return reg;
        }
        match self.held(place).filter(|held| held.place == place) {
            Some(held) => self.read_address(held),
            None => self.hold_address(place),
        }
        EA
    }

    fn publish(&mut self, access: Access) {
        let site = self.sites.last_mut().unwrap();
        site.write = access.write;
        site.checked = Some(access.soft);
        site.tlb_rip = Some(self.rip);
        site.address = access.address;
        self.a.bind(access.done);
        self.accesses.push(access);
    }

    pub fn frame(&mut self, reg: Reg, bytes: u32, write: bool) -> bool {
        if !matches!(bytes, 4 | 8) {
            return false;
        }
        let size = if bytes == 8 { X } else { a::Size::W };
        let op = if write { a::str } else { a::ldr };
        self.frame_access(op(size, reg, PTR, 0), bytes, write)
    }

    fn frame_access(&mut self, op: u32, bytes: u32, write: bool) -> bool {
        let Some(d) = self.stack_offset else {
            return false;
        };
        let aligned = if bytes == 16 {
            self.stack_alignment == Some(d & 15)
        } else {
            bytes <= 8 && d % i64::from(bytes) == 0
        };
        if !aligned || op & 0x3b3f_ffe0 != UNSIGNED | PTR.number() << 5 {
            return false;
        }
        let Some(word) = offset(op, d) else {
            return false;
        };
        let word = word & !(31 << 5) | STACK.number() << 5;
        let access = self.entry(op, bytes, write, Address::Stack(d));
        self.a.bind(access.direct);
        self.access(word, bytes);
        self.publish(access);
        true
    }

    pub fn sparse_pointer(&mut self, write: bool, miss: Label) {
        sparse_pointer(&mut self.a, write, false, miss);
    }

    /// Return to the main path with what later accesses expect in the scratch
    /// registers. Here x12 holds the address of this operand.
    fn resume(&mut self, op: &Access, tested: u64, done: Label) {
        if let Some(guard) = op.keep.guard {
            let by = op.place.above(guard.place);
            if let Some(by) = by.filter(|by| (0..4096).contains(by)) {
                self.test(EA, by as u32, tested);
            } else {
                // The next access then tests again.
                self.a.emit(a::movz(X, r(6), 1, 0));
            }
        }
        self.restore(op, done);
    }

    fn restore(&mut self, op: &Access, done: Label) {
        if let Some(place) = op.keep.address {
            self.locate(EA, place);
        }
        if let Some(place) = op.keep.pointer {
            self.locate(PTR, place);
            self.a.emit(a::add(X, PTR, BASE, PTR, Lsl, 0));
        }
        self.a.b(done);
    }

    fn locate_stack(&mut self, d: i64) {
        self.a.emit(a::sub(X, EA, STACK, BASE, Lsl, 0));
        if d > 0 && d < 4096 {
            self.a.emit(a::add_imm(X, EA, EA, d as u32, false));
        } else if d < 0 && -d < 4096 {
            self.a.emit(a::sub_imm(X, EA, EA, (-d) as u32, false));
        } else if d != 0 {
            imm(&mut self.a, r(6), d as u64);
            self.a.emit(a::add(X, EA, EA, r(6), Lsl, 0));
        }
    }

    pub fn cold_memory(
        &mut self,
        insns: &[Instruction],
        exit: Label,
        shared: bool,
    ) -> Vec<(usize, u8)> {
        if self.accesses.is_empty() {
            return Vec::new();
        }
        let ops = std::mem::take(&mut self.accesses);
        if shared {
            let mut memory_calls = Vec::new();
            for (idx, op) in ops.iter().enumerate() {
                let done = op.done;
                let tested = op.keep.guard.map_or(0, |guard| ops[guard.from].mask);
                let stack_live = ops[idx + 1..]
                    .iter()
                    .any(|later| matches!(later.address, Address::Stack(_)));
                let located = self.a.label();
                let recheck = op.inherited || op.mask & ALIGN != 0;
                if recheck {
                    self.a.bind(op.triage);
                    self.locate(EA, op.place);
                    if let Some(slow) = op.aligned {
                        self.test(EA, 0, ALIGN);
                        self.a.cbz(X, true, r(6), slow);
                    }
                    if op.mask & !ALIGN != 0 {
                        self.inside(EA, located);
                    }
                    if op.aligned.is_none() && op.write {
                        self.crossing(EA, op.bytes, located);
                    }
                    if op.keep.guard.is_some() {
                        self.a.emit(a::movz(X, r(6), 1, 0));
                    }
                    if let Some(place) = op.settled.or(op.keep.address).filter(|&at| at != op.place)
                    {
                        self.locate(EA, place);
                    }
                    self.a.b(op.direct);
                } else {
                    self.a.bind(op.triage);
                }
                self.a.bind(op.lookup);
                self.a.bind(op.soft);
                if let Address::Stack(d) = op.address {
                    self.locate_stack(d);
                } else {
                    self.locate(EA, op.place);
                }
                self.a.bind(located);
                if !op.write {
                    let a = &mut self.a;
                    a.adr(PTR, done);
                    a.emit(a::movz(X, r(6), op.bytes as u16, 0));
                    if stack_live {
                        a.emit(a::stp(X, Index::Pre, STACK, Reg::ZR, Reg::ZR, -16));
                    }
                    memory_calls.push((a.offset(), STUB_READ));
                    a.emit(a::bl(0));
                    if stack_live {
                        a.emit(a::ldp(X, Index::Post, STACK, Reg::ZR, Reg::ZR, 16));
                    }
                    a.cbz(X, false, PTR, op.slow);
                    a.emit(op.word);
                    self.resume(op, tested, done);
                } else {
                    let a = &mut self.a;
                    let miss = a.label();
                    a.adr(PTR, done);
                    let desc = u64::from(op.bytes)
                        | 32
                        | if op.next.is_some() { 64 } else { 0 }
                        | if op.locked { 128 } else { 0 };
                    a.emit(a::movz(X, r(6), desc as u16, 0));
                    if stack_live {
                        a.emit(a::stp(X, Index::Pre, STACK, Reg::ZR, Reg::ZR, -16));
                    }
                    memory_calls.push((
                        a.offset(),
                        if op.locked {
                            STUB_WRITE_LOCKED_PTR
                        } else {
                            STUB_WRITE_PTR
                        },
                    ));
                    a.emit(a::bl(0));
                    a.cbz(X, false, PTR, miss);
                    a.emit(op.word);
                    if stack_live {
                        a.emit(a::ldp(X, Index::Post, STACK, Reg::ZR, Reg::ZR, 16));
                    }
                    let needs_resume = op.keep.guard.is_some()
                        || op.keep.address.is_some()
                        || op.keep.pointer.is_some();
                    let resume_label = needs_resume.then(|| a.label());
                    if let Some(resume) = resume_label {
                        self.a.bind(resume);
                        self.resume(op, tested, done);
                    } else {
                        self.a.b(done);
                    }
                    let a = &mut self.a;
                    a.bind(miss);
                    a.emit(a::add_imm(
                        X,
                        PTR,
                        RUN,
                        offset_of!(Runtime, bytes) as u32,
                        false,
                    ));
                    a.emit(op.word);
                    memory_calls.push((a.offset(), STUB_WRITE_CHECKED));
                    a.emit(a::bl(0));
                    if stack_live {
                        a.emit(a::ldp(X, Index::Post, STACK, Reg::ZR, Reg::ZR, 16));
                    }
                    if op.restore_flags {
                        let accepted = a.label();
                        a.cbz(X, true, r(6), accepted);
                        a.emit(a::mov(X, super::abi::FLAGS, r(5)));
                        a.b(op.slow);
                        a.bind(accepted);
                    } else {
                        a.cbz(X, false, r(6), op.slow);
                    }
                    let back = resume_label.unwrap_or(done);
                    if let Some(next) = op.next {
                        a.emit(a::tst_imm(X, r(6), 2));
                        a.b_cond(Cond::Eq, back);
                        if let Some(words) = op.commit {
                            a.emit_all(&words);
                        }
                        self.settle(insns, &op.owed, None);
                        super::tier1::refund_tail(&mut self.a, insns.len() as u32, op.completed);
                        imm(&mut self.a, super::abi::NEXT, next);
                        self.a.b(exit);
                    } else {
                        a.b(back);
                    }
                }
            }
            return memory_calls;
        }

        let checked_label = self.a.label();
        for op in &ops {
            let (word, done) = op.pair.unwrap_or((op.word, op.done));
            let tested = op.keep.guard.map_or(0, |guard| ops[guard.from].mask);
            // A failed guard can only mean that its own operand is misaligned
            // or that the one it was inherited from failed.
            let recheck = op.inherited || op.mask & ALIGN != 0;
            if recheck {
                self.a.bind(op.triage);
                self.locate(EA, op.place);
                if let Some(slow) = op.aligned {
                    self.test(EA, 0, ALIGN);
                    self.a.cbz(X, true, r(6), slow);
                }
                if op.mask & !ALIGN != 0 {
                    self.inside(EA, op.lookup);
                }
                if op.aligned.is_none() && op.write {
                    self.crossing(EA, op.bytes, op.lookup);
                }
                if op.keep.guard.is_some() {
                    self.a.emit(a::movz(X, r(6), 1, 0));
                }
                if let Some(place) = op.settled.or(op.keep.address).filter(|&at| at != op.place) {
                    self.locate(EA, place);
                }
                self.a.b(op.direct);
            }
            self.a.bind(op.soft);

            if let Address::Stack(d) = op.address {
                self.locate_stack(d);
            } else {
                self.locate(EA, op.place);
            }
            {
                let a = &mut self.a;
                // A patched direct site may later run under a private lease.
                // Workers have no memory owner and the grant proves this
                // original aperture access is open, even on a cold TLB.
                let hit = a.label();
                a.emit(a::ldr(X, r(6), RUN, offset_of!(Runtime, memory) as u32));
                a.cbz(X, true, r(6), hit);
                a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
                a.emit(word);
                self.resume(op, tested, done);
                if !recheck {
                    self.a.bind(op.triage);
                }
                self.a.bind(op.lookup);
                self.locate(EA, op.place);
                self.a.bind(hit);
            }
            if op.pair.is_none() {
                self.crossing(EA, op.bytes, op.checked);
            }
            // Private/Alias locked stores hit directly; Shared/Device miss to checked.
            sparse_pointer(&mut self.a, op.write, op.locked, op.checked);
            self.a.emit(word);
            self.resume(op, tested, done);
            let a = &mut self.a;
            a.bind(op.checked);
            a.emit(a::add_imm(
                X,
                PTR,
                RUN,
                offset_of!(Runtime, bytes) as u32,
                false,
            ));
            if op.write {
                a.emit(op.word);
            }
            // The continuation immediately follows the faultable word.
            a.adr(r(6), done);
            a.emit(a::str(X, r(6), RUN, offset_of!(Runtime, access_end) as u32));
            imm(
                a,
                r(6),
                u64::from(op.bytes)
                    | if op.write { 32 } else { 0 }
                    | if op.next.is_some() { 64 } else { 0 }
                    | if op.locked { 128 } else { 0 },
            );
            a.emit(a::stp(X, Index::Pre, STACK, Reg::ZR, Reg::ZR, -16));
            a.bl(checked_label);
            a.emit(a::ldp(X, Index::Post, STACK, Reg::ZR, Reg::ZR, 16));
            if op.restore_flags {
                let accepted = a.label();
                a.cbz(X, true, r(6), accepted);
                a.emit(a::mov(X, super::abi::FLAGS, r(5)));
                a.b(op.slow);
                a.bind(accepted);
            } else {
                a.cbz(X, false, r(6), op.slow);
            }
            // The call left x6 nonzero, so a later access tests again.
            let kept = op.keep.address.is_some() || op.keep.pointer.is_some();
            let back = if kept { a.label() } else { op.done };
            if let Some(next) = op.next {
                a.emit(a::tst_imm(X, r(6), 2));
                a.b_cond(Cond::Eq, back);
                if let Some(words) = op.commit {
                    a.emit_all(&words);
                }
                self.settle(insns, &op.owed, None);
                super::tier1::refund_tail(&mut self.a, insns.len() as u32, op.completed);
                imm(&mut self.a, super::abi::NEXT, next);
                self.a.b(exit);
            } else {
                if !op.write {
                    a.emit(op.word);
                }
                if !kept {
                    a.b(back);
                }
            }
            if kept {
                self.a.bind(back);
                self.restore(op, op.done);
            }
        }
        self.a.bind(checked_label);
        checked_call(&mut self.a, false);
        Vec::new()
    }
}

/// Chunk-shared Tier-1 cold memory routines:
/// `[read, write_ptr, write_locked_ptr, write_checked]`.
/// All handle page crossing, 2-way sparse TLB lookup, and checked-owner
/// fallback without touching x0..x5 or any guest/SIMD registers.
pub(super) fn stubs(a: &mut Asm) -> [usize; 4] {
    const {
        assert!(offset_of!(Runtime, access_op) == offset_of!(Runtime, access_end) + 8);
    }
    let checked_entry = a.label();
    let miss_zero = a.label();
    let access_end = offset_of!(Runtime, access_end) as i32;
    let access_op = offset_of!(Runtime, access_op) as u32;

    let read = a.offset();
    // Inputs: EA = guest addr, PTR = access_end, x6 = width (1..=16).
    // Output: PTR = readable host ptr or &RUN.bytes, or 0 on fault.
    a.emit_all(&[
        a::stp(X, Index::Offset, PTR, r(6), RUN, access_end),
        a::and_imm(X, PTR, EA, 4095),
        a::add(X, PTR, PTR, r(6), Lsl, 0),
        a::cmp_imm(X, PTR, 1, true),
    ]);
    a.b_cond(Cond::Hi, checked_entry);
    sparse_pointer(a, false, false, checked_entry);
    a.emit(a::ret(Reg::LR));

    let write_ptr = a.offset();
    // Inputs: EA = guest addr, PTR = access_end, x6 = desc.
    // Output: PTR = writable host ptr on TLB hit, or 0 on miss/crossing.
    a.emit_all(&[
        a::stp(X, Index::Offset, PTR, r(6), RUN, access_end),
        a::and_imm(X, PTR, r(6), 31),
        a::and_imm(X, r(6), EA, 4095),
        a::add(X, PTR, PTR, r(6), Lsl, 0),
        a::cmp_imm(X, PTR, 1, true),
    ]);
    a.b_cond(Cond::Hi, miss_zero);
    sparse_pointer(a, true, false, miss_zero);
    a.emit(a::ret(Reg::LR));

    let write_locked_ptr = a.offset();
    // Inputs: EA = guest addr, PTR = access_end, x6 = desc.
    // Output: PTR = writable host ptr on Private/Alias TLB hit, or 0 on miss/external/crossing.
    a.emit_all(&[
        a::stp(X, Index::Offset, PTR, r(6), RUN, access_end),
        a::and_imm(X, PTR, r(6), 31),
        a::and_imm(X, r(6), EA, 4095),
        a::add(X, PTR, PTR, r(6), Lsl, 0),
        a::cmp_imm(X, PTR, 1, true),
    ]);
    a.b_cond(Cond::Hi, miss_zero);
    sparse_pointer(a, true, true, miss_zero);
    a.emit(a::ret(Reg::LR));

    a.bind(miss_zero);
    a.emit_all(&[a::movz(X, PTR, 0, 0), a::ret(Reg::LR)]);

    let write_checked = a.offset();
    a.bind(checked_entry);
    a.emit(a::ldr(X, r(6), RUN, access_op));
    checked_call(a, true);
    [read, write_ptr, write_locked_ptr, write_checked]
}

fn sparse_pointer(a: &mut Asm, write: bool, locked: bool, miss: Label) {
    a.emit(a::ldr(X, PTR, RUN, offset_of!(Runtime, tlb) as u32));
    if write {
        const WRITE: usize = offset_of!(NativeTlb, write);
        const { assert!(WRITE.is_multiple_of(4096)) };
        a.emit(a::add_imm(X, PTR, PTR, (WRITE >> 12) as u32, true));
    }
    let mask_external = write && !locked;
    let hit = a.label();
    a.emit_all(&[
        a::ubfx(X, r(6), EA, 12, TLB_BITS),
        a::add(X, PTR, PTR, r(6), Lsl, 5),
        a::ldr(X, r(6), PTR, 0),
    ]);
    if mask_external {
        a.emit(a::and_imm(X, r(6), r(6), !TLB_EXTERNAL_TAG));
    }
    a.emit(a::cmp(X, r(6), EA, Lsr, 12));
    a.b_cond(Cond::Eq, hit);
    a.emit_all(&[a::add_imm(X, PTR, PTR, 16, false), a::ldr(X, r(6), PTR, 0)]);
    if mask_external {
        a.emit(a::and_imm(X, r(6), r(6), !TLB_EXTERNAL_TAG));
    }
    a.emit(a::cmp(X, r(6), EA, Lsr, 12));
    a.b_cond(Cond::Ne, miss);
    a.bind(hit);
    a.emit_all(&[a::ldr(X, PTR, PTR, 8), a::add(X, PTR, PTR, EA, Lsl, 0)]);
}

/// Turn an access to one register at `[PTR]` into `[PTR, #by]`.
fn offset(word: u32, by: i64) -> Option<u32> {
    if by == 0 {
        return Some(word);
    }
    if word & 0x3b3f_ffe0 != UNSIGNED | PTR.number() << 5 {
        return None;
    }
    // The size field of a vector register counts sixteen bytes as zero.
    let quad = word & 1 << 26 != 0 && word >> 30 == 0 && word & 1 << 23 != 0;
    let scale = if quad { 4 } else { word >> 30 };
    if by > 0 && by & ((1 << scale) - 1) == 0 && by >> scale < 4096 {
        Some(word | ((by >> scale) as u32) << 10)
    } else if (-256..256).contains(&by) {
        Some(word & !(1 << 24) | (by as u32 & 0x1ff) << 12)
    } else {
        None
    }
}

/// An access to one register with a scaled immediate.
const UNSIGNED: u32 = 0x3900_0000;

/// Turn an access to one register at `[PTR]` into `[BASE, at]`.
fn indexed(word: u32, at: Reg) -> Option<u32> {
    let register = PTR.number() << 5;
    (word & 0x3b3f_ffe0 == UNSIGNED | register).then_some(
        word & !(1 << 24 | register)
            | 1 << 21
            | at.number() << 16
            | 0b011 << 13
            | 1 << 11
            | BASE.number() << 5,
    )
}

unsafe extern "C" fn checked(run: *mut Runtime, addr: u64, op: usize) -> u64 {
    // SAFETY: enter_native lends the owner exclusively to this invocation.
    let run = unsafe { &mut *run };
    let memory = unsafe { &mut *run.memory };
    let data = &mut run.bytes[..op & 31];
    let generation = memory.code_generation();
    let result = if op & 32 != 0 {
        // A code write must return to dispatch before the next instruction.
        if op & 64 == 0 && memory.overlaps_code(addr, data.len()) {
            return 0;
        }
        if op & 128 != 0 {
            memory.write_locked(addr, data)
        } else {
            memory.write(addr, data)
        }
    } else {
        memory.read(addr, data)
    };
    if result.is_err() {
        return 0;
    }
    memory.fill_tlb(addr);
    // SAFETY: only a serial chain lends the owner's redirect table.
    // The code itself stays immutable until that chain returns.
    if let Some(redirects) = unsafe { run.redirects.as_mut() } {
        redirects.checked(run.access_end - 4, || {
            memory.directly_accessible(addr, op & 31, op & 32 != 0)
        });
    }
    if memory.code_generation() == generation {
        1
    } else {
        2
    }
}

fn checked_call(a: &mut Asm, set_ptr: bool) {
    let sp = Reg::ZR;
    let active = offset_of!(Runtime, fp.active) as u32;
    let host_fpcr = offset_of!(Runtime, fp.host_fpcr) as u32;
    // x6 carries the descriptor and result. x18 is never touched.
    for n in (0..18).step_by(2) {
        a.emit(a::stp(X, Index::Pre, r(n), r(n + 1), sp, -16));
    }
    for n in (0..8).chain(16..32).step_by(2) {
        a.emit(a::stp_v(
            Q,
            Index::Pre,
            VReg::new(n),
            VReg::new(n + 1),
            sp,
            -32,
        ));
    }
    let skip_fp_before = a.label();
    a.emit_all(&[
        a::stp(X, Index::Pre, Reg::LR, Reg::ZR, sp, -16),
        a::ldr(W, r(4), RUN, active),
    ]);
    a.cbz(W, false, r(4), skip_fp_before);
    a.emit_all(&[
        a::mrs_fpsr(r(3)),
        a::mrs_fpcr(r(4)),
        a::stp(X, Index::Pre, r(3), r(4), sp, -16),
        a::ldr(W, r(4), RUN, host_fpcr),
        a::msr_fpcr(r(4)),
    ]);
    a.bind(skip_fp_before);
    a.emit_all(&[
        a::mov(X, r(0), RUN),
        a::mov(X, r(1), EA),
        a::mov(X, r(2), r(6)),
    ]);
    imm(a, r(3), checked as *const () as usize as u64);
    let skip_fp_after = a.label();
    a.emit_all(&[
        a::blr(r(3)),
        a::mov(X, r(6), r(0)),
        a::ldr(W, r(4), RUN, active),
    ]);
    a.cbz(W, false, r(4), skip_fp_after);
    a.emit_all(&[
        a::ldp(X, Index::Post, r(3), r(4), sp, 16),
        a::msr_fpcr(r(4)),
        a::msr_fpsr(r(3)),
    ]);
    a.bind(skip_fp_after);
    a.emit(a::ldp(X, Index::Post, Reg::LR, Reg::ZR, sp, 16));
    for n in (0..8).chain(16..32).rev().filter(|n| n % 2 == 0) {
        a.emit(a::ldp_v(
            Q,
            Index::Post,
            VReg::new(n),
            VReg::new(n + 1),
            sp,
            32,
        ));
    }
    for n in (0..18).step_by(2).rev() {
        a.emit(a::ldp(
            X,
            Index::Post,
            if n == 6 { Reg::ZR } else { r(n) },
            r(n + 1),
            sp,
            16,
        ));
    }
    if set_ptr {
        a.emit_all(&[
            a::add_imm(X, PTR, RUN, offset_of!(Runtime, bytes) as u32, false),
            a::cmp_imm(X, r(6), 0, false),
            a::csel(X, PTR, PTR, Reg::ZR, Cond::Ne),
        ]);
    }
    a.emit(a::ret(Reg::LR));
}
