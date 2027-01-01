//! `wineadv.drv` for AMD64: the driver table win32u.so calls through, over the
//! functions of [`crate::user`], and the image whose DllMain hands it over.
//! [`crate::win64::install`] prepares the process these serve and calls [`install`].
use adv_abi::dll64::ModuleImage64;
use adv_cpu::GuestVa;
use adv_machine::amd64::Vm64;
use adv_machine::{Ext, ServiceEnv, Services};
use adv_nt::native::UserServices;

use crate::guest;
use crate::user::{FUNCS, Funcs, MODULE, SURFACE_FUNCS, attach, display, input, surface};
use crate::win64::{Abi, DesktopThread, Wide};

pub(crate) mod tls;

/// Run the driver function whose trap the guest reached, or continue one whose
/// guest call returned.
pub use crate::win64::handle as dispatch;

/// Bytes of `struct user_driver_funcs` and the `struct window_surface_funcs`
/// the driver keeps behind it.
const TABLE: u32 = SURFACE_FUNCS.1 + 8 * surface::FUNCS.len() as u32;

/// Put the driver's state in `ext` and its table in `vm`, and build its image.
pub fn install(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
) -> Result<ModuleImage64, String> {
    ext.get_or_default::<UserServices>();
    ext.get_or_default::<input::Presentation>();
    let table = build_driver_table(vm, services, ext)?;
    ext.insert(Funcs(table.0));
    {
        let mut env = ServiceEnv {
            context: 0,
            vm,
            services,
            ext,
            thunk: 0,
        };
        display::install_wide(&mut env)?;
    }
    let desktop_thread =
        ext.get_mut::<Wide>()
            .publish(vm, Abi::Windows, &[crate::user::desktop_thread_64])?[0];
    ext.insert(DesktopThread(desktop_thread));
    image(vm, ext)
}

/// `struct user_driver_funcs` with an entry for each driver function. Unset
/// ones keep Wine's null driver behavior.
pub fn build_driver_table(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
) -> Result<GuestVa, String> {
    let handlers: Vec<_> = FUNCS
        .iter()
        .map(|func| func.handler)
        .chain(surface::FUNCS.map(|(_, handler)| handler))
        .collect();
    let entries = ext.get_mut::<Wide>().publish(vm, Abi::Unix, &handlers)?;
    let offsets = FUNCS
        .iter()
        .map(|func| func.offsets.1)
        .chain((0..surface::FUNCS.len() as u32).map(|index| SURFACE_FUNCS.1 + 8 * index));
    let mut env = ServiceEnv {
        context: 0,
        vm,
        services,
        ext,
        thunk: 0,
    };
    let table = guest::alloc(&mut env, TABLE)?;
    for (offset, entry) in offsets.zip(entries) {
        guest::write_pointer(&mut env, table + u64::from(offset), entry.0)?;
    }
    Ok(GuestVa(table))
}

/// The driver's image. Its entry is a Windows function.
pub fn image(vm: &mut Vm64, ext: &mut Ext) -> Result<ModuleImage64, String> {
    let entry = ext.get_mut::<Wide>().publish(vm, Abi::Windows, &[attach])?[0];
    ModuleImage64::build(MODULE, Some(entry), &[], &[], &[])
}
