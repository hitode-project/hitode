//! `wineadvaudio.drv` for AMD64: mmdevapi's Unix call table and WinMM's driver
//! exports, over the streams and the synthesizer of [`crate::audio`].
use adv_abi::Env;
use adv_abi::dll64::{Export64, ModuleImage64};
use adv_cpu::GuestVa;
use adv_machine::amd64::Vm64;

use crate::audio::{ENTRIES, EXPORTS, MODULE};
use crate::guest;
use crate::win64::{self, Abi, Wide};

/// Put the Unix call table in `vm` and build the image. The loader binds the
/// table to the module. [`win64::install`] does this for both drivers.
pub(crate) fn install(
    vm: &mut Vm64,
    env: &mut Env<'_>,
) -> Result<(ModuleImage64, GuestVa), String> {
    let wide = env.ext.get_mut::<Wide>();
    let entries = wide.publish(vm, Abi::Unix, &ENTRIES)?;
    let traps = wide.publish(vm, Abi::Windows, &EXPORTS.map(|(_, handler)| handler))?;
    let table = win64::lend(vm, env, |env| -> Result<u64, String> {
        let table = guest::alloc(env, 8 * entries.len() as u32)?;
        for (index, entry) in entries.iter().enumerate() {
            guest::write_pointer(env, table + 8 * index as u64, entry.0)?;
        }
        Ok(table)
    })?;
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
