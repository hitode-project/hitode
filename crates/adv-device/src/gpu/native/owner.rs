//! The GPU owner drains one stream, plans closed runs and encodes their
//! original chunks. Run storage and chunks are reused after warm-up; spans
//! stay with the encoder until its submission completes.

use super::resources::Storage;
use super::stream::{Binding, Bytes, Chunk, Command, Consumer, Draw, UploadSource, Waker};
use super::{Depth, Image, backing, modern, pass};
use crate::frame::{Base, Frame, Presenter, SwapImage};
use crate::gpu::AlphaMode;
use adv_gpu::encode::{Bind, BufferCopy, ColorAttachment, DepthAttachment, ImageCopy, Load};
use adv_gpu::resource::BufferSlice;
use adv_gpu::{Encoder, Extent, Queue, Rect, RenderPassDesc, Span, Token};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

fn retirement_wake(wake: Waker) -> Box<dyn FnOnce() + Send> {
    struct WakeOnDrop(Waker);
    impl Drop for WakeOnDrop {
        fn drop(&mut self) {
            self.0.poke();
        }
    }

    // Device loss can cancel the callback. Wake on both paths so the owner
    // polls the queue and reports the failure to slot waiters.
    let wake = WakeOnDrop(wake);
    Box::new(move || drop(wake))
}

struct OwnerExit(Option<Arc<super::record::WorkerShared>>);
impl Drop for OwnerExit {
    fn drop(&mut self) {
        if let Some(worker) = &self.0 {
            worker.close_owner();
        }
    }
}

pub(super) struct Owner {
    join: Option<std::thread::JoinHandle<()>>,
    pub failure: Arc<OnceLock<String>>,
    pub wake: Option<super::stream::Waker>,
}
impl Owner {
    #[cfg(test)]
    pub(super) fn unstarted() -> Self {
        Self {
            wake: None,
            join: None,
            failure: Arc::new(OnceLock::new()),
        }
    }
    pub fn start(
        queue: Queue,
        commands: Consumer,
        presenter: Box<dyn Presenter>,
        worker: Arc<super::record::WorkerShared>,
    ) -> Result<Self, super::super::Error> {
        let wake = Some(commands.waker());
        let failure = Arc::new(OnceLock::new());
        let owner_failure = failure.clone();
        let join = std::thread::Builder::new()
            .name("GPU owner".into())
            .spawn(move || {
                if let Err(error) = run(queue, commands, presenter, Some(worker)) {
                    let _ = owner_failure.set(error.to_string());
                }
            })
            .map_err(|error| super::super::Error::Unavailable(error.to_string()))?;
        Ok(Self {
            wake,
            join: Some(join),
            failure,
        })
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        // Gpu drops its producer before joining the queue owner.
        #[cfg(test)]
        if self.join.is_none() {
            return;
        }
        self.join
            .take()
            .unwrap()
            .join()
            .expect("GPU owner panicked");
    }
}
fn high_priority() -> adv_gpu::Result<adv_sync::interactive::Interactive> {
    // PRIORITY_DISPLAY on Android, matching HWUI (HOST-SES-13).
    let interactive = adv_sync::interactive::enter(adv_sync::interactive::Role::Display);
    let applied = interactive.applied();
    if !applied.ok && cfg!(any(target_os = "android", target_vendor = "apple")) {
        return Err(adv_gpu::Error::Unavailable(format!(
            "GPU owner priority: {}",
            std::io::Error::from_raw_os_error(applied.error)
        )));
    }
    Ok(interactive)
}

#[derive(Default)]
struct Run {
    ops: Vec<pass::Op>,
    /// Each summary points straight into a retained chunk's commands.
    locations: Vec<(usize, usize)>,
    passes: Vec<pass::Pass>,
}
struct Attachments {
    colors: super::stream::Colors,
    depth: Option<Depth>,
}

struct State {
    wake: super::stream::Waker,
    worker: Option<Arc<super::record::WorkerShared>>,
    queue: Queue,
    encoder: Option<Encoder>,
    presenter: Box<dyn Presenter>,
    target: Option<Attachments>,
    predicate_pipeline: Option<adv_gpu::ComputePipeline>,
    expansion: super::expand::Ring,
    uniforms: Vec<super::UniformWindow>,
    uniform_retire: VecDeque<(Token, Vec<super::UniformWindow>)>,
    timestamp_pipeline: Option<adv_gpu::ComputePipeline>,
    depths: Vec<std::sync::Weak<backing::DepthBuffer>>,
    run: Run,
    chunks: VecDeque<Chunk>,
    cursor: (usize, usize),
    completed: Token,
    last_submitted: Token,
    uploads: VecDeque<(Token, super::Staged)>,
    pending_uploads: usize,
    #[cfg(test)]
    passes: Vec<PassRecord>,
    #[cfg(test)]
    modern_passes: Vec<(usize, bool)>,
}
#[cfg(test)]
struct PassRecord {
    area: Rect,
    color: (adv_gpu::encode::Load<[f64; 4]>, adv_gpu::encode::Store),
    depth: Option<(adv_gpu::encode::Load<f32>, adv_gpu::encode::Store)>,
    stencil: Option<(adv_gpu::encode::Load<u32>, adv_gpu::encode::Store)>,
    transient: bool,
}

pub(super) fn run(
    queue: Queue,
    commands: Consumer,
    presenter: Box<dyn Presenter>,
    worker: Option<Arc<super::record::WorkerShared>>,
) -> adv_gpu::Result<()> {
    let _exit = OwnerExit(worker.clone());
    let _interactive = high_priority()?;
    let mut state = State::new_with_worker(queue, presenter, commands.waker(), worker);
    let wake = commands.waker();
    state.presenter.service(&mut state.queue, Some(&wake));
    loop {
        match commands.next() {
            super::stream::Next::Closed => break,
            super::stream::Next::Woken => {
                #[cfg(target_vendor = "apple")]
                objc2::rc::autoreleasepool(|_| -> adv_gpu::Result<()> {
                    state.presenter.service(&mut state.queue, Some(&wake));
                    state.poll(&commands)
                })?;
                #[cfg(not(target_vendor = "apple"))]
                {
                    state.presenter.service(&mut state.queue, Some(&wake));
                    state.poll(&commands)?;
                }
            }
            super::stream::Next::Chunk(chunk) => {
                #[cfg(feature = "test-support")]
                let _submissions = commands.submissions();
                state.chunks.push_back(chunk);
                #[cfg(target_vendor = "apple")]
                objc2::rc::autoreleasepool(|_| -> adv_gpu::Result<()> {
                    state.drain(&commands)?;
                    state.presenter.service(&mut state.queue, None);
                    state.poll(&commands)
                })?;
                #[cfg(not(target_vendor = "apple"))]
                {
                    state.drain(&commands)?;
                    state.presenter.service(&mut state.queue, None);
                    state.poll(&commands)?;
                }
            }
        }
    }
    state.close(pass::NextDepth::Keep)?;
    state.recycle(state.cursor.0, &commands);
    if state.encoder.is_some() {
        state.submit(None)?;
    }
    state.poll(&commands)?;
    Ok(())
}
impl State {
    #[cfg(test)]
    fn new(queue: Queue, presenter: Box<dyn Presenter>, wake: super::stream::Waker) -> Self {
        Self::new_with_worker(queue, presenter, wake, None)
    }
    fn new_with_worker(
        queue: Queue,
        presenter: Box<dyn Presenter>,
        wake: super::stream::Waker,
        worker: Option<Arc<super::record::WorkerShared>>,
    ) -> Self {
        Self {
            wake,
            worker,
            queue,
            encoder: None,
            presenter,
            target: None,
            predicate_pipeline: None,
            expansion: super::expand::Ring::default(),
            uniforms: Vec::new(),
            uniform_retire: VecDeque::new(),
            timestamp_pipeline: None,
            depths: Vec::new(),
            run: Run::default(),
            chunks: VecDeque::new(),
            cursor: (0, 0),
            completed: Token(0),
            last_submitted: Token(0),
            uploads: VecDeque::new(),
            pending_uploads: 0,
            #[cfg(test)]
            passes: Vec::new(),
            #[cfg(test)]
            modern_passes: Vec::new(),
        }
    }
    fn encoder(&mut self) -> &mut Encoder {
        self.encoder
            .get_or_insert_with(|| self.queue.encoder("guest commands"))
    }
    fn image(
        &mut self,
        image: &Image,
    ) -> adv_gpu::Result<(adv_gpu::Image, adv_gpu::ImageView, u32)> {
        let mut serviced = false;
        let mut blocked = false;
        loop {
            if blocked {
                if self.encoder.is_some() {
                    self.submit(None)?;
                }
                self.presenter.service(&mut self.queue, Some(&self.wake));
            }
            let result = backing::resolve(
                image,
                &mut self.queue,
                &mut *self.presenter,
                &mut self.encoder,
            );
            match result {
                Err(adv_gpu::Error::Busy) => {
                    // Drain freshly released compositor surfaces before
                    // splitting the current command buffer or sleeping.
                    if !serviced {
                        serviced = true;
                        self.presenter.service(&mut self.queue, Some(&self.wake));
                        continue;
                    }
                    self.presenter.note_pressure();
                    if blocked && !self.wake.wait() {
                        return Err(adv_gpu::Error::DeviceLost(
                            "execution closed during swap acquisition".into(),
                        ));
                    }
                    blocked = true;
                }
                Ok(resolved) => {
                    self.encoder();
                    return Ok(resolved);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn poll(&mut self, consumer: &Consumer) -> adv_gpu::Result<()> {
        let completed = self.queue.poll()?;
        while self
            .uploads
            .front()
            .is_some_and(|(token, _)| *token <= completed)
        {
            self.uploads.pop_front();
        }
        while self
            .uniform_retire
            .front()
            .is_some_and(|(token, _)| *token <= completed)
        {
            self.uniform_retire.pop_front();
        }
        if completed > self.completed {
            self.completed = completed;
            consumer.retired(completed);
        }
        Ok(())
    }
    fn close(&mut self, next: pass::NextDepth) -> adv_gpu::Result<()> {
        if self.run.ops.is_empty() {
            return Ok(());
        }
        let mut run = std::mem::take(&mut self.run);
        pass::plan_into(
            &run.ops,
            self.target
                .as_ref()
                .unwrap()
                .depth
                .as_ref()
                .map(|depth| depth.format().has_stencil()),
            next,
            &mut run.passes,
        );
        let result = self.render(&run);
        run.ops.clear();
        run.locations.clear();
        run.passes.clear();
        self.run = run;
        result
    }
    fn retain(&mut self, chunk: usize) {
        if !self.chunks[chunk].spans.is_empty() {
            self.encoder();
            for span in self.chunks[chunk].spans.drain(..) {
                self.encoder.as_mut().unwrap().retain(span);
            }
        }
    }
    fn recycle(&mut self, count: usize, consumer: &Consumer) {
        debug_assert!(self.run.ops.is_empty());
        for _ in 0..count {
            self.retain(0);
            consumer.recycle(self.chunks.pop_front().unwrap());
        }
        self.cursor.0 -= count;
    }
    fn drain(&mut self, consumer: &Consumer) -> adv_gpu::Result<()> {
        while self.cursor.0 < self.chunks.len() {
            let (chunk, at) = self.cursor;
            if at == self.chunks[chunk].commands.len() {
                self.cursor = (chunk + 1, 0);
                if self.run.ops.is_empty() {
                    self.recycle(self.cursor.0, consumer);
                }
                continue;
            }
            let current = &self.chunks[chunk];
            let op = pass::render_op(&current.commands[at], &current.draws);
            if let Some(op) = op {
                self.run.ops.push(op);
                self.run.locations.push(self.cursor);
                self.cursor.1 += 1;
                continue;
            }
            if !self.run.ops.is_empty() {
                while let Some(chunk) = consumer.try_next() {
                    self.chunks.push_back(chunk);
                }
                let next = next_depth(
                    self.target.as_ref().unwrap().depth.as_ref(),
                    self.chunks
                        .iter()
                        .skip(chunk)
                        .enumerate()
                        .flat_map(|(n, c)| {
                            c.commands
                                .iter()
                                .skip(if n == 0 { at } else { 0 })
                                .map(|command| (command, c.draws.as_slice()))
                        }),
                );
                self.close(next)?;
                self.recycle(chunk, consumer);
            }
            if self.try_modern_batch(consumer) {
                continue;
            }
            let (chunk, at) = self.cursor;
            let command = std::mem::replace(&mut self.chunks[chunk].commands[at], Command::Submit);
            if matches!(
                command,
                Command::Present { .. }
                    | Command::PresentSwap { .. }
                    | Command::Readback { .. }
                    | Command::Complete(..)
                    | Command::Submit
            ) {
                debug_assert_eq!(at + 1, self.chunks[chunk].commands.len());
                self.retain(chunk);
            }
            self.command(command, chunk)?;
            self.cursor.1 += 1;
        }
        self.poll(consumer)
    }
    fn try_modern_batch(&mut self, consumer: &Consumer) -> bool {
        const MAX_PENDING_TRANSFERS: usize = 128;
        let (chunk, at) = self.cursor;
        let is_clear = |cmd: &Command| {
            matches!(
                cmd,
                Command::ModernTransfer(transfer)
                    if matches!(
                        &**transfer,
                        modern::ModernTransfer::ClearColor { .. }
                            | modern::ModernTransfer::ClearDepth { .. }
                    )
            )
        };
        let is_hoistable = |transfer: &modern::ModernTransfer| {
            matches!(
                transfer,
                modern::ModernTransfer::Upload { .. }
                    | modern::ModernTransfer::UploadStaged { .. }
                    | modern::ModernTransfer::UploadDepthStencil { .. }
                    | modern::ModernTransfer::CopyImage { .. }
                    | modern::ModernTransfer::CopyImageBits { .. }
                    | modern::ModernTransfer::CopyBuffer { .. }
                    | modern::ModernTransfer::CopyBufferWindow { .. }
                    | modern::ModernTransfer::FillBuffer { .. }
            )
        };
        let first_cmd = &self.chunks[chunk].commands[at];
        let starts_modern = matches!(first_cmd, Command::DrawModern(..))
            || is_clear(first_cmd)
            || matches!(first_cmd, Command::ModernTransfer(t) if is_hoistable(t));
        if !starts_modern {
            return false;
        }
        while let Some(next) = consumer.try_next() {
            self.chunks.push_back(next);
        }
        let step_next = |chunks: &VecDeque<Chunk>, (mut c, mut i): (usize, usize)| {
            while c < chunks.len() && i >= chunks[c].commands.len() {
                c += 1;
                i = 0;
            }
            (c, i)
        };
        let mut scan = step_next(&self.chunks, self.cursor);
        let mut leading_ops = smallvec::SmallVec::<[(usize, usize); 16]>::new();
        while scan.0 < self.chunks.len() {
            let cmd = &self.chunks[scan.0].commands[scan.1];
            if is_clear(cmd) && leading_ops.len() < MAX_PENDING_TRANSFERS {
                leading_ops.push(scan);
                scan = step_next(&self.chunks, (scan.0, scan.1 + 1));
            } else if leading_ops.len() < MAX_PENDING_TRANSFERS
                && let Command::ModernTransfer(transfer) = cmd
                && is_hoistable(transfer)
            {
                leading_ops.push(scan);
                scan = step_next(&self.chunks, (scan.0, scan.1 + 1));
            } else {
                break;
            }
        }
        if scan.0 >= self.chunks.len() {
            return false;
        }
        let Command::DrawModern(first, first_pipeline) = &self.chunks[scan.0].commands[scan.1]
        else {
            return false;
        };
        if !pass::modern_draw_batchable(first) {
            return false;
        }
        let touches_attachment = |draw: &modern::ModernDraw, image_id: u64| {
            draw.colors.iter().any(|c| c.view.image().id() == image_id)
                || draw
                    .depth
                    .as_ref()
                    .is_some_and(|d| d.view.image().id() == image_id)
        };
        let transfer_safe = |transfer: &modern::ModernTransfer,
                             first_draw: &modern::ModernDraw,
                             chunks: &VecDeque<Chunk>,
                             prior_draws: &[(usize, usize)]| {
            use modern::ModernTransfer::*;
            match transfer {
                Upload { destination, .. }
                | UploadStaged { destination, .. }
                | UploadDepthStencil { destination, .. } => {
                    let dst_id = destination.image.id();
                    !touches_attachment(first_draw, dst_id)
                        && !prior_draws.iter().any(|&(ci, idx)| {
                            let Command::DrawModern(render, _) = &chunks[ci].commands[idx] else {
                                unreachable!()
                            };
                            render.reads_image(dst_id)
                        })
                }
                CopyImage {
                    source,
                    destination,
                }
                | CopyImageBits {
                    source,
                    destination,
                    ..
                } => {
                    let src_id = source.image.id();
                    let dst_id = destination.image.id();
                    !touches_attachment(first_draw, src_id)
                        && !touches_attachment(first_draw, dst_id)
                        && !prior_draws.iter().any(|&(ci, idx)| {
                            let Command::DrawModern(render, _) = &chunks[ci].commands[idx] else {
                                unreachable!()
                            };
                            render.reads_image(dst_id)
                        })
                }
                CopyBuffer {
                    source,
                    destination,
                    offset,
                } => {
                    let len = source.range.end.saturating_sub(source.range.start);
                    let range = *offset..offset.saturating_add(len);
                    !prior_draws.iter().any(|&(ci, idx)| {
                        let Command::DrawModern(render, _) = &chunks[ci].commands[idx] else {
                            unreachable!()
                        };
                        render.reads_buffer(destination, range.clone())
                    })
                }
                CopyBufferWindow { destination, .. } => {
                    let slice = destination.binding();
                    let range = slice.offset..slice.offset.saturating_add(slice.size);
                    !prior_draws.iter().any(|&(ci, idx)| {
                        let Command::DrawModern(render, _) = &chunks[ci].commands[idx] else {
                            unreachable!()
                        };
                        render.reads_buffer(slice.buffer, range.clone())
                    })
                }
                FillBuffer { destination, .. } => !prior_draws.iter().any(|&(ci, idx)| {
                    let Command::DrawModern(render, _) = &chunks[ci].commands[idx] else {
                        unreachable!()
                    };
                    render.reads_buffer(&destination.buffer, destination.range.clone())
                }),
                _ => false,
            }
        };
        let mut clears = pass::ModernClears::default();
        let mut fused_clears = false;
        let mut hoisted_transfers = smallvec::SmallVec::<[(usize, usize); 16]>::new();
        for &(ci, idx) in &leading_ops {
            let Command::ModernTransfer(transfer) = &self.chunks[ci].commands[idx] else {
                unreachable!()
            };
            match &**transfer {
                modern::ModernTransfer::ClearColor { view, .. }
                | modern::ModernTransfer::ClearDepth { view, .. } => {
                    if clears.try_fuse(&first.draw, transfer) {
                        fused_clears = true;
                    } else if !touches_attachment(&first.draw, view.image().id()) {
                        hoisted_transfers.push((ci, idx));
                    } else {
                        return false;
                    }
                }
                _ => {
                    if !transfer_safe(transfer, &first.draw, &self.chunks, &[]) {
                        return false;
                    }
                    hoisted_transfers.push((ci, idx));
                }
            }
        }
        let mut depth_batch = pass::ModernDepthBatch::new(first);
        let mut draw_locations = smallvec::SmallVec::<[(usize, usize); 32]>::new();
        draw_locations.push(scan);
        scan = step_next(&self.chunks, (scan.0, scan.1 + 1));
        let mut end_scan = scan;
        let mut pending_transfers = smallvec::SmallVec::<[(usize, usize); 16]>::new();
        while scan.0 < self.chunks.len() {
            match &self.chunks[scan.0].commands[scan.1] {
                Command::DrawModern(render, next_pipeline) => {
                    if !pass::modern_draws_compatible(first, first_pipeline, render, next_pipeline)
                        || !clears.covers_draw(&render.draw)
                        || !depth_batch.accept(render)
                    {
                        break;
                    }
                    hoisted_transfers.extend(pending_transfers.drain(..));
                    draw_locations.push(scan);
                    scan = step_next(&self.chunks, (scan.0, scan.1 + 1));
                    end_scan = scan;
                }
                Command::ModernTransfer(transfer)
                    if hoisted_transfers.len() + pending_transfers.len()
                        < MAX_PENDING_TRANSFERS
                        && is_hoistable(transfer)
                        && transfer_safe(transfer, &first.draw, &self.chunks, &draw_locations) =>
                {
                    pending_transfers.push(scan);
                    scan = step_next(&self.chunks, (scan.0, scan.1 + 1));
                }
                _ => break,
            }
        }
        if !fused_clears && draw_locations.len() <= 1 {
            return false;
        }
        let batch_depth_read_only = depth_batch.depth_read_only();
        #[cfg(test)]
        self.modern_passes
            .push((draw_locations.len(), fused_clears));
        for &(ci, idx) in &hoisted_transfers {
            let Command::ModernTransfer(transfer) =
                std::mem::replace(&mut self.chunks[ci].commands[idx], Command::Submit)
            else {
                unreachable!()
            };
            self.transfer(*transfer);
        }
        self.encoder();
        let (first_chunk, first_idx) = draw_locations[0];
        let Command::DrawModern(first, first_pipeline) =
            &self.chunks[first_chunk].commands[first_idx]
        else {
            unreachable!()
        };
        let mut pass = begin_modern_pass(
            self.encoder.as_mut().unwrap(),
            &first.draw,
            first_pipeline,
            (true, true),
            Some(&clears),
            batch_depth_read_only,
            false,
        );
        for &(ci, idx) in &draw_locations {
            let Command::DrawModern(render, pipeline) = &self.chunks[ci].commands[idx] else {
                unreachable!()
            };
            render.retain_uniforms(&mut self.uniforms);
            encode_modern_draw(
                &mut pass,
                (&render.draw, pipeline),
                (&render.vertex, &render.fragment),
                &render.draw.arguments,
                None,
            );
        }
        drop(pass);
        self.cursor = end_scan;
        if self.cursor.0 > 0 {
            self.recycle(self.cursor.0, consumer);
        }
        true
    }

    // Submit assigns the completion token to these pending uploads.
    fn retain_upload(&mut self, staged: super::Staged) {
        self.uploads.push_back((Token(u64::MAX), staged));
        self.pending_uploads += 1;
    }

    fn transfer(&mut self, transfer: modern::ModernTransfer) {
        use adv_gpu::encode::{ColorAttachment, DepthAttachment, Load, RenderPassDesc, Store};
        use modern::ModernTransfer::*;
        self.encoder();
        let encoder = self.encoder.as_mut().unwrap();
        match transfer {
            CopyImage {
                source,
                destination,
            } => encoder.copy_image(source.copy(), destination.copy(), source.extent),
            CopyImageBits {
                source,
                scratch,
                destination,
            } => {
                encoder.copy_image_to_buffer(source.copy(), scratch.copy(), source.extent);
                encoder.copy_buffer_to_image(
                    scratch.copy(),
                    destination.copy(),
                    destination.extent,
                );
            }
            Upload {
                source,
                destination,
            } => {
                encoder.copy_buffer_to_image(source.copy(), destination.copy(), destination.extent)
            }
            UploadStaged {
                source,
                rows,
                destination,
            } => {
                encoder.copy_buffer_to_image(
                    source.copy(rows),
                    destination.copy(),
                    destination.extent,
                );
                self.retain_upload(source);
            }
            UploadDepthStencil {
                depth,
                stencil,
                destination,
            } => {
                encoder.upload_depth_stencil(
                    depth.copy(destination.extent.height),
                    stencil.copy(destination.extent.height),
                    destination.copy(),
                    destination.extent,
                );
                self.retain_upload(depth);
                self.retain_upload(stencil);
            }
            Download {
                source,
                destination,
            } => encoder.copy_image_to_buffer(source.copy(), destination.copy(), source.extent),
            DownloadDepthStencil {
                source,
                depth,
                stencil,
            } => encoder.download_depth_stencil(
                source.copy(),
                depth.copy(),
                stencil.copy(),
                source.extent,
            ),
            CopyBuffer {
                source,
                destination,
                offset,
            } => encoder.copy_buffer(source.buffer.slice(source.range), &destination, offset),
            CopyBufferWindow {
                source,
                destination,
            } => {
                source.retain(&mut self.uniforms);
                destination.retain(&mut self.uniforms);
                let destination = destination.binding();
                encoder.copy_buffer(source.binding(), destination.buffer, destination.offset);
            }
            FillBuffer { destination, value } => {
                encoder.fill_buffer(destination.buffer.slice(destination.range), value)
            }
            ClearColor { view, value, area } => {
                #[cfg(test)]
                self.modern_passes.push((0, true));
                let size = view.size();
                drop(
                    encoder.render_pass_no_occlusion(&RenderPassDesc {
                        colors: [ColorAttachment {
                            view: &view,
                            load: Load::Clear(value),
                            store: Store::Store,
                            resolve: None,
                        }]
                        .into_iter()
                        .collect(),
                        depth_stencil: None,
                        area: area.unwrap_or(adv_gpu::Rect {
                            x: 0,
                            y: 0,
                            w: size.width,
                            h: size.height,
                        }),
                        timestamps: None,
                        label: "clear modern color",
                    }),
                );
            }
            ClearDepth {
                view,
                depth,
                stencil,
                area,
            } => {
                #[cfg(test)]
                self.modern_passes.push((0, true));
                let size = view.size();
                drop(encoder.render_pass_no_occlusion(&RenderPassDesc {
                    colors: Default::default(),
                    depth_stencil: Some(DepthAttachment {
                        view: &view,
                        depth: (depth.map_or(Load::Load, Load::Clear), Store::Store),
                        stencil: (stencil.map_or(Load::Load, Load::Clear), Store::Store),
                        read_only: false,
                    }),
                    area: area.unwrap_or(adv_gpu::Rect {
                        x: 0,
                        y: 0,
                        w: size.width,
                        h: size.height,
                    }),
                    timestamps: None,
                    label: "clear modern depth and stencil",
                }));
            }
        }
    }

    fn command(&mut self, command: Command, chunk: usize) -> adv_gpu::Result<()> {
        match command {
            Command::Target { colors, depth } => {
                self.target = Some(Attachments { colors, depth });
            }
            Command::DrawModern(render, pipeline) => self.draw_modern(&render, &pipeline)?,
            Command::Expand(work) => {
                work.plan.retain_uniforms(&mut self.uniforms);
                let device = self.queue.device().clone();
                let mut expansion = std::mem::take(&mut self.expansion);
                expansion.encode(&device, self.encoder(), *work)?;
                self.expansion = expansion;
            }
            Command::Dispatch(work) => {
                let work = *work;
                for binding in &work.bindings {
                    binding.retain_uniform(&mut self.uniforms);
                }
                for alias in work
                    .bindings
                    .iter()
                    .filter_map(modern::BoundSlot::image_alias)
                {
                    alias.copy(self.encoder(), false);
                }
                let mut pass = self
                    .encoder()
                    .compute_pass(&adv_gpu::encode::ComputePassDesc {
                        timestamps: None,
                        label: "guest dispatch",
                    });
                pass.set_pipeline(&work.pipeline);
                for binding in &work.bindings {
                    pass.bind(binding.slot, binding.binding());
                }
                match work.arguments {
                    modern::DispatchArguments::Direct([x, y, z]) => pass.dispatch(x, y, z),
                    modern::DispatchArguments::Indirect(buffer) => {
                        pass.dispatch_indirect(buffer.buffer.slice(buffer.range));
                    }
                }
                drop(pass);
                for alias in work
                    .bindings
                    .iter()
                    .filter_map(modern::BoundSlot::image_alias)
                {
                    alias.copy(self.encoder(), true);
                }
            }
            Command::Resolve {
                source,
                destination,
            } => self.encoder().resolve(&source, &destination),
            Command::GenerateMips(view) => self.encoder().generate_mips(&view),
            Command::UploadImage {
                image,
                mip,
                layer,
                staged,
                extent,
            } => {
                self.encoder().copy_buffer_to_image(
                    BufferCopy {
                        buffer: staged.buffer(),
                        offset: 0,
                        row_pitch: staged.pitch(),
                        rows: 0,
                    },
                    ImageCopy {
                        image: &image,
                        mip,
                        layer,
                        origin: (0, 0, 0),
                    },
                    extent,
                );
                self.retain_upload(staged);
            }
            Command::ReadImage {
                image,
                mip,
                layer,
                buffer,
                row_pitch,
                extent,
            } => {
                self.encoder().copy_image_to_buffer(
                    ImageCopy {
                        image: &image,
                        mip,
                        layer,
                        origin: (0, 0, 0),
                    },
                    BufferCopy {
                        buffer: &buffer,
                        offset: 0,
                        row_pitch,
                        rows: 0,
                    },
                    extent,
                );
            }

            Command::ModernTransfer(transfer) => self.transfer(*transfer),
            Command::Complete(completion) => {
                if self.encoder.is_some() {
                    let token = self.submit(None)?;
                    self.queue
                        .on_complete(token, Box::new(move || completion.finish()));
                } else if self.last_submitted > Token(0) {
                    self.queue
                        .on_complete(self.last_submitted, Box::new(move || completion.finish()));
                } else {
                    completion.finish();
                }
            }
            Command::Timestamp(slot) => self.timestamp(slot)?,
            Command::ReadQuery {
                slot,
                destination,
                offset,
            } => {
                self.encoder().resolve_queries(
                    &slot.set,
                    slot.index..slot.index + 1,
                    &destination,
                    offset,
                );
            }
            Command::Upload {
                source,
                pitch,
                image,
                mip,
                rect,
            } => {
                let (image, _, _) = self.image(&image)?;
                let source_bytes = match &source {
                    UploadSource::Ring(bytes) => slice(*bytes, &self.chunks[chunk].spans),
                    UploadSource::Staged(staged) => staged.buffer().slice(0..staged.len() as u64),
                };
                self.encoder.as_mut().unwrap().copy_buffer_to_image(
                    BufferCopy {
                        buffer: source_bytes.buffer,
                        offset: source_bytes.offset,
                        row_pitch: pitch,
                        rows: rect.h,
                    },
                    ImageCopy {
                        image: &image,
                        mip,
                        layer: 0,
                        origin: (rect.x, rect.y, 0),
                    },
                    extent(rect),
                );
                if let UploadSource::Staged(staged) = source {
                    self.retain_upload(staged);
                }
            }
            Command::CopyFront { swap, destination } => {
                let backing = swap.owner.lock().unwrap();
                self.encoder().copy_image(
                    ImageCopy {
                        image: backing.front(),
                        mip: 0,
                        layer: 0,
                        origin: (0, 0, 0),
                    },
                    ImageCopy {
                        image: &destination,
                        mip: 0,
                        layer: 0,
                        origin: (0, 0, 0),
                    },
                    destination.desc().size,
                );
            }
            Command::Copy {
                source,
                rect,
                destination,
                at,
            } => {
                let (source, _, mip) = self.image(&source)?;
                let (destination, _, destination_mip) = self.image(&destination)?;
                self.encoder().copy_image(
                    ImageCopy {
                        image: &source,
                        mip,
                        layer: 0,
                        origin: (rect.x, rect.y, 0),
                    },
                    ImageCopy {
                        image: &destination,
                        mip: destination_mip,
                        layer: 0,
                        origin: (at.0, at.1, 0),
                    },
                    extent(rect),
                );
            }
            Command::DiscardDepth(depth) => self.track_depth(&depth).discard(),
            Command::Readback {
                image,
                regions,
                into,
                done,
            } => {
                let (image, _, mip) = self.image(&image)?;
                let mut offset = 0;
                for rect in regions {
                    self.encoder().copy_image_to_buffer(
                        ImageCopy {
                            image: &image,
                            mip,
                            layer: 0,
                            origin: (rect.x, rect.y, 0),
                        },
                        BufferCopy {
                            buffer: &into,
                            offset,
                            row_pitch: rect.w * 4,
                            rows: rect.h,
                        },
                        extent(rect),
                    );
                    offset += u64::from(rect.w) * u64::from(rect.h) * 4;
                }
                let token = self.submit(None)?;
                self.queue.on_complete(token, done);
            }
            Command::Submit => {
                let token = if self.encoder.is_some() {
                    self.submit(None)?
                } else {
                    self.last_submitted
                };
                if token > self.completed {
                    // A producer waiting for a software slot may have no more
                    // commands to publish until this boundary retires.
                    self.queue
                        .on_complete(token, retirement_wake(self.wake.clone()));
                }
            }
            Command::PresentSwap {
                image,
                base_video,
                damage,
                serial,
                present_seq,
                video,
                windows,
            } => {
                self.expansion.begin_frame();
                let (raw, _, _) = self.image(&image)?;
                let mut swap = match &image.storage {
                    Storage::Fixed { .. } => SwapImage::Private(raw),
                    Storage::Swap(swap) => swap.owner.lock().unwrap().take_present(),
                };
                let presentable = match &mut swap {
                    SwapImage::Presentable(image) => Some(image),
                    _ => None,
                };
                if presentable.is_some() {
                    let ready = self.submit(presentable)?;
                    self.wake.record_present_token(present_seq, ready);
                    if let Storage::Swap(backing) = &image.storage {
                        backing
                            .owner
                            .lock()
                            .unwrap()
                            .presented(&swap, &damage, serial);
                    }
                    self.presenter.present(
                        &mut self.queue,
                        Frame {
                            serial,
                            base: Base::Gpu {
                                image: swap,
                                base_video,
                                damage,
                                ready,
                            },
                            video,
                            windows,
                            published_at: Instant::now(),
                        },
                    );
                } else {
                    // Private swap images are sampled by display stages on the same
                    // queue. Stage the open encoder so display passes submit in the
                    // same command buffer (1 submit per frame instead of 2).
                    if let Some(encoder) = self.encoder.take() {
                        self.queue.stage_encoder(encoder);
                    }
                    if let Storage::Swap(backing) = &image.storage {
                        backing
                            .owner
                            .lock()
                            .unwrap()
                            .presented(&swap, &damage, serial);
                    }
                    let prev_token = self.queue.last_submitted_token();
                    self.presenter.present(
                        &mut self.queue,
                        Frame {
                            serial,
                            base: Base::Gpu {
                                image: swap,
                                base_video,
                                damage,
                                ready: Token(0),
                            },
                            video,
                            windows,
                            published_at: Instant::now(),
                        },
                    );
                    let ready = match self.queue.take_staged_outcome(prev_token) {
                        adv_gpu::queue::StagedOutcome::StillStaged(encoder) => {
                            self.encoder = Some(*encoder);
                            self.submit(None)?
                        }
                        adv_gpu::queue::StagedOutcome::Submitted(submitted) => {
                            self.finish_submit(submitted);
                            submitted
                        }
                        adv_gpu::queue::StagedOutcome::ConsumedWithoutSubmit => {
                            return Err(adv_gpu::Error::DeviceLost(
                                "display failed after consuming staged guest encoder".into(),
                            ));
                        }
                        adv_gpu::queue::StagedOutcome::None => self.submit(None)?,
                    };
                    self.wake.record_present_token(present_seq, ready);
                }
                self.end_frame();
                if let Some(worker) = &self.worker {
                    worker.retire_frame();
                }
            }
            Command::Present {
                base,
                video,
                windows,
                serial,
            } => {
                self.expansion.begin_frame();
                let had_encoder = if let Some(encoder) = self.encoder.take() {
                    self.queue.stage_encoder(encoder);
                    true
                } else {
                    false
                };
                let prev_token = self.queue.last_submitted_token();
                self.presenter.present(
                    &mut self.queue,
                    Frame {
                        serial,
                        base,
                        video,
                        windows,
                        published_at: Instant::now(),
                    },
                );
                match self.queue.take_staged_outcome(prev_token) {
                    adv_gpu::queue::StagedOutcome::StillStaged(encoder) => {
                        self.encoder = Some(*encoder);
                        self.submit(None)?;
                    }
                    adv_gpu::queue::StagedOutcome::Submitted(submitted) => {
                        if had_encoder {
                            self.finish_submit(submitted);
                        }
                    }
                    adv_gpu::queue::StagedOutcome::ConsumedWithoutSubmit => {
                        return Err(adv_gpu::Error::DeviceLost(
                            "display failed after consuming staged guest encoder".into(),
                        ));
                    }
                    adv_gpu::queue::StagedOutcome::None => {
                        if had_encoder {
                            self.submit(None)?;
                        }
                    }
                }
                self.end_frame();
                if let Some(worker) = &self.worker {
                    worker.retire_frame();
                }
            }
            Command::Clear { .. } | Command::Draw(_) => unreachable!(),
        }
        Ok(())
    }
    fn draw_modern(
        &mut self,
        render: &modern::Render,
        pipeline: &adv_gpu::RenderPipeline,
    ) -> adv_gpu::Result<()> {
        #[cfg(test)]
        self.modern_passes.push((1, false));
        let draw = &render.draw;
        render.retain_uniforms(&mut self.uniforms);
        let predicated = draw
            .predicate
            .as_ref()
            .map(|predicate| {
                self.predicated_arguments(&draw.arguments, draw.index.is_some(), predicate)
            })
            .transpose()?;
        let arguments = predicated.as_ref().unwrap_or(&draw.arguments);
        draw_modern_pass(
            self.encoder(),
            (draw, pipeline),
            (&render.vertex, &render.fragment),
            arguments,
            render.statistics.as_ref(),
            (true, true),
        );
        Ok(())
    }

    fn predicated_arguments(
        &mut self,
        arguments: &modern::DrawArguments,
        indexed: bool,
        predicate: &modern::Predicate,
    ) -> adv_gpu::Result<modern::DrawArguments> {
        use adv_gpu::resource::{BufferDesc, BufferUsage, Memory};
        let device = self.queue.device();
        if self.predicate_pipeline.is_none() {
            let pipeline = utility_compute(
                device,
                "@group(3) @binding(0) var<storage, read_write> data: array<u32>;
                @compute @workgroup_size(1) fn main() {
                    let visible = (data[0] | data[1]) != 0u;
                    if visible == (data[2] != 0u) { data[4] = 0u; }
                }",
                0x15e1_552c_7626_1d91,
                vec![adv_gpu::pipeline::Binding {
                    slot: 0,
                    kind: adv_gpu::pipeline::BindingKind::StorageBuffer { writable: true },
                    stages: adv_gpu::pipeline::Stages::COMPUTE,
                }],
            )?;
            self.predicate_pipeline = Some(pipeline);
        }
        let pipeline = self.predicate_pipeline.as_ref().unwrap().clone();
        let size = if indexed { 20 } else { 16 };
        let buffer = device.create_buffer(&BufferDesc {
            size: 16 + size,
            usage: BufferUsage::INDIRECT | BufferUsage::STORAGE | BufferUsage::COPY_DST,
            memory: Memory::Device,
            label: "predicated draw arguments",
        })?;
        let encoder = self.encoder();
        let query = &predicate.query;
        encoder.resolve_queries(&query.set, query.index..query.index + 1, &buffer, 0);
        encoder.fill_buffer(buffer.slice(8..12), u32::from(predicate.inverted));
        match arguments {
            modern::DrawArguments::Direct {
                vertices,
                instances,
                base_vertex,
            } => {
                let last = if indexed {
                    *base_vertex as u32
                } else {
                    instances.start
                };
                for (i, word) in [
                    vertices.len() as u32,
                    instances.len() as u32,
                    vertices.start,
                    last,
                    instances.start,
                ][..(size / 4) as usize]
                    .iter()
                    .copied()
                    .enumerate()
                {
                    let start = 16 + i as u64 * 4;
                    encoder.fill_buffer(buffer.slice(start..start + 4), word);
                }
            }
            modern::DrawArguments::Indirect(source) => {
                encoder.copy_buffer(
                    source
                        .buffer
                        .slice(source.range.start..source.range.start + size),
                    &buffer,
                    16,
                );
            }
        }
        {
            let mut pass = encoder.compute_pass(&adv_gpu::encode::ComputePassDesc {
                timestamps: None,
                label: "draw predicate",
            });
            pass.set_pipeline(&pipeline);
            pass.bind(0, Bind::StorageBuffer(buffer.slice(0..16 + size)));
            pass.dispatch(1, 1, 1);
        }
        Ok(modern::DrawArguments::Indirect(modern::BufferRange {
            buffer,
            range: 16..16 + size,
        }))
    }

    fn timestamp(&mut self, slot: modern::QuerySlot) -> adv_gpu::Result<()> {
        if self.timestamp_pipeline.is_none() {
            self.timestamp_pipeline = Some(utility_compute(
                self.queue.device(),
                "@compute @workgroup_size(1) fn main() {}",
                0x0e3c_82a1_c6a0_8ade,
                Vec::new(),
            )?);
        }
        let pipeline = self.timestamp_pipeline.as_ref().unwrap().clone();
        self.encoder()
            .write_timestamp(&slot.set, slot.index, &pipeline)
    }

    fn track_depth<'a>(
        &mut self,
        depth: &'a Depth,
    ) -> std::sync::MutexGuard<'a, backing::DepthBacking> {
        let mut backing = depth.0.owner.lock().unwrap();
        if !backing.tracked {
            self.depths.push(Arc::downgrade(&depth.0));
            backing.tracked = true;
        }
        backing
    }
    fn end_frame(&mut self) {
        self.depths.retain(|depth| {
            depth
                .upgrade()
                .is_some_and(|depth| depth.owner.lock().unwrap().end_frame())
        });
    }
    fn finish_submit(&mut self, token: Token) {
        self.last_submitted = token;
        #[cfg(feature = "graphics-counters")]
        self.wake.submitted();
        for (pending, _) in self.uploads.iter_mut().rev().take(self.pending_uploads) {
            *pending = token;
        }
        self.pending_uploads = 0;
        if !self.uniforms.is_empty() {
            let windows = std::mem::take(&mut self.uniforms);
            self.uniform_retire.push_back((token, windows));
        }
    }
    fn submit(&mut self, image: Option<&mut adv_gpu::PresentImage>) -> adv_gpu::Result<Token> {
        let encoder = self
            .encoder
            .take()
            .unwrap_or_else(|| self.queue.encoder("submission boundary"));
        let token = if let Some(image) = image {
            self.queue.submit_present(encoder, &mut [image])?
        } else {
            self.queue.submit(encoder)?
        };
        self.finish_submit(token);
        Ok(token)
    }
    fn render(&mut self, run: &Run) -> adv_gpu::Result<()> {
        let Attachments { colors, depth } = self.target.as_ref().unwrap();
        let targets = colors.clone();
        let depth = depth.clone();
        let colors = targets
            .iter()
            .map(|image| self.image(image).map(|(_, view, _)| view))
            .collect::<adv_gpu::Result<arrayvec::ArrayVec<_, 8>>>()?;
        let depth_image = depth
            .as_ref()
            .map(|depth| {
                self.track_depth(depth)
                    .attachment(depth, self.queue.device(), &run.passes)
            })
            .transpose()?;
        // Swap acquisition can repair age with a copy, so it precedes the
        // render pass. Each bind below resolves the current view in place.
        for &(chunk, at) in &run.locations {
            if let Command::Draw(n) = &self.chunks[chunk].commands[at] {
                let range = self.chunks[chunk].draws[*n as usize].bindings.clone();
                for index in range {
                    if let Binding::Sampled(image) = &self.chunks[chunk].bindings[index as usize].1
                        && matches!(image.storage, Storage::Swap(_))
                    {
                        let image = image.clone();
                        self.image(&image)?;
                    }
                }
            }
        }
        self.encoder();
        for plan in &run.passes {
            let desc = RenderPassDesc {
                colors: colors
                    .iter()
                    .zip(&targets)
                    .map(|(view, image)| {
                        let mut load = plan.color.0;
                        if let Load::Clear(color) = &mut load {
                            if view.format() == adv_gpu::Format::B5g6r5Unorm {
                                let quantize = |value: f64, shift: u32, max: f64| {
                                    let channel = (value.clamp(0., 1.) * 255.).round() as u8;
                                    f64::from(channel >> shift) / max
                                };
                                color[0] = quantize(color[0], 3, 31.);
                                color[1] = quantize(color[1], 2, 63.);
                                color[2] = quantize(color[2], 3, 31.);
                                color[3] = 1.;
                            } else if image.alpha_mode() == AlphaMode::Opaque {
                                color[3] = 1.;
                            }
                        }
                        ColorAttachment {
                            view,
                            load,
                            store: plan.color.1,
                            resolve: None,
                        }
                    })
                    .collect(),
                depth_stencil: depth_image.as_ref().map(|image| DepthAttachment {
                    view: image.view(),
                    depth: plan.depth,
                    stencil: plan.stencil,
                    read_only: false,
                }),
                area: plan.area,
                timestamps: None,
                label: "guest pass",
            };
            #[cfg(test)]
            self.passes.push(PassRecord {
                area: desc.area,
                color: (desc.colors[0].load, desc.colors[0].store),
                depth: desc.depth_stencil.as_ref().map(|d| d.depth),
                stencil: desc.depth_stencil.as_ref().map(|d| d.stencil),
                transient: depth_image
                    .as_ref()
                    .is_some_and(|d| d.desc().usage.contains(adv_gpu::resource::Usage::TRANSIENT)),
            });
            let mut pass = self
                .encoder
                .as_mut()
                .unwrap()
                .render_pass_no_occlusion(&desc);
            let mut viewport = None;
            let mut scissor = None;
            let mut stencil = None;
            let mut blend = None;
            for &(chunk, at) in &run.locations[plan.ops.clone()] {
                let chunk = &self.chunks[chunk];
                let Command::Draw(n) = chunk.commands[at] else {
                    continue;
                };
                let d = &chunk.draws[n as usize];
                pass.set_pipeline(&d.pipeline);
                if viewport != Some(d.viewport) {
                    pass.set_viewport(
                        d.viewport[0],
                        d.viewport[1],
                        d.viewport[2],
                        d.viewport[3],
                        d.viewport[4],
                        d.viewport[5],
                    );
                    viewport = Some(d.viewport);
                }
                if scissor != Some(d.scissor) {
                    pass.set_scissor(d.scissor);
                    scissor = Some(d.scissor);
                }
                if stencil != Some(d.stencil_reference) {
                    pass.set_stencil_reference(d.stencil_reference);
                    stencil = Some(d.stencil_reference);
                }
                if blend != Some(d.blend_constant) {
                    pass.set_blend_constant(d.blend_constant);
                    blend = Some(d.blend_constant);
                }
                for (slot, binding) in
                    &chunk.bindings[d.bindings.start as usize..d.bindings.end as usize]
                {
                    match binding {
                        Binding::Uniform(bytes) => {
                            pass.bind(*slot, Bind::Uniform(slice(*bytes, &chunk.spans)))
                        }
                        Binding::Storage(bytes) => {
                            pass.bind(*slot, Bind::StorageBuffer(slice(*bytes, &chunk.spans)))
                        }
                        Binding::Buffer(buffer, range) => {
                            pass.bind(*slot, Bind::StorageBuffer(buffer.slice(range.clone())))
                        }
                        Binding::Sampler(sampler) => pass.bind(*slot, Bind::Sampler(sampler)),
                        Binding::Sampled(image) => match &image.storage {
                            Storage::Fixed { view, .. } => pass.bind(*slot, Bind::Sampled(view)),
                            Storage::Swap(swap) => pass.bind(
                                *slot,
                                Bind::Sampled(swap.owner.lock().unwrap().current_image().view()),
                            ),
                        },
                    }
                }
                if let Some((index, format)) = &d.index {
                    let bytes = match index {
                        Binding::Uniform(bytes) | Binding::Storage(bytes) => {
                            slice(*bytes, &chunk.spans)
                        }
                        Binding::Buffer(buffer, range) => buffer.slice(range.clone()),
                        _ => unreachable!("index binding"),
                    };
                    pass.set_index_buffer(bytes, *format);
                    pass.draw_indexed(d.vertices.clone(), d.base_vertex, d.instances.clone());
                } else {
                    pass.draw(d.vertices.clone(), d.instances.clone());
                }
            }
        }
        Ok(())
    }
}
fn utility_compute(
    device: &adv_gpu::Device,
    source: &str,
    identity: u64,
    bindings: Vec<adv_gpu::pipeline::Binding>,
) -> adv_gpu::Result<adv_gpu::ComputePipeline> {
    use adv_gpu::shader::{ShaderDesc, Source, Stage};
    let shader = device.create_shader(ShaderDesc {
        source: Source::Wgsl(source),
        identity,
        label: "guest utility",
    })?;
    device.create_compute_pipeline(
        &adv_gpu::pipeline::ComputePipelineDesc {
            entry: shader.entry("main", Stage::Compute)?,
            bindings,
            label: "guest utility",
        },
        None,
    )
}

fn slice(bytes: Bytes, spans: &[Span]) -> BufferSlice<'_> {
    let span = &spans[bytes.span as usize];
    let offset = span.offset() + u64::from(bytes.offset);
    span.buffer().slice(offset..offset + u64::from(bytes.len))
}
fn extent(rect: Rect) -> Extent {
    Extent {
        width: rect.w,
        height: rect.h,
        depth_or_layers: 1,
    }
}
fn begin_modern_pass<'a>(
    encoder: &'a mut Encoder,
    draw: &modern::ModernDraw,
    pipeline: &adv_gpu::RenderPipeline,
    chunk: (bool, bool),
    clears: Option<&pass::ModernClears>,
    depth_read_only: Option<bool>,
    occlusion: bool,
) -> adv_gpu::RenderPass<'a> {
    let desc = pass::modern_attachments(draw, chunk, clears, depth_read_only);
    let slots = draw
        .color_slots
        .unwrap_or_else(|| ((1u16 << desc.colors.len()) - 1) as u8);
    encoder.render_pass_for_pipeline_with_occlusion(&desc, slots, pipeline, occlusion)
}

pub(super) fn draw_modern_pass(
    encoder: &mut Encoder,
    (draw, pipeline): (&modern::ModernDraw, &adv_gpu::RenderPipeline),
    (vertex, fragment): (&[modern::BoundSlot], &[modern::BoundSlot]),
    arguments: &modern::DrawArguments,
    statistics: Option<&modern::QuerySlot>,
    chunk: (bool, bool),
) {
    let aliases = || fragment.iter().filter_map(modern::BoundSlot::image_alias);
    for alias in aliases() {
        alias.copy(encoder, false);
    }
    let mut pass = begin_modern_pass(
        encoder,
        draw,
        pipeline,
        chunk,
        None,
        None,
        draw.occlusion.is_some(),
    );
    encode_modern_draw(
        &mut pass,
        (draw, pipeline),
        (vertex, fragment),
        arguments,
        statistics,
    );
    drop(pass);
    for alias in aliases() {
        alias.copy(encoder, true);
    }
}

fn encode_modern_draw(
    pass: &mut adv_gpu::RenderPass<'_>,
    (draw, pipeline): (&modern::ModernDraw, &adv_gpu::RenderPipeline),
    (vertex, fragment): (&[modern::BoundSlot], &[modern::BoundSlot]),
    arguments: &modern::DrawArguments,
    statistics: Option<&modern::QuerySlot>,
) {
    #[cfg(target_vendor = "apple")]
    let _ = statistics;
    pass.set_pipeline(pipeline);
    let [x, y, w, h, min, max] = draw.viewport;
    pass.set_viewport(x, y, w, h, min, max);
    pass.set_scissor(pass::modern_scissor(draw.viewport, draw.scissor));
    pass.set_stencil_reference(draw.stencil_reference);
    pass.set_blend_constant(draw.blend_constant);
    let [constant, slope, clamp] = draw.depth_bias;
    pass.set_depth_bias(constant, slope, clamp);
    for binding in vertex {
        pass.bind_vertex(binding.slot, binding.binding());
    }
    for binding in fragment {
        pass.bind(binding.slot, binding.binding());
    }
    if let Some((index, format)) = &draw.index {
        pass.set_index_buffer(index.binding(), *format);
    }
    if let Some(query) = &draw.occlusion {
        pass.begin_occlusion(&query.set, query.index);
    }
    #[cfg(not(target_vendor = "apple"))]
    if let Some(query) = statistics {
        pass.begin_statistics(&query.set, query.index);
    }
    match arguments {
        modern::DrawArguments::Direct {
            vertices,
            instances,
            base_vertex,
        } => {
            if draw.index.is_some() {
                pass.draw_indexed(vertices.clone(), *base_vertex, instances.clone());
            } else {
                pass.draw(vertices.clone(), instances.clone());
            }
        }
        modern::DrawArguments::Indirect(buffer) => {
            pass.draw_indirect(
                buffer.buffer.slice(buffer.range.clone()),
                draw.index.is_some(),
            );
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    if statistics.is_some() {
        pass.end_statistics();
    }
    if draw.occlusion.is_some() {
        pass.end_occlusion();
    }
}

fn next_depth<'a>(
    depth: Option<&Depth>,
    commands: impl Iterator<Item = (&'a Command, &'a [Draw])>,
) -> pass::NextDepth {
    let Some(depth) = depth else {
        return pass::NextDepth::Keep;
    };
    let mut active = Some(depth.clone());
    for (command, draws) in commands {
        match command {
            Command::DiscardDepth(d) if Arc::ptr_eq(&d.0, &depth.0) => {
                return pass::NextDepth::Discarded;
            }
            Command::Target { depth, .. } => active = depth.clone(),
            Command::Clear {
                area,
                depth: clear_depth,
                stencil,
                ..
            } if active.as_ref().is_some_and(|d| Arc::ptr_eq(&d.0, &depth.0)) => {
                if clear_depth.is_some() && (stencil.is_some() || !depth.format().has_stencil()) {
                    return pass::NextDepth::Cleared(*area);
                }
                if clear_depth.is_some() || stencil.is_some() {
                    return pass::NextDepth::Keep;
                }
            }
            Command::Draw(n)
                if active.as_ref().is_some_and(|d| Arc::ptr_eq(&d.0, &depth.0))
                    && draws[*n as usize].uses_depth =>
            {
                return pass::NextDepth::Keep;
            }
            _ => {}
        }
    }
    pass::NextDepth::Keep
}
pub(super) struct Headless;
impl Presenter for Headless {
    fn presentable(&self, _: u32, _: u32) -> bool {
        false
    }
    fn present(&mut self, _: &mut Queue, _: Frame) {}
    fn service(&mut self, _: &mut Queue, _: Option<&crate::frame::Waker>) {}
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::{AlphaMode, DepthFormat};
    use super::*;
    use adv_gpu::encode::{Load, Store};
    use adv_gpu::pipeline as p;
    use adv_gpu::resource::{BufferDesc, BufferUsage, Memory, Usage};
    use adv_gpu::shader::{ShaderDesc, Source, Stage};
    use adv_gpu::{Device, Format};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(20);

    // spec: GFX-SAMPLER-4
    #[test]
    fn staged_uploads_are_retained_until_their_submission_completes() {
        let (mut gpu, queue, consumer) = super::super::resources::tests::open();
        let image = gpu.image(1, 1).unwrap();
        let staged = gpu
            .stage(4, 1, |write| {
                write(0, &[11, 22, 33, 44]);
                Ok::<(), ()>(())
            })
            .unwrap()
            .unwrap();
        let mut state = State::new(queue, Box::new(Headless), consumer.waker());
        state
            .command(
                Command::Upload {
                    source: UploadSource::Staged(staged),
                    pitch: 4,
                    image,
                    mip: 0,
                    rect: rect(0, 0, 1, 1),
                },
                0,
            )
            .unwrap();
        state.poll(&consumer).unwrap();
        assert_eq!(state.uploads.len(), 1);
        assert_eq!(state.pending_uploads, 1);
        let token = state.submit(None).unwrap();
        assert_eq!(state.uploads[0].0, token);
        assert_eq!(state.pending_uploads, 0);
        assert!(state.queue.wait(token, TIMEOUT).unwrap());
        state.poll(&consumer).unwrap();
        assert!(state.uploads.is_empty());
    }

    fn open() -> (Device, Queue) {
        open_with_granularity(None)
    }
    fn open_with_granularity(render_area_granularity: Option<(u32, u32)>) -> (Device, Queue) {
        match Device::open(&adv_gpu::queue::DeviceOptions {
            render_area_granularity,
            software: !cfg!(any(target_vendor = "apple", target_os = "android")),
            validation: !cfg!(target_os = "android"),
            label: "owner test",
            ..Default::default()
        }) {
            Ok(gpu) => gpu,
            Err(error) => panic!("device: {error}"),
        }
    }
    fn rect(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }
    fn fixed(image: adv_gpu::Image) -> Image {
        Image {
            storage: Storage::Fixed {
                view: image.view().clone(),
                image,
                level: None,
            },
            alpha: AlphaMode::Stored,
        }
    }
    fn image(device: &Device, w: u32, h: u32) -> Image {
        fixed(
            device
                .create_image(&backing::image_desc(
                    (w, h),
                    Format::Bgra8Unorm,
                    Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST | Usage::SAMPLED,
                ))
                .unwrap(),
        )
    }
    fn swap(w: u32, h: u32) -> Image {
        Image {
            storage: Storage::Swap(Arc::new(backing::Swap::new((w, h)))),
            alpha: AlphaMode::Stored,
        }
    }
    fn color(image: &Image) -> Command {
        Command::Target {
            colors: smallvec::smallvec![image.clone()],
            depth: None,
        }
    }
    fn clear(area: Rect, rgba: [f64; 4]) -> Command {
        Command::Clear {
            area,
            color: Some(rgba),
            depth: None,
            stencil: None,
        }
    }
    /// The cells of `image` the rectangles touch; none for an empty list.
    fn damage(image: &Image, rects: &[Rect]) -> crate::frame::Region {
        let mut region = crate::frame::Region::empty((image.width(), image.height()));
        for &r in rects {
            region.add(r);
        }
        region
    }
    fn whole(image: &Image) -> crate::frame::Region {
        crate::frame::Region::whole((image.width(), image.height()))
    }
    fn present(image: &Image, damage: crate::frame::Region, serial: u64) -> Command {
        Command::PresentSwap {
            image: image.clone(),
            base_video: None,
            damage,
            serial,
            present_seq: 0,
            video: Arc::from([]),
            windows: Arc::from([]),
        }
    }

    #[derive(Default)]
    struct Display {
        presentable: AtomicBool,
        frames: Mutex<VecDeque<Frame>>,
    }
    struct RecordingPresenter {
        display: Arc<Display>,
        notify: Option<mpsc::Sender<u64>>,
    }
    #[cfg(not(target_vendor = "apple"))]
    pub(in crate::gpu::native) fn swap_gpu() -> super::super::Gpu {
        let (device, queue) = open_with_granularity(Some((32, 32)));
        let display = Arc::new(Display::default());
        display
            .presentable
            .store(cfg!(target_os = "android"), Ordering::Release);
        let presenter = RecordingPresenter {
            display,
            notify: None,
        };
        super::super::Gpu::request_with_presenter(device, queue, Box::new(presenter)).unwrap()
    }
    impl Presenter for RecordingPresenter {
        fn presentable(&self, _: u32, _: u32) -> bool {
            self.display.presentable.load(Ordering::Acquire)
        }
        fn present(&mut self, _: &mut Queue, frame: Frame) {
            let serial = frame.serial;
            self.display.frames.lock().unwrap().push_back(frame);
            if let Some(notify) = &self.notify {
                notify.send(serial).unwrap();
            }
        }
        fn service(&mut self, queue: &mut Queue, wake: Option<&crate::frame::Waker>) {
            for reply in wake.map_or_else(Vec::new, |w| w.captures()) {
                let encoder = queue.encoder("owner poke");
                queue.submit(encoder).unwrap();
                reply.send(Err("owner serviced".into())).unwrap();
            }
        }
    }
    struct Harness {
        device: Device,
        state: State,
        producer: super::super::stream::Producer,
        consumer: Consumer,
        display: Arc<Display>,
    }
    impl Harness {
        fn new(device: Device, queue: Queue) -> Self {
            let (producer, consumer) = super::super::stream::channel(device.ring(4 << 20).unwrap());
            let display = Arc::new(Display::default());
            let state = State::new(
                queue,
                Box::new(RecordingPresenter {
                    display: display.clone(),
                    notify: None,
                }),
                consumer.waker(),
            );
            Self {
                device,
                state,
                producer,
                consumer,
                display,
            }
        }
        fn drain(&mut self) {
            while let Some(chunk) = self.consumer.try_next() {
                self.state.chunks.push_back(chunk);
                self.state.drain(&self.consumer).unwrap();
            }
        }
        fn read(&mut self, image: &Image) -> Vec<u8> {
            let buffer = self
                .device
                .create_buffer(&BufferDesc {
                    size: u64::from(image.width()) * u64::from(image.height()) * 4,
                    usage: BufferUsage::COPY_DST,
                    memory: Memory::Readback,
                    label: "test readback",
                })
                .unwrap();
            let (send, done) = mpsc::channel();
            self.producer.push(Command::Readback {
                image: image.clone(),
                regions: vec![rect(0, 0, image.width(), image.height())],
                into: buffer.clone(),
                done: Box::new(move || send.send(()).unwrap()),
            });
            self.drain();
            done.recv_timeout(TIMEOUT).unwrap();
            self.state.queue.poll().unwrap();
            let mut bytes = unsafe { buffer.mapped().unwrap().as_ref() }.to_vec();
            // As the guest readback does: RGBA storage (Android's presentable
            // format) comes back in the guest's BGRA order.
            let format = match &image.storage {
                Storage::Fixed { image, .. } => image.desc().format,
                Storage::Swap(_) => super::super::backing::swap_format(),
            };
            if format == Format::Rgba8Unorm {
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
            bytes
        }
        fn frame_image(&self, n: usize) -> adv_gpu::Image {
            let frames = self.display.frames.lock().unwrap();
            let Base::Gpu { image, .. } = &frames[n].base else {
                panic!("GPU frame")
            };
            match image {
                SwapImage::Private(i) => i.clone(),
                SwapImage::Presentable(i) => i.image().clone(),
            }
        }
    }
    fn pipeline(device: &Device) -> adv_gpu::RenderPipeline {
        pipeline_source(
            device,
            r#"
struct Color {rgba:vec4<f32>}
@group(0) @binding(0) var<uniform> color:Color;
@vertex fn vertex_main(@builtin(vertex_index) n:u32)->@builtin(position) vec4<f32> {
    let xy=array<vec2<f32>,3>(vec2<f32>(-1.0,-1.0),vec2<f32>(3.0,-1.0),vec2<f32>(-1.0,3.0));
    return vec4<f32>(xy[n],0.0,1.0);
}
@fragment fn fragment_main()->@location(0) vec4<f32> {return color.rgba;}
"#,
            vec![p::Binding {
                slot: 0,
                kind: p::BindingKind::UniformBuffer,
                stages: p::Stages::FRAGMENT,
            }],
        )
    }
    fn pipeline_source(
        device: &Device,
        source: &str,
        bindings: Vec<p::Binding>,
    ) -> adv_gpu::RenderPipeline {
        let shader = device
            .create_shader(ShaderDesc {
                identity: 17,
                label: "owner draw",
                source: Source::Wgsl(source),
            })
            .unwrap();
        device
            .create_render_pipeline(
                &p::RenderPipelineDesc {
                    vertex: shader.entry("vertex_main", Stage::Vertex).unwrap(),
                    fragment: Some(shader.entry("fragment_main", Stage::Fragment).unwrap()),
                    bindings,
                    primitive: p::Primitive {
                        topology: p::Topology::Triangles,
                        cull: p::Cull::None,
                        front_ccw: true,
                        wireframe: false,
                        unclipped_depth: false,
                    },
                    colors: [p::ColorTarget {
                        format: Format::Bgra8Unorm,
                        blend: None,
                        write_mask: 15,
                    }]
                    .into_iter()
                    .collect(),
                    depth_stencil: None,
                    samples: 1,
                    sample_mask: u32::MAX,
                    alpha_to_coverage: false,
                    label: "owner draw",
                },
                None,
            )
            .unwrap()
    }
    fn draw(pipeline: adv_gpu::RenderPipeline, area: Rect) -> Draw {
        Draw {
            pipeline,
            bindings: 0..0,
            index: None,
            vertices: 0..3,
            instances: 0..1,
            base_vertex: 0,
            viewport: [0., 0., 4., 4., 0., 1.],
            scissor: area,
            stencil_reference: 0,
            blend_constant: [0.; 4],
            area,
            writes_color: true,
            uses_depth: false,
            writes_depth: false,
            opaque: None,
        }
    }

    // spec: GFX-PASS-1, GFX-PASS-2, GFX-REC-1
    #[test]
    fn chunks_encode_clear_draw_copy_readback_and_present() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let source = image(&h.device, 4, 4);
        let destination = image(&h.device, 4, 4);
        h.producer.push(color(&source));
        h.producer.push(clear(rect(0, 0, 4, 4), [1., 0., 0., 1.]));
        let bytes = h
            .producer
            .bytes(
                16,
                h.device.caps().limits.uniform_offset_alignment,
                |bytes| bytes.copy_from_slice(bytemuck::cast_slice(&[0f32, 0., 1., 1.])),
            )
            .unwrap();
        let pipeline = pipeline(&h.device);
        let index = h
            .device
            .create_buffer(&BufferDesc {
                size: 12,
                usage: BufferUsage::INDEX,
                memory: Memory::Upload,
                label: "indices",
            })
            .unwrap();
        unsafe { index.mapped().unwrap().as_mut() }
            .copy_from_slice(bytemuck::cast_slice(&[0u32, 1, 2]));
        let mut d = draw(pipeline, rect(1, 1, 2, 2));
        d.index = Some((
            Binding::Buffer(index, 0..12),
            adv_gpu::encode::IndexFormat::U32,
        ));
        h.producer.draw(d, [(0, Binding::Uniform(bytes))]);
        h.producer.push(color(&destination));
        h.producer.push(clear(rect(0, 0, 4, 4), [0., 1., 0., 1.]));
        h.producer.push(Command::Copy {
            source: source.clone(),
            rect: rect(1, 1, 2, 2),
            destination: destination.clone(),
            at: (0, 0),
        });
        let pixels = h.read(&destination);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(
                    &pixels[(y * 4 + x) * 4..(y * 4 + x + 1) * 4],
                    if x < 2 && y < 2 {
                        &[255, 0, 0, 255]
                    } else {
                        &[0, 255, 0, 255]
                    }
                );
            }
        }
        let source_pixels = h.read(&source);
        assert_eq!(&source_pixels[..4], &[0, 0, 255, 255]);
        assert_eq!(&source_pixels[20..24], &[255, 0, 0, 255]);
        assert_eq!(h.state.passes[0].area, rect(0, 0, 4, 4));
        assert_eq!(
            h.state.passes[0].color,
            (Load::Clear([1., 0., 0., 1.]), Store::Store)
        );
        assert!(h.state.passes[0].depth.is_none());
        assert!(h.state.passes[0].stencil.is_none());
        assert!(!h.state.passes[0].transient);
        h.producer
            .push(present(&destination, whole(&destination), 7));
        h.drain();
        let Base::Gpu {
            image: SwapImage::Private(frame),
            ..
        } = &h.display.frames.lock().unwrap()[0].base
        else {
            panic!("private frame");
        };
        assert_eq!(
            frame.id(),
            match &destination.storage {
                Storage::Fixed { image, .. } => image.id(),
                _ => unreachable!(),
            }
        );
    }

    // spec: GFX-PASS-1
    #[test]
    fn a_run_crosses_chunks_and_small_clears_have_their_own_area() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = image(&h.device, 4, 4);
        h.producer.push(color(&image));
        h.producer.push(clear(rect(0, 0, 4, 4), [1., 0., 0., 1.]));
        let pipeline = pipeline(&h.device);
        for _ in 0..127 {
            let bytes = h
                .producer
                .bytes(
                    16,
                    h.device.caps().limits.uniform_offset_alignment,
                    |bytes| bytes.copy_from_slice(bytemuck::cast_slice(&[0f32, 0., 1., 1.])),
                )
                .unwrap();
            h.producer.draw(
                draw(pipeline.clone(), rect(0, 0, 4, 4)),
                [(0, Binding::Uniform(bytes))],
            );
        }
        assert!(
            h.read(&image)
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [255, 0, 0, 255])
        );
        assert_eq!(h.state.passes.len(), 1);
        h.producer.push(clear(rect(0, 0, 1, 1), [1., 0., 0., 1.]));
        let bytes = h
            .producer
            .bytes(
                16,
                h.device.caps().limits.uniform_offset_alignment,
                |bytes| bytes.copy_from_slice(bytemuck::cast_slice(&[0f32, 0., 1., 1.])),
            )
            .unwrap();
        h.producer.draw(
            draw(pipeline, rect(0, 0, 4, 4)),
            [(0, Binding::Uniform(bytes))],
        );
        h.read(&image);
        assert_eq!(h.state.passes.len(), 3);
        assert_eq!(h.state.passes[1].area, rect(0, 0, 1, 1));
        assert_eq!(h.state.passes[2].area, rect(0, 0, 4, 4));
    }

    // spec: GFX-REC-1
    #[test]
    fn software_and_d3d9_presents_keep_one_stream_order_and_video() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = image(&h.device, 4, 4);
        let video: Arc<[crate::frame::VideoPlane]> = Arc::from([]);
        for serial in 1..=6 {
            if serial % 2 == 0 {
                h.producer.push(color(&image));
                h.producer.push(clear(rect(0, 0, 4, 4), [1., 0., 0., 1.]));
                let mut command = present(&image, whole(&image), serial);
                let Command::PresentSwap { video: planes, .. } = &mut command else {
                    unreachable!()
                };
                *planes = video.clone();
                h.producer.push(command);
            } else {
                let slot = crate::frame::Slot::new(
                    &h.device,
                    4,
                    4,
                    16,
                    crate::surface::PixelFormat::Bgra32,
                )
                .unwrap();
                h.producer.push(Command::Present {
                    base: Base::Software {
                        slot,
                        format: crate::surface::PixelFormat::Bgra32,
                        palette: None,
                        damage: crate::frame::Region::whole((4, 4)),
                    },
                    video: video.clone(),
                    windows: Arc::from([]),
                    serial,
                });
            }
        }
        h.drain();
        let frames = h.display.frames.lock().unwrap();
        assert_eq!(frames.len(), 6);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.serial, i as u64 + 1);
            assert_eq!(matches!(frame.base, Base::Software { .. }), i % 2 == 0);
            assert!(Arc::ptr_eq(&frame.video, &video));
        }
    }

    // spec: GFX-REC-1
    #[test]
    fn a_full_ring_waits_for_owner_submission_then_completes() {
        let (device, queue) = open();
        let image = image(&device, 256, 128);
        let (mut producer, consumer) =
            super::super::stream::channel(device.ring(128 << 10).unwrap());
        let (send, events) = mpsc::channel();
        let producer_thread = std::thread::spawn(move || {
            let bytes = producer.bytes(128 << 10, 4, |bytes| bytes.fill(1)).unwrap();
            producer.push(Command::Upload {
                source: UploadSource::Ring(bytes),
                pitch: 1024,
                image: image.clone(),
                mip: 0,
                rect: rect(0, 0, 256, 128),
            });
            send.send(1).unwrap();
            let bytes = producer.bytes(128 << 10, 4, |bytes| bytes.fill(2)).unwrap();
            send.send(2).unwrap();
            producer.push(Command::Upload {
                source: UploadSource::Ring(bytes),
                pitch: 1024,
                image,
                mip: 0,
                rect: rect(0, 0, 256, 128),
            });
            producer.push(Command::Submit);
        });
        assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), 1);
        assert!(events.recv_timeout(Duration::from_millis(20)).is_err());
        let owner = std::thread::spawn(move || run(queue, consumer, Box::new(Headless), None));
        assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), 2);
        producer_thread.join().unwrap();
        owner.join().unwrap().unwrap();
    }

    // spec: DEV-FRAME-4
    #[test]
    fn flush_retires_without_more_commands() {
        let (device, queue) = open();
        let image = image(&device, 256, 128);
        let (mut producer, consumer) =
            super::super::stream::channel(device.ring(128 << 10).unwrap());
        let gate = producer.gate();
        let owner = Owner::start(
            queue,
            consumer,
            Box::new(Headless),
            Arc::new(super::super::record::WorkerShared::new()),
        )
        .unwrap();
        producer.push(color(&image));
        producer.push(clear(rect(0, 0, 256, 128), [1., 0., 0., 1.]));
        producer.push(Command::Submit);
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            let epoch = gate.retired_epoch();
            if gate.completed() > 0 {
                break;
            }
            gate.wait_retired_since(epoch);
        }
        let completed = gate.completed();
        drop(producer);
        drop(owner);
        assert!(completed > 0);
    }

    // spec: DEV-FRAME-4
    #[test]
    fn canceling_retirement_notification_wakes_the_owner() {
        let (device, _) = open();
        let (producer, consumer) = super::super::stream::channel(device.ring(128 << 10).unwrap());
        drop(retirement_wake(consumer.waker()));
        drop(producer);
        assert!(matches!(consumer.next(), super::super::stream::Next::Woken));
    }

    // spec: GFX-REC-5
    #[test]
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "android")),
        ignore = "presentable pools exist only on Apple and Android"
    )]
    fn swap_age_repair_and_role_changes_preserve_exact_content() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = swap(4, 4);
        h.display.presentable.store(true, Ordering::Release);
        h.producer.push(color(&image));
        h.producer.push(clear(rect(0, 0, 4, 4), [1., 0., 0., 1.]));
        h.producer.push(Command::Submit);
        h.drain();
        let rendered = h.state.image(&image).unwrap().0.id();
        h.producer.push(present(&image, whole(&image), 1));
        h.drain();
        let first = h.frame_image(0);
        assert_eq!(first.id(), rendered);
        h.producer.push(clear(rect(1, 1, 1, 1), [0., 0., 1., 1.]));
        h.producer
            .push(present(&image, damage(&image, &[rect(1, 1, 1, 1)]), 2));
        h.drain();
        assert_ne!(first.id(), h.frame_image(1).id());
        drop(h.display.frames.lock().unwrap().pop_front());
        h.producer.push(clear(rect(0, 0, 1, 1), [0., 1., 0., 1.]));
        h.producer
            .push(present(&image, damage(&image, &[rect(0, 0, 1, 1)]), 3));
        h.drain();
        let current = h.frame_image(1);
        assert_eq!(current.id(), first.id());
        let expected = h.read(&fixed(current));
        for y in 0..4 {
            for x in 0..4 {
                let p = &expected[(y * 4 + x) * 4..(y * 4 + x + 1) * 4];
                assert_eq!(
                    p,
                    if x == 0 && y == 0 {
                        &[0, 255, 0, 255]
                    } else if x == 1 && y == 1 {
                        &[255, 0, 0, 255]
                    } else {
                        &[0, 0, 255, 255]
                    }
                );
            }
        }
        h.display.presentable.store(false, Ordering::Release);
        assert_eq!(h.read(&image), expected);
        h.producer.push(present(&image, damage(&image, &[]), 4));
        h.drain();
        let private = h.frame_image(2);
        assert_eq!(h.read(&fixed(private.clone())), expected);
        h.display.presentable.store(true, Ordering::Release);
        assert_eq!(h.read(&image), expected);
        h.producer.push(present(&image, damage(&image, &[]), 5));
        h.drain();
        let last = h.frame_image(3);
        assert_ne!(last.id(), private.id());
        assert_eq!(h.read(&fixed(last)), expected);
    }

    // spec: GFX-REC-5
    #[test]
    fn swap_repair_preserves_split_bands_and_their_neighbours() {
        let (device, queue) = open_with_granularity(Some((32, 32)));
        let mut h = Harness::new(device, queue);
        h.display
            .presentable
            .store(cfg!(target_os = "android"), Ordering::Release);
        let image = swap(320, 180);
        h.producer.push(color(&image));
        h.producer
            .push(clear(rect(0, 0, 320, 180), [1., 0., 0., 1.]));
        h.producer.push(present(&image, whole(&image), 1));
        let bands = [
            rect(0, 0, 320, 40),
            rect(56, 40, 80, 8),
            rect(0, 128, 320, 8),
            rect(240, 136, 48, 8),
        ];
        for &band in &bands {
            h.producer.push(clear(band, [0., 1., 0., 1.]));
        }
        h.producer.push(present(&image, damage(&image, &bands), 2));
        h.drain();
        let first = h.frame_image(0).id();
        drop(h.display.frames.lock().unwrap().pop_front());
        // Reuse frame one's buffer without repainting either band.
        let patch = rect(8, 80, 8, 8);
        h.producer.push(clear(patch, [0., 0., 1., 1.]));
        h.producer
            .push(present(&image, damage(&image, &[patch]), 3));
        h.drain();
        let current = h.frame_image(1);
        assert_eq!(current.id(), first);
        let bytes = h.read(&fixed(current));
        assert_eq!(bytes.len(), 320 * 180 * 4);
        for (i, &pixel) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i as u32 % 320, i as u32 / 320);
            let inside = |r: &Rect| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y);
            let expected = if inside(&patch) {
                [255, 0, 0, 255]
            } else if bands.iter().any(inside) {
                [0, 255, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            assert_eq!(pixel, expected, "pixel {x},{y}");
        }
    }

    // spec: GFX-REC-5
    #[test]
    fn private_swaps_alternate_so_the_latest_frame_survives_the_next() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = swap(4, 4);
        let (red, green, blue) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]);
        let pixels = |bytes: &[u8], at: &dyn Fn(usize, usize) -> [u8; 4]| {
            for y in 0..4 {
                for x in 0..4 {
                    assert_eq!(bytes[(y * 4 + x) * 4..][..4], at(x, y), "pixel {x},{y}");
                }
            }
        };
        h.producer.push(color(&image));
        h.producer.push(clear(rect(0, 0, 4, 4), [1., 0., 0., 1.]));
        h.producer.push(present(&image, whole(&image), 1));
        h.producer.push(clear(rect(0, 0, 1, 1), [0., 1., 0., 1.]));
        h.producer
            .push(present(&image, damage(&image, &[rect(0, 0, 1, 1)]), 2));
        h.producer.push(clear(rect(1, 1, 1, 1), [0., 0., 1., 1.]));
        h.producer
            .push(present(&image, damage(&image, &[rect(1, 1, 1, 1)]), 3));
        h.drain();
        let (first, second, third) = (h.frame_image(0), h.frame_image(1), h.frame_image(2));
        assert_ne!(first.id(), second.id());
        assert_eq!(first.id(), third.id());
        // The third frame went to the first image, repaired from the second:
        // the second, the latest a display may keep waiting, is untouched.
        pixels(&h.read(&fixed(second)), &|x, y| {
            if (x, y) == (0, 0) { green } else { red }
        });
        pixels(&h.read(&fixed(third)), &|x, y| match (x, y) {
            (0, 0) => green,
            (1, 1) => blue,
            _ => red,
        });
    }

    // spec: GFX-REC-5
    #[test]
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "android")),
        ignore = "presentable pools exist only on Apple and Android"
    )]
    fn an_exhausted_swap_pool_services_pokes_and_waits_for_compositor_release() {
        let (device, queue) = open();
        let image = swap(4, 4);
        let (mut producer, consumer) = super::super::stream::channel(device.ring(1 << 20).unwrap());
        let wake = consumer.waker();
        let display = Arc::new(Display::default());
        display.presentable.store(true, Ordering::Release);
        let (notify, frames) = mpsc::channel();
        let presenter = RecordingPresenter {
            display: display.clone(),
            notify: Some(notify),
        };
        let owner = std::thread::spawn(move || run(queue, consumer, Box::new(presenter), None));
        producer.push(color(&image));
        // One more present than the pool holds images.
        let images = u64::from(backing::SWAP_IMAGES);
        for serial in 1..=images + 1 {
            producer.push(clear(
                rect(0, 0, 4, 4),
                [0., 0., serial as f64 / (images + 1) as f64, 1.],
            ));
            producer.push(present(&image, whole(&image), serial));
        }
        for serial in 1..=images {
            assert_eq!(frames.recv_timeout(TIMEOUT).unwrap(), serial);
        }
        assert!(frames.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(
            wake.capture()
                .recv_timeout(TIMEOUT)
                .unwrap()
                .err()
                .as_deref(),
            Some("owner serviced")
        );
        assert!(frames.recv_timeout(Duration::from_millis(20)).is_err());
        drop(display.frames.lock().unwrap().pop_front());
        wake.poke();
        assert_eq!(frames.recv_timeout(TIMEOUT).unwrap(), images + 1);
        drop(producer);
        owner.join().unwrap().unwrap();
    }

    // spec: GFX-PASS-2
    #[test]
    fn depth_is_transient_until_stored_and_a_discard_keeps_its_image() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = image(&h.device, 4, 4);
        let depth = Depth(Arc::new(backing::DepthBuffer::new(
            (4, 4),
            DepthFormat::Depth24Stencil8,
        )));
        h.producer.push(Command::Target {
            colors: smallvec::smallvec![image.clone()],
            depth: Some(depth.clone()),
        });
        let clear_depth = || Command::Clear {
            area: rect(0, 0, 4, 4),
            color: Some([1.; 4]),
            depth: Some(1.),
            stencil: Some(0),
        };
        h.producer.push(clear_depth());
        h.producer.push(Command::DiscardDepth(depth.clone()));
        h.producer.push(present(&image, whole(&image), 1));
        h.drain();
        assert!(h.state.passes[0].transient);
        assert_eq!(
            h.state.passes[0].depth,
            Some((Load::Clear(1.), Store::DontCare))
        );
        assert_eq!(
            h.state.passes[0].stencil,
            Some((Load::Clear(0), Store::DontCare))
        );
        h.producer.push(clear_depth());
        h.producer.push(present(&image, whole(&image), 2));
        h.drain();
        assert!(!h.state.passes[1].transient);
        assert_eq!(
            h.state.passes[1].depth,
            Some((Load::Clear(1.), Store::Store))
        );
        h.producer.push(clear_depth());
        h.producer.push(Command::DiscardDepth(depth.clone()));
        h.producer.push(present(&image, whole(&image), 3));
        h.drain();
        assert!(!h.state.passes[2].transient);
        assert_eq!(h.state.depths.len(), 1);
        for _ in 0..backing::DEPTH_IDLE_FRAMES {
            h.state.end_frame();
        }
        assert!(h.state.depths.is_empty());
        h.producer.push(clear_depth());
        h.producer.push(Command::DiscardDepth(depth));
        h.producer.push(present(&image, whole(&image), 4));
        h.drain();
        assert!(h.state.passes[3].transient);
        assert_eq!(
            h.state.passes[2].depth,
            Some((Load::Clear(1.), Store::DontCare))
        );
    }

    // spec: GFX-INPUT-7, GFX-INPUT-1
    #[test]
    fn indexed_and_nonindexed_draws_fetch_each_instances_stream_data() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let pipeline = pipeline_source(
            &h.device,
            r#"
struct Instance {offset:vec4<f32>,color:vec4<f32>}
@group(3) @binding(0) var<storage,read> positions:array<vec2<f32>>;
@group(3) @binding(1) var<storage,read> instances:array<Instance>;
struct Output {@builtin(position) position:vec4<f32>,@location(0) color:vec4<f32>}
@vertex fn vertex_main(@builtin(vertex_index) v:u32,@builtin(instance_index) i:u32)->Output {
    var out:Output;
    out.position=vec4<f32>(positions[v]*vec2<f32>(0.5,1.0)+instances[i].offset.xy,0.0,1.0);
    out.color=instances[i].color;return out;
}
@fragment fn fragment_main(in:Output)->@location(0) vec4<f32> {return in.color;}
"#,
            [0, 1]
                .map(|slot| p::Binding {
                    slot,
                    kind: p::BindingKind::StorageBuffer { writable: false },
                    stages: p::Stages::VERTEX,
                })
                .to_vec(),
        );
        let positions: [f32; 12] = [-1., -1., 1., -1., 1., 1., -1., -1., 1., 1., -1., 1.];
        let instances: [f32; 16] = [
            -0.5, 0., 0., 0., 1., 0., 0., 1., 0.5, 0., 0., 0., 0., 0., 1., 1.,
        ];
        for indexed in [false, true] {
            let target = image(&h.device, 4, 4);
            h.producer.push(color(&target));
            h.producer.push(clear(rect(0, 0, 4, 4), [0.; 4]));
            let align = h.device.caps().limits.storage_offset_alignment.max(32);
            let instance_at = 48u32.next_multiple_of(align);
            let index_at = instance_at + 64;
            let data = h
                .producer
                .bytes(index_at + 24, align, |bytes| {
                    bytes[..48].copy_from_slice(bytemuck::cast_slice(&positions));
                    bytes[instance_at as usize..index_at as usize]
                        .copy_from_slice(bytemuck::cast_slice(&instances));
                    bytes[index_at as usize..]
                        .copy_from_slice(bytemuck::cast_slice(&[0u32, 1, 2, 3, 4, 5]));
                })
                .unwrap();
            let part = |offset, len| Bytes {
                span: data.span,
                offset: data.offset + offset,
                len,
            };
            let mut d = draw(pipeline.clone(), rect(0, 0, 4, 4));
            d.vertices = 0..6;
            d.instances = 0..2;
            if indexed {
                d.index = Some((
                    Binding::Storage(part(index_at, 24)),
                    adv_gpu::encode::IndexFormat::U32,
                ));
            }
            h.producer.draw(
                d,
                [
                    (0, Binding::Storage(part(0, 48))),
                    (1, Binding::Storage(part(instance_at, 64))),
                ],
            );
            let pixels = h.read(&target);
            for y in 0..4 {
                for x in 0..4 {
                    assert_eq!(
                        &pixels[(y * 4 + x) * 4..(y * 4 + x + 1) * 4],
                        if x < 2 {
                            &[0, 0, 255, 255]
                        } else {
                            &[255, 0, 0, 255]
                        },
                        "indexed={indexed}, ({x}, {y})"
                    );
                }
            }
        }
    }

    // spec: GFX-PASS-2
    #[test]
    fn a_queued_depth_clear_avoids_storing_the_preceding_chunk() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        let image = image(&h.device, 4, 4);
        let depth = Depth(Arc::new(backing::DepthBuffer::new(
            (4, 4),
            DepthFormat::Depth24Stencil8,
        )));
        let clear_depth = || Command::Clear {
            area: rect(0, 0, 4, 4),
            color: Some([1.; 4]),
            depth: Some(1.),
            stencil: Some(0),
        };
        h.producer.push(Command::Target {
            colors: smallvec::smallvec![image.clone()],
            depth: Some(depth.clone()),
        });
        h.producer.push(clear_depth());
        h.producer.push(Command::Submit);
        h.producer.push(clear_depth());
        h.producer.push(Command::DiscardDepth(depth));
        h.producer.push(present(&image, whole(&image), 1));
        h.drain();
        assert_eq!(h.state.passes.len(), 2);
        for pass in &h.state.passes {
            assert_eq!(pass.depth, Some((Load::Clear(1.), Store::DontCare)));
            assert_eq!(pass.stencil, Some((Load::Clear(0), Store::DontCare)));
            assert!(pass.transient);
        }
    }

    #[test]
    fn empty_submit_and_complete_reuse_last_submission() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        assert_eq!(h.state.last_submitted, Token(0));

        // Before any real work is submitted, Submit is a no-op and Complete finishes immediately.
        h.state.command(Command::Submit, 0).unwrap();
        assert_eq!(h.state.last_submitted, Token(0));

        let (send0, recv0) = mpsc::channel();
        h.state
            .command(
                Command::Complete(super::super::stream::Completion::new(send0, None)),
                0,
            )
            .unwrap();
        assert_eq!(recv0.try_recv(), Ok(()));
        assert_eq!(h.state.last_submitted, Token(0));

        // Encode real GPU work and submit once.
        let target = image(&h.device, 4, 4);
        h.producer.push(color(&target));
        h.producer
            .push(clear(rect(0, 0, 4, 4), [0.25, 0.5, 0.75, 1.0]));
        h.producer.push(Command::Submit);
        h.drain();
        let first_token = h.state.last_submitted;
        assert!(first_token > Token(0));
        assert!(h.state.encoder.is_none());

        // Subsequent empty Submit and Complete reuse last_submitted without submitting a new buffer.
        h.state.command(Command::Submit, 0).unwrap();
        assert_eq!(h.state.last_submitted, first_token);

        let (send1, recv1) = mpsc::channel();
        h.state
            .command(
                Command::Complete(super::super::stream::Completion::new(send1, None)),
                0,
            )
            .unwrap();
        assert_eq!(h.state.last_submitted, first_token);
        recv1.recv_timeout(TIMEOUT).unwrap();
    }

    #[test]
    fn poke_mid_frame_does_not_close_or_submit_in_progress_work() {
        struct InspectPresenter {
            observed: mpsc::Sender<u64>,
        }
        impl Presenter for InspectPresenter {
            fn presentable(&self, _: u32, _: u32) -> bool {
                false
            }
            fn present(&mut self, _: &mut Queue, _: Frame) {}
            fn service(&mut self, queue: &mut Queue, wake: Option<&crate::frame::Waker>) {
                for reply in wake.map_or_else(Vec::new, |w| w.captures()) {
                    queue.wait_idle().unwrap();
                    let completed = queue.poll().unwrap().0;
                    self.observed.send(completed).unwrap();
                    reply.send(Err("inspected".into())).unwrap();
                }
            }
        }

        let (device, queue) = open();
        let (mut producer, consumer) = super::super::stream::channel(device.ring(1 << 20).unwrap());
        let wake = consumer.waker();
        let (tx, observed) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            run(
                queue,
                consumer,
                Box::new(InspectPresenter { observed: tx }),
                None,
            )
        });

        let buffer = device
            .create_buffer(&BufferDesc {
                size: 4,
                usage: BufferUsage::COPY_DST,
                memory: Memory::Readback,
                label: "poke test readback",
            })
            .unwrap();
        unsafe { buffer.mapped().unwrap().as_mut() }.fill(0);

        // Encode work that opens the encoder without submitting, then hand off the chunk.
        producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::FillBuffer {
                destination: modern::BufferRange {
                    buffer: buffer.clone(),
                    range: 0..4,
                },
                value: 0x1234_5678,
            },
        )));
        producer.flush_chunk();

        // Trigger Next::Woken mid-frame: it must service and poll without submitting in-progress work.
        let _ = wake.capture().recv_timeout(TIMEOUT).unwrap();
        assert_eq!(observed.recv_timeout(TIMEOUT).unwrap(), 0);

        // Now explicitly complete and verify the encoded work finishes intact.
        let (done_tx, done_rx) = mpsc::channel();
        producer.push(Command::Complete(super::super::stream::Completion::new(
            done_tx, None,
        )));
        done_rx.recv_timeout(TIMEOUT).unwrap();
        let words: &[u32] = bytemuck::cast_slice(unsafe { buffer.mapped().unwrap().as_ref() });
        assert_eq!(words[0], 0x1234_5678);

        drop(producer);
        owner.join().unwrap().unwrap();
    }

    #[test]
    fn modern_batch_fuses_clears_and_batches_cross_chunk_indirect_msaa_and_readonly_depth() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);

        let vs = Arc::new(
            modern::ModernShader::wgsl(
                0x501,
                r#"
@vertex fn main(@builtin(vertex_index) n: u32) -> @builtin(position) vec4<f32> {
    let xy = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4<f32>(xy[n], 0.5, 1.0);
}
"#,
                "main",
                Stage::Vertex,
            )
            .unwrap(),
        );
        let fs_green = Arc::new(
            modern::ModernShader::wgsl(
                0x502,
                "@fragment fn main() -> @location(0) vec4<f32> { return vec4(0.0, 1.0, 0.0, 1.0); }",
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );
        let fs_blue = Arc::new(
            modern::ModernShader::wgsl(
                0x503,
                "@fragment fn main() -> @location(0) vec4<f32> { return vec4(0.0, 0.0, 1.0, 1.0); }",
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );
        let fs_sample_depth = Arc::new(
            modern::ModernShader::wgsl(
                0x504,
                r#"
@group(1) @binding(0) var depth_tex: texture_depth_2d;
@fragment fn main() -> @location(0) vec4<f32> {
    let d = textureLoad(depth_tex, vec2<i32>(0, 0), 0);
    return vec4(d, 0.0, 0.0, 1.0);
}
"#,
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );

        let make_pipeline = |device: &Device,
                             fs: &Arc<modern::ModernShader>,
                             format: Format,
                             depth_format: Option<Format>,
                             depth_write: bool,
                             samples: u32| {
            let bindings: Vec<_> = vs.layout().chain(fs.layout()).collect();
            device
                .create_render_pipeline(
                    &p::RenderPipelineDesc {
                        vertex: vs.entry(device).unwrap(),
                        fragment: Some(fs.entry(device).unwrap()),
                        bindings,
                        primitive: p::Primitive {
                            topology: p::Topology::Triangles,
                            cull: p::Cull::None,
                            front_ccw: true,
                            wireframe: false,
                            unclipped_depth: false,
                        },
                        colors: [p::ColorTarget {
                            format,
                            blend: None,
                            write_mask: 15,
                        }]
                        .into_iter()
                        .collect(),
                        depth_stencil: depth_format.map(|format| p::DepthStencil {
                            format,
                            depth_compare: p::Compare::LessEqual,
                            depth_write,
                            stencil: None,
                            stencil_read_mask: 0,
                            stencil_write_mask: 0,
                            depth_bias: false,
                        }),
                        samples,
                        sample_mask: u32::MAX,
                        alpha_to_coverage: false,
                        label: "modern batch test",
                    },
                    None,
                )
                .unwrap()
        };

        let make_draw = |fs: &Arc<modern::ModernShader>,
                         color_view: adv_gpu::ImageView,
                         depth: Option<modern::ModernDepth>,
                         samples: u32,
                         scissor: Rect,
                         arguments: modern::DrawArguments| {
            modern::ModernDraw {
                state_ids: [0; 4],
                vertex: vs.clone(),
                fragment: Some(fs.clone()),
                colors: [modern::ModernColor {
                    view: color_view,
                    blend: None,
                    write_mask: 15,
                    load: Load::Load,
                    store: Store::Store,
                }]
                .into_iter()
                .collect(),
                color_slots: Some(1),
                depth,
                samples,
                sample_mask: u32::MAX,
                inexact_sample_mask: false,
                alpha_to_coverage: false,
                primitive: p::Primitive {
                    topology: p::Topology::Triangles,
                    cull: p::Cull::None,
                    front_ccw: true,
                    wireframe: false,
                    unclipped_depth: false,
                },
                area: rect(0, 0, 4, 4),
                viewport: [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
                scissor,
                stencil_reference: 0,
                blend_constant: [0.0; 4],
                depth_bias: [0.0; 3],
                arguments,
                index: None,
                occlusion: None,
                predicate: None,
            }
        };

        // 1) Fuse leading ClearColor + ClearDepth and batch a direct draw (chunk 0)
        //    with an indirect draw (chunk 1) into one render pass.
        let target_img = h
            .device
            .create_image(&backing::image_desc(
                (4, 4),
                Format::Bgra8Unorm,
                Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST | Usage::SAMPLED,
            ))
            .unwrap();
        let depth_img = h
            .device
            .create_image(&adv_gpu::resource::ImageDesc {
                dimension: adv_gpu::resource::Dimension::D2,
                size: Extent {
                    width: 4,
                    height: 4,
                    depth_or_layers: 1,
                },
                format: Format::Depth32Float,
                mips: 1,
                samples: 1,
                usage: Usage::DEPTH_STENCIL | Usage::SAMPLED,
                view_formats: &[],
                label: "modern batch depth",
            })
            .unwrap();
        let depth_attachment = |read_only: bool| modern::ModernDepth {
            view: depth_img.view().clone(),
            state: p::DepthStencil {
                format: Format::Depth32Float,
                depth_compare: p::Compare::LessEqual,
                depth_write: !read_only,
                stencil: None,
                stencil_read_mask: 0,
                stencil_write_mask: 0,
                depth_bias: false,
            },
            depth: (Load::Load, Store::Store),
            stencil: (Load::None, Store::None),
            read_only,
        };

        let indirect_buf = h
            .device
            .create_buffer(&BufferDesc {
                size: 16,
                usage: BufferUsage::INDIRECT,
                memory: Memory::Upload,
                label: "indirect draw args",
            })
            .unwrap();
        unsafe { indirect_buf.mapped().unwrap().as_mut() }
            .copy_from_slice(bytemuck::cast_slice(&[3u32, 1, 0, 0]));

        let p_green = make_pipeline(
            &h.device,
            &fs_green,
            Format::Bgra8Unorm,
            Some(Format::Depth32Float),
            true,
            1,
        );
        let p_blue = make_pipeline(
            &h.device,
            &fs_blue,
            Format::Bgra8Unorm,
            Some(Format::Depth32Float),
            true,
            1,
        );
        let draw_direct = Box::new(modern::Render {
            draw: make_draw(
                &fs_green,
                target_img.view().clone(),
                Some(depth_attachment(false)),
                1,
                rect(0, 0, 2, 4),
                modern::DrawArguments::Direct {
                    vertices: 0..3,
                    instances: 0..1,
                    base_vertex: 0,
                },
            ),
            statistics: None,
            vertex: Default::default(),
            fragment: Default::default(),
        });
        let draw_indirect = Box::new(modern::Render {
            draw: make_draw(
                &fs_blue,
                target_img.view().clone(),
                Some(depth_attachment(false)),
                1,
                rect(2, 0, 1, 4),
                modern::DrawArguments::Indirect(modern::BufferRange {
                    buffer: indirect_buf,
                    range: 0..16,
                }),
            ),
            statistics: None,
            vertex: Default::default(),
            fragment: Default::default(),
        });

        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::ClearColor {
                view: target_img.view().clone(),
                value: [1.0, 0.0, 0.0, 1.0],
                area: None,
            },
        )));
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::ClearDepth {
                view: depth_img.view().clone(),
                depth: Some(1.0),
                stencil: None,
                area: None,
            },
        )));
        h.producer.push(Command::DrawModern(draw_direct, p_green));
        h.producer.flush_chunk();
        h.producer.push(Command::DrawModern(draw_indirect, p_blue));
        h.producer.flush_chunk();
        h.drain();

        let mut expected = if cfg!(target_vendor = "apple") {
            vec![(2, true)]
        } else {
            // Vulkan `can_share_pass` requires identical compiled pipelines.
            vec![(1, true), (1, false)]
        };
        assert_eq!(h.state.modern_passes, expected);
        let pixels = h.read(&fixed(target_img.clone()));
        // x=0..2 green, x=2 blue, x=3 cleared red (BGRA byte order).
        assert_eq!(&pixels[0..4], &[0, 255, 0, 255]);
        assert_eq!(&pixels[8..12], &[255, 0, 0, 255]);
        assert_eq!(&pixels[12..16], &[0, 0, 255, 255]);

        // 2) MSAA draws batch across chunks into a single pass.
        let msaa_img = h
            .device
            .create_image(&adv_gpu::resource::ImageDesc {
                dimension: adv_gpu::resource::Dimension::D2,
                size: Extent {
                    width: 4,
                    height: 4,
                    depth_or_layers: 1,
                },
                format: Format::Rgba8Unorm,
                mips: 1,
                samples: 4,
                usage: Usage::COLOR,
                view_formats: &[],
                label: "modern batch msaa",
            })
            .unwrap();
        let p_msaa = make_pipeline(&h.device, &fs_green, Format::Rgba8Unorm, None, false, 4);
        for x in [0, 2] {
            let render = Box::new(modern::Render {
                draw: make_draw(
                    &fs_green,
                    msaa_img.view().clone(),
                    None,
                    4,
                    rect(x, 0, 2, 4),
                    modern::DrawArguments::Direct {
                        vertices: 0..3,
                        instances: 0..1,
                        base_vertex: 0,
                    },
                ),
                statistics: None,
                vertex: Default::default(),
                fragment: Default::default(),
            });
            h.producer.push(Command::DrawModern(render, p_msaa.clone()));
            h.producer.flush_chunk();
        }
        h.drain();
        expected.push((2, false));
        assert_eq!(h.state.modern_passes, expected);

        // 3) Read-only depth sampled as SRV batches into a single pass.
        let p_ro = make_pipeline(
            &h.device,
            &fs_sample_depth,
            Format::Bgra8Unorm,
            Some(Format::Depth32Float),
            false,
            1,
        );
        let mut frag_slots = modern::SlotBindings::default();
        frag_slots.images.set(0, depth_img.view().clone());
        for x in [0, 2] {
            let render = Box::new(modern::Render {
                draw: make_draw(
                    &fs_sample_depth,
                    target_img.view().clone(),
                    Some(depth_attachment(true)),
                    1,
                    rect(x, 0, 2, 4),
                    modern::DrawArguments::Direct {
                        vertices: 0..3,
                        instances: 0..1,
                        base_vertex: 0,
                    },
                ),
                statistics: None,
                vertex: Default::default(),
                fragment: fs_sample_depth.compact(&frag_slots).unwrap(),
            });
            assert!(render.can_batch());
            h.producer.push(Command::DrawModern(render, p_ro.clone()));
        }
        h.producer.flush_chunk();
        h.drain();
        expected.push((2, false));
        assert_eq!(h.state.modern_passes, expected);
    }

    #[test]
    fn modern_batch_hoists_non_conflicting_transfers_and_preserves_war_hazards() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);

        let vs = Arc::new(
            modern::ModernShader::wgsl(
                0x601,
                r#"
@vertex fn main(@builtin(vertex_index) n: u32) -> @builtin(position) vec4<f32> {
    let xy = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4<f32>(xy[n], 0.5, 1.0);
}
"#,
                "main",
                Stage::Vertex,
            )
            .unwrap(),
        );
        let fs = Arc::new(
            modern::ModernShader::wgsl(
                0x602,
                r#"
@group(0) @binding(0) var<uniform> color: vec4<f32>;
@fragment fn main() -> @location(0) vec4<f32> {
    return color;
}
"#,
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );

        let bindings: Vec<_> = vs.layout().chain(fs.layout()).collect();
        let pipeline = h
            .device
            .create_render_pipeline(
                &p::RenderPipelineDesc {
                    vertex: vs.entry(&h.device).unwrap(),
                    fragment: Some(fs.entry(&h.device).unwrap()),
                    bindings,
                    primitive: p::Primitive {
                        topology: p::Topology::Triangles,
                        cull: p::Cull::None,
                        front_ccw: true,
                        wireframe: false,
                        unclipped_depth: false,
                    },
                    colors: [p::ColorTarget {
                        format: Format::Bgra8Unorm,
                        blend: None,
                        write_mask: 15,
                    }]
                    .into_iter()
                    .collect(),
                    depth_stencil: None,
                    samples: 1,
                    sample_mask: u32::MAX,
                    alpha_to_coverage: false,
                    label: "hoist test",
                },
                None,
            )
            .unwrap();

        let target_img = h
            .device
            .create_image(&backing::image_desc(
                (4, 4),
                Format::Bgra8Unorm,
                Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST | Usage::SAMPLED,
            ))
            .unwrap();

        let make_upload = |rgba: [f32; 4]| {
            let buf = h
                .device
                .create_buffer(&BufferDesc {
                    size: 16,
                    usage: BufferUsage::COPY_SRC,
                    memory: Memory::Upload,
                    label: "hoist src",
                })
                .unwrap();
            unsafe { buf.mapped().unwrap().as_mut() }.copy_from_slice(bytemuck::cast_slice(&rgba));
            buf
        };
        let make_ubo = || {
            h.device
                .create_buffer(&BufferDesc {
                    size: 16,
                    usage: BufferUsage::UNIFORM | BufferUsage::COPY_DST,
                    memory: Memory::Device,
                    label: "hoist dst",
                })
                .unwrap()
        };
        let make_draw = |ubo: &adv_gpu::Buffer, scissor: Rect| {
            let mut frag = modern::SlotBindings::default();
            frag.uniforms.set(
                0,
                modern::BufferRange {
                    buffer: ubo.clone(),
                    range: 0..16,
                }
                .into(),
            );
            Box::new(modern::Render {
                draw: modern::ModernDraw {
                    state_ids: [0; 4],
                    vertex: vs.clone(),
                    fragment: Some(fs.clone()),
                    colors: [modern::ModernColor {
                        view: target_img.view().clone(),
                        blend: None,
                        write_mask: 15,
                        load: Load::Load,
                        store: Store::Store,
                    }]
                    .into_iter()
                    .collect(),
                    color_slots: Some(1),
                    depth: None,
                    samples: 1,
                    sample_mask: u32::MAX,
                    inexact_sample_mask: false,
                    alpha_to_coverage: false,
                    primitive: p::Primitive {
                        topology: p::Topology::Triangles,
                        cull: p::Cull::None,
                        front_ccw: true,
                        wireframe: false,
                        unclipped_depth: false,
                    },
                    area: rect(0, 0, 4, 4),
                    viewport: [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
                    scissor,
                    stencil_reference: 0,
                    blend_constant: [0.0; 4],
                    depth_bias: [0.0; 3],
                    arguments: modern::DrawArguments::Direct {
                        vertices: 0..3,
                        instances: 0..1,
                        base_vertex: 0,
                    },
                    index: None,
                    occlusion: None,
                    predicate: None,
                },
                statistics: None,
                vertex: Default::default(),
                fragment: fs.compact(&frag).unwrap(),
            })
        };

        let red = make_upload([1.0, 0.0, 0.0, 1.0]);
        let green = make_upload([0.0, 1.0, 0.0, 1.0]);
        let blue = make_upload([0.0, 0.0, 1.0, 1.0]);
        let cyan = make_upload([0.0, 1.0, 1.0, 1.0]);
        let ubo_a = make_ubo();
        let ubo_b = make_ubo();

        // 1) Clear + CopyBuffer(ubo_a=red) + Draw(ubo_a, x=0..2)
        //    + CopyBuffer(ubo_b=green) [disjoint!] + Draw(ubo_b, x=2..4)
        //    Must hoist both copies and fuse clear + 2 draws into ONE pass!
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::ClearColor {
                view: target_img.view().clone(),
                value: [0.0, 0.0, 0.0, 1.0],
                area: None,
            },
        )));
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::CopyBuffer {
                source: modern::BufferRange {
                    buffer: red,
                    range: 0..16,
                },
                destination: ubo_a.clone(),
                offset: 0,
            },
        )));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_a, rect(0, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::CopyBuffer {
                source: modern::BufferRange {
                    buffer: green,
                    range: 0..16,
                },
                destination: ubo_b.clone(),
                offset: 0,
            },
        )));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_b, rect(2, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.flush_chunk();
        h.drain();
        assert_eq!(h.state.modern_passes, vec![(2, true)]);
        let pixels = h.read(&fixed(target_img.clone()));
        assert_eq!(&pixels[0..4], &[0, 0, 255, 255]); // red in BGRA
        assert_eq!(&pixels[8..12], &[0, 255, 0, 255]); // green in BGRA

        // 2) WAR hazard: Draw1 reads ubo_a (currently red), then CopyBuffer overwrites
        //    ubo_a with blue, then Draw2 reads ubo_a. Must NOT hoist the overwrite!
        h.state.modern_passes.clear();
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_a, rect(0, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::CopyBuffer {
                source: modern::BufferRange {
                    buffer: blue,
                    range: 0..16,
                },
                destination: ubo_a.clone(),
                offset: 0,
            },
        )));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_a, rect(2, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.flush_chunk();
        h.drain();
        assert_eq!(h.state.modern_passes, vec![(1, false), (1, false)]);
        let pixels = h.read(&fixed(target_img.clone()));
        assert_eq!(&pixels[0..4], &[0, 0, 255, 255]); // Draw1 still saw red
        assert_eq!(&pixels[8..12], &[255, 0, 0, 255]); // Draw2 saw blue

        // 3) Leading transfer WITHOUT a leading clear followed by 2 compatible draws
        //    must hoist the transfer and batch both draws into one pass.
        h.state.modern_passes.clear();
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::CopyBuffer {
                source: modern::BufferRange {
                    buffer: cyan,
                    range: 0..16,
                },
                destination: ubo_a.clone(),
                offset: 0,
            },
        )));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_a, rect(0, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_b, rect(2, 0, 2, 4)),
            pipeline.clone(),
        ));
        h.producer.flush_chunk();
        h.drain();
        assert_eq!(h.state.modern_passes, vec![(2, false)]);
        let pixels = h.read(&fixed(target_img.clone()));
        assert_eq!(&pixels[0..4], &[255, 255, 0, 255]); // cyan in BGRA
        assert_eq!(&pixels[8..12], &[0, 255, 0, 255]); // green in BGRA

        // 4) Partial clear fuses into a following draw whose scissor fits inside it,
        //    preserving pixels outside the partial clear area.
        h.state.modern_passes.clear();
        h.producer.push(Command::ModernTransfer(Box::new(
            modern::ModernTransfer::ClearColor {
                view: target_img.view().clone(),
                value: [1.0, 1.0, 1.0, 1.0],
                area: Some(rect(0, 0, 2, 4)),
            },
        )));
        h.producer.push(Command::DrawModern(
            make_draw(&ubo_a, rect(0, 0, 1, 4)),
            pipeline,
        ));
        h.producer.flush_chunk();
        h.drain();
        assert_eq!(h.state.modern_passes, vec![(1, true)]);
        let pixels = h.read(&fixed(target_img));
        assert_eq!(&pixels[0..4], &[255, 255, 0, 255]); // x=0 drawn cyan
        assert_eq!(&pixels[4..8], &[255, 255, 255, 255]); // x=1 cleared white
        assert_eq!(&pixels[8..12], &[0, 255, 0, 255]); // x=2 preserved green
    }

    #[test]
    fn private_swap_present_merges_display_pass_into_single_submission() {
        struct ComposingPresenter {
            submissions: Arc<std::sync::atomic::AtomicU64>,
        }
        impl Presenter for ComposingPresenter {
            fn presentable(&self, _: u32, _: u32) -> bool {
                false
            }
            fn present(&mut self, queue: &mut Queue, _frame: Frame) {
                let encoder = queue.encoder("display stage");
                let _ = queue.submit(encoder).unwrap();
                self.submissions
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            fn service(&mut self, _: &mut Queue, _: Option<&Waker>) {}
        }

        let (device, queue) = open();
        let submissions = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut h = Harness::new(device, queue);
        h.state.presenter = Box::new(ComposingPresenter {
            submissions: submissions.clone(),
        });
        let swap = Image {
            storage: Storage::Swap(Arc::new(backing::Swap::new((4, 4)))),
            alpha: AlphaMode::Stored,
        };
        let gate = h.producer.gate();
        let before = h.state.queue.last_submitted_token();
        h.producer.push(color(&swap));
        h.producer
            .push(clear(rect(0, 0, 4, 4), [0.25, 0.5, 0.75, 1.0]));
        h.producer.push(Command::PresentSwap {
            image: swap,
            base_video: None,
            damage: crate::frame::Region::whole((4, 4)),
            serial: 1,
            present_seq: 1,
            video: Arc::from([]),
            windows: Arc::from([]),
        });
        h.drain();
        let after = h.state.queue.last_submitted_token();
        assert_eq!(submissions.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            after.0,
            before.0 + 1,
            "guest rendering and display stage must share one submission"
        );
        assert_eq!(gate.present_token(1), Some(after.0));
    }

    #[test]
    fn failed_staged_present_reports_error_without_publishing_completion() {
        struct DroppingPresenter;
        impl Presenter for DroppingPresenter {
            fn presentable(&self, _: u32, _: u32) -> bool {
                false
            }
            fn present(&mut self, queue: &mut Queue, _frame: Frame) {
                // Consume the staged guest encoder and drop it without submitting
                // (simulating a display error mid-encode or during submit_present).
                let _encoder = queue.encoder("failing display stage");
            }
            fn service(&mut self, _: &mut Queue, _: Option<&Waker>) {}
        }

        let (device, queue) = open();
        let mut h = Harness::new(device, queue);
        h.state.presenter = Box::new(DroppingPresenter);
        let swap = Image {
            storage: Storage::Swap(Arc::new(backing::Swap::new((4, 4)))),
            alpha: AlphaMode::Stored,
        };
        let gate = h.producer.gate();
        let before = h.state.queue.last_submitted_token();
        h.producer.push(color(&swap));
        h.producer
            .push(clear(rect(0, 0, 4, 4), [0.25, 0.5, 0.75, 1.0]));
        h.producer.push(Command::PresentSwap {
            image: swap,
            base_video: None,
            damage: crate::frame::Region::whole((4, 4)),
            serial: 1,
            present_seq: 1,
            video: Arc::from([]),
            windows: Arc::from([]),
        });
        h.producer.flush_chunk();
        while let Some(chunk) = h.consumer.try_next() {
            h.state.chunks.push_back(chunk);
        }
        let err = h.state.drain(&h.consumer).unwrap_err();
        assert!(
            matches!(err, adv_gpu::Error::DeviceLost(_)),
            "expected DeviceLost when staged encoder is dropped, got {err:?}"
        );
        assert_eq!(h.state.queue.last_submitted_token(), before);
        assert_eq!(gate.present_token(1), None);
    }

    #[test]
    fn modern_batch_splits_three_way_depth_writer_and_reader_in_both_orders() {
        let (device, queue) = open();
        let mut h = Harness::new(device, queue);

        let vs = Arc::new(
            modern::ModernShader::wgsl(
                0x701,
                r#"
@vertex fn main(@builtin(vertex_index) n: u32) -> @builtin(position) vec4<f32> {
    let xy = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4<f32>(xy[n], 0.5, 1.0);
}
"#,
                "main",
                Stage::Vertex,
            )
            .unwrap(),
        );
        let fs_plain = Arc::new(
            modern::ModernShader::wgsl(
                0x702,
                r#"
@fragment fn main() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0, 1.0, 0.0, 1.0);
}
"#,
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );
        let fs_sample_depth = Arc::new(
            modern::ModernShader::wgsl(
                0x703,
                r#"
@group(1) @binding(0) var depth_tex: texture_depth_2d;
@fragment fn main() -> @location(0) vec4<f32> {
    let d = textureLoad(depth_tex, vec2<i32>(0, 0), 0);
    return vec4<f32>(d, 0.0, 0.0, 1.0);
}
"#,
                "main",
                Stage::Fragment,
            )
            .unwrap(),
        );

        let make_pipeline = |fs: &Arc<modern::ModernShader>, depth_write: bool| {
            let bindings: Vec<_> = vs.layout().chain(fs.layout()).collect();
            h.device
                .create_render_pipeline(
                    &p::RenderPipelineDesc {
                        vertex: vs.entry(&h.device).unwrap(),
                        fragment: Some(fs.entry(&h.device).unwrap()),
                        bindings,
                        primitive: p::Primitive {
                            topology: p::Topology::Triangles,
                            cull: p::Cull::None,
                            front_ccw: true,
                            wireframe: false,
                            unclipped_depth: false,
                        },
                        colors: [p::ColorTarget {
                            format: Format::Bgra8Unorm,
                            blend: None,
                            write_mask: 15,
                        }]
                        .into_iter()
                        .collect(),
                        depth_stencil: Some(p::DepthStencil {
                            format: Format::Depth32Float,
                            depth_write,
                            depth_compare: p::Compare::Always,
                            stencil: None,
                            stencil_read_mask: 0,
                            stencil_write_mask: 0,
                            depth_bias: false,
                        }),
                        samples: 1,
                        sample_mask: u32::MAX,
                        alpha_to_coverage: false,
                        label: "depth-order pipe",
                    },
                    None,
                )
                .unwrap()
        };
        let p_ro = make_pipeline(&fs_plain, false);
        let p_rw = make_pipeline(&fs_plain, true);
        let p_sample = make_pipeline(&fs_sample_depth, false);

        let target_img = h
            .device
            .create_image(&backing::image_desc(
                (4, 4),
                Format::Bgra8Unorm,
                Usage::COLOR | Usage::COPY_SRC,
            ))
            .unwrap();
        let depth_img = h
            .device
            .create_image(&backing::image_desc(
                (4, 4),
                Format::Depth32Float,
                Usage::DEPTH_STENCIL | Usage::SAMPLED,
            ))
            .unwrap();

        let mut frag_slots = modern::SlotBindings::default();
        frag_slots.images.set(0, depth_img.view().clone());

        let make_cmd = |read_only: bool, sample_depth: bool| {
            let (fs, pipeline, fragment) = if sample_depth {
                (
                    &fs_sample_depth,
                    p_sample.clone(),
                    fs_sample_depth.compact(&frag_slots).unwrap(),
                )
            } else if read_only {
                (&fs_plain, p_ro.clone(), Default::default())
            } else {
                (&fs_plain, p_rw.clone(), Default::default())
            };
            Command::DrawModern(
                Box::new(modern::Render {
                    draw: modern::ModernDraw {
                        state_ids: [0; 4],
                        vertex: vs.clone(),
                        fragment: Some(fs.clone()),
                        colors: [modern::ModernColor {
                            view: target_img.view().clone(),
                            blend: None,
                            write_mask: 15,
                            load: Load::Load,
                            store: Store::Store,
                        }]
                        .into_iter()
                        .collect(),
                        color_slots: Some(1),
                        depth: Some(modern::ModernDepth {
                            view: depth_img.view().clone(),
                            state: p::DepthStencil {
                                format: Format::Depth32Float,
                                depth_compare: p::Compare::Always,
                                depth_write: !read_only,
                                stencil: None,
                                stencil_read_mask: 0,
                                stencil_write_mask: 0,
                                depth_bias: false,
                            },
                            depth: (Load::Load, Store::Store),
                            stencil: (Load::None, Store::None),
                            read_only,
                        }),
                        samples: 1,
                        sample_mask: u32::MAX,
                        inexact_sample_mask: false,
                        alpha_to_coverage: false,
                        primitive: p::Primitive {
                            topology: p::Topology::Triangles,
                            cull: p::Cull::None,
                            front_ccw: true,
                            wireframe: false,
                            unclipped_depth: false,
                        },
                        area: rect(0, 0, 4, 4),
                        viewport: [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
                        scissor: rect(0, 0, 4, 4),
                        stencil_reference: 0,
                        blend_constant: [0.0; 4],
                        depth_bias: [0.0; 3],
                        arguments: modern::DrawArguments::Direct {
                            vertices: 0..3,
                            instances: 0..1,
                            base_vertex: 0,
                        },
                        index: None,
                        occlusion: None,
                        predicate: None,
                    },
                    statistics: None,
                    vertex: Default::default(),
                    fragment,
                }),
                pipeline,
            )
        };

        // Order A-B-C: RO(no-sample) -> RW(no-sample) -> RO(sample) across chunk boundary.
        h.producer.push(make_cmd(true, false));
        h.producer.push(make_cmd(false, false));
        h.producer.flush_chunk();
        h.producer.push(make_cmd(true, true));
        h.producer.flush_chunk();
        h.drain();
        assert!(
            h.state.modern_passes.iter().all(|&(draws, _)| draws <= 2),
            "A-B-C must split before sampling depth after a writer: {:?}",
            h.state.modern_passes
        );

        // Order A-C-B: RO(no-sample) -> RO(sample) -> RW(no-sample) across chunk boundary.
        h.state.modern_passes.clear();
        h.producer.push(make_cmd(true, false));
        h.producer.push(make_cmd(true, true));
        h.producer.flush_chunk();
        h.producer.push(make_cmd(false, false));
        h.producer.flush_chunk();
        h.drain();
        assert!(
            h.state.modern_passes.iter().all(|&(draws, _)| draws <= 2),
            "A-C-B must split before a depth writer after a depth reader: {:?}",
            h.state.modern_passes
        );

        // Also check `pass::modern_run` directly on both orderings.
        let acb_run = pass::modern_run(&[
            make_cmd(true, false),
            make_cmd(true, true),
            make_cmd(false, false),
        ]);
        if cfg!(target_vendor = "apple") {
            assert_eq!(acb_run, 2);
        } else {
            assert!(acb_run <= 2);
        }
        assert!(
            pass::modern_run(&[
                make_cmd(true, false),
                make_cmd(false, false),
                make_cmd(true, true),
            ]) <= 2
        );
    }
}
