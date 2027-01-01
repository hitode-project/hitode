//! PE images for host modules. Entries carry machine-owned transport tokens,
//! never host pointers, and use the registered convention's return instruction.
//! Wine-independent import calls capture an image's IAT slot at export entry,
//! then read that slot whenever the host implementation calls it. Entries pass
//! their relocated guest image base in volatile EDX for this initial capture.
//! Host code entered another way, such as a COM method, binds with the base
//! the loader reports for the image.

use std::collections::HashMap;
use std::sync::Arc;

use adv_cpu::backend::{Backend, GuestExt, Reg};
use adv_machine::{Machine, outcome::Resume};
use adv_pe::{ExportTarget, ImportModule, PeError, scn, write::DllWriter};

use crate::{Conv, Env, Outcome};

const IMAGE_BASE: u32 = 0x1000_0000;

/// A public name and ordinal for a registered host function.
pub struct Export<'a> {
    pub name: &'a str,
    pub ordinal: u16,
}

/// An export forwarded directly to another module's symbol (`module.symbol`).
pub struct Forwarder<'a> {
    pub name: &'a str,
    pub ordinal: u16,
    pub target: &'a str,
}

/// A DLL built for the bindings of one machine. Rebuild for another machine.
pub struct ModuleImage {
    name: String,
    bytes: Vec<u8>,
}

/// The imports of each image, by its entries' thunks and by its name.
#[derive(Default)]
struct Entries {
    thunks: HashMap<u32, Arc<Vec<ImportModule>>>,
    images: HashMap<String, Arc<Vec<ImportModule>>>,
}

/// Entry code for host functions, one stub per thunk.
#[derive(Default)]
struct Stubs {
    code_rva: u32,
    code: Vec<u8>,
    entries: Vec<u32>,
    relocations: Vec<u32>,
    rvas: HashMap<u32, u32>,
}

impl Stubs {
    /// The RVA of the stub that enters the host function `module!name`.
    fn entry<B: Backend>(
        &mut self,
        machine: &mut Machine<B>,
        module: &str,
        name: &str,
    ) -> Result<u32, String> {
        if machine
            .sys
            .thunks
            .resolver()
            .host_fn(module, name)
            .is_none()
        {
            return Err(format!("host function not registered: {module}!{name}"));
        }
        machine
            .sys
            .thunks
            .publish(&mut machine.cpu, module, name)
            .map_err(|e| e.to_string())?;
        let canonical = machine.sys.thunks.resolver().canonical_name(module, name);
        let index = machine
            .sys
            .thunks
            .published_index(module, canonical.as_deref().unwrap_or(name))
            .unwrap();
        if let Some(&rva) = self.rvas.get(&index) {
            return Ok(rva);
        }
        let code = &mut self.code;
        let thunk = machine.sys.thunks.get(index);
        let rva = self.code_rva + u32::try_from(code.len()).map_err(|e| e.to_string())?;
        // Relocatable hotpatch prologue, then the same transport as the
        // machine's ordinary thunks. This entry enters the host body.
        code.extend_from_slice(&[0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d]);
        // EDX is volatile under every registered convention. A relocated
        // guest image base survives copying this entry into a detour.
        code.push(0xba); // mov edx, image_base
        self.relocations.push(self.code_rva + code.len() as u32);
        code.extend_from_slice(&IMAGE_BASE.to_le_bytes());
        code.push(0x68);
        code.extend_from_slice(&thunk.transport_token.unwrap().word().to_le_bytes());
        code.extend_from_slice(&[0xcd, adv_cpu::backend::asm::TRAP_VECTOR]);
        self.entries.push(index);
        match thunk.f.conv {
            Conv::Cdecl { .. } | Conv::CdeclVariadic { .. } => code.push(0xc3),
            Conv::Stdcall { argc } => {
                code.push(0xc2);
                code.extend_from_slice(&(u16::from(argc) * 4).to_le_bytes());
            }
        }
        self.rvas.insert(index, rva);
        Ok(rva)
    }
}

impl ModuleImage {
    /// Publish the named host functions and write their PE entries. The input
    /// import modules declare names/ordinals; their `iat_rva` fields are ignored.
    pub fn build<B: Backend>(
        machine: &mut Machine<B>,
        module: &str,
        exports: &[Export<'_>],
        imports: &[ImportModule],
    ) -> Result<Self, String> {
        Self::build_with_entry(machine, module, None, exports, imports)
    }

    /// [`Self::build`], with the host function `entry` (stdcall, three
    /// arguments) as the image's DllMain.
    pub fn build_with_entry<B: Backend>(
        machine: &mut Machine<B>,
        module: &str,
        entry: Option<&str>,
        exports: &[Export<'_>],
        imports: &[ImportModule],
    ) -> Result<Self, String> {
        Self::assemble(machine, module, entry, exports, &[], imports, None)
    }

    /// [`Self::build`] for an image that takes the place of `original`'s file,
    /// keeping its resources, such as type libraries and version information.
    pub fn build_replacing<B: Backend>(
        machine: &mut Machine<B>,
        module: &str,
        exports: &[Export<'_>],
        imports: &[ImportModule],
        original: &[u8],
    ) -> Result<Self, String> {
        let original = adv_pe::Pe::parse(original).map_err(|e| e.to_string())?;
        Self::assemble(
            machine,
            module,
            None,
            exports,
            &[],
            imports,
            Some(&original),
        )
    }

    /// [`Self::build_replacing`], adding PE export forwarders alongside host exports.
    pub fn build_replacing_with_forwarders<B: Backend>(
        machine: &mut Machine<B>,
        module: &str,
        exports: &[Export<'_>],
        forwarders: &[Forwarder<'_>],
        imports: &[ImportModule],
        original: &[u8],
    ) -> Result<Self, String> {
        let original = adv_pe::Pe::parse(original).map_err(|e| e.to_string())?;
        Self::assemble(
            machine,
            module,
            None,
            exports,
            forwarders,
            imports,
            Some(&original),
        )
    }

    fn assemble<B: Backend>(
        machine: &mut Machine<B>,
        module: &str,
        entry: Option<&str>,
        exports: &[Export<'_>],
        forwarders: &[Forwarder<'_>],
        imports: &[ImportModule],
        original: Option<&adv_pe::Pe>,
    ) -> Result<Self, String> {
        let name = module.to_ascii_lowercase();
        if !(name.ends_with(".dll") || name.ends_with(".drv")) || name.contains(['/', '\\', ':']) {
            return Err("a host module needs a DLL file name".into());
        }
        let mut writer = DllWriter::new(&name, IMAGE_BASE);
        let mut stubs = Stubs {
            code_rva: writer.next_rva(),
            ..Stubs::default()
        };
        let mut pe_exports = Vec::new();
        for export in exports {
            let rva = stubs.entry(machine, &name, export.name)?;
            pe_exports.push(adv_pe::Export {
                name: Some(export.name.into()),
                ordinal: export.ordinal,
                target: ExportTarget::Rva(rva),
            });
        }
        for forwarder in forwarders {
            pe_exports.push(adv_pe::Export {
                name: Some(forwarder.name.into()),
                ordinal: forwarder.ordinal,
                target: ExportTarget::Forwarder(forwarder.target.into()),
            });
        }
        if let Some(entry) = entry {
            let rva = stubs.entry(machine, &name, entry)?;
            writer.set_entry(rva);
        }
        let Stubs {
            code,
            entries,
            relocations,
            ..
        } = stubs;
        let result = (|| -> Result<_, PeError> {
            let len = code.len() as u32;
            writer.section(
                ".text",
                code,
                len,
                scn::CNT_CODE | scn::MEM_READ | scn::MEM_EXECUTE,
            )?;
            writer.exports(&pe_exports)?;
            let imports = writer.imports(imports)?;
            writer.relocations(&relocations)?;
            if let Some(original) = original {
                writer.resources(original)?;
            }
            Ok((writer.finish()?, Arc::new(imports)))
        })()
        .map_err(|e| e.to_string())?;
        let known = machine.ext.get_or_default::<Entries>();
        for index in entries {
            known.thunks.insert(index, result.1.clone());
        }
        known.images.insert(name.clone(), result.1.clone());
        Ok(Self {
            name,
            bytes: result.0,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// A guest IAT slot, captured at host export entry and reusable in continuations.
#[derive(Clone, Copy)]
pub struct Import {
    slot: u32,
}

impl Import {
    /// Capture before returning an Outcome or entering guest code. `name` is
    /// case-sensitive, or `#ordinal`; `module` is a DLL file name.
    pub fn bind(env: &Env<'_>, module: &str, name: &str) -> Option<Self> {
        let imports = env.ext.try_get::<Entries>()?.thunks.get(&env.thunk)?;
        Self::find(imports, env.cpu.reg(Reg::Edx), module, name)
    }

    /// Bind in the built image `image` that the loader mapped at `base`.
    pub fn bind_in(
        env: &Env<'_>,
        image: &str,
        base: u32,
        module: &str,
        name: &str,
    ) -> Option<Self> {
        Self::bind_in_ext(env.ext, image, base, module, name)
    }

    /// Bind in the built image `image` using only [`adv_machine::Ext`].
    pub fn bind_in_ext(
        ext: &adv_machine::Ext,
        image: &str,
        base: u32,
        module: &str,
        name: &str,
    ) -> Option<Self> {
        let imports = ext.try_get::<Entries>()?.images.get(image)?;
        Self::find(imports, base, module, name)
    }

    fn find(imports: &[ImportModule], base: u32, module: &str, name: &str) -> Option<Self> {
        let import = imports
            .iter()
            .find(|m| m.dll.eq_ignore_ascii_case(module))?
            .imports
            .iter()
            .find(|i| match &i.name {
                adv_pe::ImportName::Name { name: imported, .. } => imported == name,
                adv_pe::ImportName::Ordinal(ordinal) => name == format!("#{ordinal}"),
            })?;
        Some(Self {
            slot: base.wrapping_add(import.iat_rva),
        })
    }

    /// Read the live slot and enter its target as an ordinary guest call.
    /// Capture this handle in `then` to call the same import again later.
    pub fn call(
        self,
        env: &mut Env<'_>,
        args: impl Into<Vec<u32>>,
        then: impl FnOnce(&mut Env<'_>, Resume) -> Outcome + 'static,
    ) -> Outcome {
        match env.cpu.read_u32(self.slot) {
            Ok(target) => Outcome::call(target, args, then),
            Err(error) => Outcome::Fail(format!("DLL import: {error}")),
        }
    }

    /// Architecture-neutral version of [`Self::call`] over [`adv_machine::ServiceEnv`].
    pub fn call_service(
        self,
        env: &mut adv_machine::ServiceEnv<'_>,
        args: impl Into<Vec<u64>>,
        then: impl FnOnce(&mut adv_machine::ServiceEnv<'_>, Resume) -> adv_machine::ServiceOutcome
        + 'static,
    ) -> adv_machine::ServiceOutcome {
        let mut raw = [0u8; 4];
        match env.vm.mem().read(u64::from(self.slot), &mut raw) {
            Ok(()) => adv_machine::ServiceOutcome::call(
                u64::from(u32::from_le_bytes(raw)),
                adv_machine::CallAbi::Windows,
                args,
                then,
            ),
            Err(error) => adv_machine::ServiceOutcome::Fail(format!("DLL import: {error:?}")),
        }
    }
}
