//! The command stream from the execution thread to the GPU owner thread.
//!
//! The execution thread appends [`Command`]s to a chunk and writes their data
//! (vertices, constants, immediate texels) straight into its upload ring.
//! Replayable uploads hold pooled staging buffers until GPU completion.
//! Full chunks go to the owner thread, which encodes while the execution thread keeps
//! recording, so a frame costs the longer of the two, not their sum. Chunks
//! and their command storage come back for reuse: after warm-up, recording
//! allocates nothing. One lock per chunk, never per command; the owner thread
//! is woken only when it waits for work.

use super::Image;
use adv_gpu::encode::IndexFormat;
use adv_gpu::{Buffer, Rect, RenderPipeline, Ring, Sampler, Span};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// Commands per chunk: big enough that a hand-off costs nothing per command,
/// small enough that the owner starts encoding early in a frame.
const CHUNK: usize = 128;
/// Ring bytes reserved at a time for a chunk's small data.
const SPAN: u64 = 256 << 10;

/// Bytes in one of the chunk's ring spans.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bytes {
    pub span: u16,
    pub offset: u32,
    pub len: u32,
}

pub(crate) enum Binding {
    Uniform(Bytes),
    /// Vertex streams and other shader-read data in the ring.
    Storage(Bytes),
    /// A persistent buffer: static guest vertex or index data.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "persistent buffers are exercised by executor tests"
        )
    )]
    Buffer(Buffer, std::ops::Range<u64>),
    Sampled(Image),
    Sampler(Sampler),
}

pub(crate) struct Draw {
    pub pipeline: RenderPipeline,
    /// `Chunk::bindings[range]`: every slot the pipeline reads, by
    /// [`super::pipelines::slot`].
    pub bindings: std::ops::Range<u32>,
    pub index: Option<(Binding, IndexFormat)>,
    pub vertices: std::ops::Range<u32>,
    pub instances: std::ops::Range<u32>,
    pub base_vertex: i32,
    /// x, y, width, height, min depth, max depth.
    pub viewport: [f32; 6],
    pub scissor: Rect,
    pub stencil_reference: u32,
    pub blend_constant: [f32; 4],
    /// Pixels the draw may change: scissor ∩ viewport ∩ the executor's clip.
    pub area: Rect,
    /// See [`super::pass::OpKind::Draw`].
    pub writes_color: bool,
    pub uses_depth: bool,
    pub writes_depth: bool,
    pub opaque: Option<Rect>,
}

pub(crate) enum UploadSource {
    Ring(Bytes),
    Staged(super::Staged),
}

/// Color attachments of a `Target`: one inline (every legacy pass), more on the heap, so
/// the multi-target case does not size every command.
pub(crate) type Colors = smallvec::SmallVec<[Image; 1]>;

struct WakeOnDrop(Option<adv_sync::WakeEvent>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        if let Some(wake) = &self.0 {
            wake.signal();
        }
    }
}

pub(crate) struct Completion {
    // Drop fields in order. A discarded command or callback must disconnect
    // its receiver before the host wakes to check it.
    send: std::sync::mpsc::Sender<()>,
    _wake: WakeOnDrop,
}

impl Completion {
    pub fn new(send: std::sync::mpsc::Sender<()>, wake: Option<adv_sync::WakeEvent>) -> Self {
        Self {
            send,
            _wake: WakeOnDrop(wake),
        }
    }

    pub fn finish(self) {
        let _ = self.send.send(());
    }
}

pub(crate) enum Command {
    /// Following clears and draws render to these attachments.
    Target {
        colors: Colors,
        depth: Option<super::Depth>,
    },
    Clear {
        area: Rect,
        color: Option<[f64; 4]>,
        depth: Option<f32>,
        stencil: Option<u32>,
    },
    /// `Chunk::draws[index]`.
    Draw(u32),
    DrawModern(Box<super::modern::Render>, adv_gpu::RenderPipeline),
    Dispatch(Box<super::modern::Compute>),
    Expand(Box<super::expand::Work>),
    Resolve {
        source: adv_gpu::ImageView,
        destination: adv_gpu::ImageView,
    },
    GenerateMips(adv_gpu::ImageView),
    UploadImage {
        image: adv_gpu::Image,
        mip: u32,
        layer: u32,
        staged: super::Staged,
        extent: adv_gpu::Extent,
    },
    ReadImage {
        image: adv_gpu::Image,
        mip: u32,
        layer: u32,
        buffer: Buffer,
        row_pitch: u32,
        extent: adv_gpu::Extent,
    },
    ModernTransfer(Box<super::modern::ModernTransfer>),
    Complete(Completion),
    Timestamp(super::modern::QuerySlot),
    ReadQuery {
        slot: super::modern::QuerySlot,
        destination: Buffer,
        offset: u64,
    },
    /// Rows of `pitch` bytes into `image`'s `mip` at `rect`, in the image's
    /// own format: converting formats is the GPU's job.
    Upload {
        source: UploadSource,
        pitch: u32,
        image: Image,
        mip: u32,
        rect: Rect,
    },
    CopyFront {
        swap: Arc<super::backing::Swap>,
        destination: adv_gpu::Image,
    },
    Copy {
        source: Image,
        rect: Rect,
        destination: Image,
        at: (u32, u32),
    },
    /// The executor's depth buffer is undefined from here
    /// (D3D9 `DISCARD_DEPTHSTENCIL`).
    DiscardDepth(super::Depth),
    /// Pack the requested rectangles into `into` in order and submit.
    /// `done` runs when the bytes are readable.
    Readback {
        image: Image,
        regions: Vec<Rect>,
        into: Buffer,
        done: Box<dyn FnOnce() + Send>,
    },
    /// Submit everything encoded so far (the producer needs ring space).
    Submit,
    /// End of a guest frame: submit and hand `image` to presentation.
    PresentSwap {
        image: Image,
        base_video: Option<(u32, u32)>,
        damage: crate::frame::Region,
        serial: u64,
        present_seq: u64,
        video: Arc<[crate::frame::VideoPlane]>,
        windows: Arc<[crate::frame::WindowLayer]>,
    },
    Present {
        base: crate::frame::Base,
        video: Arc<[crate::frame::VideoPlane]>,
        windows: Arc<[crate::frame::WindowLayer]>,
        serial: u64,
    },
}

/// Commands, the draws they index, the draws' bindings and the ring spans
/// their [`Bytes`] point into. Draws and bindings live apart so that a
/// command stays small and a draw is not an allocation.
#[derive(Default)]
pub(crate) struct Chunk {
    pub commands: Vec<Command>,
    pub draws: Vec<Draw>,
    pub bindings: Vec<(u32, Binding)>,
    pub spans: Vec<Span>,
}

#[derive(Default)]
struct State {
    full: VecDeque<Chunk>,
    free: Vec<Chunk>,
    /// The owner thread waits for a chunk.
    idle: bool,
    closed: bool,
    consumer_closed: bool,
    poked: bool,
    retired_epoch: u64,
    captures: Vec<crate::frame::CaptureReply>,
}

#[derive(Default)]
struct PresentTokens {
    ring: VecDeque<(u64, u64)>,
    last_seq: u64,
    evicted_max_token: u64,
}

impl PresentTokens {
    fn record(&mut self, seq: u64, token: u64) {
        if seq == 0 {
            return;
        }
        self.last_seq = self.last_seq.max(seq);
        if self.ring.len() == 16
            && let Some((_, old_token)) = self.ring.pop_front()
        {
            self.evicted_max_token = self.evicted_max_token.max(old_token);
        }
        self.ring.push_back((seq, token));
    }

    fn token(&self, seq: u64) -> Option<u64> {
        if seq == 0 {
            return Some(0);
        }
        if seq > self.last_seq {
            return None;
        }
        if let Some(&(_, token)) = self.ring.iter().find(|&&(s, _)| s == seq) {
            return Some(token);
        }
        Some(self.evicted_max_token)
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    work: Condvar,
    /// Signaled by the owner thread when submissions complete, so a producer
    /// whose ring is full can reserve again.
    retired: Condvar,
    completed: std::sync::atomic::AtomicU64,
    retired_epoch: std::sync::atomic::AtomicU64,
    present_tokens: Mutex<PresentTokens>,
    #[cfg(feature = "graphics-counters")]
    traffic: Traffic,
    #[cfg(feature = "test-support")]
    submissions: Arc<TestGate>,
}

#[cfg(feature = "graphics-counters")]
#[derive(Default)]
struct Traffic {
    submissions: std::sync::atomic::AtomicU64,
    upload_bytes: std::sync::atomic::AtomicU64,
    readback_bytes: std::sync::atomic::AtomicU64,
}

#[cfg(feature = "graphics-counters")]
use std::sync::atomic::Ordering;

pub(crate) fn channel(ring: Ring) -> (Producer, Consumer) {
    let shared = Arc::new(Shared::default());
    (
        Producer {
            shared: shared.clone(),
            chunk: Chunk::default(),
            ring,
            small: None,
            chunk_generation: 0,
        },
        Consumer { shared },
    )
}

/// A wake of the same owner that consumes guest commands; it owns no GPU state.
#[derive(Clone)]
pub struct Waker {
    shared: Arc<Shared>,
    capture_hook: Option<Arc<dyn Fn(crate::frame::CaptureReply) + Send + Sync>>,
}
impl Waker {
    #[cfg(feature = "graphics-counters")]
    pub(super) fn submitted(&self) {
        self.shared
            .traffic
            .submissions
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_present_token(&self, seq: u64, token: adv_gpu::Token) {
        self.shared
            .present_tokens
            .lock()
            .unwrap()
            .record(seq, token.0);
    }

    pub fn poke(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.poked = true;
        self.shared.work.notify_one();
    }
    pub(crate) fn wait(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        let mut state = self
            .shared
            .work
            .wait_while(state, |s| !s.poked && !s.closed)
            .unwrap();
        state.poked = false;
        !state.closed
    }
    pub(crate) fn with_capture_hook(
        &self,
        hook: Arc<dyn Fn(crate::frame::CaptureReply) + Send + Sync>,
    ) -> Self {
        Self {
            shared: self.shared.clone(),
            capture_hook: Some(hook),
        }
    }
    pub(crate) fn enqueue_capture(&self, tx: crate::frame::CaptureReply) {
        let mut state = self.shared.state.lock().unwrap();
        state.captures.push(tx);
        state.poked = true;
        self.shared.work.notify_one();
    }
    pub fn capture(&self) -> std::sync::mpsc::Receiver<Result<crate::frame::Captured, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(hook) = &self.capture_hook {
            hook(tx);
        } else {
            self.enqueue_capture(tx);
        }
        rx
    }
    pub fn captures(&self) -> Vec<crate::frame::CaptureReply> {
        std::mem::take(&mut self.shared.state.lock().unwrap().captures)
    }
}
pub(crate) enum Next {
    Chunk(Chunk),
    Woken,
    Closed,
}

/// The execution thread's end.
pub(crate) struct Producer {
    shared: Arc<Shared>,
    chunk: Chunk,
    ring: Ring,
    /// The chunk's span for small data and its next free byte.
    small: Option<(u16, u64)>,
    /// Incremented whenever the active chunk is handed off; cached `Bytes`
    /// handles are valid only while this generation matches.
    chunk_generation: u64,
}

impl Producer {
    pub fn chunk_generation(&self) -> u64 {
        self.chunk_generation
    }
    /// Append a command. Chunks go to the owner when full, at frame and
    /// readback boundaries, and at a target change while the owner is idle.
    pub fn push(&mut self, command: Command) {
        let boundary = matches!(
            command,
            Command::Present { .. }
                | Command::PresentSwap { .. }
                | Command::Readback { .. }
                | Command::Complete(..)
                | Command::Submit
        );
        let target = matches!(command, Command::Target { .. });
        if target && !self.chunk.commands.is_empty() && self.shared.state.lock().unwrap().idle {
            self.hand_off();
        }
        self.chunk.commands.push(command);
        if boundary || self.chunk.commands.len() == CHUNK {
            self.hand_off();
        }
    }

    /// Ensure `count` upcoming commands fit in the current chunk without
    /// splitting shared ring spans or binding slices across chunks.
    pub fn ensure_room(&mut self, count: usize) {
        if !self.chunk.commands.is_empty() && self.chunk.commands.len() + count > CHUNK {
            self.hand_off();
        }
    }

    /// Hand off any buffered commands immediately.
    pub fn flush_chunk(&mut self) {
        if !self.chunk.commands.is_empty() {
            self.hand_off();
        }
    }

    /// `draw.bindings` is ignored and set to `bindings`.
    #[cfg(test)]
    pub fn draw(&mut self, mut draw: Draw, bindings: impl IntoIterator<Item = (u32, Binding)>) {
        let start = self.chunk.bindings.len() as u32;
        self.chunk.bindings.extend(bindings);
        draw.bindings = start..self.chunk.bindings.len() as u32;
        self.chunk.draws.push(draw);
        let index = self.chunk.draws.len() as u32 - 1;
        self.push(Command::Draw(index));
    }

    /// Emit `areas.len()` draws sharing one binding slice and ring payload.
    /// Caller MUST call `ensure_room(areas.len())` before reserving ring bytes
    /// so every emitted draw stays in the same chunk as its ring span.
    pub fn draw_clips(
        &mut self,
        base: Draw,
        bindings: impl IntoIterator<Item = (u32, Binding)>,
        areas: &[(adv_gpu::Rect, Option<adv_gpu::Rect>)],
    ) {
        self.draw_ranges(base, bindings, areas, &[], None);
    }

    pub fn draw_ranges(
        &mut self,
        base: Draw,
        bindings: impl IntoIterator<Item = (u32, Binding)>,
        areas: &[(adv_gpu::Rect, Option<adv_gpu::Rect>)],
        ranges: &[std::ops::Range<u32>],
        endpoint: Option<&adv_gpu::RenderPipeline>,
    ) {
        if areas.is_empty() {
            return;
        }
        let start = self.chunk.bindings.len() as u32;
        self.chunk.bindings.extend(bindings);
        let binding_range = start..self.chunk.bindings.len() as u32;
        let ranges = if ranges.is_empty() {
            std::slice::from_ref(&base.vertices)
        } else {
            ranges
        };
        for &(area, opaque) in areas {
            for vertices in ranges {
                let pipeline = if vertices.len() == 1 {
                    endpoint.unwrap_or(&base.pipeline)
                } else {
                    &base.pipeline
                };
                let index_binding = match &base.index {
                    Some((Binding::Storage(bytes), fmt)) => Some((Binding::Storage(*bytes), *fmt)),
                    Some((Binding::Uniform(bytes), fmt)) => Some((Binding::Uniform(*bytes), *fmt)),
                    Some((Binding::Buffer(buf, range), fmt)) => {
                        Some((Binding::Buffer(buf.clone(), range.clone()), *fmt))
                    }
                    _ => None,
                };
                let draw = Draw {
                    pipeline: pipeline.clone(),
                    bindings: binding_range.clone(),
                    index: index_binding,
                    vertices: vertices.clone(),
                    instances: base.instances.clone(),
                    base_vertex: base.base_vertex,
                    viewport: base.viewport,
                    scissor: area,
                    stencil_reference: base.stencil_reference,
                    blend_constant: base.blend_constant,
                    area,
                    writes_color: base.writes_color,
                    uses_depth: base.uses_depth,
                    writes_depth: base.writes_depth,
                    opaque,
                };
                self.chunk.draws.push(draw);
                let index = self.chunk.draws.len() as u32 - 1;
                self.chunk.commands.push(Command::Draw(index));
            }
        }
        if self.chunk.commands.len() >= CHUNK {
            self.hand_off();
        }
    }

    pub fn gate(&self) -> Gate {
        Gate(self.shared.clone())
    }

    /// Reserve `len` bytes for this chunk's commands and let `write` fill
    /// them. Small data shares one span per chunk; large uploads get their
    /// own. Waits for the GPU only when the whole ring is in flight.
    pub fn bytes(
        &mut self,
        len: u32,
        align: u32,
        write: impl FnOnce(&mut [u8]),
    ) -> adv_gpu::Result<Bytes> {
        let (len64, align64) = (u64::from(len), u64::from(align));
        let (span, offset) = if len64 > SPAN / 4 {
            (self.span(len64, align64)?, 0)
        } else {
            let fits = self
                .small
                .map(|(span, cursor)| (span, cursor.next_multiple_of(align64)))
                .filter(|(_, offset)| offset + len64 <= SPAN);
            let (span, offset) = match fits {
                Some(pair) => pair,
                None => (self.span(SPAN, align64)?, 0),
            };
            self.small = Some((span, offset + len64));
            (span, offset)
        };
        let bytes = self.chunk.spans[usize::from(span)].bytes();
        write(&mut bytes[offset as usize..(offset + len64) as usize]);
        #[cfg(feature = "graphics-counters")]
        self.count_upload(len64);
        Ok(Bytes {
            span,
            offset: offset as u32,
            len,
        })
    }

    #[cfg(feature = "graphics-counters")]
    pub(super) fn count_upload(&self, bytes: u64) {
        self.shared
            .traffic
            .upload_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    #[cfg(feature = "graphics-counters")]
    pub(super) fn count_readback(&self, bytes: u64) {
        self.shared
            .traffic
            .readback_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    fn span(&mut self, size: u64, align: u64) -> adv_gpu::Result<u16> {
        let span = loop {
            let before = self
                .shared
                .retired_epoch
                .load(std::sync::atomic::Ordering::Acquire);
            match self.ring.reserve(size, align) {
                Ok(span) => break span,
                Err(adv_gpu::Error::Busy) => {
                    if self.shared.state.lock().unwrap().consumer_closed {
                        return Err(adv_gpu::Error::DeviceLost("GPU owner stopped".into()));
                    }
                    // The ring is in flight or held by recorded commands: have
                    // the owner submit everything, then wait for completions.
                    self.wait_since(before);
                }
                Err(error) => return Err(error),
            }
        };
        self.chunk.spans.push(span);
        Ok((self.chunk.spans.len() - 1) as u16)
    }

    fn wait_since(&mut self, before: u64) {
        self.push(Command::Submit);
        let state = self.shared.state.lock().unwrap();
        drop(
            self.shared
                .retired
                .wait_while(state, |s| !s.consumer_closed && s.retired_epoch == before)
                .unwrap(),
        );
    }

    fn hand_off(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        let next = state.free.pop().unwrap_or_default();
        let full = std::mem::replace(&mut self.chunk, next);
        if !state.consumer_closed {
            state.full.push_back(full);
            if state.idle {
                self.shared.work.notify_one();
            }
        }
        drop(state);
        self.small = None;
        self.chunk_generation = self.chunk_generation.wrapping_add(1);
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        if !self.chunk.commands.is_empty() {
            self.hand_off();
        }
        self.shared.state.lock().unwrap().closed = true;
        self.shared.work.notify_one();
    }
}

/// The owner thread's end.
pub(crate) struct Consumer {
    shared: Arc<Shared>,
}

impl Consumer {
    pub fn waker(&self) -> Waker {
        Waker {
            shared: self.shared.clone(),
            capture_hook: None,
        }
    }
    /// A poke or the next chunk, blocking only while neither exists.
    pub fn next(&self) -> Next {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            // Captures must follow already published guest frames. Notifications
            // are also serviced after each chunk and at swap acquisition.
            if let Some(chunk) = state.full.pop_front() {
                state.idle = false;
                return Next::Chunk(chunk);
            }
            if state.poked {
                state.poked = false;
                state.idle = false;
                return Next::Woken;
            }
            if state.closed {
                return Next::Closed;
            }
            state.idle = true;
            state = self.shared.work.wait(state).unwrap();
        }
    }

    /// The next chunk if one is ready, without waiting.
    pub fn try_next(&self) -> Option<Chunk> {
        self.shared.state.lock().unwrap().full.pop_front()
    }

    /// Return an encoded chunk. Its spans must already be retained by the
    /// encoder that read them.
    pub fn recycle(&self, mut chunk: Chunk) {
        debug_assert!(chunk.spans.is_empty(), "spans go to the encoder");
        chunk.commands.clear();
        chunk.draws.clear();
        chunk.bindings.clear();
        self.shared.state.lock().unwrap().free.push(chunk);
    }

    /// Submissions completed: a producer waiting for ring space may retry.
    pub fn retired(&self, completed: adv_gpu::Token) {
        let mut state = self.shared.state.lock().unwrap();
        state.retired_epoch = state.retired_epoch.wrapping_add(1);
        self.shared
            .completed
            .store(completed.0, std::sync::atomic::Ordering::Release);
        self.shared
            .retired_epoch
            .store(state.retired_epoch, std::sync::atomic::Ordering::Release);
        self.shared.retired.notify_all();
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.consumer_closed = true;
        // Disconnect queued completions outside the lock, even while the
        // producer still owns the stream and waits for a readback.
        let pending = std::mem::take(&mut state.full);
        drop(state);
        drop(pending);
        self.shared.retired.notify_all();
    }
}

/// Execution-thread handle to shared stream completion and test gates (without
/// owning the upload ring or chunk producer, which live on `"adv-gfx-worker"`).
#[derive(Clone)]
pub(crate) struct Gate(Arc<Shared>);
impl Gate {
    #[cfg(feature = "graphics-counters")]
    pub(super) fn count_upload(&self, bytes: u64) {
        self.0
            .traffic
            .upload_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    #[cfg(feature = "graphics-counters")]
    pub(super) fn count_readback(&self, bytes: u64) {
        self.0
            .traffic
            .readback_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    #[cfg(feature = "graphics-counters")]
    pub(super) fn traffic(&self) -> super::super::Traffic {
        let traffic = &self.0.traffic;
        super::super::Traffic {
            submissions: traffic.submissions.load(Ordering::Relaxed),
            upload_bytes: traffic.upload_bytes.load(Ordering::Relaxed),
            readback_bytes: traffic.readback_bytes.load(Ordering::Relaxed),
            expanded_passes: 0,
            promoted_loads: 0,
            promoted_stores: 0,
        }
    }

    pub fn completed(&self) -> u64 {
        self.0.completed.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn present_token(&self, seq: u64) -> Option<u64> {
        self.0.present_tokens.lock().unwrap().token(seq)
    }
    pub fn retired_epoch(&self) -> u64 {
        self.0
            .retired_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn consumer_closed(&self) -> bool {
        self.0.state.lock().unwrap().consumer_closed
    }
    pub fn wait_retired_since(&self, before: u64) {
        let state = self.0.state.lock().unwrap();
        drop(
            self.0
                .retired
                .wait_while(state, |s| !s.consumer_closed && s.retired_epoch == before)
                .unwrap(),
        );
    }
}

/// Shared only on the execution thread; borrowing does not take a lock.
#[derive(Clone)]
pub(crate) struct ExecutionStream(pub std::rc::Rc<std::cell::RefCell<Gate>>);

#[cfg(feature = "test-support")]
#[derive(Default)]
struct TestGate {
    paused: Mutex<bool>,
    resumed: Condvar,
}
#[cfg(feature = "test-support")]
pub struct SubmissionPause(Arc<TestGate>);
#[cfg(feature = "test-support")]
impl Drop for SubmissionPause {
    fn drop(&mut self) {
        *self.0.paused.lock().unwrap() = false;
        self.0.resumed.notify_one();
    }
}
#[cfg(feature = "test-support")]
impl Gate {
    pub fn pause_submissions(&self) -> Result<SubmissionPause, super::super::Error> {
        let mut paused = self.0.submissions.paused.lock().unwrap();
        if *paused {
            return Err(super::super::Error::Busy);
        }
        *paused = true;
        Ok(SubmissionPause(self.0.submissions.clone()))
    }
    pub fn admit(&self) -> Result<(), super::super::Error> {
        if *self.0.submissions.paused.lock().unwrap() {
            Err(super::super::Error::Busy)
        } else {
            Ok(())
        }
    }
}
#[cfg(feature = "test-support")]
impl Consumer {
    pub fn submissions(&self) -> std::sync::MutexGuard<'_, bool> {
        let mut paused = self.shared.submissions.paused.lock().unwrap();
        while *paused {
            paused = self.shared.submissions.resumed.wait(paused).unwrap();
        }
        paused
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;
    // spec: GFX-REC-7 PROC-MACH-2
    #[test]
    fn canceled_completion_wakes_the_host_with_a_disconnected_fence() {
        let wake = adv_sync::WakeEvent::new().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let completion = Completion::new(send, Some(wake.clone()));
        let callback: Box<dyn FnOnce() + Send> = Box::new(move || completion.finish());
        let cancel = std::thread::spawn(move || drop(callback));
        assert!(wake.wait(Some(std::time::Duration::from_secs(10))).unwrap());
        assert_eq!(
            receive.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        cancel.join().unwrap();
    }

    #[test]
    fn pokes_coalesce_and_wake_an_idle_consumer_without_a_chunk() {
        let shared = Arc::new(Shared::default());
        let consumer = Consumer { shared };
        let wake = consumer.waker();
        wake.poke();
        wake.poke();
        assert!(matches!(consumer.next(), Next::Woken));
        let (send, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            send.send(matches!(consumer.next(), Next::Woken)).unwrap();
        });
        wake.poke();
        assert!(
            received
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        );
        thread.join().unwrap();
    }
    #[test]
    fn capture_pokes_follow_already_queued_frame_commands() {
        let shared = Arc::new(Shared::default());
        shared
            .state
            .lock()
            .unwrap()
            .full
            .push_back(Chunk::default());
        let consumer = Consumer { shared };
        let wake = consumer.waker();
        let _reply = wake.capture();
        assert!(matches!(consumer.next(), Next::Chunk(_)));
        assert!(matches!(consumer.next(), Next::Woken));
        assert_eq!(wake.captures().len(), 1);
    }

    // spec: GFX-REC-7 PROC-MACH-2
    #[test]
    fn consumer_drop_cancels_completions_and_unblocks_full_ring_reserve() {
        let (device, _queue) = match adv_gpu::Device::open(&adv_gpu::queue::DeviceOptions {
            software: !cfg!(any(target_vendor = "apple", target_os = "android")),
            ..Default::default()
        }) {
            Ok(opened) => opened,
            Err(error) => panic!("open device: {error}"),
        };
        let (mut producer, consumer) = channel(device.ring(64 << 10).unwrap());
        let gate = producer.gate();
        assert!(!gate.consumer_closed());
        let mut fence = || {
            let (send, receive) = std::sync::mpsc::channel();
            producer.push(Command::Complete(Completion::new(send, None)));
            receive
        };
        let queued = fence();
        drop(consumer);
        assert!(gate.consumer_closed());
        for completion in [queued, fence()] {
            assert_eq!(
                completion.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            );
        }
        // Larger than ring capacity triggers Error::Busy -> consumer_closed -> DeviceLost.
        let result = producer.bytes(128 << 10, 4, |_| {});
        assert!(matches!(result, Err(adv_gpu::Error::DeviceLost(_))));
    }
}
