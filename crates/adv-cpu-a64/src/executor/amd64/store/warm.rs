//! Entries that an earlier run reached compile on a worker before the guest
//! gets to them. An entry is only a hint. The owner decodes the live bytes
//! and watches them, then places a finished unit like any cold entry while
//! its pages are unchanged. A cold miss can also claim a finished unit.
use super::Store;
use crate::{
    cache::CHUNK,
    executor::amd64::{Prepared, kernels::Kernel, lower::Window, tier1},
    policy::amd64::warm::{BATCH, MAX_BYTES, WINDOW},
    translate::front::amd64::{FlowControl, Instruction},
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, SparseMemory},
};
use rustc_hash::FxHashMap;
use std::{
    collections::VecDeque,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    thread::{self, JoinHandle},
};

/// Room for a chunk's shared routines, lazy veneer slab, and a kernel's backedge.
const SLACK: usize = 8192;

/// RIP, ticket, counter, decoded instructions, and exit flag liveness masks.
type Unplaced = (u64, u64, usize, Vec<Instruction>, Vec<(u64, u32)>);

struct Job {
    window: Option<Window>,
    features: HostFeatures,
    units: Vec<Unplaced>,
}

struct Done {
    rip: u64,
    ticket: u64,
    insns: Vec<Instruction>,
    unit: tier1::Unit,
}

struct Worker {
    jobs: Option<Sender<Job>>,
    results: Receiver<Vec<Done>>,
    closing: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new() -> std::io::Result<Self> {
        let (jobs, requests) = channel::<Job>();
        let (send, results) = channel();
        let closing = Arc::<AtomicBool>::default();
        let stop = closing.clone();
        let thread = thread::Builder::new()
            .name("amd64-warm".into())
            .spawn(move || {
                adv_sync::background::compilation_priority();
                for job in requests {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let compile = |(rip, ticket, counter, insns, exit_live): Unplaced| Done {
                        rip,
                        ticket,
                        unit: tier1::compile(
                            &insns,
                            job.window,
                            job.features,
                            false,
                            counter,
                            false,
                            &exit_live,
                        ),
                        insns,
                    };
                    if send
                        .send(job.units.into_iter().map(compile).collect())
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            closing,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // At most the current batch is left to finish.
        self.closing.store(true, Ordering::Release);
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the owner keeps for a unit that another thread compiles.
struct Draft {
    ticket: u64,
    /// Reserved, because the unit names it.
    counter: usize,
    kernel: Option<Kernel>,
    pages: Vec<(u64, u64)>,
    done: Option<(Vec<Instruction>, tier1::Unit)>,
}

impl Draft {
    fn fresh(&self, memory: &SparseMemory) -> bool {
        let same = |&(page, version)| memory.page_version(page) == Some(version);
        self.pages.iter().all(same)
    }
}

pub(super) struct Ready {
    pub counter: usize,
    pub kernel: Option<Kernel>,
    pub insns: Vec<Instruction>,
    pub unit: tier1::Unit,
}

#[derive(Default)]
pub(super) struct Warm {
    drafts: FxHashMap<u64, Draft>,
    // One worker finishes in ticket order. Drain this queue before admitting
    // new drafts, skipping results already claimed by a cold miss.
    ready: VecDeque<u64>,
    worker: Option<Worker>,
    /// Units sent and not collected, whether or not their draft survives.
    sent: usize,
    serial: u64,
    /// The address and emission position of each placement.
    placed: Vec<(u64, usize)>,
    stale: usize,
    bytes: usize,
    stopped: bool,
}

impl Warm {
    pub fn placed(&mut self, rip: u64, born: usize) {
        self.placed.push((rip, born));
    }

    pub(super) fn release(&mut self, bytes: u32) {
        self.bytes -= bytes as usize;
    }

    /// The counters are gone. A result without its ticket is dropped.
    pub fn reset(&mut self) {
        self.bytes = 0;
        self.drafts.clear();
        self.ready.clear();
    }

    /// Results still in the channel go with the worker.
    fn dismiss(&mut self) {
        self.worker = None;
        self.ready.clear();
        self.sent = 0;
    }
}

impl Store {
    pub fn prepared(&self, within: Range<u64>) -> Prepared {
        let placed = || (self.warm.placed.iter()).filter(|(rip, _)| within.contains(rip));
        // A later translation at the same address is not the warmed one.
        let used = |&&(rip, born): &&(u64, usize)| {
            let entry = self.entries.get(&rip);
            entry.is_some_and(|e| e.born == born && self.counters[e.counter] != 0)
        };
        Prepared {
            placed: placed().count(),
            used: placed().filter(used).count(),
            total_stale: self.warm.stale,
        }
    }

    /// Place what the worker finished and give it the next entries. Each
    /// address is decoded as soon as it is taken, so none outlives its image
    /// here. The owner calls this between slices, never from a dispatch,
    /// until it returns false.
    pub fn prepare_entries(
        &mut self,
        memory: &mut SparseMemory,
        next: impl FnMut() -> Option<u64>,
    ) -> bool {
        if self.warm.stopped || self.unavailable {
            return false;
        }
        self.sync(memory);
        self.collect();
        self.place_ready(memory);
        if !self.warm.ready.is_empty() {
            // The next unit is waiting for space, still claimable on demand.
            return true;
        }
        // A cold miss may withdraw the last draft before its job finishes.
        // Drain that result on a later slice instead of joining a busy worker.
        let more = self.submit(memory, next) || self.warm.sent != 0;
        if !more {
            self.warm.dismiss();
        }
        more && !self.warm.stopped
    }

    /// The code cache has no room to spare for entries nobody asked for.
    #[cold]
    pub(super) fn stop_warming(&mut self) {
        self.warm.stopped = true;
        self.warm.dismiss();
        let drafts = std::mem::take(&mut self.warm.drafts);
        self.free_counters
            .extend(drafts.into_values().map(|draft| draft.counter));
    }

    fn collect(&mut self) {
        loop {
            let result = self.warm.worker.as_ref().map(|w| w.results.try_recv());
            match result {
                Some(Ok(batch)) => {
                    self.warm.sent -= batch.len();
                    for done in batch {
                        if let Some(draft) = self.warm.drafts.get_mut(&done.rip)
                            && draft.ticket == done.ticket
                        {
                            draft.done = Some((done.insns, done.unit));
                            self.warm.ready.push_back(done.rip);
                        }
                    }
                }
                Some(Err(TryRecvError::Disconnected)) => return self.stop_warming(),
                Some(Err(TryRecvError::Empty)) | None => return,
            }
        }
    }

    /// The finished unit of a cold entry, if its bytes are still the same.
    /// The caller owns the counter. An unfinished draft is withdrawn.
    pub(super) fn claim(&mut self, memory: &SparseMemory, rip: u64) -> Option<Ready> {
        if self.warm.drafts.get(&rip)?.done.is_none() {
            self.collect();
        }
        let draft = self.warm.drafts.remove(&rip)?;
        let fresh = draft.fresh(memory);
        if !fresh {
            self.warm.stale += 1;
        }
        let Some((insns, unit)) = draft.done.filter(|_| fresh) else {
            self.free_counters.push(draft.counter);
            return None;
        };
        Some(Ready {
            counter: draft.counter,
            kernel: draft.kernel,
            insns,
            unit,
        })
    }

    fn place_ready(&mut self, memory: &mut SparseMemory) {
        if self.warm.ready.is_empty() {
            return;
        }
        let mut state = Amd64State::new(0);
        while let Some(rip) = self.warm.ready.pop_front() {
            let Some(draft) = self.warm.drafts.get(&rip) else {
                continue;
            };
            let bytes = draft.done.as_ref().unwrap().1.words.len() * 4;
            if !draft.fresh(memory) {
                self.claim(memory, rip);
                continue;
            }
            // A dispatch or retirement returns speculative space. Preserve
            // ticket order while the window is full, without decoding more.
            if self.warm.bytes + bytes > MAX_BYTES {
                self.warm.ready.push_front(rip);
                return;
            }
            // Never make the cache reclaim a chunk of code that has run.
            if (self.cache.as_mut()).is_some_and(|cache| {
                cache.split_arena_remaining() < bytes
                    && !cache.ensure_in_domain(bytes + SLACK, CHUNK)
            }) {
                return self.stop_warming();
            }
            state.rip = rip;
            if self.place(memory, &state, false, u64::MAX).is_none() {
                return self.stop_warming();
            }
            self.entries.get_mut(&rip).unwrap().ahead = bytes as u32;
            self.warm.bytes += bytes;
            self.ready_to_enter();
        }
    }

    /// Return whether `next` can have more entries.
    fn submit(&mut self, memory: &mut SparseMemory, mut next: impl FnMut() -> Option<u64>) -> bool {
        let window = memory.aperture().map(Into::into);
        let features = self.features.unwrap_or_else(HostFeatures::get);
        let mut units = Vec::new();
        let mut more = true;
        // Every unit in memory is either collected or still counted as sent.
        let collected = self.warm.ready.len();
        for _ in 0..8 * WINDOW {
            if self.warm.stopped || collected + self.warm.sent + units.len() >= WINDOW {
                break;
            }
            let Some(rip) = next() else {
                more = false;
                break;
            };
            if self.entries.contains_key(&rip) || self.warm.drafts.contains_key(&rip) {
                continue;
            }
            let (mut insns, kernel) = Kernel::discover(memory, rip);
            // A lone indirect call is specialized for the registers it meets.
            let [first, rest @ ..] = insns.as_slice() else {
                continue;
            };
            if rest.is_empty() && first.flow_control() == FlowControl::IndirectCall {
                continue;
            }
            self.stitch(memory, &mut insns, u64::MAX, None);
            let exit_live = crate::executor::amd64::flags::exit_liveness(memory, &insns);
            let mut pages = Vec::new();
            for base in super::code_pages(&insns) {
                if !pages.iter().any(|&(page, _)| page == base) {
                    pages.push((base, memory.page_version(base).unwrap()));
                }
            }
            let counter = self.free_counters.pop().unwrap_or(self.counters.len());
            if counter == self.counters.len() {
                self.counters.push(0);
            }
            self.counters[counter] = 0;
            self.warm.serial += 1;
            let ticket = self.warm.serial;
            self.warm.drafts.insert(
                rip,
                Draft {
                    ticket,
                    counter,
                    kernel,
                    pages,
                    done: None,
                },
            );
            units.push((rip, ticket, counter, insns, exit_live));
            if units.len() == BATCH {
                self.send(window, features, std::mem::take(&mut units));
            }
        }
        if !units.is_empty() {
            self.send(window, features, units);
        }
        more
    }

    fn send(&mut self, window: Option<Window>, features: HostFeatures, units: Vec<Unplaced>) {
        if self.warm.worker.is_none() {
            self.warm.worker = Worker::new().ok();
        }
        let job = Job {
            window,
            features,
            units,
        };
        self.warm.sent += job.units.len();
        let jobs = self.warm.worker.as_ref().and_then(|w| w.jobs.as_ref());
        if jobs.is_none_or(|jobs| jobs.send(job).is_err()) {
            self.stop_warming();
        }
    }
}

#[cfg(test)]
mod tests;
