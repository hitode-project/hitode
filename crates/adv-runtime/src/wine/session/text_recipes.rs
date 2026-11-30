//! Bind learned setters by image, relative address and code fingerprint.

use super::super::text_hooks::{BoundSite, Site};
use super::probes;
use adv_cpu::backend::{Guest, Prot};
use adv_machine::probes::{Address, Dependency, Length, Reg, Request, Span, Timing};
use adv_machine::{
    Ext, Machine,
    text_records::{ControlKind, TextLayout, TextProbeKind},
};
use adv_nt::identity::{Images, fnv1a64};
use iced_x86::{Decoder, DecoderOptions};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FINGERPRINT_BYTES: usize = 16;
const MAGIC: [u8; 4] = *b"TXH4";
const ENTRY_BYTES: usize = 26;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recipe {
    slot: u32,
    position_slot: Option<u32>,
    timing: Timing,
    fingerprint: u64,
    stream_rva: u32,
    anchor_rva: Option<u32>,
}

pub(super) struct Recipes {
    root: PathBuf,
    saved: BTreeMap<(u64, u32), Recipe>,
    revision: Option<u64>,
}

impl Recipe {
    fn encode(self) -> [u8; ENTRY_BYTES] {
        let mut bytes = [0; ENTRY_BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&self.slot.to_le_bytes());
        bytes[8] = u8::from(self.timing == Timing::Outputs);
        bytes[9] = self.position_slot.map_or(u8::MAX, |slot| slot as u8);
        bytes[10..18].copy_from_slice(&self.fingerprint.to_le_bytes());
        bytes[18..22].copy_from_slice(&self.stream_rva.to_le_bytes());
        bytes[22..26].copy_from_slice(&self.anchor_rva.unwrap_or(u32::MAX).to_le_bytes());
        bytes
    }

    fn decode(bytes: [u8; ENTRY_BYTES]) -> Option<Self> {
        if bytes[..4] != MAGIC || bytes[8] > 1 {
            return None;
        }
        let slot = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        if slot >= 256 || !slot.is_multiple_of(4) {
            return None;
        }
        let position_slot = (bytes[9] != u8::MAX).then_some(u32::from(bytes[9]));
        if position_slot.is_some_and(|slot| !slot.is_multiple_of(4)) {
            return None;
        }
        let timing = if bytes[8] == 0 {
            Timing::Inputs
        } else {
            Timing::Outputs
        };
        let anchor = u32::from_le_bytes(bytes[22..26].try_into().ok()?);
        Some(Self {
            slot,
            position_slot,
            timing,
            fingerprint: u64::from_le_bytes(bytes[10..18].try_into().ok()?),
            stream_rva: u32::from_le_bytes(bytes[18..22].try_into().ok()?),
            anchor_rva: (anchor != u32::MAX).then_some(anchor),
        })
    }

    fn code(cpu: &dyn Guest, pc: u32) -> Option<[u8; FINGERPRINT_BYTES]> {
        let mut bytes = [0; FINGERPRINT_BYTES];
        (cpu.accessible(pc, bytes.len() as u32, Prot::EXEC)
            && cpu.peek(pc, &mut bytes) == bytes.len())
        .then_some(bytes)
    }

    fn request(self, cpu: &dyn Guest, id: u32, image: (u32, u32), rva: u32) -> Option<Request> {
        let (base, size) = image;
        if size.checked_sub(rva)? < FINGERPRINT_BYTES as u32 {
            return None;
        }
        let pc = base.checked_add(rva)?;
        let code = Self::code(cpu, pc)?;
        if fnv1a64(&code) != self.fingerprint {
            return None;
        }
        let instruction = Decoder::with_ip(32, &code, u64::from(pc), DecoderOptions::NONE).decode();
        if instruction.is_invalid() {
            return None;
        }
        let span = |slot| Span {
            address: Address {
                base: Some(Reg {
                    index: 4,
                    shift: 0,
                    width: 4,
                }),
                index: None,
                scale: 1,
                displacement: slot,
                word: false,
                fs: false,
            },
            operand: false,
            length: Length::Bytes(4),
        };
        Some(Request {
            id,
            image: Some(image),
            rva,
            bytes: code[..instruction.len()].to_vec(),
            dependency: Some(Dependency {
                address: pc,
                bytes: code.as_slice().into(),
            }),
            timing: self.timing,
            spans: [Some(span(self.slot)), self.position_slot.map(span)],
        })
    }
}

impl Recipes {
    pub fn new(prefix: &Path) -> Self {
        let root = prefix.join("hitode-text-hooks");
        let saved = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| {
                let name = file.file_name();
                let (image, rva) = name.to_str()?.split_once('-')?;
                let key = (
                    u64::from_str_radix(image, 16).ok()?,
                    u32::from_str_radix(rva, 16).ok()?,
                );
                let mut bytes = [0; ENTRY_BYTES];
                let mut file = std::fs::File::open(file.path()).ok()?;
                if file.metadata().ok()?.len() != ENTRY_BYTES as u64 {
                    return None;
                }
                use std::io::Read;
                file.read_exact(&mut bytes).ok()?;
                Some((key, Recipe::decode(bytes)?))
            })
            .collect();
        Self {
            root,
            saved,
            revision: None,
        }
    }

    pub fn names_image(&self, image: u64) -> bool {
        self.saved
            .range((image, 0)..=(image, u32::MAX))
            .next()
            .is_some()
    }

    fn remember(&mut self, cpu: &dyn Guest, images: &Images, sites: Vec<Site>) {
        for Site {
            pc,
            text_slot,
            position_slot,
            stream_site,
            anchor,
        } in sites
        {
            let Some(module) = images.containing(pc) else {
                continue;
            };
            let Some(code) = Recipe::code(cpu, pc) else {
                continue;
            };
            let (image, rva) = (module.candidate_key(), pc - module.base);
            let relative = |at: u32| at.checked_sub(module.base).filter(|&rva| rva < module.size);
            let recipe = Recipe {
                slot: text_slot,
                position_slot,
                timing: Timing::Inputs,
                fingerprint: fnv1a64(&code),
                stream_rva: relative(stream_site).unwrap_or(rva),
                anchor_rva: relative(anchor),
            };
            if self.saved.insert((image, rva), recipe) != Some(recipe) {
                write_record(
                    &self.root.join(format!("{image:016x}-{rva:08x}")),
                    &recipe.encode(),
                );
            }
        }
    }
}

fn write_record(path: &Path, record: &[u8]) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap();
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{}-{serial}", std::process::id()));
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
    {
        Ok(file) => file,
        Err(_) => return,
    };
    if file.write_all(record).is_err() || std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(temporary);
    }
}

pub(super) fn configured(ext: &Ext) -> Option<&Recipes> {
    ext.try_get::<Option<Recipes>>()?.as_ref()
}

/// Host text entry points observed only while local capture is active.
pub(super) struct ObserveHostText;

pub(super) fn refresh_host_text(ext: &mut Ext) {
    if let Some(recipes) = ext
        .try_get_mut::<Option<Recipes>>()
        .and_then(Option::as_mut)
    {
        recipes.revision = None;
    }
}

pub(super) fn host_text_image(image: &adv_nt::identity::Module) -> bool {
    image.name == "user32.dll" || library_font_image(image)
}

fn library_font_image(image: &adv_nt::identity::Module) -> bool {
    image.is_distribution() && (image.name.starts_with("d3dx9_") || image.name == "dwrite.dll")
}

fn host_text(
    cpu: &dyn Guest,
    image: &adv_nt::identity::Module,
    mut id: u32,
) -> impl Iterator<Item = probes::Learned> {
    let table = library_font_image(image).then(|| image.table()).flatten();
    [
        ("SetWindowTextW", ControlKind::WindowText, true),
        ("SetWindowTextA", ControlKind::WindowText, false),
        ("MessageBoxW", ControlKind::MessageBox, true),
        ("MessageBoxA", ControlKind::MessageBox, false),
        ("ID3DXFontImpl_DrawTextW", ControlKind::D3dxFont, true),
        ("ID3DXFontImpl_DrawTextA", ControlKind::D3dxFont, false),
        ("dwritetextlayout_Draw", ControlKind::DirectWrite, true),
    ]
    .into_iter()
    .filter_map(move |(name, kind, wide)| {
        let symbol = || image.base.checked_add(table.as_ref()?.named(name)?.rva);
        let (pc, bytes) = match kind {
            ControlKind::D3dxFont => (symbol()?, 28),
            ControlKind::DirectWrite => (symbol()?, 24),
            _ if image.name == "user32.dll" => {
                (adv_nt::process::module_export(cpu, image.base, name)?, 12)
            }
            _ => return None,
        };
        let code = Recipe::code(cpu, pc)?;
        let instruction = Decoder::with_ip(32, &code, u64::from(pc), DecoderOptions::NONE).decode();
        if instruction.is_invalid() {
            return None;
        }
        let span = Span {
            address: Address {
                base: Some(Reg {
                    index: 4,
                    shift: 0,
                    width: 4,
                }),
                index: None,
                scale: 1,
                displacement: 0,
                word: false,
                fs: false,
            },
            operand: false,
            length: Length::Bytes(bytes),
        };
        id += 1;
        Some(probes::Learned {
            request: Request {
                id,
                image: Some((image.base, image.size)),
                rva: pc - image.base,
                bytes: code[..instruction.len()].to_vec(),
                dependency: None,
                timing: Timing::Inputs,
                spans: [Some(span), None],
            },
            image_instance: image.instance,
            site: None,
            kind: TextProbeKind::Control {
                kind,
                wide,
                image: (image.base, image.size),
                // Verified against the pinned Wine's i386 dwrite_textlayout DWARF.
                layout: (kind == ControlKind::DirectWrite).then_some(TextLayout {
                    text: 28,
                    extent: 312,
                }),
            },
        })
    })
}

pub(super) fn refresh(machine: &mut Machine<adv_cpu::Cpu>) {
    if configured(&machine.ext).is_none() {
        return;
    }
    super::super::text_hooks::retire(&mut machine.ext);
    let observe_host_text = machine.ext.try_get::<ObserveHostText>().is_some();
    let sites = super::super::text_hooks::take_sites(&mut machine.ext);
    let Some((recipes, images)) = machine
        .ext
        .try_get2_installed_mut::<Option<Recipes>, Images>()
    else {
        return;
    };
    let recipes = recipes.as_mut().expect("enabled text recipes");
    let revision = images.revision();
    if sites.is_empty() && recipes.revision == Some(revision) {
        return;
    }
    recipes.revision = Some(revision);
    recipes.remember(&machine.cpu, images, sites);
    let mut learned = Vec::new();
    let mut id = 0xc000_0000;
    let mut host_id = 0xd000_0000;
    for image in images.0.values() {
        if observe_host_text && host_text_image(image) {
            let before = learned.len();
            learned.extend(host_text(&machine.cpu, image, host_id));
            host_id += (learned.len() - before) as u32;
        }
        let key = image.candidate_key();
        for (&(_, rva), &recipe) in recipes.saved.range((key, 0)..=(key, u32::MAX)) {
            if let Some(request) = recipe.request(&machine.cpu, id, (image.base, image.size), rva) {
                learned.push(probes::Learned {
                    request,
                    image_instance: image.instance,
                    kind: TextProbeKind::Setter,
                    site: Some(BoundSite {
                        anchor: recipe
                            .anchor_rva
                            .filter(|&rva| rva < image.size)
                            .and_then(|rva| image.base.checked_add(rva)),
                        stream: if recipe.stream_rva < image.size {
                            image.base + recipe.stream_rva
                        } else {
                            image.base + rva
                        },
                    }),
                });
                id += 1;
            }
        }
    }
    probes::learned(machine, learned);
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::backend::{GuestExt, asm::Asm};
    use adv_machine::{Clock, Env, HostFn, Resolver, layout::PARK_ADDR, text_records};

    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct CountAlloc;

    #[global_allocator]
    static FIXTURE_ALLOCATOR: CountAlloc = CountAlloc;

    thread_local! {
        static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    fn note_allocation() {
        let _ = ALLOCATIONS.try_with(|count| {
            if let Some(previous) = count.get() {
                count.set(Some(previous + 1));
            }
        });
    }

    // SAFETY: Every operation delegates to the same system allocator.
    unsafe impl GlobalAlloc for CountAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note_allocation();
            // SAFETY: The caller supplies the allocator's valid layout.
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note_allocation();
            // SAFETY: The caller supplies the allocator's valid layout.
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            note_allocation();
            // SAFETY: The caller supplies a valid allocation and new size.
            unsafe { System.realloc(pointer, layout, size) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            // SAFETY: The caller supplies an allocation from this allocator.
            unsafe { System.dealloc(pointer, layout) }
        }
    }

    struct Empty;

    impl Resolver for Empty {
        fn provides(&self, _: &str) -> bool {
            false
        }
        fn host_fn(&self, _: &str, _: &str) -> Option<HostFn> {
            None
        }
    }

    fn original() -> String {
        format!("{}い。", "あ".repeat(130))
    }

    fn image(prefix: &Path, shifted: bool, capture: bool) -> (Machine<adv_cpu::Cpu>, u32, u32) {
        let mut machine = Machine::new(
            adv_cpu::Cpu::new(PARK_ADDR, true).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let cpu = &mut machine.cpu;
        let vm = &mut machine.sys.vm;
        if shifted {
            vm.alloc(cpu, 4096, Prot::RW).unwrap();
        }
        let base = vm.alloc(cpu, 4096, Prot::RWX).unwrap();
        let text = vm.alloc(cpu, 4096, Prot::RW).unwrap();
        cpu.write(
            text,
            &original()
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        // Call the setter and return to the owner.
        let setter = base + 64;
        let mut code = Asm::new(base);
        code.bytes.push(0x68);
        code.bytes.extend(text.to_le_bytes());
        code.bytes.push(0xe8);
        code.bytes.extend((setter - base - 10).to_le_bytes());
        code.bytes.extend([0x83, 0xc4, 4]);
        code.jmp(PARK_ADDR);
        cpu.write(base, &code.bytes).unwrap();
        // Read the stack argument, change the first unit, then return.
        cpu.write(
            setter,
            &[0x8b, 0x44, 0x24, 4, 0x66, 0xc7, 0, 0x44, 0x30, 0xc3],
        )
        .unwrap();
        adv_nt::identity::note_unix(
            &mut Env {
                context: machine.sys.current,
                cpu,
                sys: &mut machine.sys,
                ext: &mut machine.ext,
                thunk: 0,
            },
            Path::new("fixture.so"),
            base,
            &[0; 4096],
            &[],
        );
        if capture {
            super::super::super::text_hooks::enable(
                &mut machine.ext,
                &mut machine.cpu,
                &adv_sync::WakeEvent::new().unwrap(),
                [640, 480],
                true,
            );
            machine.ext.insert(Some(Recipes::new(prefix)));
            text_records::set(&mut machine.sys, &mut machine.ext, true);
        }
        machine.spawn("text fixture", base, &[], 65536).unwrap();
        (machine, setter, text)
    }

    // spec: EXEC-PROBE-1 WINE-UNIX-15
    #[test]
    fn disabled_text_paths_do_not_allocate_or_change_generated_code() {
        use super::super::super::text_hooks;
        use adv_cpu::backend::Reg;

        let prefix = std::env::temp_dir();
        let (mut baseline, setter, text) = image(&prefix, false, false);
        let (mut disabled, _, _) = image(&prefix, false, false);
        let wake = adv_sync::WakeEvent::new().unwrap();
        let font =
            include_bytes!("../../../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");

        let measure = |action: &mut dyn FnMut()| {
            ALLOCATIONS.with(|count| count.set(Some(0)));
            action();
            ALLOCATIONS.with(|count| assert_eq!(count.replace(None), Some(0)));
        };
        measure(&mut || {
            text_hooks::enable(
                &mut disabled.ext,
                &mut disabled.cpu,
                &wake,
                [640, 480],
                false,
            );
            probes::clear(&mut disabled);
            text_records::set(&mut disabled.sys, &mut disabled.ext, false);
            refresh(&mut disabled);
        });
        let mut env = Env {
            context: disabled.sys.current,
            cpu: &mut disabled.cpu,
            sys: &mut disabled.sys,
            ext: &mut disabled.ext,
            thunk: 0,
        };
        measure(&mut || text_hooks::font_ready(&mut env, text, font));
        measure(&mut || {
            text_hooks::glyph_ready(&mut env, text, 16, text_hooks::GlyphCode::Unicode(0x3042))
        });
        measure(&mut || adv_machine::probes::buffer_exposed(&mut env, || Some((text, 16))));
        assert!(!env.ext.text_learning());
        assert!(env.ext.try_get::<adv_nt::file::ReadObserver>().is_none());
        assert!(
            env.ext
                .try_get::<adv_machine::probes::BufferObserver>()
                .is_none()
        );
        assert!(env.ext.try_get::<ObserveHostText>().is_none());
        for machine in [&mut baseline, &mut disabled] {
            machine.cpu.set_async_compilation(false);
            for _ in 0..8 {
                machine.cpu.set_reg(Reg::Eip, setter - 64);
                machine.cpu.set_reg(Reg::Esp, text + 4000);
                assert_eq!(
                    machine.cpu.executor_mut().run(PARK_ADDR, 64).unwrap(),
                    adv_cpu::RunOutcome::ReachedStop
                );
            }
            let executor = machine.cpu.executor();
            assert_eq!(executor.probe_counts().published, 0);
            assert_eq!(executor.memory().learning_writes().opened, 0);
            assert!(!executor.memory().has_read_watches());
            assert!(machine.cpu.stats().native_code_bytes > 0);
        }
        assert_eq!(
            disabled.cpu.stats().native_code_bytes,
            baseline.cpu.stats().native_code_bytes
        );
        assert_eq!(
            disabled.cpu.stats().compilations,
            baseline.cpu.stats().compilations
        );
    }

    // spec: EXEC-PROBE-1 WINE-UNIX-8
    #[test]
    fn a_saved_text_slot_binds_before_execution_and_reads_at_commit() {
        let prefix = std::env::temp_dir().join(format!("hitode-text-hooks-{}", std::process::id()));
        let (first, setter, _) = image(&prefix, false, true);
        let mut saved = Recipes::new(&prefix);
        saved.remember(
            &first.cpu,
            first.ext.get::<Images>(),
            vec![Site {
                pc: setter,
                text_slot: 4,
                position_slot: None,
                stream_site: setter - 54,
                anchor: setter,
            }],
        );
        assert_eq!(saved.saved.len(), 1);
        drop(first);

        let (mut second, relocated, text) = image(&prefix, true, true);
        assert_ne!(relocated, setter);
        refresh(&mut second);
        let batch = text_records::take(&mut second.ext);
        let [text_records::TextRecord::Probes(installation)] = batch.records.as_slice() else {
            panic!("{batch:?}");
        };
        assert_eq!(installation.bindings[0].at, Ok(relocated));
        second.run_slice(std::time::Duration::from_secs(1));
        let batch = text_records::take(&mut second.ext);
        let [text_records::TextRecord::Probe(hit)] = batch.records.as_slice() else {
            panic!("{batch:?}");
        };
        assert_eq!(hit.spans[0].as_ref().unwrap().bytes.len(), 4);
        assert_eq!(hit.text.as_deref(), Some(original().as_str()));
        assert_eq!(second.cpu.read_u16(text).unwrap(), 0x3044);
        assert_eq!(second.cpu.executor().probe_counts().published, 1);
        assert_eq!(second.cpu.executor().memory().learning_writes().opened, 0);

        use super::super::super::text_hooks;
        assert_eq!(
            text_hooks::stream_site(&second.ext, relocated),
            relocated - 54
        );
        let font =
            include_bytes!("../../../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");
        let stack = text + 3072;
        second.cpu.write(text + 1024, font).unwrap();
        second.cpu.set_reg(adv_cpu::backend::Reg::Esp, stack);
        let expose = |machine: &mut Machine<adv_cpu::Cpu>, caller| {
            machine.cpu.write_u32(stack, caller).unwrap();
            text_hooks::font_ready(
                &mut Env {
                    context: machine.sys.current,
                    cpu: &mut machine.cpu,
                    sys: &mut machine.sys,
                    ext: &mut machine.ext,
                    thunk: 0,
                },
                text + 1024,
                font,
            );
            machine.cpu.executor().memory().has_read_watches()
        };
        assert!(!expose(&mut second, relocated));
        assert!(expose(&mut second, relocated - 54));

        let (mut changed, relocated, _) = image(&prefix, true, true);
        changed.cpu.write(relocated + 10, &[0xcc]).unwrap();
        refresh(&mut changed);
        assert!(text_records::take(&mut changed.ext).records.is_empty());
        std::fs::remove_dir_all(prefix).unwrap();
    }
}
