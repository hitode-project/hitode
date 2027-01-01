//! Command lists own all input bytes. Descriptor sets are read at submission.
//! One queue orders transfers, graphics, compute and presentation. The owner's
//! completion marker is signaled by Queue::on_complete for its submission token.
use super::pipeline::{Descriptor, PUSH, Pipeline, STREAM, register};
use super::*;
use adv_device::gpu::{
    self, BufferWindow, DrawArguments, ImageRegion, ModernColor, ModernDepth, ModernDraw,
    ModernTransfer as Transfer, SlotBindings, StorageBinding,
};
use adv_gpu::{
    Extent, ImageView, Rect,
    encode::{IndexFormat, Load, Store},
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};

pub(super) enum Fence {
    Reset,
    Pending(Receiver<()>),
    Signaled,
}
impl Fence {
    fn poll(&mut self) -> Vk<bool> {
        if let Self::Pending(rx) = self {
            match rx.try_recv() {
                Ok(()) => *self = Self::Signaled,
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Err(Error::Status(-4)),
            }
        }
        Ok(matches!(self, Self::Signaled))
    }
}
pub(super) struct List {
    pool: u64,
    commands: Vec<Cmd>,
}
pub(super) struct Pass {
    colors: Vec<u32>,
    depth: Option<u32>,
    clear: Vec<bool>,
}
impl Pass {
    fn read(m: &SparseMemory, p: u64, extended: bool) -> Vk<Self> {
        let sub = wide(m, p + 40)?;
        let header = if extended { 16 } else { 0 };
        if word(m, p + 32)? != 1
            || word(m, sub + if extended { 28 } else { 8 })? != 0
            || wide(m, sub + header + 40)? != 0
        {
            return Err(Error::Status(-8));
        }
        let mut clear = Vec::new();
        for i in 0..u64::from(word(m, p + 20)?) {
            let d = wide(m, p + 24)? + i * if extended { 56 } else { 36 } + header;
            if word(m, d + 8)? != 1 {
                return Err(Error::Status(-8));
            }
            clear.push(word(m, d + 12)? == 1);
        }
        let mut colors = Vec::new();
        for i in 0..u64::from(word(m, sub + header + 24)?) {
            let index = word(
                m,
                wide(m, sub + header + 32)? + i * if extended { 32 } else { 8 } + header,
            )?;
            if index == u32::MAX {
                return Err(Error::Status(-8));
            }
            colors.push(index);
        }
        let d = wide(m, sub + header + 48)?;
        let depth = if d == 0 {
            None
        } else {
            Some(word(m, d + header)?).filter(|&n| n != u32::MAX)
        };
        Ok(Self {
            colors,
            depth,
            clear,
        })
    }
}

pub(super) struct Queries {
    set: Arc<adv_gpu::queue::QuerySet>,
    written: Vec<bool>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum BindPoint {
    Graphics,
    Compute,
}
impl BindPoint {
    fn from_vk(value: u32) -> Vk<Self> {
        match value {
            0 => Ok(Self::Graphics),
            1 => Ok(Self::Compute),
            _ => Err(Error::Status(-8)),
        }
    }
}

enum Cmd {
    Execute(u64),
    Timestamp(u64, u32),
    Reset(u64, u32, u32),
    Transfer(Box<Transfer>),
    Begin(Rect, Vec<ImageView>, Option<ImageView>),
    End,
    Pipeline(BindPoint, u64),
    Viewport([f32; 6]),
    Scissor(Rect),
    Index(BufferWindow, IndexFormat),
    Vertex(u32, gpu::BufferRange),
    Sets(BindPoint, u32, Vec<u64>, Vec<u32>),
    Push(u32, Vec<u8>),
    Draw(DrawArguments, bool),
    Dispatch([u32; 3]),
}
pub(super) fn rect(m: &SparseMemory, p: u64) -> Vk<Rect> {
    Ok(Rect {
        x: word(m, p)?,
        y: word(m, p + 4)?,
        w: word(m, p + 8)?,
        h: word(m, p + 12)?,
    })
}
pub(super) fn viewport(m: &SparseMemory, p: u64) -> Vk<[f32; 6]> {
    let mut v = [0f32; 6];
    m.read(p, bytemuck::cast_slice_mut(&mut v))?;
    Ok(v)
}
fn clear(m: &SparseMemory, p: u64) -> Vk<[f64; 4]> {
    let mut v = [0f32; 4];
    m.read(p, bytemuck::cast_slice_mut(&mut v))?;
    Ok(v.map(f64::from))
}
fn region(image: &adv_gpu::Image, m: &SparseMemory, p: u64, extent: u64) -> Vk<ImageRegion> {
    let mip = word(m, p + 4)?;
    let layer = word(m, p + 8)?;
    let layer_count = word(m, p + 12)?;
    let depth = word(m, extent + 8)?;
    let desc = image.desc();
    let depth_or_layers = if desc.dimension == adv_gpu::resource::Dimension::D3 {
        depth
    } else {
        let count = if layer_count == u32::MAX {
            desc.size.depth_or_layers.saturating_sub(layer)
        } else {
            layer_count
        };
        if count == 0
            || layer
                .checked_add(count)
                .is_none_or(|end| end > desc.size.depth_or_layers)
        {
            return Err(Error::Status(-8));
        }
        count
    };
    Ok(ImageRegion {
        image: image.clone(),
        mip,
        layer,
        origin: (word(m, p + 16)?, word(m, p + 20)?, word(m, p + 24)?),
        extent: Extent {
            width: word(m, extent)?,
            height: word(m, extent + 4)?,
            depth_or_layers,
        },
    })
}
fn handles(m: &SparseMemory, p: u64, count: u32) -> Vk<Vec<u64>> {
    (0..u64::from(count)).map(|i| wide(m, p + 8 * i)).collect()
}

impl State {
    pub(super) fn consume(&mut self, m: &SparseMemory, p: u64) -> Vk {
        for id in handles(m, wide(m, p + 24)?, word(m, p + 16)?)? {
            if self.semaphores.insert(id, false) != Some(true) {
                return Err(Error::Status(-4));
            }
        }
        Ok(())
    }

    fn submit(&mut self, m: &SparseMemory, count: u32, p: u64, fence: u64) -> Vk {
        for i in 0..u64::from(count) {
            let at = p + 72 * i;
            self.consume(m, at)?;
            for id in handles(m, wide(m, at + 48)?, word(m, at + 40)?)? {
                let list = self.commands.get(&id).ok_or(Error::Status(-4))?;
                list.execute(
                    &self.commands,
                    &mut self.gpu,
                    &self.pipelines,
                    &self.sets,
                    &self.resources,
                    &mut self.queries,
                )?;
            }
            for id in handles(m, wide(m, at + 64)?, word(m, at + 56)?)? {
                self.semaphores.insert(id, true);
            }
        }
        if fence != 0 {
            self.fences
                .insert(fence, Fence::Pending(self.gpu.completion()?));
        } else {
            self.gpu.flush()?;
        }
        Ok(())
    }

    pub(super) fn command(&mut self, api: Api, m: &mut SparseMemory, a: [u64; 10]) -> Vk<u64> {
        use Api::*;
        let [id, p, q, out, t, u, v, ..] = a;
        match api {
            CreateRenderPass | CreateRenderPass2 | CreateRenderPass2KHR => {
                let pass = Pass::read(m, p, api != CreateRenderPass)?;
                let id = self.id();
                self.passes.insert(id, pass);
                put(m, out, id)?;
            }
            DestroyRenderPass => {
                self.passes.remove(&p);
            }
            GetRenderAreaGranularity => {
                let (w, h) = self.gpu.device().caps().limits.render_area_granularity;
                put(m, q, [w, h])?;
            }
            CreateFramebuffer => {
                let views = handles(m, wide(m, p + 40)?, word(m, p + 32)?)?;
                let id = self.id();
                self.framebuffers.insert(id, views);
                put(m, out, id)?;
            }
            DestroyFramebuffer => {
                self.framebuffers.remove(&p);
            }
            CreateQueryPool => {
                let count = word(m, p + 24)?;
                if word(m, p + 20)? != 2
                    || !self
                        .gpu
                        .device()
                        .caps()
                        .features
                        .contains(adv_gpu::Features::TIMESTAMPS)
                {
                    return Err(Error::Status(-8));
                }
                let set = Arc::new(self.gpu.device().create_query_set(
                    adv_gpu::queue::QueryKind::Timestamp,
                    count.checked_mul(2).ok_or(Error::Status(-2))?,
                )?);
                let id = self.id();
                self.queries.insert(
                    id,
                    Queries {
                        set,
                        written: vec![false; count as usize],
                    },
                );
                put(m, out, id)?;
            }
            DestroyQueryPool => {
                self.queries.remove(&p);
            }
            ResetQueryPool | ResetQueryPoolEXT => {
                let pool = self.queries.get_mut(&p).ok_or(Error::Status(-4))?;
                pool.written[q as u32 as usize..][..out as u32 as usize].fill(false);
            }
            GetQueryPoolResults => {
                let pool = &self.queries[&p];
                let flags = a[7] as u32;
                let count = out as u32;
                let first = q as u32;
                let size = if flags & 1 != 0 { 8 } else { 4 };
                let available = flags & 4 != 0;
                let bytes = size * (1 + u64::from(available));
                if count == 0 {
                    return Ok(0);
                }
                if v.checked_mul(u64::from(count - 1))
                    .and_then(|x| x.checked_add(bytes))
                    .is_none_or(|n| n > t)
                {
                    return Err(Error::Status(-4));
                }
                let buffer = self
                    .gpu
                    .device()
                    .create_buffer(&adv_gpu::resource::BufferDesc {
                        size: u64::from(count) * 8,
                        usage: adv_gpu::resource::BufferUsage::COPY_DST,
                        memory: adv_gpu::resource::Memory::Readback,
                        label: "Vulkan timestamps",
                    })?;
                for i in 0..count {
                    let n = first + i;
                    if pool.written[n as usize] {
                        self.gpu.read_query(
                            gpu::QuerySlot {
                                set: pool.set.clone(),
                                index: 2 * n + 1,
                            },
                            buffer.clone(),
                            u64::from(i) * 8,
                        )?;
                    }
                }
                self.gpu
                    .completion()?
                    .recv()
                    .map_err(|_| Error::Status(-4))?;
                let mapping = buffer.mapped().ok_or(Error::Status(-4))?;
                // SAFETY: the owner has completed every timestamp copy. No
                // subsequent command uses this private readback allocation.
                let data = unsafe { mapping.as_ref() };
                let mut status = 0;
                for i in 0..count {
                    let ready = pool.written[(first + i) as usize];
                    let at = u + v * u64::from(i);
                    if ready {
                        let value =
                            bytemuck::pod_read_unaligned::<u64>(&data[i as usize * 8..][..8]);
                        let ns = (value as f64 * pool.set.period()) as u64;
                        m.write(at, &ns.to_le_bytes()[..size as usize])?;
                    } else {
                        status = 1;
                    }
                    if available {
                        m.write(at + size, &u64::from(ready).to_le_bytes()[..size as usize])?;
                    }
                }
                return Ok(status);
            }
            CreateSemaphore => {
                let id = self.id();
                self.semaphores.insert(id, false);
                put(m, out, id)?;
            }
            DestroySemaphore => {
                self.semaphores.remove(&p);
            }
            CreateFence => {
                let id = self.id();
                self.fences.insert(
                    id,
                    if word(m, p + 16)? & 1 != 0 {
                        Fence::Signaled
                    } else {
                        Fence::Reset
                    },
                );
                put(m, out, id)?;
            }
            DestroyFence => {
                self.fences.remove(&p);
            }
            ResetFences => {
                for id in handles(m, q, p as u32)? {
                    self.fences.insert(id, Fence::Reset);
                }
            }
            GetFenceStatus => {
                return Ok(u64::from(
                    !self.fences.get_mut(&p).ok_or(Error::Status(-4))?.poll()?,
                ));
            }
            WaitForFences => {
                let ids = handles(m, q, p as u32)?;
                let wait_all = out as u32 != 0;
                let start = Instant::now();
                let timeout = Duration::from_nanos(t);
                loop {
                    let mut count = 0;
                    let mut pending = None;
                    for id in &ids {
                        let fence = self.fences.get_mut(id).ok_or(Error::Status(-4))?;
                        if fence.poll()? {
                            count += 1;
                        } else if matches!(fence, Fence::Pending(_)) {
                            pending = Some(id);
                        }
                    }
                    if count == ids.len() || (!wait_all && count != 0) {
                        return Ok(0);
                    }
                    let remaining = timeout.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        return Ok(2);
                    }
                    let Some(id) = pending else {
                        return Err(Error::Yield);
                    };
                    let fence = self.fences.get_mut(id).unwrap();
                    let Fence::Pending(rx) = fence else {
                        unreachable!()
                    };
                    // Let other guest threads run during longer waits. A wait
                    // for any of several fences also checks the other tokens.
                    let slice = if !wait_all && ids.len() > 1 {
                        Duration::from_micros(50)
                    } else {
                        Duration::from_millis(1)
                    };
                    match rx.recv_timeout(remaining.min(slice)) {
                        Ok(()) => *fence = Fence::Signaled,
                        Err(RecvTimeoutError::Timeout) => return Err(Error::Yield),
                        Err(RecvTimeoutError::Disconnected) => return Err(Error::Status(-4)),
                    }
                }
            }
            QueueWaitIdle | DeviceWaitIdle => {
                self.gpu
                    .completion()?
                    .recv()
                    .map_err(|_| Error::Status(-4))?;
            }
            QueueSubmit => self.submit(m, p as u32, q, out)?,
            AllocateCommandBuffers => {
                let pool = wide(m, p + 16)?;
                for i in 0..u64::from(word(m, p + 28)?) {
                    let id = self.id();
                    self.commands.insert(
                        id,
                        List {
                            pool,
                            commands: Vec::new(),
                        },
                    );
                    put(m, q + 8 * i, id)?;
                }
            }
            FreeCommandBuffers => {
                for h in handles(m, out, q as u32)? {
                    self.commands.remove(&h);
                }
            }
            DestroyCommandPool => self.commands.retain(|_, l| l.pool != p),
            TrimCommandPool | TrimCommandPoolKHR => {
                for list in self.commands.values_mut().filter(|l| l.pool == p) {
                    list.commands.shrink_to_fit();
                }
            }
            ResetCommandPool => {
                for l in self.commands.values_mut().filter(|l| l.pool == p) {
                    l.commands.clear();
                }
            }
            BeginCommandBuffer | ResetCommandBuffer => self
                .commands
                .get_mut(&id)
                .ok_or(Error::Status(-4))?
                .commands
                .clear(),
            // The encoder derives image layouts and barriers from resource uses.
            EndCommandBuffer | CmdPipelineBarrier => {}
            _ => {
                let list = &mut self
                    .commands
                    .get_mut(&id)
                    .ok_or(Error::Status(-4))?
                    .commands;
                let r = &self.resources;
                let cmd = match api {
                    CmdExecuteCommands => {
                        for i in 0..p as u32 {
                            list.push(Cmd::Execute(wide(m, q + 8 * u64::from(i))?));
                        }
                        return Ok(0);
                    }
                    CmdResetQueryPool => Cmd::Reset(p, q as u32, out as u32),
                    CmdWriteTimestamp => Cmd::Timestamp(q, out as u32),
                    CmdUpdateBuffer => {
                        if out > 65536 || (q | out) & 3 != 0 {
                            return Err(Error::Status(-8));
                        }
                        let destination = r.range(p, q, out)?;
                        let source = self.gpu.capture_window(out as u32, |bytes| -> Vk {
                            m.read(t, bytes)?;
                            Ok(())
                        })?;
                        Cmd::Transfer(Box::new(Transfer::CopyBufferWindow {
                            source: BufferWindow::Captured(source),
                            destination: destination.into(),
                        }))
                    }
                    CmdCopyBuffer => {
                        for i in 0..out as u32 {
                            let at = t + 24 * u64::from(i);
                            let size = wide(m, at + 16)?;
                            let source = r.range(p, wide(m, at)?, size)?;
                            let dst = r.range(q, wide(m, at + 8)?, size)?;
                            list.push(Cmd::Transfer(Box::new(Transfer::CopyBuffer {
                                source,
                                destination: dst.buffer,
                                offset: dst.range.start,
                            })));
                        }
                        return Ok(0);
                    }
                    CmdCopyImage => {
                        for i in 0..u as u32 {
                            let at = v + 68 * u64::from(i);
                            let source = region(&r.images[&p], m, at, at + 56)?;
                            let destination = region(&r.images[&out], m, at + 28, at + 56)?;
                            list.push(Cmd::Transfer(Box::new(Transfer::CopyImage {
                                source,
                                destination,
                            })));
                        }
                        return Ok(0);
                    }
                    CmdCopyBufferToImage | CmdCopyImageToBuffer => {
                        let upload = api == CmdCopyBufferToImage;
                        let (buffer, image) = if upload { (p, q) } else { (out, p) };
                        for i in 0..t as u32 {
                            let at = u + 56 * u64::from(i);
                            let image = region(&r.images[&image], m, at + 16, at + 44)?;
                            let pitch = word(m, at + 8)?.max(image.extent.width)
                                * resources::texel(image.image.desc().format);
                            let rows = word(m, at + 12)?.max(image.extent.height);
                            let native = r.range(buffer, wide(m, at)?, u64::MAX)?;
                            let linear = gpu::TransferBuffer {
                                buffer: native.buffer,
                                offset: native.range.start,
                                row_pitch: pitch,
                                rows,
                            };
                            let copy = if upload {
                                Transfer::Upload {
                                    source: linear,
                                    destination: image,
                                }
                            } else {
                                Transfer::Download {
                                    source: image,
                                    destination: linear,
                                }
                            };
                            list.push(Cmd::Transfer(Box::new(copy)));
                        }
                        return Ok(0);
                    }
                    CmdClearColorImage => {
                        let image = r.images.get(&p).ok_or(Error::Status(-4))?;
                        let desc = image.desc();
                        let value = clear(m, out)?;
                        for i in 0..t as u32 {
                            let at = u + 20 * u64::from(i);
                            let base_mip = word(m, at + 4)?;
                            let level_count = word(m, at + 8)?;
                            let base_layer = word(m, at + 12)?;
                            let layer_count = word(m, at + 16)?;
                            let mip_end = if level_count == u32::MAX {
                                desc.mips
                            } else {
                                base_mip.checked_add(level_count).ok_or(Error::Status(-8))?
                            };
                            let layer_end = if layer_count == u32::MAX {
                                desc.size.depth_or_layers
                            } else {
                                base_layer
                                    .checked_add(layer_count)
                                    .ok_or(Error::Status(-8))?
                            };
                            if base_mip > mip_end
                                || mip_end > desc.mips
                                || base_layer > layer_end
                                || layer_end > desc.size.depth_or_layers
                            {
                                return Err(Error::Status(-8));
                            }
                            for mip in base_mip..mip_end {
                                for layer in base_layer..layer_end {
                                    let view = if desc.mips == 1
                                        && desc.size.depth_or_layers == 1
                                        && mip == 0
                                        && layer == 0
                                    {
                                        image.view().clone()
                                    } else {
                                        image.create_view(&adv_gpu::resource::ViewDesc {
                                            format: None,
                                            dimension: None,
                                            mips: mip..mip + 1,
                                            layers: layer..layer + 1,
                                            plane: 0,
                                        })?
                                    };
                                    list.push(Cmd::Transfer(Box::new(Transfer::ClearColor {
                                        view,
                                        value,
                                        area: None,
                                    })));
                                }
                            }
                        }
                        return Ok(0);
                    }
                    CmdBeginRenderPass | CmdBeginRenderPass2 | CmdBeginRenderPass2KHR => {
                        let pass = &self.passes[&wide(m, p + 16)?];
                        let views = &self.framebuffers[&wide(m, p + 24)?];
                        let area = rect(m, p + 32)?;
                        let mut attachment = |i: u32, depth: bool| -> Vk<ImageView> {
                            let view = r.views[&views[i as usize]].clone();
                            if pass.clear[i as usize] {
                                let at = wide(m, p + 56)? + 16 * u64::from(i);
                                let copy = if depth {
                                    Transfer::ClearDepth {
                                        view: view.clone(),
                                        depth: Some(f32::from_bits(word(m, at)?)),
                                        stencil: None,
                                        area: None,
                                    }
                                } else {
                                    Transfer::ClearColor {
                                        view: view.clone(),
                                        value: clear(m, at)?,
                                        area: Some(area),
                                    }
                                };
                                list.push(Cmd::Transfer(Box::new(copy)));
                            }
                            Ok(view)
                        };
                        let colors = pass
                            .colors
                            .iter()
                            .map(|&i| attachment(i, false))
                            .collect::<Vk<Vec<_>>>()?;
                        let depth = pass.depth.map(|i| attachment(i, true)).transpose()?;
                        Cmd::Begin(area, colors, depth)
                    }
                    CmdBeginRendering | CmdBeginRenderingKHR => {
                        let area = rect(m, p + 20)?;
                        let mut colors = Vec::new();
                        for i in 0..u64::from(word(m, p + 44)?) {
                            let info = wide(m, p + 48)? + i * 72;
                            let view = r.views[&wide(m, info + 16)?].clone();
                            if word(m, info + 44)? == 1 {
                                list.push(Cmd::Transfer(Box::new(Transfer::ClearColor {
                                    view: view.clone(),
                                    value: clear(m, info + 52)?,
                                    area: Some(area),
                                })));
                            }
                            colors.push(view);
                        }
                        let info = wide(m, p + 56)?;
                        let depth = if info == 0 || wide(m, info + 16)? == 0 {
                            None
                        } else {
                            let view = r.views[&wide(m, info + 16)?].clone();
                            if word(m, info + 44)? == 1 {
                                list.push(Cmd::Transfer(Box::new(Transfer::ClearDepth {
                                    view: view.clone(),
                                    depth: Some(f32::from_bits(word(m, info + 52)?)),
                                    stencil: None,
                                    area: None,
                                })));
                            }
                            Some(view)
                        };
                        Cmd::Begin(area, colors, depth)
                    }
                    CmdEndRenderPass | CmdEndRenderPass2 | CmdEndRenderPass2KHR
                    | CmdEndRendering | CmdEndRenderingKHR => Cmd::End,
                    CmdSetViewport => Cmd::Viewport(viewport(m, out)?),
                    CmdSetScissor => Cmd::Scissor(rect(m, out)?),
                    CmdBindPipeline => Cmd::Pipeline(BindPoint::from_vk(p as u32)?, q),
                    CmdBindIndexBuffer => Cmd::Index(
                        r.range(p, q, u64::MAX)?.into(),
                        if out as u32 == 0 {
                            IndexFormat::U16
                        } else {
                            IndexFormat::U32
                        },
                    ),
                    CmdBindVertexBuffers => {
                        for i in 0..q as u32 {
                            let offset = 8 * u64::from(i);
                            list.push(Cmd::Vertex(
                                p as u32 + i,
                                r.range(wide(m, out + offset)?, wide(m, t + offset)?, u64::MAX)?,
                            ));
                        }
                        return Ok(0);
                    }
                    CmdBindDescriptorSets => {
                        let point = BindPoint::from_vk(p as u32)?;
                        let offsets = (0..v as u32)
                            .map(|i| word(m, a[7] + 4 * u64::from(i)))
                            .collect::<Vk<Vec<_>>>()?;
                        Cmd::Sets(point, out as u32, handles(m, u, t as u32)?, offsets)
                    }
                    CmdPushConstants => {
                        let (offset, size) = (out as u32, t as u32);
                        if offset > 128 || size > 128 - offset {
                            return Err(Error::Status(-8));
                        }
                        let mut bytes = vec![0; size as usize];
                        m.read(u, &mut bytes)?;
                        Cmd::Push(offset, bytes)
                    }
                    CmdDraw | CmdDrawIndexed => {
                        let indexed = api == CmdDrawIndexed;
                        let first = out as u32;
                        let instance = if indexed { u } else { t } as u32;
                        Cmd::Draw(
                            DrawArguments::Direct {
                                vertices: first..first + p as u32,
                                instances: instance..instance + q as u32,
                                base_vertex: if indexed { t as i32 } else { 0 },
                            },
                            indexed,
                        )
                    }
                    CmdDispatch => Cmd::Dispatch([p as u32, q as u32, out as u32]),
                    _ => unreachable!(),
                };
                list.push(cmd);
            }
        }
        Ok(0)
    }
}

impl List {
    fn execute(
        &self,
        lists: &Map<u64, List>,
        gpu: &mut Gpu,
        pipelines: &Map<u64, Pipeline>,
        sets: &Map<u64, pipeline::Set>,
        r: &resources::Resources,
        queries: &mut Map<u64, Queries>,
    ) -> Vk {
        let mut graphics_pipeline = None;
        let mut compute_pipeline = None;
        let mut target = None;
        let mut vp = None;
        let mut clip = None;
        let mut index = None;
        let mut push = [0u8; 128];
        let mut graphics_slots = SlotBindings::default();
        let mut compute_slots = SlotBindings::default();
        // Secondary command buffers inherit the active render pass. Replay their
        // recorded commands in place without copying resources or guest data.
        for cmd in self.commands.iter().flat_map(|cmd| match cmd {
            Cmd::Execute(id) => lists[id].commands.as_slice(),
            _ => std::slice::from_ref(cmd),
        }) {
            match cmd {
                Cmd::Execute(_) => return Err(Error::Status(-8)),
                Cmd::Timestamp(id, n) => {
                    let pool = queries.get_mut(id).ok_or(Error::Status(-4))?;
                    gpu.timestamp(gpu::QuerySlot {
                        set: pool.set.clone(),
                        index: 2 * n,
                    })?;
                    pool.written[*n as usize] = true;
                }
                Cmd::Reset(id, first, count) => {
                    let pool = queries.get_mut(id).ok_or(Error::Status(-4))?;
                    pool.written[*first as usize..][..*count as usize].fill(false);
                }
                Cmd::Transfer(copy) => gpu.transfer((**copy).clone())?,
                Cmd::Begin(area, colors, depth) => target = Some((*area, colors, depth)),
                Cmd::End => target = None,
                Cmd::Pipeline(point, id) => match point {
                    BindPoint::Graphics => graphics_pipeline = pipelines.get(id),
                    BindPoint::Compute => compute_pipeline = pipelines.get(id),
                },
                Cmd::Viewport(v) => vp = Some(*v),
                Cmd::Scissor(s) => clip = Some(*s),
                Cmd::Index(b, f) => index = Some((b.clone(), *f)),
                Cmd::Vertex(binding, b) => graphics_slots.storage.set(
                    (STREAM | binding) as usize,
                    StorageBinding::Buffer(b.clone()),
                ),
                Cmd::Push(off, bytes) => {
                    let at = *off as usize;
                    push[at..at + bytes.len()].copy_from_slice(bytes);
                    let window = gpu.uniform_window(128, |out| {
                        out.copy_from_slice(&push);
                        Ok::<_, gpu::Error>(())
                    })?;
                    let binding = StorageBinding::Window(BufferWindow::Uniform(window));
                    graphics_slots.storage.set(PUSH as usize, binding.clone());
                    compute_slots.storage.set(PUSH as usize, binding);
                }
                Cmd::Sets(point, first, ids, offsets) => {
                    let slots = match point {
                        BindPoint::Graphics => &mut graphics_slots,
                        BindPoint::Compute => &mut compute_slots,
                    };
                    let mut dynamic = offsets.iter();
                    for (i, id) in ids.iter().enumerate() {
                        let set = &sets[id];
                        for (&(binding, element), &desc) in &set.bindings {
                            let slot = register(*first + i as u32, binding, element) as usize;
                            match desc {
                                Descriptor::Buffer {
                                    buffer,
                                    offset,
                                    size,
                                    dynamic: is_dynamic,
                                } => {
                                    let add = if is_dynamic {
                                        u64::from(*dynamic.next().ok_or(Error::Status(-4))?)
                                    } else {
                                        0
                                    };
                                    let b = r.range(buffer, offset + add, size)?;
                                    slots.storage.set(slot, StorageBinding::Buffer(b));
                                }
                                Descriptor::Image {
                                    view,
                                    sampler,
                                    storage,
                                } => {
                                    if view != 0 {
                                        let image = r.views[&view].clone();
                                        if storage {
                                            slots.storage.set(slot, StorageBinding::Image(image));
                                        } else {
                                            slots.images.set(slot, image);
                                        }
                                    }
                                    if sampler != 0 {
                                        slots.samplers.set(slot, r.samplers[&sampler].clone());
                                    }
                                }
                            }
                        }
                    }
                }
                Cmd::Dispatch(groups) => {
                    let Some(Pipeline::Compute(dispatch)) = compute_pipeline else {
                        return Err(Error::Status(-4));
                    };
                    gpu.dispatch(
                        dispatch,
                        &compute_slots,
                        gpu::DispatchArguments::Direct(*groups),
                    )?;
                }
                Cmd::Draw(arguments, indexed) => {
                    let Some(Pipeline::Graphics(g)) = graphics_pipeline else {
                        return Err(Error::Status(-4));
                    };
                    let (area, colors, depth) = target.ok_or(Error::Status(-4))?;
                    let colors = colors
                        .iter()
                        .zip(&g.blend)
                        .map(|(view, &(blend, write_mask))| ModernColor {
                            view: view.clone(),
                            blend,
                            write_mask,
                            load: Load::Load,
                            store: Store::Store,
                        })
                        .collect();
                    let depth = depth.as_ref().map(|view| ModernDepth {
                        view: view.clone(),
                        state: adv_gpu::pipeline::DepthStencil {
                            format: view.format(),
                            depth_compare: g.depth.0,
                            depth_write: g.depth.1,
                            stencil: None,
                            stencil_read_mask: 0,
                            stencil_write_mask: 0,
                            depth_bias: false,
                        },
                        depth: (Load::Load, Store::Store),
                        stencil: (Load::None, Store::None),
                        read_only: !g.depth.1,
                    });
                    let mut viewport = g.viewport.or(vp).ok_or(Error::Status(-4))?;
                    let vertex = if viewport[3] < 0. {
                        viewport[1] += viewport[3];
                        viewport[3] = -viewport[3];
                        g.inverted.as_ref().unwrap_or(&g.vertex)
                    } else {
                        &g.vertex
                    };
                    gpu.draw_modern(
                        ModernDraw {
                            state_ids: g.state_ids,
                            vertex: vertex.clone(),
                            fragment: g.fragment.clone(),
                            colors,
                            color_slots: None,
                            depth,
                            samples: 1,
                            sample_mask: u32::MAX,
                            inexact_sample_mask: false,
                            alpha_to_coverage: false,
                            primitive: g.primitive,
                            area,
                            viewport,
                            scissor: g.scissor.or(clip).ok_or(Error::Status(-4))?,
                            stencil_reference: 0,
                            blend_constant: [0.; 4],
                            depth_bias: [0.; 3],
                            arguments: arguments.clone(),
                            index: if *indexed { index.clone() } else { None },
                            occlusion: None,
                            predicate: None,
                        },
                        &graphics_slots,
                        &graphics_slots,
                    )?;
                }
            }
        }
        Ok(())
    }
}
