//! Reusable buffer windows in the resident part of the upload ring.
//! A resource can keep a window across frames while transient spans wrap.
//! Recordings and submissions keep their own leases on older windows.

use super::{BufferRange, Error, Gpu, record::gpu_error};
use adv_gpu::{
    Buffer, Device,
    resource::{BufferDesc, BufferSlice, BufferUsage, Memory},
};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

pub(super) const PAGE_BYTES: u64 = 8 << 20;
const MAX_IDLE_BYTES: u64 = 32 << 20;

struct Block {
    page_id: u64,
    buffer: Buffer,
    offset: u64,
}

struct RetainedPage {
    size: u64,
    cached_blocks: usize,
}

struct FreePool {
    classes: [Vec<Block>; u32::BITS as usize + 1],
    /// Distinct backing buffers currently kept alive by cached free blocks,
    /// keyed by `Buffer::id()`. Tracking backing pages (not just individual
    /// block sizes) guarantees fragmented release orders cannot pin unbounded
    /// 8 MiB upload pages.
    pages: rustc_hash::FxHashMap<u64, RetainedPage>,
    retained_backing_bytes: u64,
}

impl FreePool {
    fn new() -> Self {
        Self {
            classes: std::array::from_fn(|_| Vec::new()),
            pages: rustc_hash::FxHashMap::default(),
            retained_backing_bytes: 0,
        }
    }

    fn pop(&mut self, class: usize) -> Option<Block> {
        let block = self.classes[class].pop()?;
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.pages.entry(block.page_id)
        {
            entry.get_mut().cached_blocks -= 1;
            if entry.get().cached_blocks == 0 {
                let page = entry.remove();
                self.retained_backing_bytes = self.retained_backing_bytes.saturating_sub(page.size);
            }
        }
        Some(block)
    }

    fn release(&mut self, class: usize, block: Block) {
        if let Some(page) = self.pages.get_mut(&block.page_id) {
            page.cached_blocks += 1;
            self.classes[class].push(block);
            return;
        }
        let page_size = block.buffer.desc().size;
        if self.retained_backing_bytes.saturating_add(page_size) <= MAX_IDLE_BYTES {
            self.retained_backing_bytes += page_size;
            self.pages.insert(
                block.page_id,
                RetainedPage {
                    size: page_size,
                    cached_blocks: 1,
                },
            );
            self.classes[class].push(block);
        }
        // Dropping `block` when retaining a new backing page would exceed
        // `MAX_IDLE_BYTES` releases its `Buffer` ref so excess upload pages
        // reclaim completely once their remaining leases finish.
    }
}

type Free = Mutex<FreePool>;

pub(super) struct Pool {
    free: Arc<Free>,
    page: std::cell::RefCell<Block>,
    next_page_id: std::cell::Cell<u64>,
}

impl Pool {
    pub(super) fn new(buffer: Buffer, offset: u64) -> Self {
        Self {
            free: Arc::new(Mutex::new(FreePool::new())),
            page: std::cell::RefCell::new(Block {
                page_id: 0,
                buffer,
                offset,
            }),
            next_page_id: std::cell::Cell::new(1),
        }
    }

    fn allocate(&self, device: &Device, size: u32) -> Result<Allocation, Error> {
        let limits = &device.caps().limits;
        if u64::from(size) > limits.max_buffer_size {
            return Err(Error::Invalid(
                "uniform window exceeds the buffer size limit".into(),
            ));
        }
        let align = limits
            .uniform_offset_alignment
            .max(limits.storage_offset_alignment)
            .max(16);
        let size_class = u64::from(size.max(align)).next_power_of_two();
        let class = size_class.trailing_zeros() as usize;
        let block = self.free.lock().unwrap().pop(class);
        let block = match block {
            Some(block) => block,
            None => {
                let mut page = self.page.borrow_mut();
                let extent = size_class.min(limits.max_buffer_size);
                let mut offset = page.offset.next_multiple_of(u64::from(align));
                if offset + extent > page.buffer.desc().size {
                    let page_id = self.next_page_id.get();
                    self.next_page_id.set(page_id + 1);
                    page.page_id = page_id;
                    page.buffer = device
                        .create_buffer(&BufferDesc {
                            size: PAGE_BYTES.max(extent),
                            usage: BufferUsage::UNIFORM
                                | BufferUsage::INDEX
                                | BufferUsage::STORAGE
                                | BufferUsage::COPY_SRC
                                | BufferUsage::COPY_DST,
                            memory: Memory::Upload,
                            label: "resident upload ring",
                        })
                        .map_err(gpu_error)?;
                    offset = 0;
                }
                page.offset = offset + extent;
                Block {
                    page_id: page.page_id,
                    buffer: page.buffer.clone(),
                    offset,
                }
            }
        };
        Ok(Allocation {
            block: Some(block),
            class,
            free: self.free.clone(),
            gpu_written: AtomicBool::new(false),
        })
    }
}

struct Allocation {
    block: Option<Block>,
    class: usize,
    free: Arc<Free>,
    /// A recorded GPU write makes the mapping no longer the known content.
    gpu_written: AtomicBool,
}

impl Drop for Allocation {
    fn drop(&mut self) {
        if let Some(block) = self.block.take() {
            self.free.lock().unwrap().release(self.class, block);
        }
    }
}

#[derive(Clone)]
pub struct UniformWindow {
    allocation: Arc<Allocation>,
    range: Range<u64>,
}

impl UniformWindow {
    pub fn slice(&self, range: Range<u64>) -> Self {
        Self {
            allocation: self.allocation.clone(),
            range: self.range.start + range.start..self.range.start + range.end,
        }
    }

    /// Record that a GPU command writes this window.
    pub fn mark_gpu_written(&self) {
        self.allocation.gpu_written.store(true, Relaxed);
    }

    /// The bytes the CPU stored, unless a GPU command writes the allocation.
    pub fn bytes(&self) -> Option<&[u8]> {
        if self.allocation.gpu_written.load(Relaxed) {
            return None;
        }
        let slice = self.binding();
        let mapping = slice.buffer.mapped().unwrap().cast::<u8>();
        // SAFETY: The lease keeps the block from being written again, and no
        // GPU command writes it. `uniform_window` initialized the range.
        Some(unsafe {
            std::slice::from_raw_parts(
                mapping.as_ptr().add(slice.offset as usize),
                slice.size as usize,
            )
        })
    }

    /// Whether both windows hold the same known bytes.
    fn same_bytes(&self, other: &Self) -> bool {
        match (self.bytes(), other.bytes()) {
            (Some(a), Some(b)) => std::ptr::eq(a, b) || a == b,
            _ => false,
        }
    }

    fn binding(&self) -> BufferSlice<'_> {
        self.allocation
            .block
            .as_ref()
            .unwrap()
            .buffer
            .slice(self.range.clone())
    }
}

/// CPU-initialized storage used only for read-only shader and index bindings.
#[derive(Clone)]
pub struct CapturedWindow(UniformWindow);

impl CapturedWindow {
    /// # Safety
    /// This window must only be bound for GPU reads.
    pub unsafe fn bytes(&self) -> &[u8] {
        let slice = self.0.binding();
        let mapping = slice.buffer.mapped().unwrap().cast::<u8>();
        // SAFETY: The lease keeps these initialized bytes immutable. Captured
        // windows are bound for GPU reads only.
        unsafe {
            std::slice::from_raw_parts(
                mapping.as_ptr().add(slice.offset as usize),
                slice.size as usize,
            )
        }
    }
}

/// A native buffer range or a range whose allocation belongs to the ring.
#[derive(Clone)]
pub enum BufferWindow {
    Native(BufferRange),
    Uniform(UniformWindow),
    Captured(CapturedWindow),
}

impl From<BufferRange> for BufferWindow {
    fn from(value: BufferRange) -> Self {
        Self::Native(value)
    }
}

impl BufferWindow {
    /// The bytes the CPU stored, when it stored all of them.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Uniform(window) | Self::Captured(CapturedWindow(window)) => window.bytes(),
            Self::Native(_) => None,
        }
    }

    /// Whether both name the same native range, or hold the same known bytes.
    pub fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native(a), Self::Native(b)) => a.same_range(b),
            (Self::Uniform(a), Self::Uniform(b)) => a.same_bytes(b),
            (Self::Captured(a), Self::Captured(b)) => a.0.same_bytes(&b.0),
            _ => false,
        }
    }

    pub(super) fn binding(&self) -> BufferSlice<'_> {
        match self {
            Self::Native(range) => range.buffer.slice(range.range.clone()),
            Self::Uniform(window) => window.binding(),
            Self::Captured(window) => window.0.binding(),
        }
    }

    pub(super) fn retain(&self, windows: &mut Vec<UniformWindow>) {
        match self {
            Self::Uniform(window) => windows.push(window.clone()),
            Self::Captured(window) => windows.push(window.0.clone()),
            Self::Native(_) => {}
        }
    }
}

impl Gpu {
    pub fn capture_window<E>(
        &self,
        size: u32,
        read: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<CapturedWindow, E>
    where
        E: From<Error>,
    {
        let padded = u64::from(size).max(1).next_multiple_of(4);
        let padded = u32::try_from(padded)
            .map_err(|_| Error::Invalid("capture exceeds the upload window".into()))?;
        self.uniform_window(padded, |out| {
            let (bytes, padding) = out.split_at_mut(size as usize);
            read(bytes)?;
            padding.fill(0);
            Ok(())
        })
        .map(CapturedWindow)
    }

    /// Initialize a window before publishing its lease to recorders.
    pub fn uniform_window<E>(
        &self,
        size: u32,
        write: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<UniformWindow, E>
    where
        E: From<Error>,
    {
        let allocation = self.execution.uniforms.allocate(&self.device, size)?;
        let block = allocation.block.as_ref().unwrap();
        let end = block.offset + u64::from(size);
        let mapping = block.buffer.mapped().unwrap();
        // SAFETY: The block is exclusive until every recorded or submitted
        // command using it releases its lease.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                mapping.cast::<u8>().as_ptr().add(block.offset as usize),
                size as usize,
            )
        };
        write(bytes)?;
        #[cfg(feature = "graphics-counters")]
        self.count_upload(u64::from(size));
        Ok(UniformWindow {
            range: block.offset..end,
            allocation: Arc::new(allocation),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_pool_bounds_retained_backing_pages_under_fragmented_release() {
        let gpu = super::super::resources::tests::executor();
        // Allocate enough 1 MiB blocks to span 12 distinct 8 MiB backing pages.
        let blocks_per_page = (PAGE_BYTES / (1 << 20)) as usize;
        let page_count = 12usize;
        let mut live = Vec::with_capacity(blocks_per_page * page_count);
        for _ in 0..(blocks_per_page * page_count) {
            live.push(
                gpu.uniform_window(1 << 20, |out| {
                    out[0] = 1;
                    Ok::<_, Error>(())
                })
                .unwrap(),
            );
        }
        // Release one block from each page first (worst-case fragmentation),
        // then drop all remaining blocks.
        let mut first_per_page = Vec::new();
        let mut rest = Vec::new();
        for (i, w) in live.into_iter().enumerate() {
            if i % blocks_per_page == 0 {
                first_per_page.push(w);
            } else {
                rest.push(w);
            }
        }
        drop(first_per_page);
        drop(rest);

        let free = gpu.execution.uniforms.free.lock().unwrap();
        assert!(
            free.retained_backing_bytes <= MAX_IDLE_BYTES,
            "retained backing bytes {} exceeded cap {}",
            free.retained_backing_bytes,
            MAX_IDLE_BYTES
        );
        let distinct_buffers: rustc_hash::FxHashSet<u64> =
            free.classes.iter().flatten().map(|b| b.page_id).collect();
        assert_eq!(distinct_buffers.len(), free.pages.len());
        assert!(
            (distinct_buffers.len() as u64) * PAGE_BYTES <= MAX_IDLE_BYTES,
            "distinct retained pages {} exceed {} MiB cap",
            distinct_buffers.len(),
            MAX_IDLE_BYTES >> 20
        );
    }
}
