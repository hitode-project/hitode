//! Win64 Vulkan loader and device front. Guest handles are process-local keys.
//! The execution thread records commands and resolves descriptor contents at
//! submission. The shared GPU worker builds pipelines and the owner submits.
mod adapter;
mod commands;
mod packed;
mod pipeline;
mod resources;
mod spirv;

use adv_abi::dll64::{Export64, ModuleImage64};
use adv_abi::guest::GuestPtr64;
use adv_abi::guest::ms_x64::{Callee, Class, Invocation, ReturnValue};
use adv_cpu::GuestVa;
use adv_device::{gpu::Gpu, surface::SurfaceStore};
use adv_machine::Ext;
use adv_machine::amd64::{Amd64State, MemoryError, SparseMemory, Vm64};
use rustc_hash::FxHashMap as Map;
use std::sync::Arc;

pub struct Windows {
    pub client: fn(&Ext, u32) -> Option<[u32; 2]>,
    pub front_frame: fn(&Ext, u32, u32),
}

pub const DLL: &str = "vulkan-1.dll";
pub const TRAP: u32 = 0x564b_0000;
pub const DIRECT: u32 = TRAP + 1;

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Global,
    Instance,
    Device,
}

macro_rules! entries {
    ($($scope:ident { $($name:ident : $arity:literal),* $(,)? })*) => {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Api { $($($name,)*)* }
        const ENTRIES: &[(&str, Scope, Api, usize)] = &[
            $($((concat!("vk", stringify!($name)), Scope::$scope, Api::$name, $arity),)*)*
        ];
    };
}
entries! {
 Global {
    GetInstanceProcAddr:2, EnumerateInstanceVersion:1, EnumerateInstanceExtensionProperties:3,
    EnumerateInstanceLayerProperties:2, CreateInstance:3,
 }
 Instance {
    DestroyInstance:2, EnumeratePhysicalDevices:3, GetPhysicalDeviceProperties:2,
    GetPhysicalDeviceProperties2:2, GetPhysicalDeviceProperties2KHR:2,
    GetPhysicalDeviceFeatures:2, GetPhysicalDeviceFeatures2:2, GetPhysicalDeviceFeatures2KHR:2,
    GetPhysicalDeviceQueueFamilyProperties:3, GetPhysicalDeviceQueueFamilyProperties2:3,
    GetPhysicalDeviceQueueFamilyProperties2KHR:3, GetPhysicalDeviceMemoryProperties:2,
    GetPhysicalDeviceMemoryProperties2:2, GetPhysicalDeviceMemoryProperties2KHR:2,
    GetPhysicalDeviceFormatProperties:3, GetPhysicalDeviceFormatProperties2:3,
    GetPhysicalDeviceFormatProperties2KHR:3, GetPhysicalDeviceImageFormatProperties:7,
    GetPhysicalDeviceImageFormatProperties2:3, GetPhysicalDeviceImageFormatProperties2KHR:3,
    EnumerateDeviceExtensionProperties:4, EnumerateDeviceLayerProperties:3,
    GetPhysicalDeviceWin32PresentationSupportKHR:2, GetPhysicalDeviceSurfaceSupportKHR:4,
    GetPhysicalDeviceSurfaceCapabilitiesKHR:3, GetPhysicalDeviceSurfaceFormatsKHR:4,
    GetPhysicalDeviceSurfacePresentModesKHR:4, CreateWin32SurfaceKHR:4, DestroySurfaceKHR:3,
    CreateDevice:4,
 }
 Device {
    GetDeviceProcAddr:2, DestroyDevice:2, GetDeviceQueue:4, GetDeviceQueue2:3,
    CreateSwapchainKHR:4, DestroySwapchainKHR:3, GetSwapchainImagesKHR:4,
    AcquireNextImageKHR:6, QueuePresentKHR:2, QueueWaitIdle:1, DeviceWaitIdle:1,
    CreateSemaphore:4, DestroySemaphore:3, CreateFence:4, DestroyFence:3,
    GetFenceStatus:2, ResetFences:3, WaitForFences:5, QueueSubmit:4,
    GetDeviceBufferMemoryRequirements:3, GetDeviceBufferMemoryRequirementsKHR:3,
    GetDeviceImageMemoryRequirements:3, GetDeviceImageMemoryRequirementsKHR:3,
    GetDescriptorSetLayoutSupport:3, GetDescriptorSetLayoutSupportKHR:3,
    TrimCommandPool:3, TrimCommandPoolKHR:3,
    AllocateMemory:4, FreeMemory:3, MapMemory:6, UnmapMemory:2,
    FlushMappedMemoryRanges:3, InvalidateMappedMemoryRanges:3,
    CreateBuffer:4, DestroyBuffer:3, GetBufferMemoryRequirements:3,
    GetBufferMemoryRequirements2:3, GetBufferMemoryRequirements2KHR:3,
    BindBufferMemory:4, BindBufferMemory2:3, BindBufferMemory2KHR:3,
    CreateImage:4, DestroyImage:3, GetImageMemoryRequirements:3,
    GetImageMemoryRequirements2:3, GetImageMemoryRequirements2KHR:3,
    BindImageMemory:4, BindImageMemory2:3, BindImageMemory2KHR:3,
    CreateImageView:4, DestroyImageView:3, CreateSampler:4, DestroySampler:3,
    CreateCommandPool:4, ResetCommandPool:3, DestroyCommandPool:3, AllocateCommandBuffers:3,
    FreeCommandBuffers:4, BeginCommandBuffer:2, EndCommandBuffer:1, ResetCommandBuffer:2,
    CmdUpdateBuffer:5, CmdCopyBuffer:5, CmdCopyBufferToImage:6, CmdCopyImageToBuffer:6, CmdCopyImage:7,
    CmdExecuteCommands:3, CmdPipelineBarrier:10, CmdClearColorImage:6, CmdBeginRendering:2, CmdBeginRenderingKHR:2,
    CmdEndRendering:1, CmdEndRenderingKHR:1, CmdSetViewport:4, CmdSetScissor:4,
    CmdBindPipeline:3, CmdDraw:5, CmdDrawIndexed:6, CmdBindIndexBuffer:4,
    CmdBindVertexBuffers:5, CmdBindDescriptorSets:8, CmdPushConstants:6, CmdDispatch:4,
    CreateRenderPass:4, CreateRenderPass2:4, CreateRenderPass2KHR:4, DestroyRenderPass:3,
    CreateFramebuffer:4, DestroyFramebuffer:3, GetRenderAreaGranularity:3,
    CmdBeginRenderPass:3, CmdBeginRenderPass2:3, CmdBeginRenderPass2KHR:3,
    CmdEndRenderPass:1, CmdEndRenderPass2:2, CmdEndRenderPass2KHR:2,
    CreatePipelineCache:4, DestroyPipelineCache:3, GetPipelineCacheData:4, MergePipelineCaches:4,
    CreateQueryPool:4, DestroyQueryPool:3, GetQueryPoolResults:8,
    ResetQueryPool:4, ResetQueryPoolEXT:4, CmdResetQueryPool:4, CmdWriteTimestamp:4,
    CreateShaderModule:4, DestroyShaderModule:3, CreatePipelineLayout:4, DestroyPipelineLayout:3,
    CreateGraphicsPipelines:6, CreateComputePipelines:6, DestroyPipeline:3,
    CreateDescriptorPool:4, DestroyDescriptorPool:3, ResetDescriptorPool:3,
    CreateDescriptorSetLayout:4, DestroyDescriptorSetLayout:3, AllocateDescriptorSets:3,
    FreeDescriptorSets:4, UpdateDescriptorSets:5,
 }
}

#[derive(Default)]
pub struct Loader {
    base: u64,
    state: Option<State>,
    waiting: Map<u64, std::time::Instant>,
}
impl Loader {
    pub fn install(&mut self, vm: &mut Vm64) -> Result<ModuleImage64, String> {
        // Recording only reads command arguments and retains the data it
        // needs. Keep the caller's quantum across consecutive recording calls.
        let traps: Vec<_> = ENTRIES
            .iter()
            .map(|&(name, _, api, _)| {
                if name.starts_with("vkCmd")
                    || matches!(
                        api,
                        Api::GetInstanceProcAddr
                            | Api::GetDeviceProcAddr
                            | Api::BeginCommandBuffer
                            | Api::EndCommandBuffer
                            | Api::UpdateDescriptorSets
                    )
                {
                    DIRECT
                } else {
                    TRAP
                }
            })
            .collect();
        self.base = vm
            .install_thunks(&traps)
            .map_err(|e| format!("{DLL}: {e:?}"))?
            .0;
        let exports: Vec<_> = ENTRIES
            .iter()
            .enumerate()
            .map(|(i, &(name, ..))| Export64 {
                name,
                ordinal: i as u16 + 1,
                thunk: GuestVa(self.base + 2 * i as u64),
            })
            .collect();
        ModuleImage64::build(DLL, None, &exports, &[], &[])
    }

    pub fn export(&self, name: &str) -> Option<GuestVa> {
        (self.base != 0).then_some(())?;
        let index = ENTRIES.iter().position(|&(n, ..)| n == name)?;
        Some(GuestVa(self.base + 2 * index as u64))
    }

    pub fn dispatch(
        &mut self,
        entry: u64,
        state: &mut Amd64State,
        vm: &mut Vm64,
        ext: &mut Ext,
    ) -> Result<bool, String> {
        let index = (entry - self.base) / 2;
        let &(name, _, api, arity) = ENTRIES.get(index as usize).ok_or("unknown Vulkan entry")?;
        let call = Invocation {
            state,
            space: &mut vm.memory,
        };
        let mut args = call.arguments(Callee::Function, Some(Class::Integer));
        let mut a = [0u64; 10];
        for arg in &mut a[..arity] {
            *arg = args.next().map_err(|e| format!("{name}: {e:?}"))?;
        }
        if self.state.is_none() {
            self.state = Some(State::new(Gpu::request(false).map_err(|e| e.to_string())?));
        }
        let teb = state.gs_base;
        let start = if api == Api::WaitForFences && a[4] != 0 {
            let start = self
                .waiting
                .remove(&teb)
                .unwrap_or_else(std::time::Instant::now);
            a[4] = a[4].saturating_sub(start.elapsed().as_nanos() as u64);
            Some(start)
        } else {
            None
        };
        let result = self
            .state
            .as_mut()
            .unwrap()
            .call(api, a, self.base, vm, ext);
        let value = match result {
            Ok(v) => v,
            Err(Error::Yield) => {
                self.waiting.insert(teb, start.unwrap());
                state.rip = entry;
                return Ok(true);
            }
            Err(Error::Status(code)) => code as u32 as u64,
            Err(Error::Fault(e)) => return Err(format!("{name}: {e}")),
        };
        Invocation {
            state,
            space: &mut vm.memory,
        }
        .finish(Some(ReturnValue::Rax(value)))
        .map_err(|e| format!("{name}: {e:?}"))?;
        Ok(false)
    }
}

#[derive(Debug)]
enum Error {
    Yield,
    Fault(String),
    Status(i32),
}
type Vk<T = ()> = Result<T, Error>;
impl From<MemoryError> for Error {
    fn from(e: MemoryError) -> Self {
        Self::Fault(format!("guest memory: {e:?}"))
    }
}
impl From<adv_device::gpu::Error> for Error {
    fn from(e: adv_device::gpu::Error) -> Self {
        Self::Fault(e.to_string())
    }
}
impl From<adv_gpu::Error> for Error {
    fn from(e: adv_gpu::Error) -> Self {
        Self::Fault(e.to_string())
    }
}

fn word(m: &SparseMemory, p: u64) -> Vk<u32> {
    Ok(GuestPtr64::new(p).read(m)?)
}
fn wide(m: &SparseMemory, p: u64) -> Vk<u64> {
    Ok(GuestPtr64::new(p).read(m)?)
}
fn put<T: bytemuck::Pod>(m: &mut SparseMemory, p: u64, v: T) -> Vk {
    Ok(GuestPtr64::new(p).write(m, v)?)
}
fn string(m: &SparseMemory, mut p: u64) -> Vk<String> {
    let mut bytes = Vec::new();
    loop {
        let b: u8 = GuestPtr64::new(p).read(m)?;
        if b == 0 {
            break;
        }
        bytes.push(b);
        p += 1;
    }
    String::from_utf8(bytes).map_err(|_| Error::Status(-3))
}

fn enumerate<T: bytemuck::Pod>(
    m: &mut SparseMemory,
    count: u64,
    data: u64,
    items: &[T],
) -> Vk<u64> {
    if data == 0 {
        put(m, count, items.len() as u32)?;
        return Ok(0);
    }
    let n = (word(m, count)? as usize).min(items.len());
    m.write(data, bytemuck::cast_slice(&items[..n]))?;
    put(m, count, n as u32)?;
    Ok(if n < items.len() { 5 } else { 0 })
}

struct State {
    gpu: Gpu,
    next: u64,
    resources: resources::Resources,
    commands: Map<u64, commands::List>,
    fences: Map<u64, commands::Fence>,
    queries: Map<u64, commands::Queries>,
    passes: Map<u64, commands::Pass>,
    framebuffers: Map<u64, Vec<u64>>,
    semaphores: Map<u64, bool>,
    surfaces: Map<u64, u32>,
    swaps: Map<u64, resources::Swap>,
    shaders: Map<u64, pipeline::Shader>,
    pipelines: Map<u64, pipeline::Pipeline>,
    sets: Map<u64, pipeline::Set>,
}
impl State {
    fn new(gpu: Gpu) -> Self {
        Self {
            gpu,
            next: 16,
            resources: Default::default(),
            commands: Map::default(),
            fences: Map::default(),
            queries: Map::default(),
            passes: Map::default(),
            framebuffers: Map::default(),
            semaphores: Map::default(),
            surfaces: Map::default(),
            swaps: Map::default(),
            shaders: Map::default(),
            pipelines: Map::default(),
            sets: Map::default(),
        }
    }
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    fn call(&mut self, api: Api, a: [u64; 10], base: u64, vm: &mut Vm64, ext: &mut Ext) -> Vk<u64> {
        use Api::*;
        let m = &mut vm.memory;
        match api {
            GetInstanceProcAddr | GetDeviceProcAddr => {
                let name = string(m, a[1])?;
                let found = ENTRIES.iter().position(|&(n, scope, ..)| {
                    n == name
                        && if api == GetDeviceProcAddr {
                            scope == Scope::Device && a[0] != 0
                        } else {
                            a[0] != 0 || scope == Scope::Global
                        }
                });
                return Ok(found.map_or(0, |i| base + 2 * i as u64));
            }
            CreateInstance => put(m, a[2], self.id())?,
            CreateWin32SurfaceKHR => {
                let id = self.id();
                self.surfaces.insert(id, word(m, a[1] + 32)?);
                put(m, a[3], id)?;
            }
            DestroySurfaceKHR => {
                self.surfaces.remove(&a[1]);
            }
            GetPhysicalDeviceSurfaceCapabilitiesKHR => {
                let hwnd = self.surfaces[&a[1]];
                let [width, height] =
                    (ext.get::<Windows>().client)(ext, hwnd).ok_or(Error::Status(-1000000000))?;
                let dim = self.gpu.device().caps().limits.max_image_2d;
                put(
                    m,
                    a[2],
                    [2u32, 4, width, height, 1, 1, dim, dim, 1, 1, 1, 1, 0x17],
                )?;
            }
            CreateDevice | CreatePipelineCache | CreateCommandPool | CreateDescriptorPool
            | CreatePipelineLayout => put(m, a[3], self.id())?,
            CreateDescriptorSetLayout
            | GetDescriptorSetLayoutSupport
            | GetDescriptorSetLayoutSupportKHR => {
                let mut supported = true;
                let bindings = wide(m, a[1] + 24)?;
                for i in 0..u64::from(word(m, a[1] + 20)?) {
                    let at = bindings + i * 24;
                    supported &= matches!(word(m,at+4)?,0..=3|6..=9) && word(m, at + 8)? <= 256;
                }
                if api == CreateDescriptorSetLayout {
                    if !supported {
                        return Err(Error::Status(-8));
                    }
                    put(m, a[3], self.id())?;
                } else {
                    put(m, a[2] + 16, u32::from(supported))?;
                }
            }
            // The backend owns a single shared cache. No driver-specific
            // binaries are exported to a guest application cache.
            GetPipelineCacheData => {
                if a[3] == 0 {
                    put(m, a[2], 32u64)?;
                } else if wide(m, a[2])? < 32 {
                    put(m, a[2], 0u64)?;
                    return Ok(5);
                } else {
                    put(m, a[2], 32u64)?;
                    put(m, a[3], [32u32, 1, 0, 0, 0, 0, 0, 0])?;
                }
            }
            DestroyPipelineCache
            | MergePipelineCaches
            | DestroyInstance
            | DestroyDevice
            | DestroyDescriptorSetLayout
            | DestroyPipelineLayout => {}
            GetDeviceQueue => put(m, a[3], 2u64)?,
            GetDeviceQueue2 => put(m, a[2], 2u64)?,
            EnumerateInstanceVersion
            | EnumerateInstanceExtensionProperties
            | EnumerateInstanceLayerProperties
            | EnumeratePhysicalDevices
            | GetPhysicalDeviceProperties
            | GetPhysicalDeviceProperties2
            | GetPhysicalDeviceProperties2KHR
            | GetPhysicalDeviceFeatures
            | GetPhysicalDeviceFeatures2
            | GetPhysicalDeviceFeatures2KHR
            | GetPhysicalDeviceMemoryProperties
            | GetPhysicalDeviceMemoryProperties2
            | GetPhysicalDeviceMemoryProperties2KHR
            | GetPhysicalDeviceFormatProperties
            | GetPhysicalDeviceFormatProperties2
            | GetPhysicalDeviceFormatProperties2KHR
            | GetPhysicalDeviceImageFormatProperties
            | GetPhysicalDeviceImageFormatProperties2
            | GetPhysicalDeviceImageFormatProperties2KHR
            | GetPhysicalDeviceQueueFamilyProperties
            | GetPhysicalDeviceQueueFamilyProperties2
            | GetPhysicalDeviceQueueFamilyProperties2KHR
            | EnumerateDeviceExtensionProperties
            | EnumerateDeviceLayerProperties
            | GetPhysicalDeviceWin32PresentationSupportKHR
            | GetPhysicalDeviceSurfaceSupportKHR
            | GetPhysicalDeviceSurfaceFormatsKHR
            | GetPhysicalDeviceSurfacePresentModesKHR => {
                return adapter::query(self.gpu.device().caps(), api, m, a);
            }
            CreateSwapchainKHR
            | DestroySwapchainKHR
            | GetSwapchainImagesKHR
            | AcquireNextImageKHR
            | QueuePresentKHR => return self.swap(api, m, a, ext),
            AllocateMemory
            | FreeMemory
            | MapMemory
            | UnmapMemory
            | FlushMappedMemoryRanges
            | InvalidateMappedMemoryRanges
            | CreateBuffer
            | DestroyBuffer
            | GetDeviceBufferMemoryRequirements
            | GetDeviceBufferMemoryRequirementsKHR
            | GetDeviceImageMemoryRequirements
            | GetDeviceImageMemoryRequirementsKHR
            | GetBufferMemoryRequirements
            | GetBufferMemoryRequirements2
            | GetBufferMemoryRequirements2KHR
            | BindBufferMemory
            | BindBufferMemory2
            | BindBufferMemory2KHR
            | CreateImage
            | DestroyImage
            | GetImageMemoryRequirements
            | GetImageMemoryRequirements2
            | GetImageMemoryRequirements2KHR
            | BindImageMemory
            | BindImageMemory2
            | BindImageMemory2KHR
            | CreateImageView
            | DestroyImageView
            | CreateSampler
            | DestroySampler => self.resource(api, vm, a)?,
            CreateGraphicsPipelines
            | CreateComputePipelines
            | DestroyPipeline
            | CreateShaderModule
            | DestroyShaderModule
            | DestroyDescriptorPool
            | ResetDescriptorPool
            | AllocateDescriptorSets
            | FreeDescriptorSets
            | UpdateDescriptorSets => self.pipeline(api, m, a)?,
            _ => return self.command(api, m, a),
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests;
