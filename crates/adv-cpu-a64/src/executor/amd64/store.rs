//! Publish complete units at a quiescent owner boundary. A code-generation
//! change retires all direct links, return PCs and fault maps together.
use super::{
    abi,
    fault::{self, Site},
    shadow::{Fiber, SLOTS, Target},
    tier1, tier2,
};
use crate::{
    cache::CodeCache,
    encode::{self as a, Reg, Size::X},
    translate::front::amd64::trace,
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, LegacyValue, SimdValue, SparseMemory},
    fault_recovery,
};
use rustc_hash::FxHashMap;
use std::ops::Range;

const DOMAIN: usize = 128 << 20;
const CHUNK: usize = 8 << 20;

struct Entry {
    root: usize,
    counter: usize,
    body: usize,
    region: Option<usize>,
    backedges: Option<u8>,
    count: u64,
    checked: bool,
}
struct Patch {
    at: usize,
    veneer: usize,
    call: bool,
}

fn link(cache: &mut CodeCache, patch: Patch, target: usize) {
    let domain = |pc: usize| (pc - cache.base()) / DOMAIN;
    let destination = if domain(patch.at) == domain(target) {
        target
    } else {
        let pages = ((target >> 12) as isize - (patch.veneer >> 12) as isize) as u32 & 0x1f_ffff;
        let ip = Reg::new(6);
        cache.emit_at(
            patch.veneer - cache.base(),
            &[
                0x9000_0006 | (pages & 3) << 29 | (pages >> 2) << 5,
                a::add_imm(X, ip, ip, (target & 4095) as u32, false),
                a::br(ip),
            ],
        );
        patch.veneer
    };
    let branch = if patch.call { a::bl } else { a::b };
    cache.patch(
        patch.at,
        branch((destination as isize - patch.at as isize) as i32),
    );
}

pub(super) enum Run {
    Complete,
    Interpret,
    Replay,
}

#[derive(Default)]
pub(super) struct Store {
    cache: Option<CodeCache>,
    pub features: Option<HostFeatures>,
    values: FxHashMap<u64, SimdValue>,
    legacy: FxHashMap<u64, LegacyValue>,
    unavailable: bool,
    identity: (u64, u64),
    entries: FxHashMap<u64, Entry>,
    prefixes: FxHashMap<(u64, u64), usize>,
    incoming: FxHashMap<u64, Vec<Patch>>,
    sites: Vec<Site>,
    counters: Vec<u32>,
    ibt: Vec<Target>,
    fibers: Vec<Fiber>,
    current: usize,
    pub completed: bool,
    #[cfg(test)]
    pub exact_values: usize,
}

impl Store {
    #[cfg(test)]
    pub fn depth(&self) -> usize {
        self.fibers[self.current].depth()
    }

    pub fn select(&mut self, bounds: Range<u64>) {
        self.current = self
            .fibers
            .iter()
            .position(|f| f.bounds == bounds)
            .unwrap_or_else(|| {
                self.fibers.push(Fiber::new(bounds));
                self.fibers.len() - 1
            })
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.prefixes.clear();
        self.counters.clear();
        self.ibt.fill(Target::default());
        self.values.clear();
        self.legacy.clear();
        self.incoming.clear();
        self.sites.clear();
        for f in &mut self.fibers {
            *f = Fiber::new(f.bounds.clone())
        }
        if let Some(cache) = &mut self.cache {
            cache.truncate(0)
        }
    }

    pub fn ready(&self, memory: &SparseMemory, rip: u64) -> bool {
        self.identity == (memory.id(), memory.code_generation()) && self.entries.contains_key(&rip)
    }

    pub fn observe(
        &self,
        memory: &SparseMemory,
        mut counts: FxHashMap<u64, u32>,
    ) -> FxHashMap<u64, u32> {
        if self.identity == (memory.id(), memory.code_generation()) {
            for (&rip, entry) in &self.entries {
                let native = self.counters[entry.counter];
                if native != 0 {
                    let hits = counts.entry(rip).or_default();
                    *hits = hits.saturating_add(native);
                }
            }
        }
        counts
    }

    pub fn optimized(&self, rip: u64) -> bool {
        self.entries.get(&rip).is_some_and(|e| e.region.is_some())
    }

    fn place(
        &mut self,
        memory: &mut SparseMemory,
        rip: u64,
        optimize: bool,
        checked: bool,
        fuel: u64,
    ) -> Option<()> {
        let mut insns = trace(memory, rip);
        let prefix = insns.len() as u64 > fuel;
        insns.truncate(fuel as usize);
        if insns.is_empty() {
            return None;
        }
        if self.cache.is_none() {
            self.cache = fault_recovery::install_amd64(fault::redirect)
                .and_then(|()| CodeCache::with_limit(CHUNK, CHUNK, CHUNK))
                .ok();
            self.unavailable = self.cache.is_none();
            self.cache.as_ref()?;
        }
        let counter = self
            .entries
            .get(&rip)
            .map_or(self.counters.len(), |e| e.counter);
        let unit = tier1::compile(
            &insns,
            memory.aperture(),
            self.features.unwrap_or_else(HostFeatures::get),
            optimize,
            counter,
            checked || prefix,
        );
        let bytes = unit.words.len() * 4;
        let cache = self.cache.as_mut()?;
        if !cache.ensure_in_domain(bytes, DOMAIN) {
            self.clear();
            self.place(memory, rip, false, checked, u64::MAX)?;
            if prefix {
                self.place(memory, rip, false, true, fuel)?;
            }
            return Some(());
        }
        let start = cache.used();
        let root = cache.append(&unit.words)?;
        let body = root + unit.entry;
        self.sites.extend(unit.sites.into_iter().map(|mut s| {
            s.offset += start;
            s.resume += start;
            s
        }));
        for i in &insns {
            if let Some(value) = SimdValue::decode(i) {
                self.values.insert(i.ip(), value);
            } else if LegacyValue::supports(i) {
                let value = memory
                    .with_executable_bytes(i.ip(), |bytes| {
                        LegacyValue::decode(i, &bytes[..i.len()])
                    })
                    .ok()??;
                self.legacy.insert(i.ip(), value);
            }
        }
        let candidate = tier2::candidate(&insns);
        if prefix {
            self.prefixes.insert((rip, fuel), root);
            cache.sync();
            return Some(());
        } else if optimize {
            self.entries.get_mut(&rip)?.region = Some(root);
        } else if let Some(entry) = self.entries.get_mut(&rip) {
            entry.checked = true;
            entry.body = body;
            entry.root = root;
            entry.region = None;
        } else {
            self.counters.push(0);
            self.entries.insert(
                rip,
                Entry {
                    root,
                    counter,
                    body,
                    region: None,
                    backedges: candidate.then_some(0),
                    count: insns.len() as u64,
                    checked,
                },
            );
        }
        for l in unit.links.into_iter().filter(|_| !optimize) {
            // Leave the cold backedge with the owner until it earns a region.
            if l.target == rip && candidate {
                continue;
            }
            let patch = Patch {
                at: root + l.offset,
                veneer: root + l.veneer,
                call: l.call,
            };
            if let Some(target) = self.entries.get(&l.target) {
                link(cache, patch, target.body)
            } else {
                self.incoming.entry(l.target).or_default().push(patch)
            }
        }
        if let Some(incoming) = self.incoming.remove(&rip) {
            for patch in incoming {
                link(cache, patch, body)
            }
        }
        cache.sync();
        Some(())
    }

    pub fn run(&mut self, memory: &mut SparseMemory, state: &mut Amd64State, fuel: u64) -> Run {
        if self.unavailable {
            return Run::Interpret;
        }
        let key = (memory.id(), memory.code_generation());
        if self.identity != key {
            self.clear();
            self.identity = key
        }
        let rip = state.rip;
        let promote = self.entries.get(&rip).is_some_and(|e| {
            e.backedges == Some(tier2::HOT) && e.region.is_none() && e.count <= fuel
        });
        let checked = self.entries.get(&rip).is_some_and(|e| e.checked);
        if (promote || !self.entries.contains_key(&rip))
            && self
                .place(memory, rip, promote, checked, u64::MAX)
                .is_none()
        {
            return Run::Interpret;
        }
        let prefix = fuel < self.entries[&rip].count;
        if prefix && !self.prefixes.contains_key(&(rip, fuel)) {
            self.place(memory, rip, false, true, fuel)
                .expect("existing executable prefix");
        }
        if self.fibers.is_empty() {
            self.select(0..u64::MAX)
        }
        self.ibt.resize(SLOTS, Target::default());
        let entry = &self.entries[&rip];
        self.ibt[rip as usize & (SLOTS - 1)] = Target {
            rip,
            body: entry.body,
        };
        let fiber = &mut self.fibers[self.current];
        let mut runtime = fiber.begin(
            state,
            self.ibt.as_ptr(),
            memory.native_tlb(),
            self.features.unwrap_or_else(HostFeatures::get),
            self.counters.as_mut_ptr(),
        );
        let pointer = std::ptr::from_mut(&mut runtime).cast();
        let active = fault::Active {
            base: self.cache.as_ref().unwrap().base(),
            runtime: pointer as usize,
            sites: &self.sites,
        };
        let entry = self.entries.get_mut(&rip).unwrap();
        let root = if prefix {
            self.prefixes[&(rip, fuel)]
        } else {
            entry.region.unwrap_or(entry.root)
        };
        // SAFETY: a synchronized root with the entry ABI emitted by abi::enter.
        // Store, lease, shadow slots and fault sites are pinned until return.
        let result = active.run(|| unsafe {
            memory.enter_native(
                std::mem::transmute::<
                    usize,
                    unsafe extern "C" fn(
                        *mut Amd64State,
                        *mut std::ffi::c_void,
                        usize,
                        u64,
                        *mut SparseMemory,
                    ) -> u64,
                >(root),
                state,
                pointer,
                fuel,
            )
        });
        #[cfg(test)]
        if result & !abi::COUNTED == abi::SIMD_VALUE {
            self.exact_values += 1;
        }
        runtime.fp.fold(state);
        let remaining = runtime.remaining;
        fiber.finish(runtime);
        if result == abi::GUARD {
            if !self.entries[&state.rip].checked {
                self.place(memory, state.rip, false, true, u64::MAX)
                    .expect("guarded executable entry");
            }
            return if remaining == fuel {
                self.run(memory, state, fuel)
            } else {
                Run::Complete
            };
        }
        if entry.region == Some(root) {
            let iterations = (fuel - remaining) / entry.count;
            self.counters[entry.counter] =
                self.counters[entry.counter].saturating_add(iterations.min(u32::MAX as u64) as u32);
        }
        if result == 0
            && state.rip == rip
            && let Some(hits) = &mut entry.backedges
        {
            *hits = hits.saturating_add(1).min(tier2::HOT);
        }
        if result == 0
            || (result & !abi::COUNTED == abi::LEGACY
                && self.legacy[&state.rip].execute(state, memory).is_ok())
            || (result & !abi::COUNTED == abi::SIMD_VALUE
                && self.values[&state.rip].execute(state, memory).is_ok())
        {
            Run::Complete
        } else if result & abi::COUNTED != 0 {
            Run::Replay
        } else {
            Run::Interpret
        }
    }
}

// spec: A64-CTL-1, A64-CTL-4
#[cfg(test)]
#[test]
fn cross_domain_bl_preserves_the_return_pc() {
    let mut cache = CodeCache::new(DOMAIN + (64 << 10)).unwrap();
    let saved = Reg::new(15);
    let root = cache
        .append(&[
            a::mov(X, saved, Reg::LR),
            a::NOP,
            a::ret(saved),
            a::NOP,
            a::NOP,
            a::NOP,
        ])
        .unwrap();
    cache.select(DOMAIN, cache.len());
    let target = cache
        .append(&[a::movz(X, Reg::new(0), 42, 0), a::ret(Reg::LR)])
        .unwrap();
    link(
        &mut cache,
        Patch {
            at: root + 4,
            veneer: root + 12,
            call: true,
        },
        target,
    );
    cache.sync();
    assert_eq!(cache.word(root + 4), a::bl(8));
    assert_eq!(cache.word(root + 20), a::br(Reg::new(6)));
    // SAFETY: both sequences are synchronized AAPCS64 leaves in this lease.
    let run = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(root) };
    assert_eq!(unsafe { run() }, 42);
}

// spec: A64-AMD64-1
#[cfg(test)]
#[test]
fn rollover_retires_old_targets_and_runs_the_new_body() {
    use adv_cpu_core::amd64::Prot;
    let mut memory = SparseMemory::new(1);
    memory.map_zeroed(4096, 4096, Prot::RWX.into()).unwrap();
    memory
        .write(4096, &[0x90, 0xcc, 0x48, 0xff, 0xc0, 0xcc])
        .unwrap();
    let mut state = Amd64State::new(4096);
    let mut store = Store::default();
    assert!(matches!(
        store.run(&mut memory, &mut state, 1),
        Run::Complete
    ));
    let cache = store.cache.as_mut().unwrap();
    cache.select(CHUNK - 4, CHUNK);
    state.rip = 4098;
    assert!(matches!(
        store.run(&mut memory, &mut state, 1),
        Run::Complete
    ));
    assert_eq!((state.rip, state.regs[0]), (4101, 1));
    assert!(!store.ready(&memory, 4096));
    assert_eq!(store.ibt[0].body, 0);
    assert!(store.ready(&memory, 4098));
}
