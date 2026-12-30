//! Publish complete units at a quiescent owner boundary. A code-generation
//! change retires all direct links, return PCs and fault maps together.
use super::{
    abi,
    fault::{self, Site},
    shadow::Fiber,
    tier1, tier2,
};
use crate::{
    cache::{CodeCache, MAX_LEN},
    encode::{self as a, Reg, Size::X},
    translate::front::amd64::trace,
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, SimdValue, SparseMemory},
    fault_recovery,
};
use rustc_hash::FxHashMap;
use std::{cell::Cell, ops::Range};

const DOMAIN: usize = 128 << 20;
const CHUNK: usize = 8 << 20;

struct Entry {
    root: usize,
    counter: usize,
    body: usize,
    region: Option<usize>,
    backedges: Option<u8>,
    count: u64,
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
        let ip = Reg::new(17);
        cache.emit_at(
            patch.veneer - cache.base(),
            &[
                0x9000_0011 | (pages & 3) << 29 | (pages >> 2) << 5,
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
    unavailable: bool,
    identity: (u64, u64),
    entries: FxHashMap<u64, Entry>,
    incoming: FxHashMap<u64, Vec<Patch>>,
    sites: Vec<Site>,
    counters: Vec<u32>,
    fibers: Vec<Fiber>,
    current: usize,
    pub completed: bool,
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
        self.counters.clear();
        self.values.clear();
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

    fn place(&mut self, memory: &mut SparseMemory, rip: u64, optimize: bool) -> Option<()> {
        let insns = trace(memory, rip);
        if insns.is_empty() {
            return None;
        }
        if self.cache.is_none() {
            self.cache = fault_recovery::install_amd64(fault::redirect)
                .and_then(|()| CodeCache::with_limit(CHUNK, MAX_LEN, CHUNK))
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
        );
        let bytes = unit.words.len() * 4;
        let cache = self.cache.as_mut()?;
        if !cache.ensure_in_domain(bytes, DOMAIN) {
            self.clear();
            return None;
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
            }
        }
        let candidate = tier2::candidate(&insns);
        if optimize {
            self.entries.get_mut(&rip)?.region = Some(root);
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
                },
            );
        }
        for l in unit.links {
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
        if (promote || !self.entries.contains_key(&rip))
            && self.place(memory, rip, promote).is_none()
        {
            return Run::Interpret;
        }
        if self.fibers.is_empty() {
            self.select(0..u64::MAX)
        }
        let fiber = &mut self.fibers[self.current];
        let mut runtime = fiber.begin(
            state.mxcsr,
            self.features.unwrap_or_else(HostFeatures::get),
            self.counters.as_mut_ptr(),
        );
        let pointer = std::ptr::from_mut(&mut runtime).cast();
        let active = fault::Active {
            base: self.cache.as_ref().unwrap().base(),
            runtime: pointer as usize,
            sites: &self.sites,
            fault: Cell::new(None),
        };
        let entry = self.entries.get_mut(&rip).unwrap();
        let root = entry
            .region
            .filter(|_| fuel >= entry.count)
            .unwrap_or(entry.root);
        // SAFETY: a synchronized root with the entry ABI emitted by abi::enter.
        // Store, lease, shadow slots and fault sites are pinned until return.
        let result = active.run(|| unsafe {
            memory.enter_native(
                std::mem::transmute::<
                    usize,
                    unsafe extern "C" fn(*mut Amd64State, *mut std::ffi::c_void, usize, u64) -> u64,
                >(root),
                state,
                pointer,
                fuel,
            )
        });
        runtime.fp.fold(state);
        fiber.finish(runtime);
        if let Some(fault) = active.fault.get() {
            let site = fault.site;
            state.rip = site.rip;
            if let Some(next) = site.store_next
                && memory
                    .write(
                        fault.linear,
                        &fault.value.to_le_bytes()[..site.width as usize],
                    )
                    .is_ok()
            {
                state.rip = next;
                return Run::Complete;
            }
        }
        if result == 0
            && state.rip == rip
            && let Some(hits) = &mut entry.backedges
        {
            *hits = hits.saturating_add(1).min(tier2::HOT);
        }
        if result == 0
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
    assert_eq!(cache.word(root + 20), a::br(Reg::new(17)));
    // SAFETY: both sequences are synchronized AAPCS64 leaves in this lease.
    let run = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(root) };
    assert_eq!(unsafe { run() }, 42);
}
