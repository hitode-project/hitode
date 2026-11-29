//! Read barriers for temporary observations of guest data accesses.

use super::{Memory, PAGE_SIZE, READ, SHARED};
use crate::CpuState;
use iced_x86::{CodeSize, Decoder, DecoderOptions, InstructionInfoFactory, OpAccess, Register};
use std::ops::Range;

pub(super) struct Watch {
    id: u64,
    range: Range<usize>,
}

impl Watch {
    pub(super) fn pages(&self) -> Range<usize> {
        self.range.start / PAGE_SIZE..self.range.end.div_ceil(PAGE_SIZE)
    }

    pub(super) fn meets(&self, range: &Range<usize>) -> bool {
        self.range.start < range.end && range.start < self.range.end
    }
}

/// A guest operand about to be read, with EIP and registers still at input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadObservation {
    pub watch: u64,
    pub address: u32,
    pub len: u32,
    pub fault: bool,
    /// Whether the instruction reads the watched bytes. Other reports count page faults.
    pub matched: bool,
}

impl Memory {
    pub fn watch_reads(&mut self, id: u64, address: u32, len: usize) -> bool {
        let Ok(range) = self.committed(address, len) else {
            return false;
        };
        let watch = Watch { id, range };
        let pages = watch.pages();
        if len == 0
            || self.read_watches.iter().any(|watch| watch.id == id)
            || !pages
                .clone()
                .all(|page| self.perms[page] & (READ | SHARED) == READ)
        {
            return false;
        }
        self.read_watches.push(watch);
        self.refresh_read_barrier(pages);
        true
    }

    pub fn unwatch_reads(&mut self, id: u64) {
        if let Some(index) = self.read_watches.iter().position(|watch| watch.id == id) {
            let watch = self.read_watches.remove(index);
            self.refresh_read_barrier(watch.pages());
        }
    }

    pub(super) fn unwatch_unmapped_reads(&mut self, unmapped: &Range<usize>) {
        while let Some(index) = self
            .read_watches
            .iter()
            .position(|watch| watch.meets(unmapped))
        {
            let watch = self.read_watches.remove(index);
            self.refresh_read_barrier(watch.pages());
        }
    }

    fn refresh_read_barrier(&mut self, pages: Range<usize>) {
        self.sync_window(pages.clone())
            .expect("change the window read barrier");
        self.fast.invalidate(pages);
        self.epoch += 1;
    }

    pub fn has_read_watches(&self) -> bool {
        !self.read_watches.is_empty()
    }

    pub fn read_watch_meets(&self, address: u32, len: usize) -> bool {
        self.has_read_watches()
            && self
                .range(address, len)
                .is_ok_and(|range| self.read_watches.iter().any(|watch| watch.meets(&range)))
    }

    pub fn read_observations(&self, state: &CpuState, fault: bool) -> Vec<ReadObservation> {
        if !self.has_read_watches() || !self.executable(state.eip, 1) {
            return Vec::new();
        }
        let mut code = [0; 15];
        let (len, _) = self.peek(state.eip, &mut code);
        let instruction =
            Decoder::with_ip(32, &code[..len], u64::from(state.eip), DecoderOptions::NONE).decode();
        let mut info = InstructionInfoFactory::new();
        let mut hits: Vec<ReadObservation> = Vec::new();
        for access in info.info(&instruction).used_memory() {
            let reads = matches!(
                access.access(),
                OpAccess::Read | OpAccess::CondRead | OpAccess::ReadWrite | OpAccess::ReadCondWrite
            );
            let writes = matches!(access.access(), OpAccess::Write | OpAccess::CondWrite);
            if !(reads || fault && writes) {
                continue;
            }
            if instruction.has_rep_prefix() || instruction.has_repne_prefix() {
                let count = state.regs[1];
                if (if access.address_size() == CodeSize::Code16 {
                    count & 0xffff
                } else {
                    count
                }) == 0
                {
                    continue;
                }
            }
            let Some(address) = access
                .virtual_address(0, |register, _, _| match register {
                    Register::FS => Some(u64::from(state.fs_base)),
                    r if r.is_segment_register() => Some(0),
                    r if r.is_gpr32() => Some(u64::from(state.regs[r.number()])),
                    r if r.is_gpr16() => Some(u64::from(state.regs[r.number()] & 0xffff)),
                    _ => None,
                })
                .map(|address| address as u32)
            else {
                continue;
            };
            let mut len = access.memory_size().size();
            if len == 0 {
                len = instruction.memory_size().size();
            }
            if len == 0 || !self.accessible(address, len, READ) {
                continue;
            }
            let range = self.range(address, len).expect("readable operand");
            let pages = range.start / PAGE_SIZE..range.end.div_ceil(PAGE_SIZE);
            for watch in &self.read_watches {
                let matched = reads && watch.meets(&range);
                if !matched {
                    let watched = watch.pages();
                    if !fault || watched.start >= pages.end || pages.start >= watched.end {
                        continue;
                    }
                }
                let hit = ReadObservation {
                    watch: watch.id,
                    address,
                    len: len as u32,
                    fault,
                    matched,
                };
                match hits.iter_mut().find(|old| old.watch == watch.id) {
                    Some(old) if !old.matched && matched => *old = hit,
                    Some(_) => {}
                    None => hits.push(hit),
                }
            }
        }
        hits
    }
}
