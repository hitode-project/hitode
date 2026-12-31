//! The display the driver reports: one adapter and monitor, at a fixed
//! 2560x1440 desktop, with the bounded mode list the old stack's DirectDraw
//! offers. Fronts change what is presented; the desktop never changes.
use adv_abi::{Conv, Registry};
use adv_cpu::backend::Prot;
use adv_machine::layout::PAGE;
use adv_machine::{ServiceEnv, ServiceOutcome};

use super::MODULE;
use crate::guest::{self, Target};
use crate::win64::Abi;

/// The desktop's size. A high-density host screen shows a 1920x1080 client at one
/// device pixel per game pixel, so the desktop leaves room for it and its frame:
/// win32u clamps windows to the screen as the old stack never did.
pub const DESKTOP: (u32, u32) = (2560, 1440);
/// The old stack's taskbar, which its work area leaves out at the bottom.
const TASKBAR: u32 = 40;
const SIZES: [(u32, u32); 7] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
];
const DEPTHS: [u32; 2] = [32, 16];

/// `sizeof(DEVMODEW)`, and its fields the modes set.
const DEVMODE: u32 = 220;
const DM_SIZE: u32 = 68;
const DM_FIELDS: u32 = 72;
const DM_BITS_PER_PEL: u32 = 168;
const DM_PELS_WIDTH: u32 = 172;
const DM_PELS_HEIGHT: u32 = 176;
const DM_DISPLAY_FREQUENCY: u32 = 184;
const FIELDS: u32 = 0x80 | 0x4_0000 | 0x8_0000 | 0x10_0000 | 0x20_0000 | 0x40_0000;
const DM_POSITION: u32 = 0x20;
/// ATTACHED_TO_DESKTOP, PRIMARY_DEVICE and VGA_COMPATIBLE.
const SOURCE_FLAGS: u32 = 0x15;
const DPI: u32 = 96;

/// Where the page that `UpdateDisplayDevices` hands win32u lays out each
/// part: `struct pci_id`, the source name, `struct gdi_monitor`, then the
/// current mode followed by the mode list.
const PCI_ID: u32 = 0;
const NAME: u32 = 8;
const MONITOR: u32 = 16;
const CURRENT: u32 = 64;
const MODES: u32 = CURRENT + DEVMODE;

/// The guest page that describes the display.
struct Display(u64);

pub(super) fn register(registry: &mut Registry) {
    registry.add(
        MODULE,
        "UpdateDisplayDevices",
        Conv::Cdecl { argc: 2 },
        |env| crate::run_service(env, 2, update),
    );
}

fn mode(width: u32, height: u32, depth: u32) -> [u8; DEVMODE as usize] {
    let mut mode = [0; DEVMODE as usize];
    for (offset, value) in [
        (DM_FIELDS, FIELDS),
        (DM_BITS_PER_PEL, depth),
        (DM_PELS_WIDTH, width),
        (DM_PELS_HEIGHT, height),
        (DM_DISPLAY_FREQUENCY, 60),
    ] {
        mode[offset as usize..offset as usize + 4].copy_from_slice(&value.to_le_bytes());
    }
    mode[DM_SIZE as usize..DM_SIZE as usize + 2].copy_from_slice(&(DEVMODE as u16).to_le_bytes());
    mode
}

/// `rc_monitor` and `rc_work` of `struct gdi_monitor`: the whole screen, and
/// the screen above the taskbar, as the old stack's work area.
fn monitor(width: u32, height: u32) -> [u32; 8] {
    [0, 0, width, height, 0, 0, width, height - TASKBAR]
}

/// Write the display's page.
pub(super) fn install(
    machine: &mut adv_machine::Machine<impl adv_cpu::backend::Backend>,
) -> Result<(), String> {
    let page = machine
        .sys
        .vm
        .alloc(&mut machine.cpu, PAGE, Prot::RW)
        .map_err(|e| e.to_string())?;
    machine
        .cpu
        .write(page, &contents())
        .map_err(|e| e.to_string())?;
    machine.ext.insert(Display(page.into()));
    Ok(())
}

/// [`install`] for the process [`crate::win64`] serves.
pub(crate) fn install_wide(env: &mut ServiceEnv<'_>) -> Result<(), String> {
    let page = guest::alloc(env, PAGE)?;
    guest::write(env, page, &contents())?;
    env.ext.insert(Display(page));
    Ok(())
}

/// The page both widths share: AMD64's `struct gdi_monitor` ends where the
/// current mode starts, and leaves its EDID empty.
fn contents() -> Vec<u8> {
    let mut bytes = vec![0u8; PAGE as usize];
    bytes[NAME as usize..NAME as usize + 8].copy_from_slice(b"Default\0");
    let (width, height) = DESKTOP;
    for (index, side) in monitor(width, height).into_iter().enumerate() {
        let at = MONITOR as usize + 4 * index;
        bytes[at..at + 4].copy_from_slice(&side.to_le_bytes());
    }
    let mut current = mode(width, height, DEPTHS[0]);
    current[DM_FIELDS as usize..DM_FIELDS as usize + 4]
        .copy_from_slice(&(FIELDS | DM_POSITION).to_le_bytes());
    bytes[CURRENT as usize..MODES as usize].copy_from_slice(&current);
    let modes = DEPTHS
        .into_iter()
        .flat_map(|depth| SIZES.map(|(width, height)| mode(width, height, depth)));
    for (index, mode) in modes.enumerate() {
        let at = (MODES + DEVMODE * index as u32) as usize;
        bytes[at..at + DEVMODE as usize].copy_from_slice(&mode);
    }
    bytes
}

/// The virtual screen's rectangle, in guest memory.
pub(super) fn screen(env: &ServiceEnv<'_>) -> u64 {
    // The monitor's rectangle comes first in `struct gdi_monitor`.
    env.ext.get::<Display>().0 + u64::from(MONITOR)
}

/// UpdateDisplayDevices(*manager, param): the adapter, its source, the
/// monitor and the modes, through the manager's callbacks.
pub(super) fn update(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let (manager, param) = (guest::arg(env, 0), guest::arg(env, 1));
    let page = env.ext.get::<Display>().0;
    let part = move |offset: u32| page + u64::from(offset);
    let pointer = guest::pick(env.ext, 4, 8);
    let callbacks = (0..4)
        .map(|index| {
            let address = guest::read_pointer(env, manager + pointer * index)?;
            Ok(Target {
                address,
                abi: Abi::Unix,
            })
        })
        .collect();
    let Ok::<Vec<_>, String>(callbacks) = callbacks else {
        return ServiceOutcome::Fail(format!("{MODULE}: unreadable device manager"));
    };
    let &[add_gpu, add_source, add_monitor, add_modes] = callbacks.as_slice() else {
        unreachable!()
    };
    let count = (SIZES.len() * DEPTHS.len()) as u64;
    guest::call(env, add_gpu, [0, part(PCI_ID), 0, param], move |env, _| {
        let source = [part(NAME), SOURCE_FLAGS.into(), DPI.into(), param];
        guest::call(env, add_source, source, move |env, _| {
            guest::call(env, add_monitor, [part(MONITOR), param], move |env, _| {
                let modes = [part(CURRENT), count, part(MODES), param];
                guest::call(env, add_modes, modes, |_, _| ServiceOutcome::Return(0))
            })
        })
    })
}

#[cfg(test)]
mod tests {
    // spec: WINE-GFX-9
    #[test]
    fn the_work_area_leaves_out_the_taskbar() {
        assert_eq!(
            super::monitor(1920, 1080),
            [0, 0, 1920, 1080, 0, 0, 1920, 1040]
        );
    }

    // spec: WINE-GFX-9
    #[test]
    fn the_desktop_holds_a_framed_full_hd_window() {
        // win32u's SM_CYMAXTRACK is the screen height plus 4 and two frames;
        // a full-HD client adds a caption and two frames.
        let (width, height) = super::DESKTOP;
        assert!(width >= 1920 + 2 * 8 && height + 4 >= 1080 + 23 + 2 * 8);
        assert!(super::SIZES.contains(&(width, height)));
    }
}
