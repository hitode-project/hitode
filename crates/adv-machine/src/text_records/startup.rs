//! Early hits held until a delivered reader names their backing.
use super::Sample;
use adv_cpu::backend::Guest;
use adv_cpu::integer::{Address, Reg};
use adv_cpu::{memory::Memory, probe::Hit};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupProbe {
    pub register: Reg,
    pub destination: Address,
    pub width: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Number {
    pub source: Sample,
    pub number: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub hits: u64,
    pub retained: u64,
    pub retained_bytes: u64,
    pub discarded: u64,
    pub discarded_bytes: u64,
    pub joined: u64,
    pub refused: u64,
    pub saved_windows: u64,
    pub opening_switches: u64,
    pub self_overwrite_retirements: u64,
    pub budget_retirements: u64,
}

pub(super) struct Recipe {
    probe: StartupProbe,
    armed: usize,
    overwrites: usize,
}

struct Raw {
    id: u32,
    sequence: u64,
    address: u32,
    width: u8,
    number: u32,
    witness: u64,
}

#[derive(Default)]
pub(super) struct Startup {
    pub recipes: HashMap<u32, Recipe>,
    pending: VecDeque<Raw>,
    pending_bytes: usize,
    missed: HashMap<u32, u32>,
    pub counts: Counts,
    pub joined: Vec<(u32, Sample)>,
    pub refused: HashSet<u32>,
}

impl Startup {
    const HITS: usize = 256;
    const BYTES: usize = 512;

    pub fn set_probes(
        &mut self,
        probes: impl Iterator<Item = (u32, StartupProbe)>,
        cpu: &mut dyn Guest,
    ) {
        let mut previous = std::mem::take(&mut self.recipes);
        for (id, probe) in probes {
            if self.refused.contains(&id) || self.joined.iter().any(|&(joined, _)| joined == id) {
                continue;
            }
            let recipe = previous.remove(&id).map_or(
                Recipe {
                    probe,
                    armed: 0,
                    overwrites: 0,
                },
                |old| Recipe { probe, ..old },
            );
            self.recipes.insert(id, recipe);
        }
        self.release(cpu);
    }

    pub fn captured(&mut self, hit: &Hit, sequence: u64, watches: &mut u64, memory: &mut Memory) {
        let Some(recipe) = self.recipes.get_mut(&hit.probe) else {
            return;
        };
        self.counts.hits += 1;
        let probe = recipe.probe;
        let at = probe.destination.resolve_regs(&hit.regs, 0);
        // The store has committed, and its write events still wait for the owner.
        if memory.has_write_events() {
            let mut overwritten = self.pending.iter().filter(|raw| {
                raw.id == hit.probe
                    && u64::from(raw.address) < u64::from(at) + u64::from(probe.width)
                    && u64::from(at) < u64::from(raw.address) + u64::from(raw.width)
                    && memory.ended_watch_writer(raw.witness) == Some(hit.pc)
            });
            if let Some(raw) = overwritten.next() {
                recipe.overwrites += 1;
                if recipe.overwrites == 2 || overwritten.next().is_some() {
                    self.counts.self_overwrite_retirements += 1;
                    self.retire(hit.probe, memory);
                    return;
                }
                self.ended(raw.witness);
            }
        }
        *watches += 1;
        let witness = *watches;
        let epoch = memory.epoch;
        let width = usize::from(probe.width);
        if !memory.watch_writes(witness, at, width) {
            self.refused.insert(hit.probe);
            self.counts.refused += 1;
            return;
        }
        let recipe = self.recipes.get_mut(&hit.probe).unwrap();
        recipe.armed += 1;
        let exhausted = recipe.armed == Self::HITS;
        while self.pending.len() == Self::HITS || self.pending_bytes + width > Self::BYTES {
            let old = self.pending.pop_front().unwrap();
            memory.unwatch_writes(old.witness);
            self.drop_raw(&old);
        }
        self.counts.opening_switches += memory.epoch - epoch;
        self.pending_bytes += width;
        self.counts.retained += 1;
        self.counts.retained_bytes += u64::from(probe.width);
        self.pending.push_back(Raw {
            id: hit.probe,
            sequence,
            address: at,
            width: probe.width,
            number: probe.register.read(&hit.regs),
            witness,
        });
        if exhausted {
            self.counts.budget_retirements += 1;
            self.retire(hit.probe, memory);
        }
    }

    fn retire(&mut self, id: u32, memory: &mut Memory) {
        self.recipes.remove(&id);
        self.refused.insert(id);
        self.release_witnesses(|witness| memory.unwatch_writes(witness));
    }

    fn drop_raw(&mut self, raw: &Raw) {
        self.pending_bytes -= usize::from(raw.width);
        self.counts.discarded += 1;
        self.counts.discarded_bytes += u64::from(raw.width);
    }

    pub fn ended(&mut self, witness: u64) {
        if let Some(at) = self.pending.iter().position(|raw| raw.witness == witness) {
            let old = self.pending.remove(at).unwrap();
            self.drop_raw(&old);
            self.missed.insert(old.id, old.address);
        }
    }

    pub fn reconcile(
        &mut self,
        requests: &[(Sample, u64, bool)],
        cpu: &mut dyn Guest,
    ) -> Vec<Number> {
        let mut numbers = Vec::new();
        let mut used = HashSet::new();
        let mut verifiable = HashSet::new();
        let mut saved = HashSet::new();
        for &(sample, cut, gap) in requests {
            let Some((address, len)) = sample.bytes() else {
                continue;
            };
            verifiable.extend(
                self.missed
                    .iter()
                    .filter(|(_, at)| **at == address)
                    .map(|(&id, _)| id),
            );
            for raw in self.pending.iter().filter(|raw| raw.address == address) {
                verifiable.insert(raw.id);
                if raw.sequence >= cut
                    || u32::from(raw.width) != len
                    || !cpu.write_watch_active(raw.witness)
                {
                    continue;
                }
                if gap {
                    numbers.push(Number {
                        source: sample,
                        number: raw.number,
                    });
                    if saved.insert((address, len)) {
                        self.counts.saved_windows += 1;
                    }
                }
                if used.insert(raw.id) {
                    self.joined.push((raw.id, sample));
                    self.counts.joined += 1;
                }
                break;
            }
        }
        for id in verifiable.difference(&used) {
            self.refused.insert(*id);
            self.counts.refused += 1;
        }
        self.refused.retain(|id| !used.contains(id));
        self.release(cpu);
        self.recipes.retain(|id, _| !verifiable.contains(id));
        self.missed.retain(|id, _| self.recipes.contains_key(id));
        numbers
    }

    pub fn release(&mut self, cpu: &mut dyn Guest) {
        self.release_witnesses(|witness| cpu.unwatch_writes(witness));
    }

    fn release_witnesses(&mut self, mut unwatch: impl FnMut(u64)) {
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|raw| {
            let joined = self.joined.iter().any(|&(id, _)| id == raw.id);
            if self.refused.contains(&raw.id) || joined || !self.recipes.contains_key(&raw.id) {
                unwatch(raw.witness);
                if joined {
                    self.pending_bytes -= usize::from(raw.width);
                } else {
                    self.drop_raw(raw);
                }
                false
            } else {
                true
            }
        });
        self.pending = pending;
        self.missed.retain(|id, _| self.recipes.contains_key(id));
    }
}
