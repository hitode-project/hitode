//! One prefix server per execution owner; guest machines last only one session.
use super::*;

/// The Wine environment of an execution owner. A host runs sessions sequentially
/// against one prefix, without restarting Wine's global server. The
/// installation can gain, change or lose its 64-bit half between sessions.
#[derive(Default)]
pub struct Host {
    binding: Option<Binding>,
    pub(super) fonts: fonts::Catalog,
}

struct Binding {
    prefix: PathBuf,
    /// Installation whose links are currently provisioned in `drive`.
    /// `None` while prefix preparation is in progress or after a partial
    /// failure, forcing repair on the next session even if `dist` reverts.
    dist: Option<Installation>,
    drive: PathBuf,
    driver: Rc<RefCell<Driver>>,
    booted: bool,
    /// Whether the registry has the 64-bit keys of `dist`.
    seeded: bool,
}

/// The files behind an installation's path. A player can install, replace or
/// remove the 64-bit half between two sessions without changing the path.
#[derive(Debug, PartialEq, Eq)]
struct Installation {
    path: PathBuf,
    halves: [Option<(u64, u64, i64, i64)>; 2],
}

impl Installation {
    fn of(dist: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            path: dist.to_owned(),
            halves: [MODULES, MODULES64].map(|modules| {
                let meta = dist.join(modules).join("ntdll.dll").metadata().ok()?;
                Some((meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec()))
            }),
        }
    }
}

impl Host {
    pub(super) fn prefix(
        &mut self,
        config: &Config<'_>,
    ) -> Result<(PathBuf, PathBuf, Option<PrefixLock>), String> {
        let drive = config
            .drive
            .map_or_else(|| config.prefix.join("drive_c"), Path::to_owned);
        let dist = Installation::of(config.dist);
        if self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.drive == drive && binding.dist.as_ref() == Some(&dist))
        {
            Ok((config.prefix.to_owned(), drive, None))
        } else {
            let owns_server = self.binding.is_some();
            if let Some(binding) = &mut self.binding {
                // Invalidate prepared state before mutating prefix links so a
                // mid-prepare failure forces repair even if dist reverts.
                binding.dist = None;
                binding.seeded = false;
                adv_nt::identity::forget_tables();
                adv_wineserver::names_changed();
            }
            let (prefix, prepared, lock) = prefix(config, owns_server)?;
            if let Some(binding) = &mut self.binding {
                binding.drive = drive;
                binding.dist = Some(dist);
            }
            Ok((prefix, prepared, Some(lock)))
        }
    }

    pub(super) fn booted(&self) -> bool {
        self.binding.as_ref().is_some_and(|binding| binding.booted)
    }

    pub(super) fn finish_boot(&mut self) {
        self.binding.as_mut().unwrap().booted = true;
    }

    /// Give the running registry the 64-bit keys of an installation that it
    /// did not start with (WINE-SES-3).
    fn seed(
        &mut self,
        config: &Config<'_>,
        socket: &Path,
        shared: &Shared,
        time: Time,
    ) -> Result<(), String> {
        let binding = self.binding.as_mut().unwrap();
        if !binding.seeded && dist_arch(config.dist) == PrefixArch::Win64 {
            registry::seed_native(
                &config.dist.join(TEMPLATE),
                socket,
                &mut shared.clone(),
                time,
            )
            .map_err(|e| format!("64-bit registry: {e}"))?;
        }
        binding.seeded = true;
        Ok(())
    }

    pub fn start(
        &mut self,
        config: &Config<'_>,
        wake: WakeEvent,
        options: &SessionOptions,
        prepare: impl FnOnce(&mut Machine<Cpu>) -> Result<(), String>,
    ) -> Result<Session, String> {
        Session::start_on(self, config, wake, options, prepare)
    }

    /// Start a native AMD64 process on a unified installation. The prepare
    /// hook can load ELF64 dependencies and bind the mapped entry's imports.
    pub fn start_amd64(
        &mut self,
        config: &Config<'_>,
        prepare: impl FnOnce(&mut Machine64, &mut Elf64Session) -> Result<(), String>,
    ) -> Result<Session64, String> {
        self.start_amd64_with_options(config, SessionOptions::default(), prepare)
    }

    /// Start a native AMD64 process with the host's graphics, wake and settings.
    pub fn start_amd64_with_options<'a>(
        &mut self,
        config: &Config<'_>,
        options: impl Into<Win64Options<'a>>,
        prepare: impl FnOnce(&mut Machine64, &mut Elf64Session) -> Result<(), String>,
    ) -> Result<Session64, String> {
        let native_options = options.into();
        let options = native_options.session;

        self.check(config)?;
        if dist_arch(config.dist) != PrefixArch::Win64 {
            return Err("AMD64 requires both x86_64-windows and i386-windows Wine modules".into());
        }
        let exe = match options.program.as_ref().map(|program| &program.image) {
            Some(Image::Host(path)) => Some(path.as_path()),
            Some(Image::Guest(_)) => None,
            None => Some(config.exe.ok_or("missing AMD64 executable")?),
        };
        // One of Wine's own programs may not have its contents yet.
        let host_bytes = exe
            .map(|exe| {
                let mut bytes = Vec::new();
                adv_nt::file::bundled::open(exe)
                    .and_then(|mut file| std::io::Read::read_to_end(&mut file, &mut bytes))
                    .map(|_| bytes)
                    .map_err(|e| format!("{}: {e}", exe.display()))
            })
            .transpose()?;
        let (prefix, drive, lock) = self.prefix(config)?;
        if prefix_arch(&prefix)? != PrefixArch::Win64 {
            return Err("AMD64 requires a #arch=win64 prefix".into());
        }
        let (mut lease, socket, mut clock) = self.boot_server(config, &prefix, &drive, lock)?;
        let prepared = files::prepare(config, &options, &prefix)?;
        let bytes = match host_bytes {
            Some(bytes) => bytes,
            // A guest path names a program on a disc or in the prefix.
            None => files::read_image(&prepared.mounts, &prefix, &prepared.image)?,
        };
        lease.0.driver.borrow_mut().mounts = prepared.mounts.clone();
        clock.wall_offset_us = i64::from(options.profile.date_offset_days) * 86_400_000_000;
        let (connection, first) = Connection::connect(&socket, &mut lease.0, Time::now(&mut clock))
            .map_err(|e| e.to_string())?;
        lease.0.id.set(first.unix_pid);
        let wake = native_options
            .wake
            .map_or_else(WakeEvent::new, Ok)
            .map_err(|e| e.to_string())?;
        let mut host = new_host64(
            config,
            clock.clone(),
            &wake,
            &adv_device::AudioControl::new(true),
            first.pid,
        )?;
        let fonts = self.fonts.prepare(config, &prefix, &drive, &options)?;
        host.ext.insert(prepared.mounts);
        host.ext.insert(Rc::new(
            RefCell::new(adv_nt::unix::WineLogCounts::default()),
        ));
        let program = options.program.as_ref();
        let output = program.and_then(|p| p.output);
        let startup = Startup {
            image: &prepared.image,
            command_line: &prepared.command_line,
            directory: &prepared.start,
            environment: ENVIRONMENT,
            locale: config.locale,
            profile: &options.profile,
            debug: config.debug,
            stdin: program.and_then(|p| p.input),
            stdout: output.or(config.stdout),
            stderr: output,
            graphics_driver: super::super::GRAPHICS_DRIVER,
            fonts: config.fonts,
        };
        let notify = wake.clone();
        lease
            .0
            .driver
            .borrow_mut()
            .server
            .set_waker(Box::new(move || notify.signal()));
        let workers = fronts64::Workers::start(&mut host, &wake, true)?;
        if let Some(configure) = native_options.configure {
            configure(&mut host)?;
        }
        #[cfg(feature = "gpu")]
        let has_gpu = native_options.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        let has_gpu = false;
        #[cfg(feature = "gpu")]
        if let Some(gpu) = native_options.gpu {
            if host.ext.try_get::<adv_device::frame::Waker>().is_none() {
                host.ext.insert(gpu.waker());
            }
            attach_gpu64(&mut host.ext, workers.cpu.clone(), gpu, wake.clone())?;
        }
        let journal: adv_nt::journal::SharedJournal = Rc::default();
        host.ext.insert(journal.clone());
        let mut context = SaveTrackingContext::new(
            prepared.game_dir,
            drive.clone(),
            options.install_dir.clone(),
            prepared.replaced_files,
        );
        context.arch = PrefixArch::Win64;
        let saves = Some(fronts64::Saves {
            journal,
            context,
            checkpoint: RefCell::default(),
            cloned: Cell::default(),
        });
        host.ext.insert(process::Children::unified());
        host.ext.insert(lease.0.clone());
        let milestones = std::sync::Arc::new(adv_device::Milestones::default());
        host.ext.insert(milestones.clone());
        host.ext.get_mut::<SurfaceStore>().milestones = Some(milestones);
        let settings = Settings {
            time_skip: native_options.time_skip.clone(),
            held_input: native_options.held_input.clone(),
            exe: prepared.host_image,
            dist: config.dist.to_owned(),
            prefix: prefix.clone(),
            drive: drive.clone(),
            locale: config.locale,
            profile: options.profile.clone(),
            fonts: config.fonts.to_owned(),
            debug: config.debug.to_owned(),
            width: config.width,
            height: config.height,
            jit: config.jit,
            ntdll: std::fs::read(config.dist.join(NTDLL)).map_err(|e| e.to_string())?,
            apisets: std::fs::read(config.dist.join(MODULES).join("apisetschema.dll"))
                .map_err(|e| e.to_string())?,
            hotpatch: Default::default(),
        };
        if let Some(observe) = native_options.program_observer {
            observe(&bytes);
        }
        let mut session = Self::native_process(
            config,
            &drive,
            &prefix,
            &bytes,
            &startup,
            (connection, first),
            host,
            workers,
            wake,
            native_options.graphics || has_gpu,
            native_options.frames,
            native_options.image_observer,
            prepare,
        )?;
        session.time_skip = native_options.time_skip;
        session.held_input = native_options.held_input;
        session.root = Some(Box::new(NativeRoot {
            settings,
            fonts,
            system: locale::SystemState::new(config.locale, &options.profile),
            _lease: lease,
        }));
        let root = session.root.as_mut().unwrap();
        {
            let mut env = nt(&mut session.host, 0);
            root.fonts.install_caller(&mut env, false)?;
            root.fonts.apply_caller(&mut env)?;
            root.system.apply_caller(&mut env)?;
            root.system.apply_process_caller(&mut env, startup.image)?;
        }
        session.saves = saves;
        Ok(session)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn native_process(
        config: &Config<'_>,
        drive: &Path,
        prefix: &Path,
        bytes: &[u8],
        startup: &Startup<'_>,
        (connection, first): (Connection, adv_nt::server::FirstThread),
        mut host: Host64,
        workers: fronts64::Workers,
        wake: WakeEvent,
        graphics: bool,
        frames: Option<(crate::FrameProducer, WakeEvent)>,
        image_observer: Option<ImageObserver64>,
        prepare: impl FnOnce(&mut Machine64, &mut Elf64Session) -> Result<(), String>,
    ) -> Result<Session64, String> {
        use adv_cpu::GuestVa;
        use adv_nt::image64::Images64;
        use adv_pe::{ExportTarget, Pe64Image, dir, file_flags};
        let shared = host.ext.get::<Shared>().clone();
        let mut clock = host.services.clock.clone();
        let image = Pe64Image::parse(bytes).map_err(|e| e.to_string())?;
        if image.is_dll() {
            return Err("expected a PE32+ executable".into());
        }
        let base = GuestVa(image.preferred_image_base());
        let mut machine = Machine64::with_adaptive_aperture(1 << 20)
            .map_err(|e| format!("AMD64 aperture: {e:?}"))?;
        let mut images = Images64::default();
        let view = images
            .map(&mut machine.vm, &image, Placement::Fixed(base))
            .map_err(|e| e.to_string())?;
        if !view.il_only
            && (image.headers().entry_rva == 0
                || !machine
                    .vm
                    .memory
                    .page_permissions(view.entry.0)
                    .is_some_and(|p| p.execute))
        {
            return Err("PE32+ entry is not executable".into());
        }
        let tls = view.tls;
        let path = config.dist.join(MODULES64).join("ntdll.dll");
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let ntdll = Pe64Image::parse(&bytes).map_err(|e| format!("AMD64 ntdll: {e}"))?;
        if !ntdll.is_dll() {
            return Err("expected an AMD64 ntdll DLL".into());
        }
        // Claim the fixed page before a relocated DLL can span it at the top of a 2 GiB view.
        let shared_data =
            adv_nt::kuser::SharedData64::map(&mut machine.vm, config.locale, Time::now(&mut clock))
                .map_err(|e| format!("KUSER_SHARED_DATA: {e:?}"))?;
        let preferred = GuestVa(ntdll.preferred_image_base());
        let headers = ntdll.headers();
        let placement = if !headers.dirs[dir::BASERELOC].is_present()
            || headers.characteristics & file_flags::RELOCS_STRIPPED != 0
        {
            Placement::Fixed(preferred)
        } else if machine
            .vm
            .memory
            .aperture()
            .unwrap()
            .offset(preferred, ntdll.mapped_size() as usize)
            .is_some()
        {
            Placement::Hint(preferred)
        } else {
            Placement::ApertureTopDown
        };
        let native = images
            .map(&mut machine.vm, &ntdll, placement)
            .map_err(|e| format!("AMD64 ntdll: {e}"))?;
        let native_base = native.base;
        let mut fronts = fronts64::Fronts {
            identities: config.dist.join("share/hitode/identity/x86_64-windows"),
            modules: config
                .dist
                .join(MODULES64)
                .canonicalize()
                .map_err(|e| e.to_string())?,
            ..Default::default()
        };
        for export in ntdll.exports().map_err(|e| e.to_string())? {
            if let (Some(name), ExportTarget::Rva(rva)) = (export.name, export.target) {
                fronts
                    .ntdll
                    .insert(name, GuestVa(native.base.0 + u64::from(rva)));
            }
        }
        let dispatcher = *fronts
            .ntdll
            .get("KiUserExceptionDispatcher")
            .ok_or("AMD64 ntdll has no KiUserExceptionDispatcher")?;
        if !machine
            .vm
            .memory
            .page_permissions(dispatcher.0)
            .is_some_and(|p| p.execute)
        {
            return Err("KiUserExceptionDispatcher is not executable".into());
        }
        images.name(base, startup.image.rsplit(['\\', '/']).next().unwrap());
        images.name(native_base, "ntdll.dll");
        let mut process = Process64::new_in_session(
            &mut machine.vm,
            images,
            base,
            first.pid,
            false,
            first.session_id,
        )
        .map_err(|e| format!("PEB64: {e:#x}"))?;
        let mut elf = Elf64Session::default();
        let exit = machine
            .vm
            .install_thunks(&[0, 1, 2, 3, 4, 5])
            .map_err(|e| format!("AMD64 exit: {e:?}"))?;
        fronts.unix = GuestVa(exit.0 + 2);
        fronts.returned = GuestVa(exit.0 + 4);
        fronts.register = GuestVa(exit.0 + 6);
        fronts.callback = GuestVa(exit.0 + 8);
        fronts.once = GuestVa(exit.0 + 10);
        elf.define(b"KeAddSystemServiceTable", fronts.register);
        elf.define(b"KeUserModeCallback", fronts.callback);
        prepare(&mut machine, &mut elf)?;
        let mut handle = GuestVa(u64::from(adv_nt::dispatch::NTDLL_UNIXLIB));
        for (module, table) in elf.unix_tables() {
            let name = module.rsplit('/').next().unwrap();
            process.name_unix_table(name, table);
            if name.eq_ignore_ascii_case("ntdll.so") {
                handle = table;
            }
        }
        process.register_unix_table(native_base, handle);
        if let Some(slot) = fronts.ntdll.get("__wine_unixlib_handle") {
            machine
                .vm
                .memory
                .write(slot.0, &handle.0.to_le_bytes())
                .map_err(|e| format!("Unix library handle: {e:?}"))?;
        }
        if let Some(slot) = fronts.ntdll.get("__wine_unix_call_dispatcher") {
            machine
                .vm
                .memory
                .write(slot.0, &fronts.unix.0.to_le_bytes())
                .map_err(|e| format!("Unix dispatcher: {e:?}"))?;
        }
        let loader = fronts
            .ntdll
            .get("LdrInitializeThunk")
            .zip(fronts.ntdll.get("RtlUserThreadStart"));
        let callbacks = if let Some((&loader, &start)) = loader {
            let schema = config.dist.join(MODULES64).join("apisetschema.dll");
            let bytes = std::fs::read(&schema).map_err(|e| format!("{}: {e}", schema.display()))?;
            process.install_loader(&mut machine.vm, loader, start, &bytes)?;
            let vm = &mut machine.vm;
            let code = [0x0f, 0x05, 0xc3, 0x90]; // syscall; ret
            fronts.syscall = vm
                .allocate(Placement::ApertureTopDown, 4096)
                .map_err(|e| format!("syscall dispatcher: {e:?}"))?;
            vm.memory
                .write(fronts.syscall.0, &code)
                .and_then(|_| vm.protect(fronts.syscall, 4096, adv_machine::amd64::RX))
                .map_err(|e| format!("syscall dispatcher: {e:?}"))?;
            if let Some(slot) = fronts.ntdll.get("__wine_syscall_dispatcher") {
                vm.memory
                    .write(slot.0, &fronts.syscall.0.to_le_bytes())
                    .map_err(|e| format!("syscall dispatcher: {e:?}"))?;
            }
            Vec::new()
        } else {
            // Standalone images without Wine's loader use the session's import and TLS setup.
            fronts.imports = image.imports().map_err(|e| e.to_string())?;
            tls.map(|tls| image.tls_callbacks_at(&tls, base.0))
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or_default()
        };
        let thread = process
            .start_thread(&mut machine, first.tid, exit)
            .map_err(|e| format!("TEB64: {e:?}"))?;
        let tls = elf
            .init_thread(&mut machine)
            .map_err(|e| format!("ELF64 TLS: {e:?}"))?;
        host.ext.insert(super::super::dc64::Dcs::new(process.peb.0));
        adv_drv::codec::vorbisfile::prepare(
            &mut host.ext,
            &prefix.join("dosdevices"),
            startup.image,
            true,
        );
        let provider = *host.ext.get::<adv_drv::Provider>();
        let drivers =
            adv_drv::win64::install(&mut machine, &mut host.services, &mut host.ext, provider)?;
        process.name_unix_table(drivers.audio.name(), drivers.audio_table);
        for (name, table) in drivers.media_tables {
            process.name_unix_table(name, table);
        }
        process.name_unix_table(super::super::bcrypt::MODULE, fronts64::BCRYPT_UNIXLIB);
        let system = drive.join("windows/system32");
        let winmm = super::super::winmm::win64::install(
            &mut machine.vm,
            &mut host.ext,
            &fronts.modules,
            &system,
        )?;
        let xaudio2 = super::super::xaudio2::install64(
            &mut machine.vm,
            &mut host.services,
            &mut host.ext,
            &fronts.modules,
            &system,
        )?;
        let images = [drivers.user, drivers.audio, winmm].into_iter();
        let images = images.chain(xaudio2);
        #[cfg(feature = "gpu")]
        let images = images.chain(if graphics || frames.is_some() {
            host.ext.insert(adv_dx::vulkan::Windows {
                client: |ext, hwnd| {
                    let [left, top, right, bottom] = adv_drv::user::window(ext, hwnd)?.client;
                    Some([(right - left).max(0) as u32, (bottom - top).max(0) as u32])
                },
                front_frame: adv_drv::user::input::front_frame,
            });
            Some(fronts.vulkan.install(&mut machine.vm)?)
        } else {
            None
        });
        for image in images {
            // The i386 builtin installer targets syswow64 on this drive.
            let path = system.join(image.name());
            let mut bytes = image.bytes().to_vec();
            let signature = b"Wine builtin DLL\0";
            bytes[0x40..0x40 + signature.len()].copy_from_slice(signature);
            if path.is_symlink() || !std::fs::read(&path).is_ok_and(|existing| existing == bytes) {
                match std::fs::remove_file(&path) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.to_string()),
                }
                std::fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                adv_wineserver::names_changed();
            }
            process.bind_builtin(path.canonicalize().map_err(|e| e.to_string())?, bytes);
        }
        use adv_nt::dispatch::amd64::win32k;
        host.ext.insert(win32k::Display {
            size: (config.width, config.height),
            foreground: adv_drv::user::input::presented_window,
            window: |ext, hwnd| {
                adv_drv::user::window(ext, hwnd).map(|window| win32k::Window {
                    client: window.client,
                    outer: window.outer,
                    origin: window.origin,
                })
            },
        });
        host.ext.insert(adv_nt::file::Files {
            dosdevices: prefix.join("dosdevices"),
        });
        host.ext.insert(adv_nt::server::Link::new(
            connection,
            Box::new(shared.clone()),
            Time::now(&mut clock),
            0,
            first.tid,
            &mut host.services,
        ));
        adv_nt::nls::set_locales(
            &mut host.ext,
            config.locale,
            startup.profile.region.unwrap_or(config.locale),
        );
        process
            .install_parameters(
                &mut machine.vm,
                &mut nt(&mut host, 0),
                startup,
                first.info_size,
            )
            .map_err(|e| format!("process parameters: {e:?}"))?;
        if loader.is_some() {
            process
                .register_image(&mut nt(&mut host, 0), startup.image, &image)
                .map_err(|e| format!("main image view: {e:?}"))?;
        }
        let mut done = adv_nt::protocol::InitProcessDoneRequest {
            teb: thread.teb.0,
            peb: process.peb.0,
            ..Default::default()
        };
        let (reply, _) = adv_nt::server::request(&mut nt(&mut host, 0), &mut done, &[], &mut [])
            .map_err(|e| format!("init_process_done: {e:?}"))?;
        if reply.header.error != 0 {
            return Err(format!("init_process_done: {:#x}", reply.header.error));
        }
        super::super::xaudio2::register_class(&mut nt(&mut host, 0), "")?;
        let mut main = ThreadSlot64::main();
        if reply.suspend != 0 {
            main.suspend_start(&mut host)?;
        }
        host.services.proves_polls = true;
        machine.set_host_interrupt_flag(wake.interrupt_flag());
        let mut session = Session64 {
            fronts,
            workers,
            saves: None,
            threads: vec![main],
            current: 0,
            live: Rc::new(Cell::new(1)),
            wake,
            machine,
            process,
            thread,
            elf,
            tls,
            shared_data,
            wall_anchor: None,
            exit,
            dispatcher,
            finished: None,
            failed: None,
            callbacks: callbacks.clone(),
            reschedule: false,
            interruptible: false,
            pause_at: None,
            host,
            shared,
            root: None,
            mixed: None,
            family_slice: false,
            suspended: false,
            time_skip: None,
            held_input: None,
            idle_until: None,
            round: Default::default(),
            image_observer,
            text: Default::default(),
            audio_pump_us: None,
            audio_wake_gen: 0,
            non_audio_pump_us: None,
            non_audio_wake_gen: 0,
            processes_spawned: 1,
        };
        if graphics || frames.is_some() {
            session.install_win64_fronts(frames)?;
        } else {
            session.install_imports(false)?;
        }
        if session.fronts.syscall.0 != 0 {
            session.bind_image(
                native_base,
                &session.fronts.modules.join("ntdll.dll"),
                &bytes,
            )?;
        }
        session.image_loaded(native_base.0, bytes);
        let deadline = session.deadline();
        for callback in callbacks {
            let entry = session.machine.state.clone();
            session.machine.state.rip = callback;
            session.machine.state.regs[1] = base.0;
            session.machine.state.regs[2] = 1; // DLL_PROCESS_ATTACH
            session.machine.state.regs[8] = 0;
            match session.run_frame(deadline)? {
                FrameExit64::Returned => session.machine.state = entry,
                FrameExit64::Terminated(_) => break,
                FrameExit64::Paused => {
                    return Err("PE32+ TLS callback exceeded its time budget".into());
                }
            }
        }
        session.interruptible = true;
        Ok(session)
    }

    /// Imports a `.reg` file into this host's Wine prefix (WINE-SES-11).
    pub fn import_registry(
        &mut self,
        config: &Config<'_>,
        file: &Path,
    ) -> Result<registry::RegistryReport, String> {
        registry::import_reg(self, config, file)
    }

    /// Snapshots portable vendor registry subtrees for save archiving or set switching.
    pub fn export_registry_trees(
        &mut self,
        config: &Config<'_>,
        logical_keys: &[String],
    ) -> Result<BTreeMap<String, registry::RegistryTree>, String> {
        registry::export_trees(self, config, logical_keys)
    }

    /// Clears and writes managed save registry subtrees on the host prefix.
    pub fn restore_registry_trees(
        &mut self,
        config: &Config<'_>,
        managed_roots: &[String],
        trees: &BTreeMap<String, registry::RegistryTree>,
    ) -> Result<usize, String> {
        registry::restore_trees(self, config, managed_roots, trees)
    }

    /// The registry a script is about to change, when `options` start one.
    pub fn watch_registry(
        &mut self,
        config: &Config<'_>,
        options: &SessionOptions,
    ) -> Result<Option<registry::RegistryWatch>, String> {
        let script = match options.program.as_ref().map(|program| &program.image) {
            Some(Image::Host(path)) => registry::is_script(path),
            Some(Image::Guest(path)) => registry::is_script(Path::new(path)),
            None => false,
        };
        if script {
            registry::watch(self, config).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Count script writes and mirror WOW6432Node only on win32 prefixes (WINE-SES-11).
    pub fn settle_registry(
        &mut self,
        config: &Config<'_>,
        watch: &registry::RegistryWatch,
    ) -> Result<registry::RegistryReport, String> {
        registry::settle(self, config, watch)
    }

    /// Settles a completed session's write journal into portable save
    /// locations, verifying live registry keys against this host's server
    /// (WINE-SES-16).
    pub fn settle_saves(
        &mut self,
        config: &Config<'_>,
        pending: &saves::PendingSaves,
    ) -> Result<saves::SaveObservation, String> {
        saves::settle_on_host(self, config, pending)
    }

    /// The programs setups registered on this host's prefix, where they lie
    /// on the host (WINE-SES-14).
    pub fn installed(
        &mut self,
        config: &Config<'_>,
        options: &SessionOptions,
    ) -> Result<Vec<super::Installed>, String> {
        super::installed::installed(self, config, options)
    }

    /// As Wine's `run_wineboot`, but restarting: the template stands for
    /// what `--init` installs, and no services run. Once per host. The boot
    /// shares the caller's modules and audio, so it holds no second copy.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn boot(
        &mut self,
        config: &Config<'_>,
        prefix: &Path,
        drive: &Path,
        socket: &Path,
        clock: &mut adv_machine::Clock,
        wake: &WakeEvent,
        shared: &Shared,
        mounts: &adv_nt::file::volume::Mounts,
        (ntdll, apisets): (&[u8], &[u8]),
        audio: &adv_device::AudioControl,
    ) -> Result<(), String> {
        if self.booted() {
            return self.seed(config, socket, shared, Time::now(clock));
        }
        let process_config = Config {
            fonts: "",
            ..*config
        };
        let (connection, registered) =
            Connection::connect(socket, &mut shared.clone(), Time::now(clock))
                .map_err(|e| format!("wineboot: {e}"))?;
        let mut boot = new_machine(
            &process_config,
            drive,
            clock.clone(),
            wake,
            audio,
            registered.pid,
        )?;
        boot.cpu.executor_mut().use_tier1_only();
        boot.ext.insert(mounts.clone());
        let command_line = format!("\"{WINEBOOT}\" --restart");
        let startup = Startup {
            image: WINEBOOT,
            command_line: &command_line,
            directory: r"C:\windows\system32\",
            environment: ENVIRONMENT,
            locale: config.locale,
            profile: &Default::default(),
            debug: config.debug,
            stdin: None,
            stdout: None,
            stderr: None,
            graphics_driver: super::super::GRAPHICS_DRIVER,
            fonts: "",
        };
        let started = process::start_connected(
            &mut boot,
            ntdll,
            apisets,
            &startup,
            prefix,
            Box::new(shared.clone()),
            (connection, registered),
        )
        .map_err(|e| format!("wineboot: {e}"))?;
        boot.ext.insert(shared.clone());
        adv_nt::identity::note_ntdll(&mut boot, &config.dist.join(NTDLL), ntdll);
        // The server's signals and memory access name the process they mean.
        shared.id.set(started.thread.unix_pid);
        let stop = run(
            &mut boot,
            wake,
            Instant::now() + BOOT,
            |_| Ok(false),
            None,
            None,
        );
        shared.id.set(0);
        match stop {
            Stop::Exited(0) => {}
            stop => return Err(format!("wineboot: {stop:?}")),
        }
        drop(boot);
        self.finish_boot();
        self.seed(config, socket, shared, Time::now(clock))
    }

    /// Runs `work` against the booted prefix server while no session runs:
    /// its socket, the connection owner and the time of the call.
    pub(super) fn serve<R>(
        &mut self,
        config: &Config<'_>,
        work: impl FnOnce(&Path, &mut Shared, Time) -> Result<R, String>,
    ) -> Result<R, String> {
        self.check(config)?;
        let (prefix, drive, lock) = self.prefix(config)?;
        let (mut lease, socket, mut clock) = self.boot_server(config, &prefix, &drive, lock)?;
        work(&socket, &mut lease.0, Time::now(&mut clock))
    }

    fn boot_server(
        &mut self,
        config: &Config<'_>,
        prefix: &Path,
        drive: &Path,
        lock: Option<PrefixLock>,
    ) -> Result<(Lease, PathBuf, adv_machine::Clock), String> {
        let wake = WakeEvent::new().map_err(|e| e.to_string())?;
        let mut clock = adv_machine::Clock::real();
        let mounts = adv_nt::file::volume::Mounts::default();
        let shared = self.connect(config, &mut clock, &wake, mounts.clone(), lock)?;
        let lease = Lease(shared);
        let socket = lease
            .0
            .driver
            .borrow()
            .server
            .socket_dir()
            .ok_or("the server has no socket")?;
        if !self.booted() {
            let module = |name: &str| {
                let path = config.dist.join(MODULES).join(name);
                std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))
            };
            let (ntdll, apisets) = (module("ntdll.dll")?, module("apisetschema.dll")?);
            let audio = adv_device::AudioControl::new(true);
            self.boot(
                config,
                prefix,
                drive,
                &socket,
                &mut clock,
                &wake,
                &lease.0,
                &mounts,
                (&ntdll, &apisets),
                &audio,
            )?;
        } else {
            self.seed(config, &socket, &lease.0, Time::now(&mut clock))?;
        }
        Ok((lease, socket, clock))
    }

    pub(super) fn check(&self, config: &Config<'_>) -> Result<(), String> {
        if let Some(binding) = &self.binding {
            // The server serves one prefix for the life of its process. The
            // installation can change, which it only reads when it starts.
            if binding.prefix != config.prefix {
                return Err("this process already runs another Wine prefix".into());
            }
            if Rc::strong_count(&binding.driver) != 1 {
                return Err("a Wine session is already running".into());
            }
        }
        Ok(())
    }

    pub(super) fn connect(
        &mut self,
        config: &Config<'_>,
        clock: &mut adv_machine::Clock,
        wake: &WakeEvent,
        mounts: adv_nt::file::volume::Mounts,
        _lock: Option<PrefixLock>,
    ) -> Result<Shared, String> {
        if self.binding.is_none() {
            let time = GuestClock(Cell::new(Time::now(clock)));
            // Name the bundled half, which a later session cannot remove.
            let nls = dist_part(config.dist, NLS);
            let install = nls.ancestors().nth(3).unwrap_or(config.dist);
            let mut server = Server::start_with_arch(
                &adv_wineserver::Config {
                    prefix: config.prefix.to_owned(),
                    server_dir: config.prefix.join("server"),
                    install: install.to_owned(),
                    debug: 0,
                },
                &time,
                prefix_arch(config.prefix)?,
            )
            .map_err(|e| e.to_string())?;
            server.keep_alive();
            let input = server.input_generation();
            self.binding = Some(Binding {
                prefix: config.prefix.to_owned(),
                dist: Some(Installation::of(config.dist)),
                drive: config
                    .drive
                    .map_or_else(|| config.prefix.join("drive_c"), Path::to_owned),
                booted: false,
                seeded: false,
                driver: Rc::new(RefCell::new(Driver {
                    server,
                    clock: time,
                    parked: BTreeMap::new(),
                    peers: Default::default(),
                    signals: Vec::new(),
                    generation: 0,
                    deadline: None,
                    guest_deadline: None,
                    input,
                    mounts: Default::default(),
                    #[cfg(test)]
                    resumes: 0,
                })),
            });
        }
        let driver = self.binding.as_ref().unwrap().driver.clone();
        {
            let mut driver = driver.borrow_mut();
            // A new game's clock starts beyond the last server observation.
            clock.epoch_us = driver.clock.monotonic() / 10 + 1;
            driver.clock.0.set(Time::now(clock));
            driver.mounts = mounts;
            let wake = wake.clone();
            driver.server.set_waker(Box::new(move || wake.signal()));
            let delay = match driver.server.state() {
                State::Waiting(delay) => delay,
                State::Exited(code) => return Err(format!("Wine server exited with {code}")),
            };
            driver.deadline = delay.map(|delay| Instant::now() + delay);
            driver.guest_deadline =
                delay.map(|delay| driver.clock.monotonic() + delay.as_nanos() as u64 / 100);
        }
        Ok(Shared {
            driver,
            id: Rc::new(Cell::new(0)),
        })
    }
}

pub(super) struct Lease(pub Shared);

impl Drop for Lease {
    fn drop(&mut self) {
        // Machines hold Shared too; drop them outside the driver's borrow.
        let parked = std::mem::take(&mut self.0.driver.borrow_mut().parked);
        drop(parked);
        let mut driver = self.0.driver.borrow_mut();
        let Driver { server, clock, .. } = &mut *driver;
        server.flush(clock);
        server.set_waker(Box::new(|| {}));
        driver.signals.clear();
        driver.mounts = Default::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-10
    #[test]
    fn partial_hot_attach_failure_repairs_links_on_fallback() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wine::session::host::tests::partial_hot_attach_failure_child",
                "--ignored",
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "one in-process Wine server per test process"]
    fn partial_hot_attach_failure_child() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("adv-hot-attach-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dist_i386 = root.join("dist-i386");
        let dist_x64 = root.join("dist-x64");
        let prefix_dir = root.join("prefix");

        let make_dist = |dist: &Path, wide: bool, links_tsv: &str| {
            let template = dist.join(TEMPLATE);
            for dir in [MODULES, TEMPLATE, NLS] {
                fs::create_dir_all(dist.join(dir)).unwrap();
            }
            fs::write(dist.join(MODULES).join("ntdll.dll"), b"i386").unwrap();
            fs::copy(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../vendor/wine/nls/l_intl.nls"
                ),
                dist.join(NLS).join("l_intl.nls"),
            )
            .unwrap();
            for hive in HIVES {
                fs::write(
                    template.join(hive),
                    "WINE REGISTRY Version 2\n\n#arch=win64\n",
                )
                .unwrap();
            }
            fs::write(template.join("links.tsv"), links_tsv).unwrap();
            if wide {
                fs::create_dir_all(dist.join(MODULES64)).unwrap();
                fs::write(dist.join(MODULES64).join("ntdll.dll"), b"x64").unwrap();
            }
        };

        make_dist(&dist_i386, false, "");
        // Valid x86_64 modules so `link_modules` mutates `system32`, followed by
        // an invalid `links.tsv` so `link_template` fails mid-prepare.
        make_dist(&dist_x64, true, "malformed-line-without-tab\n");

        let base_cfg = Config {
            dist: &dist_i386,
            prefix: &prefix_dir,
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
        let cfg_i386 = Config {
            dist: &dist_i386,
            ..base_cfg
        };
        let cfg_x64 = Config {
            dist: &dist_x64,
            ..base_cfg
        };

        let mut host = Host::default();
        let (_, drive, lock) = host.prefix(&cfg_i386).unwrap();
        let mut clock = adv_machine::Clock::real();
        let wake = WakeEvent::new().unwrap();
        let shared = host
            .connect(
                &cfg_i386,
                &mut clock,
                &wake,
                adv_nt::file::volume::Mounts::default(),
                lock,
            )
            .unwrap();
        drop(shared);

        // Hot-attach to x64 fails after `link_modules` has already linked system32/ntdll.dll.
        assert!(host.prefix(&cfg_x64).is_err());
        let sys32_ntdll = drive.join("windows/system32/ntdll.dll");
        assert!(sys32_ntdll.is_symlink());

        // Uninstall x64 so the stale link dangles, then revert to the original i386 dist.
        fs::remove_dir_all(&dist_x64).unwrap();
        assert!(!sys32_ntdll.exists());

        // Next session on the original i386 dist must NOT skip repair.
        let (_, _, lock) = host.prefix(&cfg_i386).unwrap();
        assert!(lock.is_some());
        assert!(sys32_ntdll.symlink_metadata().is_err());
        assert_eq!(
            fs::read_link(drive.join("windows/syswow64/ntdll.dll")).unwrap(),
            dist_i386.join(MODULES).join("ntdll.dll")
        );

        drop(lock);
        drop(host);
        fs::remove_dir_all(&root).unwrap();
    }
}
