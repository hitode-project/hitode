//! Win64 imports and Wine Unix calls. [`adv_dx::win64`] publishes the
//! interfaces and vtables of the DirectX fronts.
use super::super::bcrypt;
use super::*;
use adv_abi::guest::ms_x64::direct;
use adv_cpu::GuestVa;
use adv_pe::{ImportModule, ImportName};
use adv_sync::background::{self, Priority, Task};
use std::sync::mpsc;

/// Direct USER service, with the same original-entry fallback as CRT bodies.
const KEY_STATE: u32 = 0x5553_0000;

/// The thunk address identifies the binding. Callers can reuse numeric IDs.
#[derive(Clone, Copy)]
pub(super) enum Direct {
    Body { guest: GuestVa, takes_size: bool },
    KeyState(GuestVa),
}

/// Lightweight Win64 thunk name table, replacing 32-bit `Sys::thunks`.
#[derive(Default)]
pub(super) struct ThunkTable64 {
    entries: Vec<(String, String)>,
    index: HashMap<(String, String), u32>,
}

impl ThunkTable64 {
    pub(super) fn publish(&mut self, module: &str, name: &str) -> u32 {
        let key = (module.to_owned(), name.to_owned());
        if let Some(&id) = self.index.get(&key) {
            return id;
        }
        // Start at 1 so thunk id 0 remains reserved for Session64::exit.
        let id = self.entries.len() as u32 + 1;
        self.entries.push(key.clone());
        self.index.insert(key, id);
        id
    }

    pub(super) fn name(&self, id: u32) -> &str {
        id.checked_sub(1)
            .and_then(|i| self.entries.get(i as usize))
            .map_or("<unknown>", |(_, name)| name.as_str())
    }
}

/// Pure 64-bit host state for a Win64 process — zero 32-bit `Machine<Cpu>`,
/// zero 32-bit CPU, and zero 32-bit guest RAM.
pub struct Host64 {
    pub services: adv_machine::Services,
    pub ext: adv_machine::Ext,
    pub(super) registry: Registry,
    pub(super) thunks: ThunkTable64,
}

/// Sets up the host services a Win64 process uses, before any runs.
pub type Configure<'a> = Box<dyn FnOnce(&mut Host64) -> Result<(), String> + 'a>;

/// Called once with the file buffer used to map the program.
pub type ProgramObserver<'a> = Box<dyn FnOnce(&[u8]) + 'a>;

/// A display endpoint is moved into its session. The ordinary SessionOptions
/// remains usable by shells that construct it as a struct literal.
pub struct Win64Options<'a> {
    pub session: SessionOptions,
    pub frames: Option<(crate::FrameProducer, WakeEvent)>,
    pub graphics: bool,
    /// Live skip intent, with the same startup-poll argument as Machine.
    pub time_skip: Option<std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>>,
    /// Held host input prevents a clock jump even before guest delivery.
    pub held_input: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    #[cfg(feature = "gpu")]
    pub gpu: Option<adv_device::gpu::Gpu>,
    /// What the host wakes an idle session with. Otherwise it has one of its own.
    pub wake: Option<WakeEvent>,
    /// The host's display grid, capture and codecs, and settings of the fronts.
    pub configure: Option<Configure<'a>>,
    pub program_observer: Option<ProgramObserver<'a>>,
    /// Receive each DLL's original file bytes when the root process loads it.
    pub image_observer: Option<ImageObserver64>,
}

impl From<SessionOptions> for Win64Options<'_> {
    fn from(session: SessionOptions) -> Self {
        Self {
            session,
            frames: None,
            graphics: false,
            time_skip: None,
            held_input: None,
            #[cfg(feature = "gpu")]
            gpu: None,
            wake: None,
            configure: None,
            program_observer: None,
            image_observer: None,
        }
    }
}

impl SessionOptions {
    pub fn with_frame_producer<'a>(
        self,
        frames: crate::FrameProducer,
        wake: WakeEvent,
    ) -> Win64Options<'a> {
        Win64Options {
            frames: Some((frames, wake)),
            ..self.into()
        }
    }
    pub fn with_graphics<'a>(self) -> Win64Options<'a> {
        Win64Options {
            graphics: true,
            ..self.into()
        }
    }
}

#[derive(Default)]
pub(super) struct U64Hasher(u64);

impl std::hash::Hasher for U64Hasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

pub(super) type FastMap<V> = HashMap<u64, V, std::hash::BuildHasherDefault<U64Hasher>>;

#[derive(Clone, Copy)]
pub(super) enum PointerCall {
    Enable,
    EnableForThread,
    IsEnabled,
}

#[derive(Default)]
pub(super) struct Fronts {
    #[cfg(feature = "gpu")]
    pub vulkan: adv_dx::vulkan::Loader,
    pub imports: Vec<ImportModule>,
    pub modules: PathBuf,
    pub identities: PathBuf,
    pub symbols: FastMap<String>,
    pub font_queries: BTreeMap<GuestVa, super::super::fonts::native64::Kind>,
    pub pointer_calls: BTreeMap<GuestVa, PointerCall>,
    pub comparators: FastMap<GuestVa>,
    pub ntdll: BTreeMap<String, GuestVa>,
    pub(super) direct: BTreeMap<u64, Direct>,
    /// DirectX methods and exports by the address of their trap.
    pub(super) dx: FastMap<thunks::Front>,
    pub(super) bindings: BTreeMap<(String, String), GuestVa>,
    pub unix: GuestVa,
    pub syscall: GuestVa,
    pub returned: GuestVa,
    pub register: GuestVa,
    pub callback: GuestVa,
    pub once: GuestVa,
    pub locks: FastMap<(usize, u32)>,
    pub rwlocks: FastMap<adv_unix::sysv64::Rwlock>,
    pub libc: adv_unix::sysv64::Host,
}

pub(super) struct Workers {
    pub cpu: background::LocalSender,
    pub io: background::LocalSender,
    pub files: threads64::FileQueue,
    pub saves: background::LocalSender,
    _service: background::Service,
}

impl Workers {
    pub fn start(host: &mut Host64, wake: &WakeEvent, root: bool) -> Result<Self, String> {
        let mut builder = background::Builder::new(wake.clone())
            .map_err(|e| e.to_string())?
            .with_work_policy(background::WorkPolicy::responsive(256));
        let mut port = || {
            builder
                .sender(16, 16)
                .map(|s| s.into_local())
                .map_err(|e| e.to_string())
        };
        let cpu = port()?;
        let io = port()?;
        let saves = port()?;
        let service = builder.start().map_err(|e| e.to_string())?;
        #[cfg(feature = "gpu")]
        adv_dx::d3d9::set_background(&mut host.ext, cpu.clone(), wake.clone());
        if root {
            host.ext
                .get::<adv_device::AudioControl>()
                .stream()
                .set_waker(wake.clone())
                .map_err(|_| "audio wake already installed")?;
        }
        Ok(Self {
            cpu,
            io,
            files: Default::default(),
            saves,
            _service: service,
        })
    }
}

pub(super) struct Saves {
    pub journal: adv_nt::journal::SharedJournal,
    pub context: SaveTrackingContext,
    pub checkpoint: RefCell<Option<(u64, mpsc::Receiver<SaveObservation>)>>,
    /// The revision last given to [`Session64::clone_save_journal`]'s caller.
    pub cloned: Cell<u64>,
}

/// The handle of [`bcrypt`]'s calls, which no guest table is behind.
pub(super) const BCRYPT_UNIXLIB: GuestVa = GuestVa(adv_nt::dispatch::NTDLL_UNIXLIB as u64 + 1);

/// The process that made a Unix call the host answers.
struct CallerMemory<'a>(&'a mut adv_machine::amd64::SparseMemory, &'a mut Process64);

impl bcrypt::Memory for CallerMemory<'_> {
    const WIDE: bool = true;
    fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), u32> {
        self.0
            .read(at, bytes)
            .map_err(|_| adv_nt::status::ACCESS_VIOLATION)
    }
    fn write(&mut self, at: u64, bytes: &[u8]) -> Result<(), u32> {
        self.1.write_guest(self.0, at, bytes)
    }
}

impl Session64 {
    /// Configure the native graphics front before guest code runs.
    #[cfg(feature = "gpu")]
    pub fn configure_graphics(ext: &mut adv_machine::Ext, sm3: bool, cache: Option<PathBuf>) {
        adv_dx::d3d9::set_shader_caps(
            ext,
            adv_dx::d3d9::ShaderCaps {
                sm3,
                ..Default::default()
            },
        );
        adv_dx::d3d9::set_shader_cache(ext, cache);
    }

    pub fn frames_presented(&self) -> u64 {
        self.with_ext(|ext| ext.get::<SurfaceStore>().stats.presentations)
    }

    pub fn audio_stream(&self) -> adv_device::AudioStream {
        self.host.ext.get::<adv_device::AudioControl>().stream()
    }

    /// Show `take` the latest presented frame, read back from the GPU if native.
    pub fn capture<T>(&mut self, take: impl FnOnce(&crate::Snapshot) -> T) -> Result<T, String> {
        if let Some(front) = self.mixed.as_mut().and_then(Mixed::front_mut) {
            return front.capture(take);
        }
        let memory = adv_drv::sparse_surface_memory(&mut self.machine.vm.memory);
        let surfaces = self.host.ext.get_mut::<SurfaceStore>();
        #[cfg(feature = "gpu")]
        surfaces.flush(&memory, adv_device::surface::FlushReason::Immediate)?;
        #[cfg(not(feature = "gpu"))]
        surfaces.capture_latest(&memory)?;
        #[cfg(feature = "gpu")]
        capture_ext(&mut self.host.ext)?;
        Ok(take(&self.host.ext.get::<SurfaceStore>().presenter))
    }

    /// Stop or resume the clock and the PCM of a process that is not run
    /// meanwhile. The host stops its audio callback first.
    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
        if let Some(mixed) = &mut self.mixed {
            mixed.suspended(suspended);
        }
        if suspended {
            self.host.services.clock.pause();
        } else {
            self.host.services.clock.resume();
        }
        let audio = self.host.ext.get::<adv_device::AudioControl>();
        audio.suspend(suspended);
    }

    /// The saves written since the last clone, for the host to settle.
    pub fn clone_save_journal(&self) -> Option<PendingSaves> {
        let saves = self.saves.as_ref()?;
        clone_journal(&saves.journal, &saves.context, &saves.cloned)
    }

    pub fn take_save_journal(&mut self) -> Option<PendingSaves> {
        let saves = self.saves.take()?;
        Some(PendingSaves {
            journal: std::mem::take(&mut *saves.journal.borrow_mut()),
            context: saves.context,
        })
    }

    pub(super) fn checkpoint_saves(&self) {
        let Some(saves) = &self.saves else {
            return;
        };
        let journal = saves.journal.borrow();
        let revision = journal.revision;
        if revision == 0
            || saves
                .checkpoint
                .borrow()
                .as_ref()
                .is_some_and(|(old, _)| *old == revision)
        {
            return;
        }
        let pending = PendingSaves {
            context: saves.context.clone(),
            journal: journal.clone(),
        };
        let (send, recv) = mpsc::channel();
        let job = Task::new(move || {
            let _ = send.send(pending.settle_offline());
        });
        if self
            .workers
            .saves
            .borrow_mut()
            .try_submit(Priority::Background, job)
            .is_ok()
        {
            saves.checkpoint.replace(Some((revision, recv)));
        }
    }

    /// Poll a background settlement from the latest execution slice.
    pub fn save_snapshot(&self) -> Option<SaveObservation> {
        self.checkpoint_saves();
        let saves = self.saves.as_ref()?;
        let mut checkpoint = saves.checkpoint.borrow_mut();
        let (_, recv) = checkpoint.as_ref()?;
        let result = recv.try_recv().ok()?;
        if saves
            .journal
            .borrow()
            .mapped_candidates
            .iter()
            .any(|c| c.mapped_rw)
        {
            checkpoint.take();
        }
        (!result.is_empty()).then_some(result)
    }

    pub fn unix_call_thunk(&self) -> GuestVa {
        self.fronts.unix
    }

    pub(super) fn unix_call(&mut self) -> Result<(), String> {
        let m = &mut self.machine;
        let table = m.state.regs[1];
        let index = m.state.regs[2] as u32;
        if table == u64::from(adv_nt::dispatch::NTDLL_UNIXLIB) {
            m.state.regs[0] = match adv_nt::unix::call64(
                &mut nt(&mut self.host, self.current as u32),
                &mut m.vm.memory,
                index,
                m.state.regs[8],
            ) {
                Ok(s) | Err(adv_nt::status::Error::Status(s)) => s.into(),
                Err(adv_nt::status::Error::Unsupported(e)) => return Err(e),
            };
            return Ok(());
        }
        if table == BCRYPT_UNIXLIB.0 {
            let mut memory = CallerMemory(&mut m.vm.memory, &mut self.process);
            m.state.regs[0] = self
                .host
                .ext
                .get_or_default::<bcrypt::Keys>()
                .call(&mut memory, index, m.state.regs[8])
                .into();
            return Ok(());
        }
        let at = table
            .checked_add(u64::from(index) * 8)
            .ok_or("Unix call table overflow")?;
        let mut bytes = [0; 8];
        m.vm.memory
            .read(at, &mut bytes)
            .map_err(|e| format!("Unix call table: {e:?}"))?;
        let entry = GuestVa(u64::from_le_bytes(bytes));
        m.state.regs[1] = m.state.regs[8];
        let call = adv_unix::sysv64::Call::enter(
            m,
            entry,
            self.fronts.returned,
            &[adv_unix::sysv64::Class::Integer],
            false,
        )
        .map_err(|e| format!("Unix call: {e:?}"))?;
        self.threads[self.current]
            .unix
            .push((call, unix64::Return::Value));
        Ok(())
    }

    pub(super) fn bind_image(
        &mut self,
        base: GuestVa,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), String> {
        if path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("mscorlib.dll"))
        {
            self.machine.vm.memory.bind_mono_bcl(bytes);
        }
        if path.parent() != Some(&self.fronts.modules) {
            let vm = &mut self.machine.vm;
            let ext = &mut self.host.ext;
            let exports = adv_drv::codec::vorbisfile::bind64(vm, ext, path, bytes)?;
            if exports.is_empty() {
                adv_drv::codec::theora64::bind(&mut self.machine, base, bytes, ext);
                return Ok(());
            }
            let images = &mut self.process.images;
            return images
                .bind_exports(vm, base, &exports)
                .map_err(|e| format!("vorbisfile: {e:?}"));
        }
        let module = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        let dx = is_front(&module);
        let user = module == "win32u.dll" && !self.host.services.clock.is_virtual();
        if !dx
            && !user
            && !matches!(
                module.as_str(),
                "msvcrt.dll" | "ucrtbase.dll" | "ntdll.dll" | "kernel32.dll" | "kernelbase.dll"
            )
        {
            return Ok(());
        }
        let table = self.fronts.identities.join(format!("{module}.tsv"));
        let exports = adv_nt::image64::exports(&table, bytes, |name| {
            if user {
                name == "NtUserGetKeyState"
            } else if dx {
                adv_dx::win64::lookup(&module, name).is_some()
            } else {
                !answers_differently(&module, name) && direct::lookup(name).is_some()
            }
        })
        .map_err(|e| format!("{module}: {e}"))?;
        let mut bindings = Vec::new();
        for (name, slot, rva) in exports {
            let original = GuestVa(base.0 + u64::from(rva));
            if module == "ntdll.dll"
                && name == "memcpy"
                && self
                    .bind_internal_copy(original)
                    .map_err(|e| format!("ntdll memcpy: {e:?}"))?
            {
                continue;
            }
            let target = if user {
                let entry = self
                    .machine
                    .vm
                    .install_thunks(&[KEY_STATE])
                    .map_err(|e| format!("{module}!{name}: {e:?}"))?;
                self.fronts
                    .direct
                    .insert(entry.0, Direct::KeyState(original));
                entry
            } else if dx {
                let Some(target) = self.win64_import(&module, &name, None)? else {
                    continue;
                };
                target
            } else {
                let body = direct::lookup(&name).unwrap();
                self.register_direct(self.fronts.direct.len() as u32, body, original)
                    .map_err(|e| format!("{module}!{name}: {e:?}"))?
            };
            bindings.push((slot, target));
        }
        self.process
            .images
            .bind_exports(&mut self.machine.vm, base, &bindings)
            .map_err(|e| format!("{module}: {e:?}"))
    }

    /// Bind supported imports, retaining executable Wine entries for body declines.
    pub fn install_win64_fronts(
        &mut self,
        frames: Option<(crate::FrameProducer, WakeEvent)>,
    ) -> Result<(), String> {
        if let Some((frames, wake)) = frames {
            self.host
                .ext
                .get_mut::<SurfaceStore>()
                .set_frame_mailbox(frames, wake);
        }
        self.install_imports(true)
    }

    pub(super) fn install_imports(&mut self, graphics: bool) -> Result<(), String> {
        let modules = std::mem::take(&mut self.fronts.imports);
        for module in modules {
            let dll = module.dll.to_ascii_lowercase();
            if !graphics && is_front(&dll) {
                self.fronts.imports.push(module);
                continue;
            }
            for import in module.imports {
                let name = match import.name {
                    ImportName::Name { name, .. } => name,
                    ImportName::Ordinal(n) => format!("#{n}"),
                };
                let slot = self.process.image_base.0 + u64::from(import.iat_rva);
                let mut raw = [0; 8];
                self.machine
                    .vm
                    .memory
                    .read(slot, &mut raw)
                    .map_err(|e| format!("IAT: {e:?}"))?;
                let current = u64::from_le_bytes(raw);
                let native = self.fronts.ntdll.get(&name).copied();
                let original = if self
                    .machine
                    .vm
                    .memory
                    .page_permissions(current)
                    .is_some_and(|p| p.execute)
                {
                    Some(GuestVa(current))
                } else if dll == "ntdll.dll" {
                    native
                } else {
                    None
                };
                let Some(target) = self.win64_import(&dll, &name, original)? else {
                    continue;
                };
                let vm = &mut self.machine.vm;
                let page = GuestVa(slot & !4095);
                let perm = vm.memory.page_permissions(slot).ok_or("unmapped IAT")?;
                if !perm.write {
                    vm.protect(page, 4096, adv_machine::amd64::RW)
                        .map_err(|e| format!("IAT protection: {e:?}"))?;
                }
                let result = vm.memory.write(slot, &target.0.to_le_bytes());
                if !perm.write {
                    vm.protect(page, 4096, perm)
                        .map_err(|e| format!("IAT protection: {e:?}"))?;
                }
                result.map_err(|e| format!("IAT binding: {e:?}"))?;
            }
        }
        Ok(())
    }

    pub fn win64_import(
        &mut self,
        module: &str,
        name: &str,
        guest: Option<GuestVa>,
    ) -> Result<Option<GuestVa>, String> {
        #[cfg(feature = "gpu")]
        if module.eq_ignore_ascii_case(adv_dx::vulkan::DLL) {
            return Ok(self.fronts.vulkan.export(name).or(guest));
        }
        let key = (module.to_ascii_lowercase(), name.to_owned());
        if let Some(&target) = self.fronts.bindings.get(&key) {
            return Ok(Some(target));
        }
        let module = key.0.as_str();
        let target = if name == "__wine_unix_call" && module == "ntdll.dll" {
            self.fronts.unix
        } else if matches!(
            module,
            "msvcrt.dll" | "ucrtbase.dll" | "ntdll.dll" | "kernel32.dll" | "kernelbase.dll"
        ) && !answers_differently(module, name)
            && let Some(body) = direct::lookup(name)
        {
            let executable = |p: &GuestVa| {
                self.machine
                    .vm
                    .memory
                    .page_permissions(p.0)
                    .is_some_and(|v| v.execute)
            };
            let fallback = guest.filter(executable).or_else(|| {
                // kernel32 forwards its locks to the names ntdll has.
                let lock = name.contains("CriticalSection") || name.contains("SRWLock");
                let export = if lock && !name.starts_with("Rtl") {
                    format!("Rtl{name}")
                } else {
                    name.to_owned()
                };
                self.fronts.ntdll.get(&export).copied().filter(executable)
            });
            let fallback = match fallback {
                Some(entry) => entry,
                None if name == "memset" => {
                    // A bare CRT import can precede the Wine CRT. A byte loop
                    // preserves guest faults and preemption on a body decline.
                    let bytes = [
                        0x48, 0x89, 0xc8, // mov rax, rcx
                        0x4d, 0x85, 0xc0, 0x74, 10, // test r8,r8 / jz done
                        0x88, 0x11, 0x48, 0xff, 0xc1, // mov [rcx],dl / inc rcx
                        0x49, 0xff, 0xc8, 0x75, 0xf6, 0xc3, // dec r8 / jnz loop / ret
                    ];
                    let vm = &mut self.machine.vm;
                    let entry = vm
                        .allocate(Placement::TopDown, bytes.len() as u64)
                        .map_err(|e| format!("memset: {e:?}"))?;
                    vm.memory
                        .write(entry.0, &bytes)
                        .and_then(|_| vm.protect(entry, bytes.len() as u64, adv_machine::amd64::RX))
                        .map_err(|e| format!("memset: {e:?}"))?;
                    entry
                }
                None => return Ok(None),
            };
            self.register_direct(self.fronts.bindings.len() as u32, body, fallback)
                .map_err(|e| format!("{name}: {e:?}"))?
        } else if self.has_front(module, name) {
            self.bind_bodies(module)?;
            // Which may have been what was asked for.
            if let Some(&target) = self.fronts.bindings.get(&key) {
                return Ok(Some(target));
            }
            self.register_dx(module, name)?
        } else {
            return Ok(guest);
        };
        self.fronts.bindings.insert(key, target);
        Ok(Some(target))
    }

    /// Whether this build has the front behind an entry: those that draw need a GPU.
    fn has_front(&self, module: &str, name: &str) -> bool {
        // The Win64-only factory uses the same installed front as Factory1.
        let required = match name {
            "CreateDXGIFactory2" => "CreateDXGIFactory1",
            _ => name,
        };
        is_front(module)
            && adv_dx::win64::lookup(module, name).is_some()
            && self.host.registry.is_implemented(module, required)
    }

    /// Give the methods of `module` that have a faster form traps of their own,
    /// before any vtable lists them. The others share the trap their process
    /// first entered.
    fn bind_bodies(&mut self, module: &str) -> Result<(), String> {
        if self
            .fronts
            .bindings
            .keys()
            .any(|(known, _)| known == module)
        {
            return Ok(());
        }
        let names: Vec<_> = self
            .host
            .registry
            .registered()
            .filter(|&(dll, name, _)| dll == module && adv_dx::win64::body(module, name).is_some())
            .map(|(_, name, _)| name.to_owned())
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let listed: Vec<_> = names.iter().map(String::as_str).collect();
        let first = self.bind_dx(module, &listed)?;
        for (index, name) in names.into_iter().enumerate() {
            let entry = GuestVa(first.0 + 2 * index as u64);
            self.fronts
                .bindings
                .insert((module.to_owned(), name), entry);
        }
        Ok(())
    }

    pub(super) fn handle_direct(&mut self, id: u32) -> Result<bool, String> {
        let entry = self.machine.state.rip - 1;
        let size = self.machine.state.regs[8];
        #[cfg(feature = "gpu")]
        if id == adv_dx::vulkan::DIRECT {
            // A clock read can follow immediately, before the next scheduler stop.
            self.host.services.clock.work();
            self.threads[self.current].poller.command(entry + 1, size);
            self.end_witness(false);
            return self.handle_thunk(id);
        }
        let first = self.machine.state.regs[1];
        let (guest, size) = match self.fronts.direct.get(&entry).copied() {
            None => return Ok(false),
            // A shorter prototype leaves unrelated caller data in R8.
            // Never use it to extend the range of tracked views.
            Some(Direct::Body { guest, takes_size }) => (guest, if takes_size { size } else { 0 }),
            Some(Direct::KeyState(guest)) => {
                // MS x64 INT in ECX, SHORT in AX. The thunk's RET is still ahead.
                let key = first as u32;
                if let Some(state) = adv_nt::native::queue_key_state(self.thread.tid, key) {
                    self.machine.state.regs[0] = state.into();
                    self.threads[self.current]
                        .poller
                        .key_state(entry, key, state);
                    self.host.services.clock.work();
                    self.end_witness(false);
                } else {
                    self.machine.state.rip = guest.0;
                }
                return Ok(true);
            }
        };
        self.threads[self.current].poller.body(entry + 1, size);
        // Native bodies can write directly into the sparse memory. Run the
        // guest implementation when a destination needs view store traps.
        if self.process.tracks_store(first, size.max(40)) {
            self.machine.state.rip = guest.0;
            return Ok(true);
        }
        self.machine.dispatch_host_call(id)
    }

    pub(super) fn handle_thunk(&mut self, id: u32) -> Result<bool, String> {
        let entry = self.machine.state.rip - 1;
        #[cfg(feature = "gpu")]
        if matches!(id, adv_dx::vulkan::TRAP | adv_dx::vulkan::DIRECT) {
            self.reschedule = self.fronts.vulkan.dispatch(
                entry,
                &mut self.machine.state,
                &mut self.machine.vm,
                &mut self.host.ext,
            )?;
            return Ok(true);
        }
        if entry == self.fronts.register.0 {
            let r = self.machine.state.regs;
            self.machine.state.regs[0] = u64::from(adv_nt::dispatch::amd64::win32k::register(
                &mut self.host.ext,
                r[7],
                r[2] as u32,
                r[1],
                r[8] as u32,
            ));
            return Ok(true);
        }
        if entry == self.fronts.callback.0 {
            let callback = self
                .fronts
                .ntdll
                .get("KiUserCallbackDispatcher")
                .ok_or(adv_nt::status::NOT_SUPPORTED)
                .and_then(|&dispatcher| {
                    adv_nt::dispatch::amd64::win32k::Callback::start(
                        &mut self.machine,
                        &mut self.thread,
                        dispatcher,
                    )
                });
            match callback {
                Ok(callback) => self.threads[self.current].callbacks.push(callback),
                Err(e) => self.machine.state.regs[0] = e.into(),
            }
            return Ok(true);
        }
        if entry == self.fronts.unix.0 {
            self.unix_call()?;
            return Ok(true);
        }
        if entry == self.fronts.returned.0 {
            let (call, returned) = self.threads[self.current]
                .unix
                .pop()
                .ok_or("unexpected Unix return")?;
            returned.resume(self, call)?;
            return Ok(true);
        }
        if self.fronts.dx.contains_key(&entry) {
            self.machine.state.rip = entry;
            self.run_front(entry, None)?;
            return Ok(true);
        }
        if entry == self.fronts.once.0 {
            let m = &mut self.machine;
            let mut ptr = [0; 8];
            m.vm.memory
                .read(m.state.regs[4], &mut ptr)
                .and_then(|_| {
                    m.vm.memory
                        .write(u64::from_le_bytes(ptr), &2u32.to_le_bytes())
                })
                .map_err(|e| format!("pthread_once: {e:?}"))?;
            m.state.regs[4] += 8;
            m.state.regs[0] = 0;
            return Ok(true);
        }
        if let Some(&target) = self.fronts.comparators.get(&entry) {
            let call = adv_unix::sysv64::Call::enter(
                &mut self.machine,
                target,
                self.fronts.returned,
                &[adv_unix::sysv64::Class::Integer; 2],
                false,
            )
            .map_err(|e| format!("qsort comparator: {e:?}"))?;
            self.threads[self.current]
                .unix
                .push((call, unix64::Return::Value));
            return Ok(true);
        }
        if self.fronts.symbols.contains_key(&entry) {
            self.unix_import(entry)?;
            return Ok(true);
        }
        self.machine.dispatch_host_call(id)
    }
}

/// The modules whose exports and interfaces [`adv_dx::win64`] answers.
fn is_front(module: &str) -> bool {
    matches!(
        module,
        "d3d9.dll" | "d3d11.dll" | "ddraw.dll" | "dsound.dll" | "dxgi.dll"
    )
}

/// Whether `module` has its own form of a function the shared bodies answer.
/// The comparisons of Wine 11's ntdll return the difference of the characters,
/// where those of the CRT return its sign.
fn answers_differently(module: &str, name: &str) -> bool {
    module == "ntdll.dll" && matches!(name, "strncmp" | "wcscmp")
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-3
    #[test]
    fn host64_initializes_pure_64bit_services_without_win32_machine() {
        let wake = WakeEvent::new().unwrap();
        let audio = adv_device::AudioControl::new(false);
        let config = Config {
            dist: Path::new(""),
            prefix: Path::new(""),
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: None,
            width: 640,
            height: 480,
            jit: false,
            debug: "",
            stdout: None,
        };
        let mut host = new_host64(
            &config,
            adv_machine::Clock::virtual_time(),
            &wake,
            &audio,
            42,
        )
        .expect("pure 64-bit Host64 should initialize without a 32-bit Machine<Cpu>");
        assert_eq!(host.services.pid, 42);
        assert!(host.ext.try_get::<SurfaceStore>().is_some());
        assert!(host.ext.try_get::<adv_dx::ddraw::front::State>().is_some());
        assert!(host.ext.try_get::<adv_dx::dsound::Sound>().is_some());
        assert!(
            host.ext
                .try_get::<super::super::super::fonts::Fonts>()
                .is_some()
        );
        #[cfg(feature = "gpu")]
        {
            assert!(host.ext.try_get::<adv_dx::dxgi::swap::Services>().is_some());
            assert!(host.ext.try_get::<adv_dx::interop::MemoryDc>().is_some());
            assert!(!adv_dx::dxgi::has_swap_chain(&host.ext, 0));
        }
        // Win32-only process heap and i386 font frontend must not be installed.
        assert!(host.ext.try_get::<adv_os::Heaps>().is_none());
        assert!(host.ext.try_get::<adv_nt::native::FontFrontend>().is_none());

        let first = host.thunks.publish("dsound.dll", "DirectSoundCreate8");
        assert_eq!(first, 1);
        assert_eq!(
            host.thunks.publish("dsound.dll", "DirectSoundCreate8"),
            first
        );
        assert_eq!(host.thunks.name(first), "DirectSoundCreate8");
    }
}
