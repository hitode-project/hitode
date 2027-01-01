//! Direct3D 11 device and context front.
mod abi;
pub mod caps;
pub mod desc;
mod exports;
mod glue;
pub mod object;
mod ops;
#[cfg(feature = "gpu")]
pub mod recording;
#[cfg(feature = "gpu")]
mod resource;
pub mod state;

pub(crate) use glue::win64::lookup as win64;
pub use glue::{
    attach_pipeline, attach_resource, attach_view, configure_devices, configure_devices_ext,
    install_children, install_children64, register_children,
};

#[cfg(feature = "gpu")]
pub use glue::{
    configure_event_signal, configure_event_signal_ext, configure_gpu, configure_gpu_ext,
    configure_surface_dc, configure_surface_dc_ext, configure_swap_chains,
    configure_swap_chains_ext, fork_gpu, fork_gpu_ext, pump, pump64,
};

#[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
pub use glue::{capture_counters, frame_counters, traffic, variant_counters};
