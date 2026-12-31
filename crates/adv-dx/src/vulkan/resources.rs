use super::*;
use adv_device::gpu::{BufferRange, Image, Target};
use adv_gpu::resource::{
    Address, BorderColor, BufferDesc, BufferUsage, Dimension, Filter, ImageDesc, Memory,
    SamplerDesc, Usage, ViewDesc,
};
use adv_gpu::{Buffer, Extent, Format, ImageView, Sampler};
use adv_machine::amd64::{PAGE, Placement, RW};

#[derive(Default)]
pub(super) struct Resources {
    allocations: Map<u64, Allocation>,
    buffers: Map<u64, Binding>,
    pub images: Map<u64, adv_gpu::Image>,
    pub views: Map<u64, ImageView>,
    pub samplers: Map<u64, Sampler>,
}
struct Allocation {
    size: u64,
    visible: bool,
    buffer: Option<Buffer>,
    mapped: Option<GuestVa>,
}
struct Binding {
    size: u64,
    memory: u64,
    offset: u64,
}
pub(super) struct Swap {
    images: Vec<u64>,
    surfaces: Vec<u32>,
    hwnd: u32,
    next: usize,
    acquired: Vec<bool>,
}

impl Allocation {
    // Images are tiled allocations on the backend. Allocate linear storage
    // only for blocks used by buffers or mapped by the guest.
    fn linear(&mut self, gpu: &Gpu) -> Vk<&Buffer> {
        if self.buffer.is_none() {
            let size = self
                .size
                .checked_next_multiple_of(PAGE)
                .ok_or(Error::Status(-2))?;
            if size == 0 || size > gpu.device().caps().limits.max_buffer_size {
                return Err(Error::Status(-2));
            }
            self.buffer = Some(
                gpu.device()
                    .create_buffer(&BufferDesc {
                        size,
                        memory: if self.visible {
                            Memory::Upload
                        } else {
                            Memory::Device
                        },
                        usage: BufferUsage::all(),
                        label: "Vulkan memory",
                    })
                    .map_err(|_| Error::Status(-2))?,
            );
        }
        Ok(self.buffer.as_ref().unwrap())
    }
}
impl Resources {
    pub fn range(&self, id: u64, offset: u64, size: u64) -> Vk<BufferRange> {
        let b = self.buffers.get(&id).ok_or(Error::Status(-4))?;
        let end = if size == u64::MAX {
            b.size
        } else {
            offset.checked_add(size).ok_or(Error::Status(-4))?
        };
        if offset >= end || end > b.size {
            return Err(Error::Status(-4));
        }
        let buffer = self
            .allocations
            .get(&b.memory)
            .and_then(|a| a.buffer.clone())
            .ok_or(Error::Status(-4))?;
        Ok(BufferRange {
            buffer,
            range: b.offset + offset..b.offset + end,
        })
    }
    fn bind(&mut self, gpu: &Gpu, id: u64, mem: u64, offset: u64, image: bool) -> Vk {
        let alloc = self.allocations.get_mut(&mem).ok_or(Error::Status(-2))?;
        if image {
            let size = image_bytes(self.images[&id].desc());
            if offset > alloc.size || size > alloc.size - offset {
                return Err(Error::Status(-2));
            }
        } else {
            let b = self.buffers.get_mut(&id).ok_or(Error::Status(-2))?;
            if offset > alloc.size || b.size > alloc.size - offset {
                return Err(Error::Status(-2));
            }
            alloc.linear(gpu)?;
            b.memory = mem;
            b.offset = offset;
        }
        Ok(())
    }
}

pub(super) fn texel(f: Format) -> u32 {
    match f {
        Format::R8Unorm => 1,
        Format::Rg8Unorm | Format::R16Float | Format::Depth16Unorm => 2,
        Format::Rg32Float | Format::Rgba16Float | Format::Depth32FloatStencil8 => 8,
        Format::Rgb32Float => 12,
        Format::Rgba32Float => 16,
        _ => 4,
    }
}
fn image_bytes(d: &ImageDesc) -> u64 {
    let mut size = 0;
    for i in 0..d.mips {
        size += u64::from((d.size.width >> i).max(1)) * u64::from((d.size.height >> i).max(1));
    }
    size * u64::from(d.size.depth_or_layers) * u64::from(texel(d.format))
}
fn image_desc(m: &SparseMemory, p: u64, swap: bool, dim: u32) -> Vk<ImageDesc> {
    let (fmt, at, layers, mips, flags) = if swap {
        (word(m, p + 36)?, p + 44, 1, 1, word(m, p + 56)?)
    } else {
        if word(m, p + 20)? != 1 || word(m, p + 48)? != 1 || word(m, p + 52)? != 0 {
            return Err(Error::Status(-11));
        }
        (
            word(m, p + 24)?,
            p + 28,
            word(m, p + 44)?,
            word(m, p + 40)?,
            word(m, p + 56)?,
        )
    };
    let format = adapter::format(fmt)?;
    let size = Extent {
        width: word(m, at)?,
        height: word(m, at + 4)?,
        depth_or_layers: layers,
    };
    if !(1..=dim).contains(&size.width) || !(1..=dim).contains(&size.height) {
        return Err(Error::Status(if swap { -1000001004 } else { -11 }));
    }
    let mut usage = Usage::COPY_SRC | Usage::COPY_DST;
    if flags & 4 != 0 || swap {
        usage |= Usage::SAMPLED;
    }
    if flags & 8 != 0 {
        usage |= Usage::STORAGE;
    }
    if flags & 16 != 0 || swap {
        usage |= Usage::COLOR;
    }
    if flags & 32 != 0 {
        usage |= Usage::DEPTH_STENCIL;
    }
    Ok(ImageDesc {
        dimension: Dimension::D2,
        size,
        format,
        mips,
        samples: 1,
        usage,
        view_formats: &[],
        label: "Vulkan image",
    })
}

impl State {
    pub(super) fn resource(&mut self, api: Api, vm: &mut Vm64, a: [u64; 10]) -> Vk {
        use Api::*;
        let [_, p, q, out, ..] = a;
        let m = &mut vm.memory;
        let r = &mut self.resources;
        match api {
            AllocateMemory => {
                let size = wide(m, p + 16)?;
                let visible = word(m, p + 24)? == 1;
                let id = self.id();
                self.resources.allocations.insert(
                    id,
                    Allocation {
                        size,
                        visible,
                        buffer: None,
                        mapped: None,
                    },
                );
                put(m, out, id)?;
            }
            FreeMemory | UnmapMemory => {
                if let Some(alloc) = r.allocations.get_mut(&p)
                    && let Some(at) = alloc.mapped.take()
                {
                    vm.unmap(at)?;
                }
                if api == FreeMemory {
                    r.allocations.remove(&p);
                }
            }
            MapMemory => {
                let alloc = r.allocations.get_mut(&p).ok_or(Error::Status(-5))?;
                if !alloc.visible
                    || alloc.mapped.is_some()
                    || q >= alloc.size
                    || (out != u64::MAX && out > alloc.size - q)
                {
                    return Err(Error::Status(-5));
                }
                let buffer = alloc.linear(&self.gpu)?.clone();
                let mapping = buffer.mapped().ok_or(Error::Status(-5))?;
                let len = mapping.len() as u64;
                let at = vm.reserve(Placement::TopDown, len)?;
                let result = vm.map_pages_with(at, len, RW, |space| {
                    // SAFETY: the page-rounded coherent buffer stays mapped for its
                    // entire lifetime. Each page retains the allocation. The guest owns
                    // CPU access and synchronizes GPU use through queue fences.
                    unsafe { space.map_device(at.0, RW, mapping, Box::new(buffer)) }
                });
                if result.is_err() {
                    vm.unmap(at)?;
                    return Err(Error::Status(-5));
                }
                alloc.mapped = Some(at);
                put(&mut vm.memory, a[5], at.0 + q)?;
            }
            // The exposed host-visible memory type is coherent.
            FlushMappedMemoryRanges | InvalidateMappedMemoryRanges => {}
            CreateBuffer => {
                let size = wide(m, p + 24)?;
                let id = self.id();
                self.resources.buffers.insert(
                    id,
                    Binding {
                        size,
                        memory: 0,
                        offset: 0,
                    },
                );
                put(m, out, id)?;
            }
            DestroyBuffer => {
                r.buffers.remove(&p);
            }
            CreateImage => {
                let native = self.gpu.device().create_image(&image_desc(
                    m,
                    p,
                    false,
                    self.gpu.device().caps().limits.max_image_2d,
                )?)?;
                let id = self.id();
                self.resources.images.insert(id, native);
                put(m, out, id)?;
            }
            DestroyImage => {
                r.images.remove(&p);
            }
            GetDeviceBufferMemoryRequirements
            | GetDeviceBufferMemoryRequirementsKHR
            | GetDeviceImageMemoryRequirements
            | GetDeviceImageMemoryRequirementsKHR
            | GetBufferMemoryRequirements
            | GetBufferMemoryRequirements2
            | GetBufferMemoryRequirements2KHR
            | GetImageMemoryRequirements
            | GetImageMemoryRequirements2
            | GetImageMemoryRequirements2KHR => {
                let new = !matches!(
                    api,
                    GetBufferMemoryRequirements | GetImageMemoryRequirements
                );
                let id = if new { wide(m, p + 16)? } else { p };
                let dest = if new { q + 16 } else { q };
                let (size, bits) = match api {
                    GetDeviceBufferMemoryRequirements | GetDeviceBufferMemoryRequirementsKHR => {
                        (wide(m, id + 24)?, 3u32)
                    }
                    GetDeviceImageMemoryRequirements | GetDeviceImageMemoryRequirementsKHR => (
                        image_bytes(&image_desc(
                            m,
                            id,
                            false,
                            self.gpu.device().caps().limits.max_image_2d,
                        )?),
                        1,
                    ),
                    GetBufferMemoryRequirements
                    | GetBufferMemoryRequirements2
                    | GetBufferMemoryRequirements2KHR => (r.buffers[&id].size, 3),
                    _ => (image_bytes(r.images[&id].desc()), 1),
                };
                put(m, dest, size)?;
                put(m, dest + 8, 256u64)?;
                put(m, dest + 16, bits)?;
                if new {
                    let next = wide(m, q + 8)?;
                    if next != 0 && word(m, next)? == 1000127000 {
                        put(m, next + 16, 0u64)?;
                    }
                }
            }
            BindImageMemory | BindBufferMemory => {
                r.bind(&self.gpu, p, q, out, api == BindImageMemory)?
            }
            BindBufferMemory2 | BindBufferMemory2KHR | BindImageMemory2 | BindImageMemory2KHR => {
                for i in 0..p as u32 {
                    let info = q + 40 * u64::from(i);
                    r.bind(
                        &self.gpu,
                        wide(m, info + 16)?,
                        wide(m, info + 24)?,
                        wide(m, info + 32)?,
                        matches!(api, BindImageMemory2 | BindImageMemory2KHR),
                    )?;
                }
            }
            CreateImageView => {
                let native = &r.images[&wide(m, p + 24)?];
                let fmt = adapter::format(word(m, p + 36)?)?;
                let desc = native.desc();
                let range = |at, max| -> Vk<_> {
                    let start = word(m, at)?;
                    let n = word(m, at + 4)?;
                    Ok(start..if n == u32::MAX { max } else { start + n })
                };
                let mips = range(p + 60, desc.mips)?;
                let layers = range(p + 68, desc.size.depth_or_layers)?;
                let view = if fmt == desc.format
                    && mips == (0..desc.mips)
                    && layers == (0..desc.size.depth_or_layers)
                {
                    native.view().clone()
                } else {
                    native.create_view(&ViewDesc {
                        format: Some(fmt),
                        dimension: None,
                        mips,
                        layers,
                        plane: 0,
                    })?
                };
                let id = self.id();
                self.resources.views.insert(id, view);
                put(m, out, id)?;
            }
            DestroyImageView => {
                r.views.remove(&p);
            }
            CreateSampler => {
                let filter = |off| -> Vk<_> {
                    Ok(if word(m, p + off)? == 0 {
                        Filter::Nearest
                    } else {
                        Filter::Linear
                    })
                };
                let address = |off| -> Vk<_> {
                    Ok(match word(m, p + off)? {
                        0 => Address::Repeat,
                        1 => Address::Mirror,
                        2 => Address::Clamp,
                        3 => Address::Border,
                        _ => Address::MirrorOnce,
                    })
                };
                let lod = |off| -> Vk<_> { Ok(f32::from_bits(word(m, p + off)?) * 256.) };
                let sampler = self.gpu.device().sampler(&SamplerDesc {
                    mag: filter(20)?,
                    min: filter(24)?,
                    mip: filter(28)?,
                    address: [address(32)?, address(36)?, address(40)?],
                    lod_bias: lod(44)? as i16,
                    lod_min: lod(64)? as u16,
                    lod_max: lod(68)? as u16,
                    anisotropy: if word(m, p + 48)? == 0 {
                        1
                    } else {
                        f32::from_bits(word(m, p + 52)?) as u8
                    },
                    compare: if word(m, p + 56)? == 0 {
                        None
                    } else {
                        Some(pipeline::compare(word(m, p + 60)?))
                    },
                    border: match word(m, p + 72)? {
                        2 | 3 => BorderColor::OpaqueBlack,
                        4 | 5 => BorderColor::OpaqueWhite,
                        _ => BorderColor::TransparentBlack,
                    },
                })?;
                let id = self.id();
                self.resources.samplers.insert(id, sampler);
                put(m, out, id)?;
            }
            DestroySampler => {
                r.samplers.remove(&p);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn swap(
        &mut self,
        api: Api,
        m: &mut SparseMemory,
        a: [u64; 10],
        ext: &mut Ext,
    ) -> Vk<u64> {
        use Api::*;
        let [_, p, q, out, ..] = a;
        match api {
            CreateSwapchainKHR => {
                let count = word(m, p + 32)?;
                if !(2..=4).contains(&count) {
                    return Err(Error::Status(-3));
                }
                let hwnd = self.surfaces[&wide(m, p + 24)?];
                let desc = image_desc(m, p, true, self.gpu.device().caps().limits.max_image_2d)?;
                let store = ext.get_mut::<SurfaceStore>();
                let mut images = Vec::new();
                let mut surfaces = Vec::new();
                for _ in 0..count {
                    let native = self.gpu.device().create_image(&desc)?;
                    let target = Target::from_parts(Image::from_native(native.clone()), None);
                    surfaces.push(store.insert_native(target).map_err(Error::Fault)?);
                    let id = self.id();
                    self.resources.images.insert(id, native);
                    images.push(id);
                }
                let id = self.id();
                self.swaps.insert(
                    id,
                    Swap {
                        hwnd,
                        images,
                        surfaces,
                        next: 0,
                        acquired: vec![false; count as usize],
                    },
                );
                put(m, out, id)?;
            }
            DestroySwapchainKHR => {
                if let Some(s) = self.swaps.remove(&p) {
                    for id in s.images {
                        self.resources.images.remove(&id);
                    }
                    for id in s.surfaces {
                        ext.get_mut::<SurfaceStore>().delete(id);
                    }
                }
            }
            GetSwapchainImagesKHR => return enumerate(m, q, out, &self.swaps[&p].images),
            AcquireNextImageKHR => {
                let swap = self.swaps.get_mut(&p).ok_or(Error::Status(-1000001004))?;
                let n = swap.images.len();
                let Some(index) = (0..n)
                    .map(|i| (swap.next + i) % n)
                    .find(|&i| !swap.acquired[i])
                else {
                    return Ok(if q == 0 { 1 } else { 2 });
                };
                swap.acquired[index] = true;
                swap.next = (index + 1) % n;
                if out != 0 {
                    self.semaphores.insert(out, true);
                }
                if a[4] != 0 {
                    self.fences.insert(a[4], commands::Fence::Signaled);
                }
                put(m, a[5], index as u32)?;
            }
            QueuePresentKHR => {
                self.consume(m, p)?;
                let chains = wide(m, p + 40)?;
                let indices = wide(m, p + 48)?;
                let results = wide(m, p + 56)?;
                for i in 0..u64::from(word(m, p + 32)?) {
                    let swap = self
                        .swaps
                        .get_mut(&wide(m, chains + i * 8)?)
                        .ok_or(Error::Status(-1000001004))?;
                    let index = word(m, indices + i * 4)? as usize;
                    let id = swap.surfaces[index];
                    ext.get_mut::<SurfaceStore>()
                        .present_native(id, None, &mut self.gpu)
                        .map_err(Error::Fault)?;
                    (ext.get::<Windows>().front_frame)(ext, swap.hwnd, id);
                    swap.acquired[index] = false;
                    if results != 0 {
                        put(m, results + 4 * i, 0u32)?;
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(0)
    }
}
