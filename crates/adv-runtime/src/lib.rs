//! Assembly of the Wine userland with the host fronts, devices and execution.
pub use adv_codepage as codepage;
pub use adv_device::midi::check_bank as check_sound_bank;
pub use adv_device::text::Overrides as FontOverrides;
pub use adv_device::text::system_font_families;
pub use adv_nt::file::network;
mod debug_views;
pub mod disc;
mod graphics;
pub mod reallive;
/// The Wine userland: sessions, the host fronts and their drivers.
#[cfg(unix)]
pub mod wine;
/// The in-process JIT address map, for the debugger's sampler.
#[cfg(target_arch = "aarch64")]
pub use adv_cpu::jit_map::{
    Location as JitLocation, Part as JitPart, code_of as jit_map_code_of,
    enable_memory as jit_map_enable, locate as jit_map_locate, lookup as jit_map_lookup,
    stub as jit_map_stub,
};
pub use adv_cpu::translate::context::panic_context;
#[cfg(target_os = "ios")]
pub use adv_cpu::{
    CodePoolSnapshot, code_pool_snapshot, code_pool_state, prepare_code_pool_after_attach,
    prepare_code_pool_if_debugged,
};
pub use adv_cpu::{CompileStrategy, Cpu, Engine, EngineOptions, HostFeatures};
pub use adv_drv::user::input::Pointer;
pub use adv_nt::native::{
    BodyCount as NativeBodyCount, Boundary as NativeBoundary,
    observe_host_calls as native_observe_host_calls,
};
pub use debug_views::DebugTarget;

/// Reserves the guest window for the life of the app (IOS-MEM-3); call it
/// at launch before any webview loads.
#[cfg(target_os = "ios")]
pub fn reserve_guest_window() -> Result<(), String> {
    adv_cpu::virtual_memory::GuestWindow::preserve()
}

/// What `reserve_guest_window` saw (IOS-MEM-5).
#[cfg(target_os = "ios")]
pub fn guest_address_space() -> Option<adv_cpu::virtual_memory::AddressSpace> {
    adv_cpu::virtual_memory::GuestWindow::launch_address_space()
}
pub use adv_device::ui::{
    ControlKind, DialogControl, DialogEvent, DialogFont, DialogImage, DialogSet, DialogTarget,
    DialogWindow, InputView, MenuBar, MenuCommand, MenuEvent, MenuItem, MenuKey, PopupPresentation,
    WindowView, kind as control_kind,
};
#[cfg(feature = "gpu")]
pub use adv_dx::d3d9::{
    FrameCounters as D3d9Counters, frame_counters as d3d9_counters, frame_trace as d3d9_frame,
};
pub use adv_dx::dsound::{AudioSourceStatus, PcmDigest};
#[cfg(all(feature = "gpu", feature = "graphics-counters"))]
pub use adv_dx::{
    d3d9::traffic as d3d9_traffic,
    d3d11::{
        capture_counters as d3d11_capture_counters, frame_counters as d3d11_counters,
        traffic as d3d11_traffic, variant_counters as d3d11_variant_counters,
    },
};
pub use graphics::{
    FrameConsumer, FrameProducer, FrameView, GraphicsStats, PendingFrame, Presenter, Snapshot,
    VideoCursorRegion, frame_mailbox,
};
