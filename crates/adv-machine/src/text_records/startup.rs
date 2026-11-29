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
    pub recipes: HashMap<u32, StartupProbe>,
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

    pub fn captured(&mut self, hit: &Hit, sequence: u64, watches: &mut u64, memory: &mut Memory) {
        let Some(&recipe) = self.recipes.get(&hit.probe) else {
            return;
        };
        self.counts.hits += 1;
        let at = recipe.destination.resolve_regs(&hit.regs, 0);
        *watches += 1;
        let witness = *watches;
        let epoch = memory.epoch;
        if !memory.watch_writes(witness, at, usize::from(recipe.width)) {
            self.refused.insert(hit.probe);
            self.counts.refused += 1;
            return;
        }
        let width = usize::from(recipe.width);
        while self.pending.len() == Self::HITS || self.pending_bytes + width > Self::BYTES {
            let old = self.pending.pop_front().unwrap();
            memory.unwatch_writes(old.witness);
            self.drop_raw(&old);
        }
        self.counts.opening_switches += memory.epoch - epoch;
        self.pending_bytes += width;
        self.counts.retained += 1;
        self.counts.retained_bytes += u64::from(recipe.width);
        self.pending.push_back(Raw {
            id: hit.probe,
            sequence,
            address: at,
            width: recipe.width,
            number: recipe.register.read(&hit.regs),
            witness,
        });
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
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|raw| {
            let joined = self.joined.iter().any(|&(id, _)| id == raw.id);
            if self.refused.contains(&raw.id) || joined || !self.recipes.contains_key(&raw.id) {
                cpu.unwatch_writes(raw.witness);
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
