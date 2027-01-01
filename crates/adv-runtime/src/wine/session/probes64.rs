//! Native subtitle probes (EXEC-PROBE-1, WINE-UNIX-8). A reader borrows
//! the interrupted thread. Only the original instruction can commit its hit.
use super::{Session64, Stop64};
use adv_cpu::{GuestAbi, GuestVa, amd64::Fault64};
use adv_drv::win64::{module_base, module_export};
use adv_machine::{
    amd64::{Amd64State, ArchitecturalState64, Exit64, FaultKind64, PAGE, RSP, SparseMemory},
    probes::{Binding, Unbound},
    text_records::{self, ProbeHit64, ProbesInstalled64, StaleProbe, TextBatch, TextRecord},
};
use adv_nt::image64::{Images64, View};
use iced_x86::{Decoder, DecoderOptions};
use std::{
    collections::{BTreeMap, HashSet},
    rc::Rc,
};

type Reader = dyn Fn(&Amd64State, &SparseMemory) -> Option<Vec<u8>>;

/// One instruction of a mapped PE32+ image. Without a recipe the provider
/// reads the arguments itself on the calling thread.
#[derive(Clone)]
pub struct TextProbe64 {
    pub id: u32,
    pub image: String,
    pub rva: u32,
    pub bytes: Vec<u8>,
    pub read: Option<Rc<Reader>>,
}

#[derive(Default)]
pub(super) struct Text {
    requests: Vec<TextProbe64>,
    images: (u64, usize),
    mappings: Vec<Option<u64>>,
    bound: BTreeMap<u64, usize>,
    generation: u32,
    pending: Option<Request>,
    registry: u64,
    revision: Option<u32>,
    callback: u64,
    limit: u16,
    pub ready: bool,
}

enum Request {
    Load {
        module: &'static str,
        entry: &'static str,
        read: &'static str,
    },
    Sample(u32),
}

#[derive(Clone, Copy)]
enum Return {
    Loaded {
        entry: &'static str,
        read: &'static str,
    },
    Attached(u64),
    Read {
        id: u32,
        direct: bool,
    },
}

struct Call {
    state: ArchitecturalState64,
    last_error: [u8; 4],
    then: Option<Return>,
}

#[derive(Default)]
pub(super) struct Thread {
    call: Option<Box<Call>>,
    attempt: Option<Box<Attempt>>,
}

struct Attempt {
    id: u32,
    pc: u64,
    regs: [u64; 17],
    payload: Option<Vec<u8>>,
    // The first attempt after a callback takes its result even when the
    // callback installed a different recipe, including an empty result.
    staged: bool,
}

fn registers(state: &Amd64State) -> [u64; 17] {
    let mut regs = [0; 17];
    regs[..16].copy_from_slice(&state.regs);
    regs[16] = state.rflags;
    regs
}

fn unique<'a>(images: &'a Images64, name: &str) -> Option<&'a View> {
    let mut matches = images.named().filter(|v| v.name.eq_ignore_ascii_case(name));
    let image = matches.next()?;
    matches.next().is_none().then_some(image)
}

fn instruction(memory: &SparseMemory, image: &View, pc: u64) -> Result<Vec<u8>, Unbound> {
    let offset = pc.wrapping_sub(image.base.0);
    if offset >= u64::from(image.size) {
        return Err(Unbound::OutsideImage);
    }
    let bytes = memory.probe_instruction(pc).ok_or(Unbound::NotExecutable)?;
    if offset + bytes.len() as u64 > u64::from(image.size) {
        return Err(Unbound::OutsideImage);
    }
    // Fetch-only redirects present an INT3 in place of a guest CALL.
    if bytes == [0xcc] {
        return Err(Unbound::Replaced);
    }
    Ok(bytes)
}

impl Session64 {
    pub fn text_memory(&self) -> &SparseMemory {
        &self.machine.vm.memory
    }

    /// Start or stop collecting this process's drawn lines and probes.
    pub fn set_text_lines(&mut self, enabled: bool) {
        self.machine.vm.memory.set_instruction_probes([]);
        self.text = Text::default();
        for thread in &mut self.threads {
            thread.text.attempt = None;
            for (_, resume) in &mut thread.unix {
                if let super::unix64::Return::Syscall(
                    _,
                    pending @ Some(super::unix64::FontCall::Record(_)),
                ) = resume
                {
                    *pending = None;
                }
            }
            // The guest must still return through the saved frame.
            if let Some(call) = &mut thread.text.call {
                call.then = None;
            }
        }
        if enabled {
            text_records::start_lines(&mut self.host.ext);
        } else {
            text_records::set_ext(&mut self.host.ext, false);
        }
    }

    pub fn take_text_records(&mut self) -> TextBatch {
        text_records::take(&mut self.host.ext)
    }

    pub fn glyph_characters(&mut self, font: u32, glyph: u32) -> Vec<u32> {
        super::super::fonts::glyph_characters(&mut self.host.ext, font, glyph)
    }

    pub fn text_instruction(
        &self,
        module: Option<&str>,
        export: Option<&str>,
        offset: u64,
    ) -> Result<(String, u32, Vec<u8>), String> {
        let images = &self.process.images;
        let memory = &self.machine.vm.memory;
        let name = match module {
            Some(name) => name,
            None => {
                &images
                    .named()
                    .find(|v| offset.wrapping_sub(v.base.0) < u64::from(v.size))
                    .ok_or("No matching image is loaded")?
                    .name
            }
        };
        let image = unique(images, name).ok_or("The hook needs a unique site in a loaded image")?;
        let base = image.base.0;
        let origin = match export {
            Some(name) => module_export(memory, base, name)
                .ok_or("No matching direct export in this image")?,
            None if module.is_some() => base,
            None => 0,
        };
        let pc = origin.wrapping_add(offset);
        let bytes =
            instruction(memory, image, pc).map_err(|_| "No executable instruction at this site")?;
        Ok((image.name.clone(), (pc - base) as u32, bytes))
    }

    /// Earlier requests take priority at a shared address.
    pub fn set_text_probes(&mut self, probes: Vec<TextProbe64>) -> Vec<Binding<u64>> {
        if !text_records::lines_only(&self.host.ext) {
            return probes
                .into_iter()
                .map(|p| Binding {
                    id: p.id,
                    at: Err(Unbound::NoImage),
                })
                .collect();
        }
        self.text.requests = probes;
        self.bind_text()
    }

    fn bind_text(&mut self) -> Vec<Binding<u64>> {
        let images = &self.process.images;
        let memory = &mut self.machine.vm.memory;
        let text = &mut self.text;
        text.images = images.revision();
        text.mappings.clear();
        text.bound.clear();
        let mut ids = HashSet::new();
        let mut bindings = Vec::new();
        for (index, probe) in text.requests.iter().enumerate() {
            let image = unique(images, &probe.image);
            text.mappings.push(image.map(|v| v.mapping));
            let id = probe.id;
            let at = (|| {
                let image = image.ok_or(Unbound::NoImage)?;
                let pc = image.base.0 + u64::from(probe.rva);
                if !ids.insert(id) || text.bound.contains_key(&pc) {
                    return Err(Unbound::Duplicate);
                }
                if instruction(memory, image, pc)? != probe.bytes {
                    return Err(Unbound::Differs);
                }
                text.bound.insert(pc, index);
                Ok(pc)
            })();
            bindings.push(Binding { id, at });
        }
        memory.set_instruction_probes(text.bound.keys().copied());
        for slot in &mut self.threads {
            if slot.text.attempt.as_ref().is_some_and(|a| !a.staged) {
                slot.text.attempt = None;
            }
        }
        text.generation += 1;
        if let Some(mut records) = text_records::lines(&self.host.ext) {
            let sequence = records.sequence();
            records.push(TextRecord::Probes64(ProbesInstalled64 {
                sequence,
                generation: text.generation,
                bindings: bindings.clone(),
            }));
        }
        bindings
    }

    pub(super) fn refresh_text(&mut self) {
        let images = &self.process.images;
        let text = &mut self.text;
        if !text.requests.is_empty() && text.images != images.revision() {
            text.images = images.revision();
            if text
                .requests
                .iter()
                .zip(&text.mappings)
                .any(|(probe, mapping)| unique(images, &probe.image).map(|v| v.mapping) != *mapping)
            {
                self.bind_text();
            }
        }
    }

    pub fn start_text_provider(
        &mut self,
        module: &'static str,
        entry: &'static str,
        read: &'static str,
        limit: u16,
    ) {
        if !self.fronts.modules.join(module).is_file() {
            log::warn!(
                "Automatic text detection unavailable, {module} is absent from the Wine distribution"
            );
            return;
        }
        self.text.limit = limit;
        self.text.pending = Some(Request::Load {
            module,
            entry,
            read,
        });
    }

    pub fn take_text_registry(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.text.ready) {
            return None;
        }
        self.text.revision = revision(&self.machine.vm.memory, self.text.registry);
        self.text.revision.map(|_| self.text.registry)
    }

    pub fn sample_text(&mut self, id: u32) -> bool {
        if self.text.callback == 0
            || self.text.pending.is_some()
            || self.threads.iter().any(|t| t.text.call.is_some())
        {
            return false;
        }
        self.text.pending = Some(Request::Sample(id));
        true
    }

    pub(super) fn begin_text_turn(&mut self) {
        let thread = &mut self.threads[self.current].text;
        // A resumed REP can leave the instruction through an edited CONTEXT.
        if thread.attempt.as_ref().is_some_and(|a| {
            a.pc != self.machine.state.rip && self.machine.state.regs[RSP] >= a.regs[RSP]
        }) {
            thread.attempt = None;
        }
        if thread.call.is_some() || thread.attempt.is_some() {
            return;
        }
        // A provider may enter the loader or the heap. Leave a request
        // pending inside a Wine service or nested callback. An idle game may
        // stop only at the return instruction of a completed syscall.
        if self.text.pending.is_none() {
            return;
        }
        let slot = &self.threads[self.current];
        if self.machine.state.abi != GuestAbi::MsX64
            || !slot.unix.is_empty()
            || !slot.callbacks.is_empty()
            || self.process.images.named().any(|v| {
                self.machine.state.rip.wrapping_sub(v.base.0) < u64::from(v.size)
                    && (v.name.eq_ignore_ascii_case("ntdll.dll")
                        || v.name.eq_ignore_ascii_case("win32u.dll"))
            }) && {
                let mut opcode = [0];
                self.machine
                    .vm
                    .memory
                    .read(self.machine.state.rip, &mut opcode)
                    .is_err()
                    || opcode != [0xc3]
            }
        {
            return;
        }
        match self.text.pending.take() {
            Some(Request::Load {
                module,
                entry,
                read,
            }) => {
                let memory = &self.machine.vm.memory;
                let peb = self.process.peb.0;
                if let Some(base) = module_base(memory, peb, module) {
                    self.attach(base, entry, read);
                    return;
                }
                let load = ["kernelbase.dll", "kernel32.dll"]
                    .into_iter()
                    .find_map(|dll| {
                        module_export(memory, module_base(memory, peb, dll)?, "LoadLibraryW")
                    });
                let path: Vec<_> = format!(r"C:\windows\system32\{module}")
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect();
                if load
                    .and_then(|target| self.invoke(target, Return::Loaded { entry, read }, &path))
                    .is_none()
                {
                    log::warn!("Could not load text provider {module}");
                }
            }
            Some(Request::Sample(id)) => {
                self.invoke(self.text.callback, Return::Read { id, direct: true }, &[]);
            }
            None => (),
        }
    }

    fn attach(&mut self, base: u64, entry: &'static str, read: &'static str) {
        let memory = &self.machine.vm.memory;
        if base != 0
            && let Some(target) = module_export(memory, base, entry)
            && let Some(callback) = module_export(memory, base, read)
            && self
                .invoke(target, Return::Attached(callback), &[])
                .is_some()
        {
            return;
        }
        log::warn!("Could not initialize the native text provider");
    }

    /// Place the argument copy above the Windows home space, below any SysV
    /// red zone. The normal scheduler owns this call until it reaches exit.
    fn invoke(&mut self, target: u64, then: Return, data: &[u8]) -> Option<()> {
        let m = &mut self.machine;
        let state = &mut m.state;
        let red_zone = if state.abi == GuestAbi::SysV64 {
            128
        } else {
            0
        };
        let data_at = state.regs[RSP].checked_sub(red_zone + data.len() as u64)? & !15;
        let rsp = data_at.checked_sub(40)?;
        let mut last_error = [0; 4];
        m.vm.memory
            .read(self.thread.teb.0 + 0x68, &mut last_error)
            .ok()?;
        if rsp >= self.thread.stack.bottom.0 && rsp < self.thread.stack.limit.0 {
            self.thread
                .grow(&mut m.vm, GuestVa(rsp & !(PAGE - 1)))
                .ok()?;
        }
        m.vm.memory.write(rsp, &self.exit.0.to_le_bytes()).ok()?;
        if !data.is_empty() {
            m.vm.memory.write(data_at, data).ok()?;
        }
        self.threads[self.current].text.call = Some(Box::new(Call {
            state: state.capture_architecture(),
            last_error,
            then: Some(then),
        }));
        match then {
            Return::Loaded { .. } => state.regs[1] = data_at,
            Return::Read { id, direct } => {
                state.regs[1] = id.into();
                state.regs[2] = if direct { 0 } else { data_at };
            }
            Return::Attached(_) => (),
        }
        state.regs[RSP] = rsp;
        state.rip = target;
        state.abi = GuestAbi::MsX64;
        state.rflags &= !0x10500; // TF, DF and RF belong to the interrupted code.
        Some(())
    }

    pub(super) fn text_returned(&mut self) -> Result<bool, String> {
        let Some(call) = self.threads[self.current].text.call.take() else {
            return Ok(false);
        };
        let result = self.machine.state.regs[0];
        self.machine
            .state
            .restore_architecture(&call.state)
            .map_err(|e| format!("restoring text reader context: {e:?}"))?;
        let memory = &mut self.machine.vm.memory;
        memory
            .write(self.thread.teb.0 + 0x68, &call.last_error)
            .map_err(|e| format!("restoring text reader LastError: {e:?}"))?;
        match call.then {
            Some(Return::Loaded { entry, read }) => self.attach(result, entry, read),
            Some(Return::Attached(callback)) => {
                if revision(memory, result).is_some() {
                    self.text.registry = result;
                    self.text.callback = callback;
                    self.text.ready = true;
                } else {
                    log::warn!("Native text provider returned an invalid registry");
                }
            }
            Some(Return::Read { id, direct }) => {
                let payload = reading(memory, result, self.text.limit);
                self.text.ready = revision(memory, self.text.registry) != self.text.revision;
                let regs = registers(&self.machine.state);
                if direct {
                    if payload.is_some() {
                        self.publish(id, None, regs, payload);
                    }
                } else {
                    self.threads[self.current].text.attempt = Some(Box::new(Attempt {
                        id,
                        pc: self.machine.state.rip,
                        regs,
                        payload,
                        staged: true,
                    }));
                }
            }
            None => (),
        }
        Ok(true)
    }

    fn publish(&self, id: u32, pc: Option<u64>, regs: [u64; 17], payload: Option<Vec<u8>>) {
        if let Some(mut records) = text_records::lines(&self.host.ext) {
            let sequence = records.sequence();
            records.push(TextRecord::Probe64(ProbeHit64 {
                sequence,
                thread: self.thread.tid,
                probe: id,
                generation: self.text.generation,
                pc,
                regs,
                payload,
            }));
        }
    }

    /// Return the instruction's boundary to the ordinary owner only after
    /// publishing the hit. None re-enters guest execution on this turn.
    pub(super) fn text_probe(&mut self) -> Result<Option<Stop64>, String> {
        self.refresh_text();
        let pc = self.machine.state.rip;
        let Some(&index) = self.text.bound.get(&pc) else {
            return Ok(None);
        };
        let probe = &self.text.requests[index];
        let id = probe.id;
        let memory = &mut self.machine.vm.memory;
        if memory.probe_instruction(pc).as_ref() != Some(&probe.bytes) {
            self.text.bound.remove(&pc);
            memory.set_instruction_probes(self.text.bound.keys().copied());
            self.threads[self.current].text.attempt = None;
            if let Some(mut records) = text_records::lines(&self.host.ext) {
                let sequence = records.sequence();
                records.push(TextRecord::Stale(StaleProbe {
                    sequence,
                    thread: self.thread.tid,
                    probe: id,
                    generation: self.text.generation,
                }));
            }
            return Ok(None);
        }
        let thread = &mut self.threads[self.current].text;
        let active = thread.call.is_some();
        let attempt = if active {
            None
        } else if let Some(a) = thread.attempt.take().filter(|a| a.id == id && a.pc == pc) {
            Some(a)
        } else {
            let regs = registers(&self.machine.state);
            let payload = if let Some(read) = &probe.read {
                read(&self.machine.state, memory).filter(|p| p.len() <= 24 + u16::MAX as usize)
            } else {
                if self.text.callback != 0
                    && self
                        .invoke(
                            self.text.callback,
                            Return::Read { id, direct: false },
                            regs.map(u64::to_le_bytes).as_flattened(),
                        )
                        .is_some()
                {
                    return Ok(None);
                }
                None
            };
            Some(Box::new(Attempt {
                id,
                pc,
                regs,
                payload,
                staged: false,
            }))
        };
        let budget = self.machine.execution_budget();
        self.machine.set_execution_budget(None);
        let stop = self.process.step(&mut self.machine);
        self.machine.set_execution_budget(budget);
        let stop = stop.map_err(|s| format!("shared mapping: {s:#x}"))?;
        if let Some(mut a) = attempt {
            let interrupted = matches!(stop, Stop64::Backend(Exit64::Interrupted { .. }));
            let repeating = self.machine.state.rip == pc && {
                let bytes = &self.text.requests[index].bytes;
                let insn = Decoder::new(64, bytes, DecoderOptions::NONE).decode();
                insn.is_string_instruction() && (insn.has_rep_prefix() || insn.has_repne_prefix())
            };
            if repeating || interrupted {
                a.staged = false;
                self.threads[self.current].text.attempt = Some(a);
            } else if matches!(
                stop,
                Stop64::Budget
                    | Stop64::HostCall(_)
                    | Stop64::Syscall(_)
                    | Stop64::Backend(
                        Exit64::Trap { .. }
                            | Exit64::Fault(Fault64 {
                                kind: FaultKind64::SingleStep,
                                ..
                            })
                    )
            ) {
                self.publish(id, Some(pc), a.regs, a.payload);
            }
        }
        Ok((stop != Stop64::Budget).then_some(stop))
    }
}

fn revision(memory: &SparseMemory, at: u64) -> Option<u32> {
    let mut header = [0; 8];
    memory.read(at, &mut header).ok()?;
    (header[..4] == 0x3641_484cu32.to_le_bytes())
        .then(|| u32::from_le_bytes(header[4..].try_into().unwrap()))
}

fn reading(memory: &SparseMemory, at: u64, limit: u16) -> Option<Vec<u8>> {
    let mut header = [0; 40];
    memory.read(at, &mut header).ok()?;
    let data = u64::from_le_bytes(header[..8].try_into().unwrap());
    let size = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if !(1..=u32::from(limit)).contains(&size) {
        return None;
    }
    let mut payload = vec![0; 24 + size as usize];
    payload[..8].copy_from_slice(&header[12..20]);
    payload[8..24].copy_from_slice(&header[24..40]);
    memory.read(data, &mut payload[24..]).ok()?;
    Some(payload)
}
