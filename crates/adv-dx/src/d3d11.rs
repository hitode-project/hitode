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

pub use glue::{
    attach_pipeline, attach_resource, attach_view, configure_devices, inspect_resource,
    install_children, register_children, shadow_write_seq,
};

#[cfg(feature = "gpu")]
pub use glue::{
    configure_event_signal, configure_gpu, configure_surface_dc, configure_swap_chains, fork_gpu,
    present_extent, pump, readback_present,
};

#[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
pub use glue::{capture_counters, frame_counters, traffic, variant_counters};
