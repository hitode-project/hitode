//! Text probes (EXEC-PROBE-1) named by image file: the session binds each
//! to the image instance mapped under that name, and binds them again
//! before a slice when an image they name was mapped or unmapped. An image
//! loaded later is probed from the slice after the one that mapped it.
use super::{Cpu, GuestExt, Session, Session64, set_records};
use adv_cpu::backend::Guest;
use adv_machine::probes::{self, Request, SPANS, Span, Timing};
use adv_machine::{Env, Ext, Machine, Outcome, text_records};
use adv_nt::process::{module_base, module_export};
use std::{collections::HashSet, path::Path};

/// A probe on an instruction of an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextProbe {
    /// The installer's name for the probe, which its hits carry.
    pub id: u32,
    /// The image's file name, matched without regard to case.
    pub image: String,
    pub rva: u32,
    /// The instruction's bytes, as relocated in the mapped image.
    pub bytes: Vec<u8>,
    pub timing: Timing,
    pub spans: [Option<Span>; SPANS],
}

/// The probes asked for, the images they were last bound against, and the
/// image each named then.
#[derive(Default)]
pub(super) struct TextProbes {
    probes: Vec<TextProbe>,
    images: Vec<(u32, u32)>,
    named: Vec<Option<(u32, u32)>>,
}

/// Mapped images as base, size and lowercase file name.
fn images(ext: &Ext) -> Vec<(u32, u32, String)> {
    let Some(images) = ext.try_get::<adv_nt::identity::Images>() else {
        return Vec::new();
    };
    images
        .0
        .values()
        .map(|module| {
            let name = module.path.as_deref().and_then(|path| path.file_name());
            let name = name.and_then(|name| name.to_str()).unwrap_or_default();
            (module.base, module.size, name.to_ascii_lowercase())
        })
        .collect()
}

/// Whether the mapped images are still `bound`.
fn unchanged(ext: &Ext, bound: &[(u32, u32)]) -> bool {
    let images = ext.try_get::<adv_nt::identity::Images>();
    let mapped = images.into_iter().flat_map(|images| images.0.values());
    mapped
        .map(|module| (module.base, module.size))
        .eq(bound.iter().copied())
}

/// Install `asked` in place of the installed probes.
pub(super) fn set<B: adv_cpu::backend::Backend>(
    machine: &mut Machine<B>,
    asked: Vec<TextProbe>,
) -> Vec<probes::Binding> {
    let installed = machine.ext.try_get::<TextProbes>();
    if asked.is_empty() && installed.is_none_or(|text| text.probes.is_empty()) {
        return Vec::new();
    }
    let mapped = images(&machine.ext);
    let named = named(&asked, &mapped);
    let requests: Vec<Request> = asked
        .iter()
        .zip(&named)
        .map(|(probe, &image)| Request {
            id: probe.id,
            image,
            rva: probe.rva,
            bytes: probe.bytes.clone(),
            timing: probe.timing,
            spans: probe.spans,
        })
        .collect();
    let bindings = probes::install(machine, &requests);
    *machine.ext.get_or_default::<TextProbes>() = TextProbes {
        probes: asked,
        images: mapped.iter().map(|image| (image.0, image.1)).collect(),
        named,
    };
    bindings
}

/// The base and size of the image each of `probes` names in `mapped`.
fn named(probes: &[TextProbe], mapped: &[(u32, u32, String)]) -> Vec<Option<(u32, u32)>> {
    probes
        .iter()
        .map(|probe| {
            let name = probe.image.to_ascii_lowercase();
            let image = mapped.iter().find(|image| image.2 == name)?;
            Some((image.0, image.1))
        })
        .collect()
}

/// Bind the probes again when an image they name was mapped or unmapped
/// since they were bound.
pub(super) fn refresh<B: adv_cpu::backend::Backend>(machine: &mut Machine<B>) {
    let Some(text) = machine.ext.try_get::<TextProbes>() else {
        return;
    };
    if text.probes.is_empty() || unchanged(&machine.ext, &text.images) {
        return;
    }
    let mapped = images(&machine.ext);
    if named(&text.probes, &mapped) != text.named {
        let asked = text.probes.clone();
        set(machine, asked);
        return;
    }
    // Other images changed: the bindings stand.
    let images = mapped.iter().map(|image| (image.0, image.1)).collect();
    machine.ext.get_mut::<TextProbes>().images = images;
}

/// The process in front of a family, whichever machine type its root has.
/// A reader takes it again after each run, which can change the front.
pub enum TextGuest<'a> {
    I386(TextMachine<'a>),
    Amd64(&'a mut Session64),
}

/// An i386 process in front, the family's root or a child of either root.
pub struct TextMachine<'a> {
    pub machine: &'a mut Machine<Cpu>,
    pub(super) dist: &'a Path,
}

impl<'a> From<&'a mut Session> for TextGuest<'a> {
    fn from(session: &'a mut Session) -> Self {
        session.text_guest()
    }
}

impl<'a> From<&'a mut Session64> for TextGuest<'a> {
    fn from(session: &'a mut Session64) -> Self {
        session.text_guest()
    }
}

impl TextMachine<'_> {
    /// Start or stop collecting drawn lines and probes.
    pub fn set_text_lines(&mut self, enabled: bool) {
        if !enabled || text_records::lines_only(&self.machine.ext) {
            set_records(self.machine, false);
        }
        if enabled {
            text_records::start_lines(&mut self.machine.ext);
        }
    }

    /// Frames presented so far.
    pub fn presented_frames(&self) -> u64 {
        let surfaces = self.machine.ext.get::<super::SurfaceStore>();
        surfaces.stats.presentations
    }

    /// Read this process's address space.
    pub fn inspect_memory(&self, address: u32, len: u32) -> Option<Vec<u8>> {
        let mut bytes = vec![0; len as usize];
        self.machine.cpu.read(address, &mut bytes).ok()?;
        Some(bytes)
    }

    pub fn take_text_records(&mut self) -> text_records::TextBatch {
        text_records::take(&mut self.machine.ext)
    }

    pub fn glyph_characters(&mut self, font: u32, glyph: u32) -> Vec<u32> {
        super::super::fonts::glyph_characters(&mut self.machine.ext, font, glyph)
    }

    pub fn set_text_probes(&mut self, probes: Vec<TextProbe>) -> Vec<probes::Binding> {
        set(self.machine, probes)
    }

    /// Bind an absolute, image-relative or export-relative site using the
    /// mapped image. Read code at bind time, including demand-paged image text.
    pub fn text_instruction(
        &self,
        module: Option<&str>,
        export: Option<&str>,
        offset: u32,
    ) -> Result<(String, u32, Vec<u8>), String> {
        let machine = &*self.machine;
        let mapped = images(&machine.ext);
        let (base, size, name) = mapped
            .iter()
            .find(|(base, size, name)| match module {
                Some(module) => name.eq_ignore_ascii_case(module),
                None => offset.wrapping_sub(*base) < *size,
            })
            .ok_or("No matching image is loaded")?;
        if name.is_empty() || mapped.iter().filter(|(_, _, n)| n == name).count() != 1 {
            return Err("The hook needs a unique site in a loaded image".into());
        }
        let origin = match export {
            Some(function) => adv_nt::process::module_export(&machine.cpu, *base, function)
                .ok_or("No matching direct export in this image")?,
            None if module.is_some() => *base,
            None => 0,
        };
        let pc = origin.wrapping_add(offset);
        let rva = pc.wrapping_sub(*base);
        if rva >= *size {
            return Err("The hook is outside the loaded image".into());
        }
        let mut bytes = [0; 15];
        let mut read = (size - rva).min(15) as usize;
        if machine.cpu.read(pc, &mut bytes[..read]).is_err() {
            // A short instruction can end before an inaccessible next page.
            read = read.min(4096 - (pc as usize & 4095));
            machine
                .cpu
                .read(pc, &mut bytes[..read])
                .map_err(|_| "Cannot read the instruction")?;
        }
        let len = adv_cpu::probe::instruction_len(&bytes[..read], pc)
            .ok_or("No readable instruction at this site")?;
        Ok((name.clone(), rva, bytes[..len].to_vec()))
    }
}

#[derive(Default)]
pub(super) struct Provider {
    pub ready: bool,
    registry: u32,
    target: u32,
    revision: u32,
    active: HashSet<u32>,
    sample: Option<(u32, Vec<u8>)>,
    limit: u32,
}

/// Install changes to the provider registry before guest execution resumes.
fn text_provider_changed(
    env: &mut Env<'_>,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    env.ext.get_mut::<Provider>().ready = true;
    Outcome::host_request(then)
}

impl TextMachine<'_> {
    /// Start a bundled text provider on an ordinary guest context. Its attach
    /// routine and the loader can block and call back just like guest APIs.
    /// Return to the reader before the interrupted program gets to continue.
    pub fn start_text_provider(
        &mut self,
        module: &'static str,
        entry: &'static str,
        read: &'static str,
        limit: u16,
    ) {
        if !self.dist.join(super::MODULES).join(module).is_file() {
            log::warn!(
                "Automatic text detection unavailable, {module} is absent from the Wine distribution"
            );
            return;
        }
        let machine = &mut *self.machine;
        machine.ext.insert(Provider {
            limit: limit.into(),
            ..Provider::default()
        });
        machine.ext.insert(probes::Callback(on_probe));
        machine.before_run = Some(Box::new(move |env| {
            let Ok(checkpoint) = env.checkpoint() else {
                return Outcome::Fail("could not capture guest context for text provider".into());
            };
            let last_error = env.sys.current_context().teb + 0x34;
            let saved = env.cpu.read_u32(last_error).ok();
            let finish = move |env: &mut Env<'_>, registry, callback| {
                if let Some(value) = saved {
                    let _ = env.cpu.write_u32(last_error, value);
                }
                if registry == 0 || callback == 0 {
                    log::warn!(
                        "Automatic text detection unavailable, could not initialize {module}"
                    );
                    return Outcome::ResumeExecution(checkpoint);
                }
                let provider = env.ext.get_mut::<Provider>();
                provider.registry = registry;
                provider.target = callback;
                text_provider_changed(env, move |_| Outcome::ResumeExecution(checkpoint))
            };
            let attach = move |env: &mut Env<'_>, base| {
                let Some(target) = (base != 0)
                    .then(|| module_export(env.cpu, base, entry))
                    .flatten()
                else {
                    return finish(env, 0, 0);
                };
                let callback = module_export(env.cpu, base, read).unwrap_or(0);
                Outcome::call(target, vec![], move |env, result| {
                    finish(env, result.value(), callback)
                })
            };
            if let Some(base) = module_base(env.cpu, env.sys.peb, module) {
                return attach(env, base);
            }
            let load = ["kernelbase.dll", "kernel32.dll"]
                .into_iter()
                .find_map(|name| {
                    let base = module_base(env.cpu, env.sys.peb, name)?;
                    module_export(env.cpu, base, "LoadLibraryW")
                });
            let Some(load) = load else {
                return attach(env, 0);
            };
            let path: Vec<_> = format!(r"C:\windows\system32\{module}")
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            let allocator = super::super::allocator();
            let Some(at) = (allocator.allocate)(env, path.len() as u32) else {
                return attach(env, 0);
            };
            if env.cpu.write(at, &path).is_err() {
                (allocator.free)(env, at);
                return attach(env, 0);
            }
            Outcome::call(load, vec![at], move |env, result| {
                (allocator.free)(env, at);
                attach(env, result.value())
            })
        }));
    }

    /// Each change pauses the process until the owner has refreshed its probes.
    pub fn take_text_registry(&mut self) -> Option<u32> {
        let machine = &mut *self.machine;
        let provider = machine.ext.try_get_mut::<Provider>()?;
        if !std::mem::take(&mut provider.ready) {
            return None;
        }
        provider.revision = machine
            .cpu
            .read_u32(provider.registry.checked_add(4)?)
            .ok()?;
        Some(provider.registry)
    }

    pub fn take_text_sample(&mut self) -> Option<(u32, Vec<u8>)> {
        let machine = &mut *self.machine;
        machine.ext.try_get_mut::<Provider>()?.sample.take()
    }

    /// Start a direct read on the next normal slice without waking an idle guest.
    pub fn sample_text(&mut self, id: u32) -> bool {
        let machine = &mut *self.machine;
        if machine.before_run.is_some() || !machine.ext.get::<Provider>().active.is_empty() {
            return false;
        }
        machine.before_run = Some(Box::new(move |env| {
            read_text(env, id, true).unwrap_or_else(|| {
                Outcome::Fail("could not capture guest context for direct reader".into())
            })
        }));
        true
    }
}

fn on_probe(env: &mut Env<'_>, id: u32) -> Option<Outcome> {
    let thread = env.sys.current_context().tid;
    if env.ext.get::<Provider>().active.contains(&thread)
        || text_records::lines(env.ext)?.staged(thread, id)
    {
        return None;
    }
    read_text(env, id, false)
}

// The reader receives a copy of the interrupted registers. A null register
// pointer requests a direct sample. Both paths restore flags, FP and LastError.
fn read_text(env: &mut Env<'_>, id: u32, direct: bool) -> Option<Outcome> {
    let saved = env.checkpoint().ok()?;
    let context = env.sys.current_context();
    let thread = context.tid;
    let last_error = context.teb + 0x34;
    let error = env.cpu.read_u32(last_error).ok()?;
    let args = if direct {
        vec![id, 0]
    } else {
        let regs = saved.state.regs;
        let stack = regs[4].checked_sub(48)?;
        if stack < context.stack_lo {
            return None;
        }
        let mut args = Vec::with_capacity(11);
        args.extend([id, stack + 12]);
        args.extend(regs);
        args.push(saved.state.eflags);
        args
    };
    let provider = env.ext.get_mut::<Provider>();
    provider.active.insert(thread);
    let limit = provider.limit;
    Some(Outcome::call(provider.target, args, move |env, result| {
        let _ = env.cpu.write_u32(last_error, error);
        let payload = reading(env, result.value(), limit);
        let provider = env.ext.get::<Provider>();
        // A trigger can register the next instruction. Install its new
        // probes first, then attach this result to the interrupted attempt.
        let changed = provider.registry != 0
            && env
                .cpu
                .read_u32(provider.registry + 4)
                .is_ok_and(|rev| rev != provider.revision);
        let resume = move |env: &mut Env<'_>| {
            let provider = env.ext.get_mut::<Provider>();
            // Replacing the subscription cancels its outstanding calls.
            if !provider.active.remove(&thread) {
                return Outcome::ResumeExecution(saved);
            }
            if direct {
                provider.sample = payload.map(|bytes| (id, bytes));
            } else if let Some(mut records) = text_records::lines(env.ext) {
                records.stage(thread, id, payload.unwrap_or_default());
            }
            Outcome::ResumeExecution(saved)
        };
        if changed {
            text_provider_changed(env, resume)
        } else {
            resume(env)
        }
    }))
}

fn reading(env: &Env<'_>, address: u32, limit: u32) -> Option<Vec<u8>> {
    if address == 0 {
        return None;
    }
    let mut header = [0; 24];
    env.cpu.read(address, &mut header).ok()?;
    let data = u32::from_le_bytes(header[..4].try_into().ok()?);
    let size = u32::from_le_bytes(header[4..8].try_into().ok()?);
    if !(1..=limit).contains(&size) {
        return None;
    }
    let mut payload = vec![0; 16 + size as usize];
    payload[..16].copy_from_slice(&header[8..]);
    env.cpu.read(data, &mut payload[16..]).ok()?;
    Some(payload)
}
