//! Only immutable translation inputs cross the queue. The owner publishes
//! code and recovery sites together, after checking the entry's ticket.
use super::{kernels::Kernel, lower::Window, offload::OffloadPlan, ssa, tier1};
use crate::native::compile::workers;
use crate::policy::amd64::MAX_JOBS;
use crate::translate::front::amd64::Instruction;
use adv_cpu_core::HostFeatures;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

pub(super) struct Job {
    pub rip: u64,
    pub identity: (u64, u64),
    pub insns: Vec<Instruction>,
    pub extended: bool,
    pub path: bool,
    pub window: Option<Window>,
    pub features: HostFeatures,
    pub counter: usize,
    pub guards: tier1::GuardPolicy,
    pub exit_live: Vec<(u64, u32)>,
    /// RBP less RSP at the entry, where RBP may address the same frame.
    pub pointer: u64,
}

pub(super) struct Compiled {
    pub rip: u64,
    pub identity: (u64, u64),
    pub ticket: u64,
    pub unit: tier1::Unit,
    pub runs: Option<Box<[(u64, usize)]>>,
    pub count: u64,
    pub kernel: Option<Kernel>,
    pub plan: Option<OffloadPlan>,
    pub ssa: Option<ssa::Compiled>,
}

pub(super) struct Compiler64 {
    jobs: Option<SyncSender<(u64, Job)>>,
    results: workers::Results<Compiled>,
    workers: Vec<JoinHandle<()>>,
    closing: Arc<AtomicBool>,
    serial: u64,
    pub outstanding: usize,
}

impl Compiler64 {
    pub fn new() -> std::io::Result<Self> {
        let (jobs, requests) = sync_channel::<(u64, Job)>(MAX_JOBS);
        let requests = Arc::new(Mutex::new(requests));
        let (send, results) = workers::channel();
        let mut pool = Self {
            jobs: Some(jobs),
            results,
            workers: Vec::new(),
            closing: Arc::default(),
            serial: 0,
            outstanding: 0,
        };
        let count = workers::worker_count(2);
        for _ in 0..count {
            let requests = requests.clone();
            let stop = pool.closing.clone();
            let send = send.clone();
            let worker = thread::Builder::new()
                .name("amd64-compile".into())
                .spawn(move || {
                    adv_sync::background::compilation_priority();
                    loop {
                        // Only consumers share this lock. Release it before translation.
                        let request = requests.lock().unwrap().recv();
                        let Ok((ticket, job)) = request else { break };
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let plan = if job.path {
                            None
                        } else {
                            OffloadPlan::classify(&job.insns)
                        };
                        let mut window = job.window;
                        if let Some(view) = &mut window
                            && plan.is_some()
                        {
                            // Split workers have no fault recovery. A stream entering
                            // sparse pages needs its own check before the first access.
                            view.guard_end = view.width;
                        }
                        let unit = tier1::compile(
                            &job.insns,
                            window,
                            job.features,
                            !job.path,
                            job.counter,
                            job.guards,
                            &job.exit_live,
                        );
                        let ssa = if job.path {
                            None
                        } else {
                            ssa::Compiled::new(&job.insns, job.pointer, job.features, job.window)
                        };
                        let runs = job.path.then(|| {
                            crate::translate::front::amd64::paths(&job.insns)
                                .map(|part| (part[0].ip(), part.len()))
                                .collect()
                        });
                        let result = Compiled {
                            runs,
                            rip: job.rip,
                            identity: job.identity,
                            ticket,
                            unit,
                            count: job.insns.len() as u64,
                            kernel: if job.extended {
                                Kernel::detect(&job.insns)
                            } else {
                                None
                            },
                            plan,
                            ssa,
                        };
                        if send.send(result).is_err() {
                            break;
                        }
                    }
                })?;
            pool.workers.push(worker);
        }
        Ok(pool)
    }

    pub fn submit(&mut self, job: impl FnOnce() -> Job) -> Option<u64> {
        // Bound queued, in-flight and completed work together.
        if self.outstanding == MAX_JOBS {
            return None;
        }
        self.serial += 1;
        self.jobs.as_ref()?.try_send((self.serial, job())).ok()?;
        self.outstanding += 1;
        Some(self.serial)
    }

    pub fn poll(&mut self) -> Option<Compiled> {
        if self.outstanding == 0 {
            return None;
        }
        let result = self.results.next(false)?;
        self.outstanding -= 1;
        Some(result)
    }
}

impl Drop for Compiler64 {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.jobs.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}
