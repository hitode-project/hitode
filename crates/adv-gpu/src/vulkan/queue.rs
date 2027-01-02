use super::*;
use std::sync::mpsc;
use std::time::Duration;

pub(crate) struct Queue {
    device: crate::Device,
    _owner: std::marker::PhantomData<std::cell::Cell<()>>,
    pub(super) shared: Arc<Shared>,
    bindings: Option<binding::Bindings>,
    staged: Option<crate::Encoder>,
    sender: Option<mpsc::Sender<Message>>,
    waiter: Option<std::thread::JoinHandle<()>>,
}
pub(super) struct Shared {
    pub(super) context: Arc<Context>,
    handle: vk::Queue,
    pub(super) state: Mutex<State>,
    pub(super) descriptors: Mutex<Vec<binding::DescriptorArena>>,
    pub(super) storage_window: Mutex<Option<crate::Buffer>>,
    pub(super) texels: OnceLock<Option<Arc<texels::Texels>>>,
}
pub(super) struct State {
    next: u64,
    completed: u64,
    pending: VecDeque<Submission>,
    callbacks: Vec<(u64, Callback)>,
    pub(super) pools: Vec<encode::Commands>,
    fences: Vec<vk::Fence>,
    /// Fences currently blocked on by `wait_oldest` or `Queue::wait`. Fences
    /// are externally synchronized, so retiring a waited fence defers reset
    /// until its last waiter returns.
    waiting: Vec<WaitingFence>,
    #[cfg(target_os = "android")]
    sync: present::Semaphores,
}
struct WaitingFence {
    fence: vk::Fence,
    waiters: u32,
    retired: bool,
}
impl State {
    fn begin_fence_wait(&mut self, fence: vk::Fence) {
        if fence == vk::Fence::null() {
            return;
        }
        if let Some(entry) = self.waiting.iter_mut().find(|w| w.fence == fence) {
            entry.waiters += 1;
        } else {
            self.waiting.push(WaitingFence {
                fence,
                waiters: 1,
                retired: false,
            });
        }
    }
    /// Marks `fence` retired if any waiter holds it; returns `true` when the
    /// caller must leave reset/recycling to the last waiter.
    fn defer_fence_retire(&mut self, fence: vk::Fence) -> bool {
        if let Some(entry) = self.waiting.iter_mut().find(|w| w.fence == fence) {
            entry.retired = true;
            true
        } else {
            false
        }
    }
    /// Finishes one wait on `fence`; returns `true` when this was the last
    /// waiter and `fence` was already retired while waited on.
    fn end_fence_wait(&mut self, fence: vk::Fence) -> bool {
        if fence == vk::Fence::null() {
            return false;
        }
        let i = self
            .waiting
            .iter()
            .position(|w| w.fence == fence)
            .expect("balanced fence wait");
        self.waiting[i].waiters -= 1;
        if self.waiting[i].waiters == 0 {
            self.waiting.swap_remove(i).retired
        } else {
            false
        }
    }
}
struct Submission {
    token: u64,
    fence: vk::Fence,
    commands: encode::Commands,
    _resources: encode::Resources,
}
enum Message {
    Wake,
    Stop,
}
type Callback = Box<dyn FnOnce() + Send>;
impl Queue {
    pub(super) fn new(device: crate::Device) -> Result<Self> {
        let context = device.inner.0.clone();
        let shared = Arc::new(Shared {
            handle: unsafe { context.device.get_device_queue(context.family, 0) },
            context,
            descriptors: Mutex::new(Vec::new()),
            storage_window: Mutex::new(None),
            texels: OnceLock::new(),
            state: Mutex::new(State {
                next: 1,
                completed: 0,
                pending: VecDeque::new(),
                callbacks: Vec::new(),
                pools: Vec::new(),
                fences: Vec::new(),
                waiting: Vec::new(),
                #[cfg(target_os = "android")]
                sync: present::Semaphores::default(),
            }),
        });
        let _ = shared.context.queue.set(Arc::downgrade(&shared));
        let (sender, receiver) = mpsc::channel();
        let backend = shared.clone();
        let waiter = std::thread::Builder::new()
            .name("adv-gpu waiter".into())
            .spawn(move || {
                // Sleeps on the GPU, never on a timer: blocked on the oldest
                // pending submission, or on messages when none is pending.
                // Wait before the first poll so startup never races an idle
                // queue's budgeted reap count.
                let mut ready = Vec::new();
                'waiter: loop {
                    if !backend.wait_oldest() && !matches!(receiver.recv(), Ok(Message::Wake)) {
                        break;
                    }
                    if !backend.dispatch_callbacks(&mut ready) {
                        return;
                    }
                    loop {
                        match receiver.try_recv() {
                            Ok(Message::Wake) => {}
                            Ok(Message::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                                break 'waiter;
                            }
                            Err(mpsc::TryRecvError::Empty) => break,
                        }
                    }
                }
                if backend
                    .context
                    .result("device wait idle", unsafe {
                        backend.context.device.device_wait_idle()
                    })
                    .is_ok()
                {
                    backend.dispatch_callbacks(&mut ready);
                }
                backend.cancel_callbacks();
            })
            .map_err(|e| Error::Unavailable(format!("GPU waiter thread: {e}")))?;
        Ok(Self {
            _owner: std::marker::PhantomData,
            device,
            shared,
            bindings: None,
            staged: None,
            sender: Some(sender),
            waiter: Some(waiter),
        })
    }
    pub(crate) fn device(&self) -> &crate::Device {
        &self.device
    }
    pub(crate) fn stage_encoder(&mut self, encoder: crate::Encoder) {
        debug_assert!(self.staged.is_none(), "staged encoder already present");
        self.staged = Some(encoder);
    }
    pub(crate) fn take_staged_encoder(&mut self) -> Option<crate::Encoder> {
        self.staged.take()
    }
    pub(crate) fn encoder(&mut self, _label: &'static str) -> crate::Encoder {
        let bindings = self.bindings.take().unwrap_or_default();
        crate::Encoder {
            inner: Encoder::new(self.shared.clone(), bindings),
        }
    }
    pub(crate) fn submit(&mut self, encoder: crate::Encoder) -> Result<Token> {
        Ok(self.submit_present(encoder, &[])?.0)
    }
    /// Releases each buffer to the compositor and exports the same batch's
    /// binary semaphore once; the shared pool duplicates its fd per image.
    pub(crate) fn submit_present(
        &mut self,
        mut encoder: crate::Encoder,
        buffers: &[(&super::Image, &super::PresentBuffer)],
    ) -> Result<(Token, Option<super::Fence>)> {
        let context = &self.shared.context;
        context.check()?;
        if let Some(error) = encoder.inner.error.take() {
            return Err(error);
        }
        encoder.inner.submit_barrier();
        #[cfg(target_os = "android")]
        {
            for (image, _) in buffers {
                encoder.inner.release(&image.core);
            }
            encoder.inner.release_borrowed();
        }
        #[cfg(not(target_os = "android"))]
        let _ = buffers;
        context.result("end command buffer", unsafe {
            context.device.end_command_buffer(encoder.inner.command)
        })?;
        let mut state = self.shared.state.lock().unwrap();
        let token = state.next;
        let timeline = context.timeline_semaphore;
        let fence = if timeline == vk::Semaphore::null() {
            match state.fences.pop() {
                Some(f) => f,
                None => context.result("fence", unsafe {
                    context
                        .device
                        .create_fence(&vk::FenceCreateInfo::default(), None)
                })?,
            }
        } else {
            vk::Fence::null()
        };
        #[cfg(target_os = "android")]
        let signal = if buffers.is_empty() {
            vk::Semaphore::null()
        } else {
            match context.result("signal semaphore", state.sync.semaphore(context)) {
                Ok(semaphore) => semaphore,
                Err(error) => {
                    if fence != vk::Fence::null() {
                        state.fences.push(fence);
                    }
                    return Err(error);
                }
            }
        };
        let mut commands = std::mem::take(&mut encoder.inner.commands);
        commands.push(encoder.inner.command);
        let mut semaphores = arrayvec::ArrayVec::<_, 2>::new();
        let mut values = arrayvec::ArrayVec::<_, 2>::new();
        if timeline != vk::Semaphore::null() {
            semaphores.push(timeline);
            values.push(token);
        }
        #[cfg(target_os = "android")]
        if signal != vk::Semaphore::null() {
            semaphores.push(signal);
            values.push(0);
        }
        let mut timeline_info =
            vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
        let mut submit = vk::SubmitInfo::default()
            .command_buffers(&commands)
            .signal_semaphores(&semaphores);
        if timeline != vk::Semaphore::null() {
            submit = submit.push_next(&mut timeline_info);
        }
        #[cfg(target_os = "android")]
        {
            submit = submit
                .wait_semaphores(&state.sync.waits)
                .wait_dst_stage_mask(&state.sync.stages);
        }
        if let Err(error) = context.result("queue submit", unsafe {
            context
                .device
                .queue_submit(self.shared.handle, &[submit], fence)
        }) {
            if fence != vk::Fence::null() {
                state.fences.push(fence);
            }
            #[cfg(target_os = "android")]
            if signal != vk::Semaphore::null() {
                state.sync.free.push(signal);
            }
            commands.pop();
            encoder.inner.commands = commands;
            return Err(error);
        }
        ring::Span::submit_batch(&mut encoder.inner.resources.spans, token);
        context.rings.lock().unwrap().retain(|weak| {
            if let Some(ring) = weak.upgrade() {
                ring.submit_unused(token);
                true
            } else {
                false
            }
        });
        if let Some(bindings) = encoder.inner.bindings.take() {
            self.bindings = Some(bindings);
        }
        let resources = std::mem::take(&mut encoder.inner.resources);
        state.pending.push_back(Submission {
            token,
            fence,
            commands: encoder.inner.pool.take().unwrap(),
            _resources: resources,
        });
        state.next += 1;
        context.next.store(state.next, Ordering::Release);
        context.open.fetch_sub(1, Ordering::Release);
        encoder.inner.submitted = true;
        let _ = self.sender.as_ref().unwrap().send(Message::Wake);
        #[cfg(target_os = "android")]
        let acquire = {
            state.sync.submitted(token);
            if signal != vk::Semaphore::null() {
                state.sync.export(context, signal, token)?
            } else {
                None
            }
        };
        #[cfg(not(target_os = "android"))]
        let acquire = None;
        Ok((Token(token), acquire))
    }
    pub(crate) fn poll(&mut self) -> Result<Token> {
        self.shared.poll()
    }
    pub(crate) fn trim(&mut self) -> Result<Token> {
        self.shared.poll_with_budget(None)
    }
    pub(crate) fn wait_idle(&mut self) -> Result<()> {
        self.shared.wait_idle()
    }
    pub(crate) fn wait(&mut self, token: Token, timeout: Duration) -> Result<bool> {
        self.shared.context.check()?;
        let mut state = self.shared.state.lock().unwrap();
        if token.0 <= state.completed {
            drop(state);
            self.shared.poll_with_budget(None)?;
            return Ok(true);
        }
        if token.0 >= state.next {
            return Err(Error::Invalid("unknown submission token".into()));
        }
        let timeout = timeout.as_nanos().min(u64::MAX as u128) as u64;
        let context = &self.shared.context;
        let timeline = context.timeline_semaphore;
        let result = if timeline != vk::Semaphore::null() {
            drop(state);
            let semaphores = [timeline];
            let values = [token.0];
            let info = vk::SemaphoreWaitInfo::default()
                .semaphores(&semaphores)
                .values(&values);
            unsafe {
                if context.api >= vk::API_VERSION_1_2 {
                    context.device.wait_semaphores(&info, timeout)
                } else {
                    context.timeline.wait_semaphores(&info, timeout)
                }
            }
        } else {
            let Some(fence) = state
                .pending
                .iter()
                .find(|s| s.token == token.0)
                .map(|s| s.fence)
            else {
                drop(state);
                self.shared.poll_with_budget(None)?;
                return Ok(true);
            };
            state.begin_fence_wait(fence);
            drop(state);
            let result = unsafe { context.device.wait_for_fences(&[fence], true, timeout) };
            let mut state = self.shared.state.lock().unwrap();
            if state.end_fence_wait(fence) {
                let _ = unsafe { context.device.reset_fences(&[fence]) };
                state.fences.push(fence);
            }
            drop(state);
            result
        };
        if result == Err(vk::Result::TIMEOUT) {
            return Ok(false);
        }
        context.result("wait for submission", result)?;
        self.shared.poll_with_budget(None)?;
        Ok(true)
    }
    pub(crate) fn on_complete(&mut self, token: Token, callback: Callback) {
        let mut state = self.shared.state.lock().unwrap();
        if self.shared.context.check().is_err() {
            return;
        }
        if token.0 <= state.completed {
            // The waiter may already be asleep on a later submission.
            drop(state);
            callback();
        } else {
            state.callbacks.push((token.0, callback));
            drop(state);
            let _ = self.sender.as_ref().unwrap().send(Message::Wake);
        }
    }
    /// Makes the next submission wait on a compositor release fence.
    pub(crate) fn wait_next(&mut self, fence: super::Fence) -> Result<()> {
        #[cfg(target_os = "android")]
        return self
            .shared
            .state
            .lock()
            .unwrap()
            .sync
            .wait_next(&self.shared.context, fence);
        #[cfg(not(target_os = "android"))]
        match fence {}
    }
}
impl Shared {
    fn dispatch_callbacks(&self, ready: &mut Vec<Callback>) -> bool {
        if matches!(self.poll(), Err(Error::DeviceLost(_))) {
            self.cancel_callbacks();
            return false;
        }
        {
            let mut state = self.state.lock().unwrap();
            let completed = state.completed;
            ready.extend(
                state
                    .callbacks
                    .extract_if(.., |(token, _)| *token <= completed)
                    .map(|(_, callback)| callback),
            );
        }
        for callback in ready.drain(..) {
            callback();
        }
        true
    }
    fn cancel_callbacks(&self) {
        // Dropping a readback callback publishes failure without touching its
        // mapping. Never run a success callback for unfinished GPU work.
        let callbacks = std::mem::take(&mut self.state.lock().unwrap().callbacks);
        drop(callbacks);
    }
    /// Wait for the oldest submission, unless a callback became ready since
    /// the last drain. False means there is no GPU work to wait for.
    fn wait_oldest(&self) -> bool {
        let (token, fence) = {
            let mut state = self.state.lock().unwrap();
            if self.context.lost.load(Ordering::Relaxed)
                || state
                    .callbacks
                    .iter()
                    .any(|(token, _)| *token <= state.completed)
            {
                return true;
            }
            let Some(oldest) = state.pending.front() else {
                return false;
            };
            let oldest = (oldest.token, oldest.fence);
            state.begin_fence_wait(oldest.1);
            oldest
        };
        let timeline = self.context.timeline_semaphore;
        let result = unsafe {
            if timeline != vk::Semaphore::null() {
                let semaphores = [timeline];
                let values = [token];
                let info = vk::SemaphoreWaitInfo::default()
                    .semaphores(&semaphores)
                    .values(&values);
                if self.context.api >= vk::API_VERSION_1_2 {
                    self.context.device.wait_semaphores(&info, u64::MAX)
                } else {
                    self.context.timeline.wait_semaphores(&info, u64::MAX)
                }
            } else {
                self.context
                    .device
                    .wait_for_fences(&[fence], true, u64::MAX)
            }
        };
        let _ = self.context.result("wait for submission", result);
        let mut state = self.state.lock().unwrap();
        if state.end_fence_wait(fence) {
            let _ = unsafe { self.context.device.reset_fences(&[fence]) };
            state.fences.push(fence);
        }
        true
    }
    pub(super) fn query_completed_fences(&self) -> Result<u64> {
        self.context.check()?;
        let state = self.state.lock().unwrap();
        let mut completed = state.completed;
        for submission in &state.pending {
            if self.context.result("fence status", unsafe {
                self.context.device.get_fence_status(submission.fence)
            })? {
                completed = submission.token;
            } else {
                break;
            }
        }
        self.context
            .completed
            .fetch_max(completed, Ordering::Release);
        Ok(completed)
    }
    fn poll(&self) -> Result<Token> {
        self.poll_with_budget(Some(REAP_BUDGET_PER_POLL))
    }

    fn wait_idle(&self) -> Result<()> {
        self.context.check()?;
        self.context.result("device wait idle", unsafe {
            self.context.device.device_wait_idle()
        })?;
        let _ = self.poll_with_budget(None)?;
        self.context.reap(u64::MAX);
        Ok(())
    }

    pub(super) fn poll_with_budget(&self, budget: Option<usize>) -> Result<Token> {
        self.context.check()?;
        let _reaping = self.context.reaping.lock().unwrap();
        let mut retired_resources = Vec::new();
        let completed = {
            let mut state = self.state.lock().unwrap();
            let completed = if let Some(completed) = self.context.poll_timeline()? {
                completed
            } else {
                let mut completed = state.completed;
                for submission in &state.pending {
                    if self.context.result("fence status", unsafe {
                        self.context.device.get_fence_status(submission.fence)
                    })? {
                        completed = submission.token;
                    } else {
                        break;
                    }
                }
                completed
            };
            let completed = state.completed.max(completed);
            state.completed = completed;
            self.context
                .completed
                .fetch_max(completed, Ordering::Release);
            while state.pending.front().is_some_and(|s| s.token <= completed) {
                let mut submission = state.pending.pop_front().unwrap();
                if let Some(arena) = submission._resources.descriptors.take() {
                    self.descriptors.lock().unwrap().push(arena);
                }
                let fence = submission.fence;
                if fence != vk::Fence::null() && !state.defer_fence_retire(fence) {
                    self.context.result("reset fences", unsafe {
                        self.context.device.reset_fences(&[fence])
                    })?;
                    state.fences.push(fence);
                }
                let mut commands = submission.commands;
                commands.reset(&self.context)?;
                state.pools.push(commands);
                retired_resources.push(submission._resources);
            }
            #[cfg(target_os = "android")]
            state.sync.retire(completed);
            completed
        };
        drop(retired_resources);
        self.context.rings.lock().unwrap().retain(|weak| {
            if let Some(ring) = weak.upgrade() {
                ring.retire(completed);
                true
            } else {
                false
            }
        });
        self.context.reap_locked(completed, budget);
        Ok(Token(completed))
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        let _ = self.sender.take().unwrap().send(Message::Stop);
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap();
        unsafe {
            let _ = self.context.device.device_wait_idle();
            for mut submission in state.pending.drain(..) {
                if let Some(mut arena) = submission._resources.descriptors.take() {
                    arena.destroy(&self.context);
                }
                if submission.fence != vk::Fence::null() {
                    self.context.device.destroy_fence(submission.fence, None);
                }
                submission.commands.destroy(&self.context);
            }
            for commands in state.pools.drain(..) {
                commands.destroy(&self.context);
            }
            for fence in state.fences.drain(..) {
                self.context.device.destroy_fence(fence, None);
            }
            #[cfg(target_os = "android")]
            state.sync.destroy(&self.context);
            for arena in self.descriptors.get_mut().unwrap() {
                arena.destroy(&self.context);
            }
        }
    }
}
