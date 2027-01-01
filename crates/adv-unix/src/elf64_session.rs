//! Live AMD64 ELF objects share the process VM. Static TLS grows down from
//! the thread pointer so loading another module preserves prior TPOFF values.
use crate::{
    elf64::Error,
    elf64_image::{self, Definition, Symbol, TlsLayout},
};
use adv_cpu::{GuestAbi, GuestVa};
use adv_machine::amd64::{
    Context64, Cpu64, Machine64, MemoryError, PAGE, Permissions, Placement, RSP, RW, Stop64, Vm64,
};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Elf(#[from] Error),
    #[error("ELF64 mapping failed: {0:?}")]
    Memory(MemoryError),
    #[error("ELF64 constructor stopped at {0:#x}: {1:?}")]
    Constructor(u64, Stop64),
}

impl From<MemoryError> for LoadError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

/// An ELF thread owns the entire TLS area, including the alignment padding.
#[must_use]
pub struct Elf64Thread {
    pub fs: GuestVa,
    allocation: GuestVa,
    reservation: u64,
    space: u64,
}

impl Elf64Thread {
    pub fn retire<C>(mut self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        self.release(machine)
    }

    pub fn release<C>(&mut self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        if machine.vm.memory.id() != self.space
            || machine.vm.reservation_id(self.allocation) != Some(self.reservation)
        {
            return Err(MemoryError::InvalidPageRange);
        }
        machine.vm.unmap(self.allocation)?;
        if machine.state.fs_base == self.fs.0 {
            machine.state.fs_base = 0;
        }
        self.fs = GuestVa(0);
        Ok(())
    }
}

struct Template {
    distance: u64,
    data: Vec<u8>,
}

// The Unix TEB key lives after the TCB and before the DTV header.
const TEB: u8 = 64;
const DTV: u64 = TEB as u64 + 32;

#[derive(Default)]
pub struct Elf64Session {
    current_teb: Option<GuestVa>,
    modules: BTreeMap<String, GuestVa>,
    symbols: BTreeMap<GuestVa, BTreeMap<Vec<u8>, GuestVa>>,
    exports: BTreeMap<Vec<u8>, Definition>,
    templates: Vec<Template>,
    alignment: u64,
}

impl Elf64Session {
    /// Each Wine Unix library exports the same symbol. Retain the defining
    /// object as well as its process-wide ELF symbol resolution order.
    pub fn unix_tables(&self) -> impl Iterator<Item = (&str, GuestVa)> {
        self.modules.iter().filter_map(|(name, &base)| {
            self.symbol(base, b"__wine_unix_call_funcs")
                .map(|table| (name.as_str(), table))
        })
    }

    /// Look up an address in a particular ELF object, as for dlsym(handle, name).
    pub fn symbol(&self, base: GuestVa, name: &[u8]) -> Option<GuestVa> {
        self.symbols.get(&base)?.get(name).copied()
    }

    /// Supply a process-owned entry for imports of subsequently loaded objects.
    pub fn define(&mut self, name: &[u8], entry: GuestVa) {
        self.exports
            .insert(name.to_vec(), Definition::Address(entry.0));
    }

    pub fn export(&self, name: &[u8]) -> Option<GuestVa> {
        match self.exports.get(name)? {
            Definition::Address(address) => Some(GuestVa(*address)),
            _ => None,
        }
    }

    /// The caller supplies the builtin's Unix library name, including for
    /// objects without DT_SONAME. Placement applies only to the first load.
    pub fn load<C: Cpu64>(
        &mut self,
        machine: &mut Machine64<C>,
        name: &str,
        file: &[u8],
        placement: Placement,
        lookup: impl FnMut(Symbol<'_>) -> Option<Definition>,
    ) -> Result<GuestVa, LoadError> {
        if let Some(&bias) = self.modules.get(name) {
            return Ok(bias);
        }
        self.load_image(machine, name, elf64_image::load(file)?, placement, lookup)
    }

    /// Resolve undefined imports through guest bodies or per-symbol SysV
    /// thunks. The guest objects already loaded retain priority over both.
    pub fn load_unixlib<C: Cpu64, S: std::hash::BuildHasher>(
        &mut self,
        machine: &mut Machine64<C>,
        name: &str,
        file: &[u8],
        thunks: &mut std::collections::HashMap<u64, String, S>,
    ) -> Result<GuestVa, LoadError> {
        if let Some(&base) = self.modules.get(name) {
            return Ok(base);
        }
        let image = elf64_image::load(file)?;
        let mut undefined: Vec<_> = image
            .symbols
            .iter()
            .filter(|s| {
                s.section == 0
                    && (s.binding == 1 || s.binding == 2 && s.name == b"NtCurrentTeb")
                    && !self.exports.contains_key(s.name)
            })
            .map(|s| s.name)
            .collect();
        let mut imports = BTreeMap::new();
        if undefined.contains(&b"NtCurrentTeb".as_slice()) {
            // mov rax, fs:[TEB]; ret. Wine's Unix getter reads a thread key.
            let at = match self.current_teb {
                Some(at) => at,
                None => {
                    let at = machine
                        .vm
                        .install_code(&[0x64, 0x48, 0x8b, 0x04, 0x25, TEB, 0, 0, 0, 0xc3])?;
                    self.current_teb = Some(at);
                    at
                }
            };
            imports.insert(b"NtCurrentTeb".as_slice(), Definition::Address(at.0));
            undefined.retain(|&symbol| symbol != b"NtCurrentTeb");
        }
        if !undefined.is_empty() {
            let base = machine.vm.install_thunks(&vec![0; undefined.len()])?;
            for (i, symbol) in undefined.into_iter().enumerate() {
                let at = base.0 + i as u64 * 2;
                imports.insert(symbol, Definition::Address(at));
                thunks.insert(at, String::from_utf8_lossy(symbol).into_owned());
            }
        }
        self.load_image(machine, name, image, Placement::ApertureTopDown, |s| {
            imports.get(s.name).copied()
        })
    }

    fn load_image<C: Cpu64>(
        &mut self,
        machine: &mut Machine64<C>,
        name: &str,
        image: elf64_image::Image<'_>,
        placement: Placement,
        mut lookup: impl FnMut(Symbol<'_>) -> Option<Definition>,
    ) -> Result<GuestVa, LoadError> {
        let vm = &mut machine.vm;
        if image.symbols.iter().any(|s| s.kind == 10) {
            return Err(Error::Invalid("unsupported GNU IFUNC").into());
        }
        let segments = &image.object.segments;
        let end = segments.last().unwrap();
        let size = end.virtual_address + end.memory_size;
        let mut alignment = self.alignment.max(16);
        let mut distance = self.templates.last().map_or(0, |t| t.distance);
        let mut layout = None;
        if let Some(tls) = image.object.tls {
            let align = tls.alignment.max(1);
            alignment = alignment.max(align);
            let residue = tls.virtual_address % align;
            distance = distance
                .checked_add(tls.memory_size)
                .and_then(|n| n.checked_add(residue))
                .and_then(|n| n.checked_next_multiple_of(align))
                .and_then(|n| n.checked_sub(residue))
                .filter(|&n| n <= i64::MAX as u64)
                .ok_or(Error::Invalid("TLS span"))?;
            layout = Some(TlsLayout {
                module_id: self.templates.len() as u64 + 1,
                tp_offset: Some(-(distance as i64)),
            });
        }
        let bias = vm.reserve(placement, size)?;
        let mapped = (|| -> Result<_, LoadError> {
            let mut flags = BTreeMap::<u64, u32>::new();
            for segment in segments {
                let at = bias.0 + segment.virtual_address;
                if !bias.0.is_multiple_of(segment.alignment.max(1)) {
                    return Err(Error::Invalid("load bias alignment").into());
                }
                vm.commit(GuestVa(at), segment.memory_size, RW)?;
                vm.memory.write(at, segment.data)?;
                for page in (at & !(PAGE - 1)..at + segment.memory_size).step_by(PAGE as usize) {
                    *flags.entry(page).or_default() |= segment.flags;
                }
            }
            image.relocate(
                bias.0,
                layout,
                |s| self.exports.get(s.name).copied().or_else(|| lookup(s)),
                |at, bytes| {
                    vm.memory
                        .write(at, bytes)
                        .map_err(|_| Error::Invalid("relocation target"))
                },
            )?;
            let template = if let Some(tls) = image.object.tls {
                let mut data = tls.data.to_vec();
                if !data.is_empty()
                    && image
                        .object
                        .mapped(tls.virtual_address, data.len() as u64)
                        .is_ok()
                {
                    vm.memory.read(bias.0 + tls.virtual_address, &mut data)?;
                }
                Some(Template { distance, data })
            } else {
                None
            };
            for (page, flags) in flags {
                vm.protect(
                    GuestVa(page),
                    PAGE,
                    Permissions {
                        read: flags & 4 != 0,
                        write: flags & 2 != 0,
                        execute: flags & 1 != 0,
                    },
                )?;
            }
            let mut exports = Vec::new();
            for symbol in image.exports() {
                let definition = match (symbol.kind, symbol.section) {
                    (6, _) => Definition::Tls {
                        layout: layout.ok_or(Error::Invalid("TLS symbol without PT_TLS"))?,
                        offset: symbol.value,
                    },
                    (_, 0xfff1) => Definition::Address(symbol.value),
                    _ => Definition::Address(
                        bias.0
                            .checked_add(symbol.value)
                            .ok_or(Error::Invalid("symbol address"))?,
                    ),
                };
                exports.push((symbol.name.to_vec(), definition));
            }
            Ok((template, exports))
        })();
        let (template, exports) = match mapped {
            Ok(result) => result,
            Err(e) => {
                vm.unmap(bias)?;
                return Err(e);
            }
        };
        let old_alignment = self.alignment;
        if let Some(template) = template {
            self.templates.push(template);
            self.alignment = alignment;
        }
        if let Err(error) = self.initialize(machine, &image, bias) {
            if layout.is_some() {
                self.templates.pop();
                self.alignment = old_alignment;
            }
            machine.vm.unmap(bias)?;
            return Err(error);
        }
        let mut symbols = BTreeMap::new();
        for (name, definition) in exports {
            if let Definition::Address(addr) = definition {
                symbols.insert(name.clone(), GuestVa(addr));
            }
            self.exports.entry(name).or_insert(definition);
        }
        self.symbols.insert(bias, symbols);
        self.modules.insert(name.to_owned(), bias);
        Ok(bias)
    }

    /// Run the relocated initializer list on a private bootstrap stack.
    /// A fault must leave neither a published module nor an active guest frame.
    fn initialize<C: Cpu64>(
        &self,
        machine: &mut Machine64<C>,
        image: &elf64_image::Image<'_>,
        bias: GuestVa,
    ) -> Result<(), LoadError> {
        if image.init.is_none() && image.init_array.is_none_or(|(_, size)| size == 0) {
            return Ok(());
        }
        let state = machine.state.clone();
        let saved_abi = machine.abi;
        let saved_budget = machine.execution_budget();
        machine.set_execution_budget(None);
        let thread = match self.init_thread(machine) {
            Ok(thread) => thread,
            Err(error) => {
                machine.set_execution_budget(saved_budget);
                machine.abi = saved_abi;
                return Err(error.into());
            }
        };
        let mut allocations = Vec::new();
        let result = (|| {
            let stack = machine.vm.allocate(Placement::ApertureTopDown, 4 * PAGE)?;
            allocations.push(stack);
            let gate = machine.vm.install_thunks(&[0])?;
            allocations.push(gate);
            let call = |m: &mut Machine64<C>, address| -> Result<(), LoadError> {
                let rsp = stack.0 + 4 * PAGE - 8;
                m.vm.memory.write(rsp, &gate.0.to_le_bytes())?;
                m.state.regs[RSP] = rsp;
                m.state.rip = address;
                m.abi = GuestAbi::SysV64;
                let stop = m.run(1_000_000);
                if stop != Stop64::HostCall(0) || m.state.rip != gate.0 + 1 {
                    return Err(LoadError::Constructor(m.state.rip, stop));
                }
                Ok(())
            };
            if let Some(init) = image.init {
                call(machine, bias.0 + init)?;
            }
            if let Some((array, size)) = image.init_array {
                for offset in (0..size).step_by(8) {
                    let mut pointer = [0; 8];
                    machine
                        .vm
                        .memory
                        .read(bias.0 + array + offset, &mut pointer)?;
                    let address = u64::from_le_bytes(pointer);
                    if !matches!(address, 0 | u64::MAX) {
                        call(machine, address)?;
                    }
                }
            }
            Ok(())
        })();
        for at in allocations {
            machine.vm.unmap(at)?;
        }
        thread.retire(machine)?;
        machine.set_execution_budget(saved_budget);
        machine.abi = saved_abi;
        machine.state = state;
        result
    }

    /// Install a private variant-II TLS area and DTV after loading the
    /// thread's modules. FS:0 and FS:16 both reference the TCB.
    pub fn init_thread<C>(&self, machine: &mut Machine64<C>) -> Result<Elf64Thread, MemoryError> {
        let thread = self.allocate_tls(&mut machine.vm, machine.state.gs_base)?;
        machine.state.fs_base = thread.fs.0;
        Ok(thread)
    }

    /// Prepare a parked thread without touching the active thread's FS.
    pub fn init_context<T>(
        &self,
        vm: &mut Vm64,
        context: &mut Context64<T>,
    ) -> Result<Elf64Thread, MemoryError> {
        if !context.belongs_to(vm) || context.state.fs_base.0 != 0 {
            return Err(MemoryError::InvalidPageRange);
        }
        let thread = self.allocate_tls(vm, context.state.gs_base.0)?;
        context.bind_fs(vm, thread.fs);
        Ok(thread)
    }

    fn allocate_tls(&self, vm: &mut Vm64, teb: u64) -> Result<Elf64Thread, MemoryError> {
        let size = self.templates.last().map_or(0, |t| t.distance);
        let align = self.alignment.max(16);
        let total = size
            .checked_add(align)
            .and_then(|n| n.checked_add(DTV + 16 * (1 + self.templates.len() as u64)))
            .ok_or(MemoryError::AddressOverflow)?;
        let base = vm.allocate(Placement::ApertureTopDown, total)?;
        let fs = (base.0 + size).next_multiple_of(align);
        let dtv = fs + DTV;
        let init = (|| {
            let memory = &mut vm.memory;
            for (at, value) in [
                (fs, fs),
                (fs + 8, dtv),
                (fs + 16, fs),
                (fs + u64::from(TEB), teb),
                (dtv - 16, self.templates.len() as u64),
                (dtv, 1),
            ] {
                memory.write(at, &value.to_le_bytes())?;
            }
            for (index, template) in self.templates.iter().enumerate() {
                let address = fs - template.distance;
                memory.write(address, &template.data)?;
                memory.write(dtv + (index as u64 + 1) * 16, &address.to_le_bytes())?;
            }
            Ok::<_, MemoryError>(())
        })();
        if let Err(error) = init {
            vm.unmap(base)?;
            return Err(error);
        }
        Ok(Elf64Thread {
            fs: GuestVa(fs),
            allocation: base,
            reservation: vm.reservation_id(base).unwrap(),
            space: vm.memory.id(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-1, NT-PROC-2
    #[test]
    fn retired_parked_thread_cannot_resume_on_a_reused_tls_address() {
        let session = Elf64Session::default();
        let mut m = Machine64::new(2);
        let mut active = "A";
        let mut b = m.capture("B");
        let mut c = m.capture("C");
        let a_tls = session.init_thread(&mut m).unwrap();
        let b_tls = session.init_context(&mut m.vm, &mut b).unwrap();
        let address = b_tls.fs;
        m.switch(&mut active, &mut b).unwrap();
        m.switch(&mut active, &mut b).unwrap();
        b_tls.retire(&mut m).unwrap();
        let c_tls = session.init_context(&mut m.vm, &mut c).unwrap();
        assert_eq!(address, c_tls.fs);
        assert_eq!(
            m.switch(&mut active, &mut b),
            Err(adv_machine::amd64::SwitchError::RetiredTls)
        );
        assert_eq!((active, m.state.fs_base), ("A", a_tls.fs.0));
        m.switch(&mut active, &mut c).unwrap();
        assert_eq!((active, m.state.fs_base), ("C", c_tls.fs.0));
        // A was parked by the switch, even though its TLS was installed live.
        a_tls.retire(&mut m).unwrap();
        assert_eq!(
            m.switch(&mut active, &mut c),
            Err(adv_machine::amd64::SwitchError::RetiredTls)
        );
        c_tls.retire(&mut m).unwrap();
        assert_eq!(m.vm.reservation_count(), 0);
    }

    // spec: WINE-UNIX-1, NT-PROC-2
    #[test]
    fn parallel_owners_allocate_private_variant_two_blocks_from_one_layout() {
        let session = Elf64Session {
            templates: vec![
                Template {
                    distance: 64,
                    data: vec![23],
                },
                Template {
                    distance: 96,
                    data: vec![42],
                },
            ],
            alignment: 64,
            ..Default::default()
        };
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for owner in 1..=4u8 {
                let session = &session;
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut m = Machine64::new(1);
                    barrier.wait();
                    for _ in 0..32 {
                        let thread = session.init_thread(&mut m).unwrap();
                        let fs = thread.fs.0;
                        assert_eq!(fs % 64, 0);
                        let mut bytes = [0; 2];
                        m.vm.memory.read(fs - 64, &mut bytes).unwrap();
                        assert_eq!(bytes, [23, 0]);
                        m.vm.memory.write(fs - 95, &[owner]).unwrap();
                        m.vm.memory.read(fs - 96, &mut bytes).unwrap();
                        assert_eq!(bytes, [42, owner]);
                        assert!(matches!(
                            session.init_thread(&mut m),
                            Err(MemoryError::PageLimit)
                        ));
                        assert_eq!(m.state.fs_base, fs);
                        thread.retire(&mut m).unwrap();
                        assert_eq!(m.state.fs_base, 0);
                        assert_eq!(m.vm.reservation_count(), 0);
                    }
                });
            }
        });
    }
}
