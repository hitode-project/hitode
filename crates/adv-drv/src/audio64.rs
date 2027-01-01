//! `wineadvaudio.drv` for AMD64: mmdevapi's Unix call table and WinMM's driver
//! exports, over the streams and the synthesizer of [`crate::audio`].
use adv_abi::dll64::{Export64, ModuleImage64};
use adv_cpu::GuestVa;
use adv_machine::amd64::Vm64;
use adv_machine::{Ext, Services};

use crate::audio::{ENTRIES, EXPORTS, MODULE};
use crate::win64::{Abi, Wide};

/// Put the Unix call table in `vm` and build the image. The loader binds the
/// table to the module. [`crate::win64::install`] does this for both drivers.
pub(crate) fn install(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
) -> Result<(ModuleImage64, GuestVa), String> {
    let table = crate::win64::unix_table(vm, services, ext, &ENTRIES)?;
    let traps =
        ext.get_mut::<Wide>()
            .publish(vm, Abi::Windows, &EXPORTS.map(|(_, handler)| handler))?;
    let exports: Vec<_> = EXPORTS
        .iter()
        .zip(traps)
        .zip(1..)
        .map(|((&(name, _), thunk), ordinal)| Export64 {
            name,
            ordinal,
            thunk,
        })
        .collect();
    let image = ModuleImage64::build(MODULE, None, &exports, &[], &[])?;
    Ok((image, table))
}
