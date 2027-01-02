use super::*;
use std::cell::Cell;
use std::marker::PhantomData;

pub(crate) struct Queue {
    device: crate::Device,
    raw: Object<dyn MTLCommandQueue>,
    event: Object<dyn MTLSharedEvent>,
    completions: Arc<Completions>,
    next: u64,
    bindings: Option<Box<encode::Bindings>>,
    vertex_bindings: Option<Box<encode::Bindings>>,
    visibility_pool: VecDeque<(u64, Object<dyn MTLBuffer>)>,
    // The public queue has one submitting owner.
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: Queue has one owning thread at a time and MTLBuffer is thread-safe to move.
unsafe impl Send for Queue {}

impl Device {
    pub(crate) fn open(options: &DeviceOptions) -> Result<(crate::Device, crate::Queue)> {
        let raw = MTLCreateSystemDefaultDevice()
            .ok_or_else(|| Error::Unavailable("no system Metal device".into()))?;
        // The floor is A12 on iOS and M1 on macOS. On Apple silicon a
        // Mac2-only device is the paravirtual GPU of a macOS guest (CI
        // runners); the caps treat it as a Mac2 GPU. Intel Macs stay out.
        let supported = if cfg!(target_os = "ios") {
            raw.supportsFamily(MTLGPUFamily::Apple5)
        } else {
            raw.supportsFamily(MTLGPUFamily::Apple7)
                || (cfg!(target_arch = "aarch64") && raw.supportsFamily(MTLGPUFamily::Mac2))
        };
        if !supported {
            return Err(Error::Unavailable(
                "Metal GPU family below the platform baseline".into(),
            ));
        }
        let caps = caps::query(&raw);
        let queue = raw.newCommandQueue().ok_or(Error::OutOfMemory(None))?;
        queue.setLabel(Some(&NSString::from_str(options.label)));
        let event = raw.newSharedEvent().ok_or(Error::OutOfMemory(None))?;
        let default_depth = raw
            .newDepthStencilStateWithDescriptor(&MTLDepthStencilDescriptor::new())
            .ok_or(Error::OutOfMemory(None))?;
        let device = crate::Device {
            inner: Device(Arc::new(DeviceState {
                #[cfg(feature = "counters")]
                creations: Default::default(),
                raw,
                caps,
                event: event.clone(),
                lost: Arc::new(OnceLock::new()),
                samplers: Mutex::new(HashMap::new()),
                rings: Mutex::new(Vec::new()),
                clears: Mutex::new(HashMap::new()),
                default_depth,
                pipelines: Mutex::new(pipeline::Pipelines::default()),
                resolve_pool: Mutex::new(encode::ResolveScratchPool::default()),
                occlusion_queries: AtomicBool::new(false),
            })),
        };
        let queue = crate::Queue {
            inner: Queue {
                device: device.clone(),
                raw: queue,
                completions: Arc::new(Completions {
                    event: event.clone(),
                    waiting: Mutex::default(),
                    main: Mutex::default(),
                }),
                event,
                next: 1,
                bindings: None,
                vertex_bindings: None,
                visibility_pool: VecDeque::new(),
                _not_sync: PhantomData,
            },
        };
        Ok((device, queue))
    }
}

impl Queue {
    pub(crate) fn device(&self) -> &crate::Device {
        &self.device
    }
    pub(crate) fn encoder(&mut self, label: &'static str) -> crate::Encoder {
        // commandBuffer retains every referenced Metal resource until completion.
        let command = self
            .raw
            .commandBuffer()
            .expect("Metal command buffer allocation");
        set_label(label, |ns| command.setLabel(Some(ns)));
        let bindings = self.bindings.take().unwrap_or_else(encode::Bindings::new);
        let vertex_bindings = self.vertex_bindings.take();
        let visibility = if self
            .device
            .inner
            .0
            .occlusion_queries
            .load(Ordering::Acquire)
            && self
                .visibility_pool
                .front()
                .is_some_and(|(token, _)| *token <= self.event.signaledValue())
        {
            self.visibility_pool.pop_front().map(|(_, buf)| buf)
        } else {
            None
        };
        crate::Encoder {
            inner: Encoder::new(
                self.device.inner.clone(),
                command,
                bindings,
                vertex_bindings,
                visibility,
            ),
        }
    }
    pub(crate) fn submit(&mut self, mut encoder: crate::Encoder) -> Result<Token> {
        self.device.inner.check()?;
        if let Some(error) = encoder.inner.error.take() {
            return Err(error);
        }
        encoder.inner.finish_blit();
        let command = encoder.inner.command.clone();
        let spans = std::mem::take(&mut encoder.inner.spans);
        let resolves = std::mem::take(&mut encoder.inner.resolves);
        let resolve_scratch = std::mem::take(&mut encoder.inner.resolve_scratch);
        if let Some(bindings) = encoder.inner.bindings.take() {
            self.bindings = Some(bindings);
        }
        if let Some(vertex_bindings) = encoder.inner.vertex_bindings.take() {
            self.vertex_bindings = Some(vertex_bindings);
        }
        let visibility = encoder.inner.visibility.take();
        let token = Token(self.next);
        self.next += 1;
        if !resolve_scratch.is_empty() {
            let mut pool = self.device.inner.0.resolve_pool.lock().unwrap();
            for (key, scratch) in resolve_scratch {
                pool.release(key, scratch, token.0);
            }
        }
        if let Some(visibility) = visibility {
            self.visibility_pool.push_back((token.0, visibility));
        }
        ring::Span::submit_batch(spans, token.0);
        self.rings(|ring| ring.submitted(token.0));
        // Timestamp resolves go to a buffer queued right behind this one and
        // encoded once it completes (see `encode::Resolve`); that buffer
        // signals the token, so completion still implies the results.
        let follow = (!resolves.is_empty()).then(|| {
            command.enqueue();
            let follow = self
                .raw
                .commandBuffer()
                .expect("Metal command buffer allocation");
            follow.enqueue();
            follow
        });
        let pending = Mutex::new(follow.clone().map(|follow| (follow, resolves)));
        let lost = self.device.inner.0.lost.clone();
        let event = self.event.clone();
        let completions = self.completions.clone();
        let block = block2::RcBlock::new(
            move |command: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                let error = unsafe { command.as_ref() }.error();
                if let Some(error) = &error {
                    // Faulted work cannot signal its encoded event. Publish the loss
                    // before waking shared-event waiters so they return DeviceLost.
                    if matches!(error.code(), 1..=4 | 11) {
                        let _ = lost.set(format!("Metal command failed: {error}"));
                    }
                    event.setSignaledValue(event.signaledValue().max(token.0));
                }
                completions.run();
                let Some((follow, resolves)) = pending.lock().unwrap().take() else {
                    return;
                };
                if error.is_none() {
                    resolve(&follow, &resolves);
                }
                follow.encodeSignalEvent_value(ProtocolObject::from_ref(&*event), token.0);
                let completions = completions.clone();
                let block = block2::RcBlock::new(
                    move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| completions.run(),
                );
                unsafe { follow.addCompletedHandler(block2::RcBlock::as_ptr(&block)) };
                follow.commit();
            },
        );
        unsafe {
            command.addCompletedHandler(block2::RcBlock::as_ptr(&block));
            if follow.is_none() {
                command.encodeSignalEvent_value(ProtocolObject::from_ref(&*self.event), token.0);
            }
        }
        command.commit();
        Ok(token)
    }
    fn rings(&self, mut f: impl FnMut(&mut ring::State)) {
        self.device.inner.0.rings.lock().unwrap().retain(|weak| {
            if let Some(ring) = weak.upgrade() {
                f(&mut ring.lock().unwrap());
                true
            } else {
                false
            }
        });
    }
    pub(crate) fn poll(&mut self) -> Result<Token> {
        let completed = self.event.signaledValue();
        self.rings(|ring| ring.retire(completed));
        self.device.inner.check()?;
        Ok(Token(completed))
    }
    pub(crate) fn trim(&mut self) -> Result<Token> {
        let token = self.poll()?;
        self.device
            .inner
            .0
            .resolve_pool
            .lock()
            .unwrap()
            .trim(token.0);
        Ok(token)
    }
    pub(crate) fn wait_idle(&mut self) -> Result<()> {
        if self.next > 1 {
            let last = Token(self.next - 1);
            let _ = self.wait(last, Duration::MAX)?;
        }
        let _ = self.trim()?;
        Ok(())
    }
    pub(crate) fn wait(&mut self, token: Token, timeout: Duration) -> Result<bool> {
        self.device.inner.check()?;
        if self.event.signaledValue() < token.0 {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            self.on_complete(
                token,
                Box::new(move || {
                    let _ = sender.send(());
                }),
            );
            let _ = receiver.recv_timeout(timeout);
        }
        Ok(self.poll()? >= token)
    }
    pub(crate) fn on_complete(&mut self, token: Token, callback: Callback) {
        self.completions.add(token, callback);
    }
    pub(crate) fn main_notifier(&self) -> MainNotifier {
        MainNotifier(self.completions.clone())
    }
    /// Metal tracks hazards and Core Animation needs no queue transfer, so a
    /// hand-off is a plain submit and there is no acquire fence.
    pub(crate) fn submit_present(
        &mut self,
        encoder: crate::Encoder,
        _buffers: &[(&super::Image, &super::PresentBuffer)],
    ) -> Result<(Token, Option<super::Fence>)> {
        Ok((self.submit(encoder)?, None))
    }
    pub(crate) fn wait_next(&mut self, fence: super::Fence) -> Result<()> {
        match fence {}
    }
}

fn resolve(follow: &ProtocolObject<dyn MTLCommandBuffer>, resolves: &[encode::Resolve]) {
    let blit = follow.blitCommandEncoder().expect("Metal blit encoder");
    for r in resolves {
        let QueryData::Timestamp { raw, .. } = &*r.set else {
            unreachable!("only timestamps resolve late");
        };
        unsafe {
            blit.resolveCounters_inRange_destinationBuffer_destinationOffset(
                raw,
                NSRange::new(r.range.start as usize, r.range.len()),
                &r.dst,
                r.offset,
            );
            // Passes without work wrote no samples: zero, an empty duration.
            for (i, _) in r.empty.iter().enumerate().filter(|(_, empty)| **empty) {
                blit.fillBuffer_range_value(&r.dst, NSRange::new(r.offset + i * 8, 8), 0);
            }
        }
    }
    blit.endEncoding();
}

#[derive(Clone)]
pub(crate) struct QuerySet(pub(super) Arc<QueryData>);
pub(super) enum QueryData {
    Timestamp {
        raw: Object<dyn MTLCounterSampleBuffer>,
        period: f64,
        /// Indices whose pass ended without work. Apple GPUs sample counters
        /// at stage boundaries only, so such a pass writes nothing; resolves
        /// report it as zero duration instead (see `RenderPassDesc::timestamps`).
        empty: Mutex<Vec<bool>>,
    },
    Occlusion(Object<dyn MTLBuffer>),
}
impl Device {
    pub(crate) fn create_query_set(
        &self,
        kind: QueryKind,
        count: u32,
    ) -> Result<crate::queue::QuerySet> {
        self.check()?;
        let data = match kind {
            QueryKind::PipelineStatistics => {
                return Err(Error::Unavailable("pipeline statistics queries".into()));
            }
            QueryKind::Occlusion => {
                self.0.occlusion_queries.store(true, Ordering::Release);
                QueryData::Occlusion(
                    self.new_buffer(
                        count as usize * 8,
                        MTLResourceOptions::StorageModePrivate
                            | MTLResourceOptions::HazardTrackingModeTracked,
                    )
                    .ok_or(Error::OutOfMemory(None))?,
                )
            }
            QueryKind::Timestamp => {
                if !self.caps().features.contains(Features::TIMESTAMPS) {
                    return Err(Error::Invalid(
                        "stage-boundary timestamps unavailable".into(),
                    ));
                }
                let d = MTLCounterSampleBufferDescriptor::new();
                d.setCounterSet(caps::timestamp_counter(&self.0.raw).as_deref());
                d.setStorageMode(MTLStorageMode::Private);
                unsafe {
                    d.setSampleCount(count as usize);
                }
                let raw = self
                    .0
                    .raw
                    .newCounterSampleBufferWithDescriptor_error(&d)
                    .map_err(|e| Error::Invalid(e.to_string()))?;
                let period = if self.0.raw.supportsFamily(MTLGPUFamily::Apple5) {
                    1.0
                } else {
                    // Immediate-mode GPUs have a separate timestamp clock. CPU
                    // samples are nanoseconds, as specified by sampleTimestamps.
                    let (mut cpu0, mut gpu0, mut cpu1, mut gpu1) = (0, 0, 0, 0);
                    unsafe {
                        self.0.raw.sampleTimestamps_gpuTimestamp(
                            NonNull::from(&mut cpu0),
                            NonNull::from(&mut gpu0),
                        );
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    unsafe {
                        self.0.raw.sampleTimestamps_gpuTimestamp(
                            NonNull::from(&mut cpu1),
                            NonNull::from(&mut gpu1),
                        );
                    }
                    (cpu1 - cpu0) as f64 / (gpu1 - gpu0) as f64
                };
                QueryData::Timestamp {
                    raw,
                    period,
                    empty: Mutex::new(vec![false; count as usize]),
                }
            }
        };
        Ok(crate::queue::QuerySet {
            inner: QuerySet(Arc::new(data)),
        })
    }
}
impl QueryData {
    /// Record whether the pass that owns timestamps `first` and `first + 1`
    /// ended without work.
    pub(super) fn mark(&self, first: u32, empty: bool) {
        if let Self::Timestamp { empty: flags, .. } = self {
            let mut flags = flags.lock().unwrap();
            flags[first as usize] = empty;
            flags[first as usize + 1] = empty;
        }
    }
}
impl QuerySet {
    pub(crate) fn period(&self) -> f64 {
        match &*self.0 {
            QueryData::Timestamp { period, .. } => *period,
            QueryData::Occlusion(_) => 1.0,
        }
    }
}

// Query allocation handles are immutable; the queue alone encodes their writes.
unsafe impl Send for QueryData {}
unsafe impl Sync for QueryData {}

type Callback = Box<dyn FnOnce() + Send>;

/// Callbacks waiting for the shared event to reach their token. Each command
/// buffer's completion handler runs the ones it retired. Metal's own
/// `notifyListener:atValue:block:` crashes on macOS 13.5.
struct Completions {
    event: Object<dyn MTLSharedEvent>,
    waiting: Mutex<Vec<(u64, Callback)>>,
    /// Callbacks for the main dispatch queue, in registration order.
    main: Mutex<VecDeque<(u64, Callback)>>,
}
// SAFETY: MTLSharedEvent is a thread-safe Metal object.
unsafe impl Send for Completions {}
unsafe impl Sync for Completions {}
impl Completions {
    fn add(&self, token: Token, callback: Callback) {
        let mut waiting = self.waiting.lock().unwrap();
        // The event is signaled before `run` takes the lock, so a token still
        // pending here has its `run` ahead of it.
        if self.event.signaledValue() < token.0 {
            waiting.push((token.0, callback));
        } else {
            drop(waiting);
            callback();
        }
    }
    fn run(&self) {
        self.run_main();
        let ready: Vec<_> = {
            let mut waiting = self.waiting.lock().unwrap();
            let completed = self.event.signaledValue();
            waiting
                .extract_if(.., |(token, _)| *token <= completed)
                .collect()
        };
        for (_, callback) in ready {
            callback();
        }
    }
    /// Hands retired callbacks to the main queue. The lock covers the hand-off
    /// and a later callback never passes an earlier one, so layer commits stay
    /// in order.
    fn run_main(&self) {
        let mut main = self.main.lock().unwrap();
        let completed = self.event.signaledValue();
        while let Some((_, callback)) = main.pop_front_if(|(token, _)| *token <= completed) {
            dispatch2::DispatchQueue::main().exec_async(callback);
        }
    }
}

/// Completion callbacks delivered on the main dispatch queue in the order
/// they were registered.
pub(crate) struct MainNotifier(Arc<Completions>);
impl MainNotifier {
    pub(crate) fn on_complete(&self, token: Token, callback: Callback) {
        self.0.main.lock().unwrap().push_back((token.0, callback));
        self.0.run_main();
    }
}
