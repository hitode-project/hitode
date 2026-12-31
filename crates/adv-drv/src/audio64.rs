//! `wineadvaudio.drv` for AMD64: mmdevapi's Unix call table and WinMM's driver
//! exports, over the streams and the synthesizer of [`crate::audio`].
use adv_abi::dll64::{Export64, ModuleImage64};
use adv_cpu::GuestVa;
use adv_machine::amd64::Vm64;
use adv_machine::{Ext, ServiceEnv, Services};

use crate::audio::{ENTRIES, EXPORTS, MODULE};
use crate::guest;
use crate::win64::{Abi, Wide};

/// Put the Unix call table in `vm` and build the image. The loader binds the
/// table to the module. [`crate::win64::install`] does this for both drivers.
pub(crate) fn install(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
) -> Result<(ModuleImage64, GuestVa), String> {
    let wide = ext.get_mut::<Wide>();
    let entries = wide.publish(vm, Abi::Unix, &ENTRIES)?;
    let traps = wide.publish(vm, Abi::Windows, &EXPORTS.map(|(_, handler)| handler))?;
    let table = {
        let mut env = ServiceEnv {
            context: 0,
            vm,
            services,
            ext,
            thunk: 0,
        };
        let table = guest::alloc(&mut env, 8 * entries.len() as u32)?;
        for (index, entry) in entries.iter().enumerate() {
            guest::write_pointer(&mut env, table + 8 * index as u64, entry.0)?;
        }
        table
    };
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
    Ok((image, GuestVa(table)))
}
