//! AMD64 PE images for host modules, the 64-bit counterpart of [`crate::dll`].
//! `Machine64` recognizes a host call by the address of its trap, so an image
//! cannot hold traps of its own. Each entry jumps to one with the caller's
//! registers and stack untouched: the handler sees the Microsoft x64 call the
//! guest made, and answers it with [`crate::guest::ms_x64::Invocation`].

use std::collections::HashMap;

use adv_cpu::GuestVa;
use adv_cpu::amd64::{GuestAddressSpace, MemoryError};
use adv_pe::{ExportTarget, ImportModule, ImportName, PeError, scn, write64::DllWriter64};

use crate::dll::Forwarder;

const IMAGE_BASE: u64 = 0x1_8000_0000;
/// Bytes of one entry: the jump and its padding.
const STUB: usize = 8;

/// A public name and ordinal for a host trap of `Machine64`, as
/// `register_host_thunk` or `install_thunks` returned it.
pub struct Export64<'a> {
    pub name: &'a str,
    pub ordinal: u16,
    pub thunk: GuestVa,
}

/// A DLL built for the traps of one machine. Rebuild for another machine.
pub struct ModuleImage64 {
    name: String,
    bytes: Vec<u8>,
    imports: Vec<ImportModule>,
}

/// Entries by trap address, one per distinct trap.
struct Stubs {
    code_rva: u32,
    slots_rva: u32,
    slots: Vec<u8>,
    code: Vec<u8>,
    rvas: HashMap<u64, u32>,
}

impl Stubs {
    /// The RVA of the entry that reaches `thunk`.
    fn entry(&mut self, thunk: GuestVa) -> u32 {
        if let Some(&rva) = self.rvas.get(&thunk.0) {
            return rva;
        }
        let slot = self.slots_rva + self.slots.len() as u32;
        let rva = self.code_rva + self.code.len() as u32;
        // jmp [rip+slot]. The slot holds an address outside the image, which
        // rebasing must not change, so it has no relocation.
        self.code.extend_from_slice(&[0xff, 0x25]);
        self.code
            .extend_from_slice(&slot.wrapping_sub(rva + 6).to_le_bytes());
        self.code
            .resize(self.code.len().next_multiple_of(STUB), 0xcc);
        self.slots.extend_from_slice(&thunk.0.to_le_bytes());
        self.rvas.insert(thunk.0, rva);
        rva
    }
}

impl ModuleImage64 {
    /// Write entries for `exports` and, as DllMain, for `entry`. A forwarder
    /// without a name has only its ordinal. The input
    /// import modules declare names and ordinals; their `iat_rva` fields are
    /// ignored.
    pub fn build(
        module: &str,
        entry: Option<GuestVa>,
        exports: &[Export64<'_>],
        forwarders: &[Forwarder<'_>],
        imports: &[ImportModule],
    ) -> Result<Self, String> {
        let name = module.to_ascii_lowercase();
        if !(name.ends_with(".dll") || name.ends_with(".drv")) || name.contains(['/', '\\', ':']) {
            return Err("a host module needs a DLL file name".into());
        }
        let mut writer = DllWriter64::new(&name, IMAGE_BASE);
        let slots_rva = writer.next_rva();
        let traps = exports.len() + usize::from(entry.is_some());
        let slots_size = u32::try_from(traps * 8).map_err(|e| e.to_string())?;
        let mut stubs = Stubs {
            code_rva: slots_rva + slots_size.max(1).next_multiple_of(0x1000),
            slots_rva,
            slots: Vec::with_capacity(slots_size as usize),
            code: Vec::with_capacity(traps * STUB),
            rvas: HashMap::new(),
        };
        let mut pe_exports: Vec<_> = exports
            .iter()
            .map(|export| adv_pe::Export {
                name: Some(export.name.into()),
                ordinal: export.ordinal,
                target: ExportTarget::Rva(stubs.entry(export.thunk)),
            })
            .collect();
        pe_exports.extend(forwarders.iter().map(|forwarder| adv_pe::Export {
            name: (!forwarder.name.is_empty()).then(|| forwarder.name.into()),
            ordinal: forwarder.ordinal,
            target: ExportTarget::Forwarder(forwarder.target.into()),
        }));
        if let Some(entry) = entry {
            writer.set_entry(stubs.entry(entry));
        }
        let (bytes, imports) = (|| -> Result<_, PeError> {
            writer.section(".rdata", stubs.slots, slots_size, scn::MEM_READ | 0x40)?;
            let len = stubs.code.len() as u32;
            let flags = scn::CNT_CODE | scn::MEM_READ | scn::MEM_EXECUTE;
            let code_rva = writer.section(".text", stubs.code, len, flags)?;
            debug_assert_eq!(code_rva, stubs.code_rva);
            writer.exports(&pe_exports)?;
            let imports = writer.imports(imports)?;
            Ok((writer.finish()?, imports))
        })()
        .map_err(|e| e.to_string())?;
        Ok(Self {
            name,
            bytes,
            imports,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The slot of `module!name` in this image mapped at `base`. `name` is
    /// case-sensitive, or `#ordinal`; `module` is a DLL file name.
    pub fn import(&self, base: GuestVa, module: &str, name: &str) -> Option<Import64> {
        let import = self
            .imports
            .iter()
            .find(|m| m.dll.eq_ignore_ascii_case(module))?
            .imports
            .iter()
            .find(|i| match &i.name {
                ImportName::Name { name: imported, .. } => imported == name,
                ImportName::Ordinal(ordinal) => name == format!("#{ordinal}"),
            })?;
        let slot = base.0.checked_add(import.iat_rva.into())?;
        Some(Import64 {
            slot: GuestVa(slot),
        })
    }
}

/// A guest IAT slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Import64 {
    slot: GuestVa,
}

impl Import64 {
    /// The function the slot holds now. Read it for every call, so that guest
    /// changes to the slot intercept the next one.
    pub fn target(self, space: &GuestAddressSpace) -> Result<GuestVa, MemoryError> {
        let mut target = [0; 8];
        space.read(self.slot.0, &mut target)?;
        Ok(GuestVa(u64::from_le_bytes(target)))
    }
}
