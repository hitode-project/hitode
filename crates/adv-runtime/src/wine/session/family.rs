//! A single execution owner for Wine processes of either machine type.
use super::*;

struct Factory<'a> {
    settings: &'a Settings,
    fonts: &'a fonts::Fonts,
    system: &'a mut locale::SystemState,
    wake: &'a WakeEvent,
}

fn inherit_ext(parent: &adv_machine::Ext, child: &mut adv_machine::Ext) {
    fn copy<T: Clone + 'static>(parent: &adv_machine::Ext, child: &mut adv_machine::Ext) {
        if let Some(value) = parent.try_get::<T>() {
            child.insert(value.clone());
        }
    }
    copy::<Rc<RefCell<adv_nt::exception::StubGaps>>>(parent, child);
    copy::<Rc<RefCell<adv_nt::unix::WineLogCounts>>>(parent, child);
    copy::<super::wide::Refused>(parent, child);
    copy::<Rc<RefCell<adv_nt::unix::Links>>>(parent, child);
    copy::<adv_nt::journal::SharedJournal>(parent, child);
}

impl Factory<'_> {
    fn spawn(
        &mut self,
        parent: &mut Task<'_>,
        child: process::Child,
    ) -> Result<(i32, Member), String> {
        let (shared_parent, parent_clock, audio, codec_mode, vsync, milestones, children_fork) =
            parent.with_services(|services, ext| {
                (
                    ext.get::<Shared>().clone(),
                    services.clock.clone(),
                    ext.get::<adv_device::AudioControl>().clone(),
                    adv_drv::codec::mode(ext),
                    ext.try_get::<std::sync::Arc<adv_sync::vsync::Vsync>>()
                        .cloned(),
                    ext.get::<std::sync::Arc<adv_device::Milestones>>().clone(),
                    ext.get::<process::Children>().fork(),
                )
            });
        #[cfg(feature = "gpu")]
        let waker =
            parent.with_services(|_, ext| ext.try_get::<adv_device::frame::Waker>().cloned());
        let shared = shared_parent.process();
        let native = child.machine != adv_nt::server::MACHINE_I386;
        let image = child.image;
        let time = parent.with_services(|services, _| Time::now(&mut services.clock));
        let (connection, registered) =
            Connection::from_socket(child.socket, &mut shared.clone(), time)
                .map_err(|e| e.to_string())?;
        let c = self.settings;
        let config = Config {
            dist: &c.dist,
            prefix: &c.prefix,
            drive: None,
            locale: c.locale,
            fonts: &c.fonts,
            exe: Some(Path::new(&image)),
            width: c.width,
            height: c.height,
            jit: c.jit && !native,
            debug: &c.debug,
            stdout: None,
        };
        shared.id.set(registered.unix_pid);
        let startup = Startup {
            image: &image,
            command_line: "",
            directory: "",
            environment: &[],
            locale: c.locale,
            profile: &c.profile,
            debug: &c.debug,
            stdin: None,
            stdout: None,
            stderr: None,
            graphics_driver: super::super::GRAPHICS_DRIVER,
            fonts: &c.fonts,
        };
        if native {
            let mut host = new_host64(&config, parent_clock, self.wake, &audio, registered.pid)?;
            self.fonts.configure_ext(&mut host.ext);
            adv_drv::codec::install(&mut host.ext, codec_mode);
            parent.with_services(|services, _| {
                host.services
                    .set_frame_pacer(services.frame_pacer().cloned());
                host.services.inherit_frame_observer(services);
            });
            if let Some(vsync) = vsync {
                host.ext.insert(vsync);
            }
            host.ext
                .insert(shared_parent.driver.borrow().mounts.clone());
            let workers = fronts64::Workers::start(&mut host, self.wake, false)?;
            #[cfg(feature = "gpu")]
            parent.with_services(|_, ext| -> Result<(), String> {
                adv_dx::d3d9::fork_host_state(ext, &mut host.ext)?;
                adv_dx::d3d11::fork_gpu_ext(ext, &mut host.ext, self.wake.clone())
            })?;
            #[cfg(feature = "gpu")]
            if let Some(waker) = waker {
                host.ext.insert(waker);
            }
            host.ext
                .get_mut::<SurfaceStore>()
                .set_deferred_presentation(true)?;
            host.ext.insert(milestones.clone());
            host.ext.get_mut::<SurfaceStore>().milestones = Some(milestones);
            host.ext.insert(c.hotpatch.clone());
            host.ext.insert(children_fork);
            host.ext.insert(shared.clone());
            let bytes = {
                let mounts = host.ext.get::<adv_nt::file::volume::Mounts>();
                files::read_image(mounts, &c.prefix, &image)?
            };
            let mut session = Box::new(Host::native_process(
                &config,
                &c.drive,
                &c.prefix,
                &bytes,
                &startup,
                (connection, registered),
                host,
                workers,
                self.wake.clone(),
                true,
                None,
                None,
                |_, _| Ok(()),
            )?);
            self.system
                .apply_process_caller(&mut nt(&mut session.host, 0), &image)?;
            parent.with_services(|_, ext| inherit_ext(ext, &mut session.host.ext));
            session.family_slice = true;
            return Ok((shared.id.get(), Member::Native(session)));
        }

        // Only allocate a 32-bit `Machine<Cpu>` when a real i386 child starts.
        let mut machine = new_machine(
            &config,
            &c.drive,
            parent_clock,
            self.wake,
            &audio,
            registered.pid,
        )?;
        self.fonts.configure(&mut machine)?;
        adv_drv::codec::install(&mut machine.ext, codec_mode);
        match parent {
            Task::I386(parent) => {
                machine.inherit_policy(parent);
                if parent.cpu.executor().tier1_only() {
                    machine.cpu.executor_mut().use_tier1_only();
                }
                machine
                    .cpu
                    .set_background_sender(parent.cpu.background_sender()?)?;
            }
            Task::Native(parent) => {
                machine
                    .sys
                    .services
                    .set_frame_pacer(parent.host.services.frame_pacer().cloned());
                machine
                    .sys
                    .services
                    .inherit_frame_observer(&parent.host.services);
                machine
                    .cpu
                    .set_background_sender(parent.workers.cpu.clone())?;
            }
        }
        if let Some(vsync) = vsync {
            machine.ext.insert(vsync);
        }
        machine
            .ext
            .insert(shared_parent.driver.borrow().mounts.clone());
        #[cfg(feature = "gpu")]
        parent.with_services(|_, ext| -> Result<(), String> {
            adv_dx::d3d9::fork_host_state(ext, &mut machine.ext)?;
            adv_dx::d3d11::fork_gpu(ext, &mut machine, self.wake.clone())
        })?;
        // Captures read the foreground machine's frames through the host GPU.
        #[cfg(feature = "gpu")]
        if let Some(waker) = waker {
            machine.ext.insert(waker);
        }
        // Until foreground handoff, a child queues frames for the session's
        // consumer; Snapshot cannot present native GPU frames directly.
        machine
            .ext
            .get_mut::<SurfaceStore>()
            .set_deferred_presentation(true)?;
        machine.ext.insert(milestones.clone());
        machine.ext.get_mut::<SurfaceStore>().milestones = Some(milestones);
        machine.ext.insert(c.hotpatch.clone());
        machine.ext.insert(children_fork);
        machine.ext.insert(shared.clone());
        adv_drv::codec::vorbisfile::prepare(
            &mut machine.ext,
            &c.prefix.join("dosdevices"),
            startup.image,
            false,
        );
        process::start_connected(
            &mut machine,
            &c.ntdll,
            &c.apisets,
            &startup,
            &c.prefix,
            Box::new(shared.clone()),
            (connection, registered),
        )
        .map_err(|e| e.to_string())?;
        self.system.apply_process(&mut machine, startup.image)?;
        adv_nt::identity::note_ntdll(&mut machine, &c.dist.join(NTDLL), &c.ntdll);
        parent.with_services(|_, ext| inherit_ext(ext, &mut machine.ext));
        Ok((shared.id.get(), Member::I386(Box::new(machine))))
    }
}

impl Session {
    /// Keep the live host policy when a native child moves the family
    /// to the mixed scheduler.
    pub fn set_time_skip_source(
        &mut self,
        source: Option<std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>>,
        held: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        self.machine.set_time_skip_source(source.clone());
        self.settings.time_skip = source;
        self.settings.held_input = held;
    }

    pub(super) fn spawn_children(&mut self) -> Result<(), String> {
        let pending = &mut self.machine.ext.get_mut::<process::Children>().pending;
        if pending.is_empty()
            || pending
                .iter()
                .any(|child| child.machine != adv_nt::server::MACHINE_I386)
        {
            return Ok(());
        }
        let children = std::mem::take(pending);
        self.machine.set_time_skip_source(None);
        for machine in self.shared.driver.borrow_mut().parked.values_mut() {
            machine.set_time_skip_source(None);
        }
        let mut factory = Factory {
            settings: &self.settings,
            fonts: &self.fonts,
            system: &mut self.system,
            wake: &self.wake,
        };
        for child in children {
            let (pid, Member::I386(machine)) =
                factory.spawn(&mut Task::I386(&mut self.machine), child)?
            else {
                unreachable!()
            };
            self.processes_spawned += 1;
            self.shared.driver.borrow_mut().parked.insert(pid, *machine);
        }
        Ok(())
    }
}

pub(super) enum Member {
    I386(Box<Machine<Cpu>>),
    Native(Box<Session64>),
}

impl Member {
    fn task(&mut self) -> Task<'_> {
        match self {
            Self::I386(machine) => Task::I386(machine),
            Self::Native(session) => Task::Native(session),
        }
    }

    pub(super) fn with_ext<T>(&self, f: impl FnOnce(&adv_machine::Ext) -> T) -> T {
        match self {
            Self::I386(machine) => f(&machine.ext),
            Self::Native(session) => f(&session.host.ext),
        }
    }

    pub(super) fn with_services<T>(
        &mut self,
        f: impl FnOnce(&mut adv_machine::Services, &mut adv_machine::Ext) -> T,
    ) -> T {
        self.task().with_services(f)
    }

    pub(super) fn capture<T>(
        &mut self,
        take: impl FnOnce(&crate::Snapshot) -> T,
    ) -> Result<T, String> {
        match self {
            Self::I386(machine) => {
                capture(machine)?;
                Ok(take(&machine.ext.get::<SurfaceStore>().presenter))
            }
            Self::Native(session) => session.capture(take),
        }
    }
}

pub(super) enum Transfer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Transfer<'_> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Read(data) => data.len(),
            Self::Write(data) => data.len(),
        }
    }
    pub(super) fn i386(self, cpu: &mut dyn Guest, address: u64) -> u32 {
        let Ok(at) = u32::try_from(address) else {
            return 0xc000_000d;
        };
        let ok = match self {
            Self::Read(data) => cpu.read(at, data).is_ok(),
            Self::Write(data) => {
                cpu.accessible(at, data.len() as u32, adv_cpu::backend::Prot::WRITE)
                    && cpu.write(at, data).is_ok()
            }
        };
        if ok { 0 } else { 0x8000_000d }
    }
}

struct Parked<'a> {
    root: Option<(i32, Task<'a>)>,
    members: &'a mut BTreeMap<i32, Member>,
}

// The server calls Trace synchronously inside a slice. Only the inactive
// machines are lent to it. The running member is already out of the map.
#[derive(Default)]
pub(super) struct Peers(Option<std::ptr::NonNull<Parked<'static>>>);

impl Peers {
    fn during<'a, T>(
        driver: &RefCell<Driver>,
        root: Option<(i32, Task<'a>)>,
        members: &'a mut BTreeMap<i32, Member>,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Reset<'a>(&'a RefCell<Driver>);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().peers.0 = None;
            }
        }
        let mut parked = Parked { root, members };
        driver.borrow_mut().peers.0 = Some(std::ptr::NonNull::from(&mut parked).cast());
        let _reset = Reset(driver);
        run()
    }

    fn parked(&mut self) -> Option<&mut Parked<'_>> {
        let mut ptr = self.0?.cast::<Parked<'_>>();
        // SAFETY: during holds exclusive references to root and members and
        // clears the pointer before either loan ends, including on unwind.
        // Every access borrows this driver's slot exclusively via RefCell.
        Some(unsafe { ptr.as_mut() })
    }

    pub(super) fn transfer(&mut self, pid: i32, address: u64, transfer: Transfer<'_>) -> u32 {
        let Some(parked) = self.parked() else {
            return 0xc000_000b;
        };
        let target = if let Some((id, root)) = &mut parked.root
            && *id == pid
        {
            root.reborrow()
        } else if let Some(member) = parked.members.get_mut(&pid) {
            member.task()
        } else {
            return 0xc000_000b;
        };
        match target {
            Task::I386(m) => transfer.i386(&mut m.cpu, address),
            Task::Native(s) => {
                let mem = &mut s.machine.vm.memory;
                let ok = match transfer {
                    Transfer::Read(data) => mem.read(address, data).is_ok(),
                    Transfer::Write(data) => s.process.write_guest(mem, address, data).is_ok(),
                };
                if ok { 0 } else { 0x8000_000d }
            }
        }
    }

    pub(super) fn process(&mut self, pid: u32) -> Option<Task<'_>> {
        let parked = self.parked()?;
        parked
            .root
            .iter_mut()
            .map(|(_, root)| root.reborrow())
            .chain(parked.members.values_mut().map(Member::task))
            .find(|task| match task {
                Task::I386(m) => m.sys.pid == pid,
                Task::Native(s) => s.process.pid == pid,
            })
    }

    pub(super) fn query(
        &mut self,
        pid: u32,
        address: u64,
    ) -> Option<Result<adv_nt::memory::amd64::BasicInformation64, u32>> {
        Some(match self.process(pid)? {
            Task::I386(m) => adv_nt::memory::basic_information64(&mut service_env(m, 0), address),
            Task::Native(s) => s.process.nt_query_virtual_memory(&s.machine.vm, address),
        })
    }
}

pub(super) enum Task<'a> {
    I386(&'a mut Machine<Cpu>),
    Native(&'a mut Session64),
}

impl Task<'_> {
    fn with_services<T>(
        &mut self,
        f: impl FnOnce(&mut adv_machine::Services, &mut adv_machine::Ext) -> T,
    ) -> T {
        match self {
            Self::I386(machine) => f(&mut machine.sys.services, &mut machine.ext),
            Self::Native(session) => f(&mut session.host.services, &mut session.host.ext),
        }
    }

    fn reborrow(&mut self) -> Task<'_> {
        match self {
            Self::I386(m) => Task::I386(m),
            Self::Native(s) => Task::Native(s),
        }
    }

    fn is_polling(&self) -> bool {
        match self {
            Self::I386(m) => m.has_ready_context(),
            Self::Native(s) => s.blocks_skip(),
        }
    }

    fn step_server(&mut self) -> Result<(), String> {
        match self {
            Self::I386(m) => m.visit_context(None, |env| {
                let _ = adv_nt::server::run(env);
            }),
            Self::Native(s) => {
                let _ = adv_nt::server::run(&mut nt(&mut s.host, s.current as u32));
                Ok(())
            }
        }
    }

    fn deliver(&mut self) -> Result<bool, String> {
        match self {
            Self::I386(m) => {
                let delivered = m.visit_context(None, |env| adv_nt::server::deliver(env))?;
                Ok(deliver_signals(m)? || delivered)
            }
            Self::Native(s) => {
                let mut env = nt(&mut s.host, s.current as u32);
                Ok(adv_nt::server::deliver(&mut env)
                    || adv_nt::server::suspend_pending(&env)
                    || s.shared
                        .driver
                        .borrow()
                        .signals
                        .iter()
                        .any(|s1| s1.0 == s.shared.id.get()))
            }
        }
    }

    fn transfer(&mut self, target: &mut Task<'_>) -> Result<bool, String> {
        let transfer_lines = match self {
            Self::I386(source) => {
                let enabled = super::super::text_records::lines_only(&source.ext);
                if enabled {
                    set_records(source, false);
                }
                enabled
            }
            Self::Native(source) => {
                let enabled = super::super::text_records::lines_only(&source.host.ext);
                if enabled {
                    source.set_text_lines(false);
                }
                enabled
            }
        };
        target.with_services(|_, target_ext| {
            if transfer_lines {
                super::super::text_records::start_lines(target_ext);
            }
            let target = target_ext.get_mut::<SurfaceStore>();
            match self {
                Self::I386(machine) => {
                    let memory = crate::graphics::guest_memory(&mut machine.cpu);
                    machine
                        .ext
                        .get_mut::<SurfaceStore>()
                        .transfer_frame_mailbox_to(target, &memory)?;
                }
                Self::Native(session) => {
                    let memory = adv_drv::sparse_surface_memory(&mut session.machine.vm.memory);
                    session
                        .host
                        .ext
                        .get_mut::<SurfaceStore>()
                        .transfer_frame_mailbox_to(target, &memory)?;
                }
            }
            Ok(transfer_lines)
        })
    }

    fn detach(&mut self) -> Result<(), String> {
        match self {
            Self::I386(m) => {
                m.visit_context(None, |env| adv_nt::server::disconnect_process(env))?;
            }
            Self::Native(s) => {
                if s.finished.is_none() {
                    s.finish_process(0)?;
                }
            }
        }
        self.with_services(|services, ext| {
            ext.get::<process::Children>().exited();
            ext.get::<adv_device::AudioControl>()
                .remove_owner(services.pid);
        });
        Ok(())
    }

    fn slice(&mut self, end: Instant, ui: bool) -> Result<(Stop, Option<Option<u64>>), String> {
        match self {
            Self::I386(machine) => {
                machine.visit_context(None, |env| adv_nt::server::run(env))?;
                deliver_signals(machine)?;
                probes::refresh(machine);
                adv_drv::codec::pump(machine)?;
                let result = if let Some(code) = machine.sys.process_identity.completion.exit_code()
                {
                    SliceResult::Complete(RunResult::Exited(code))
                } else {
                    machine.run_slice(end.saturating_duration_since(Instant::now()))
                };
                let served = serve(machine)?;
                Ok(match result {
                    SliceResult::Complete(RunResult::Exited(code)) => (Stop::Exited(code), None),
                    SliceResult::Complete(RunResult::Failed(error)) => return Err(error.message),
                    SliceResult::Complete(RunResult::Idle { next_deadline }) if !served => {
                        (Stop::Paused, Some(with_notices(machine, next_deadline)))
                    }
                    _ => (Stop::Paused, None),
                })
            }
            Self::Native(session) => {
                session.idle_until = None;
                let prior = session.pause_at;
                session.pause_at = ui.then(|| session.frames_presented() + 1);
                let result = session.run_one(Some(end));
                session.pause_at = prior;
                Ok((result, session.idle_until))
            }
        }
    }
}

fn has_window(ext: &adv_machine::Ext) -> bool {
    project::view(ext)
        .windows
        .iter()
        .any(|window| window.visible)
}

/// The root stays in its public Session or Session64. Other processes are
/// independent machines, all scheduled between returned execution leases.
pub(super) struct Mixed {
    root: i32,
    root_live: bool,
    members: BTreeMap<i32, Member>,
    foreground: Foreground,
    cursor: i32,
    pub(super) total: u32,
    retired_fallbacks: u64,
    done: Option<u32>,
    failure: Option<(u32, String)>,
}

impl Mixed {
    fn new(shared: &Shared, foreground: Foreground, total: u32) -> Self {
        let root = shared.id.get();
        let members = std::mem::take(&mut shared.driver.borrow_mut().parked)
            .into_iter()
            .map(|(pid, machine)| (pid, Member::I386(Box::new(machine))))
            .collect();
        Self {
            root,
            root_live: true,
            members,
            foreground,
            cursor: root,
            total,
            retired_fallbacks: 0,
            done: None,
            failure: None,
        }
    }

    pub(super) fn failed_pid(&self) -> Option<u32> {
        self.failure.as_ref().map(|(pid, _)| *pid)
    }

    pub(super) fn visit_i386(&self, visit: &mut impl FnMut(&Machine<Cpu>)) {
        for member in self.members.values() {
            if let Member::I386(machine) = member {
                visit(machine);
            }
        }
    }

    pub(super) fn visit_ext(&self, visit: &mut impl FnMut(&adv_machine::Ext)) {
        for member in self.members.values() {
            member.with_ext(&mut *visit);
        }
    }

    pub(super) fn front(&self) -> Option<&Member> {
        self.members.get(&self.foreground.id())
    }
    pub(super) fn front_mut(&mut self) -> Option<&mut Member> {
        self.members.get_mut(&self.foreground.id())
    }
    /// The child in front for the text reader. None leaves the root in front.
    pub(super) fn text_guest<'a>(&'a mut self, dist: &'a Path) -> Option<TextGuest<'a>> {
        Some(match self.front_mut()? {
            Member::I386(machine) => TextGuest::I386(TextMachine { machine, dist }),
            Member::Native(session) => TextGuest::Amd64(session),
        })
    }
    pub(super) fn fallbacks(&self) -> u64 {
        self.retired_fallbacks
            + self
                .members
                .values()
                .map(|child| match child {
                    Member::Native(session) => session.machine.interpreter_fallbacks(),
                    Member::I386(_) => 0,
                })
                .sum::<u64>()
    }

    pub(super) fn suspended(&mut self, paused: bool) {
        for member in self.members.values_mut() {
            member.with_services(|services, _| {
                if paused {
                    services.clock.pause()
                } else {
                    services.clock.resume()
                }
            });
        }
    }

    // A moved line reader must reattach before its new process runs.
    fn handoff(&mut self, root: &mut Task<'_>, next: Foreground) -> Result<bool, String> {
        let old = self.foreground.id();
        let new = next.id();
        let reader = if old == new {
            false
        } else if old == self.root {
            root.transfer(&mut self.members.get_mut(&new).unwrap().task())?
        } else {
            let mut source = self.members.remove(&old).unwrap();
            let result = if new == self.root {
                source.task().transfer(root)
            } else {
                source
                    .task()
                    .transfer(&mut self.members.get_mut(&new).unwrap().task())
            };
            self.members.insert(old, source);
            result?
        };
        self.foreground = next;
        Ok(reader)
    }

    fn spawn(&mut self, parent: &mut Task<'_>, factory: &mut Factory<'_>) -> Result<(), String> {
        let children = parent.with_services(|_, ext| {
            std::mem::take(&mut ext.get_mut::<process::Children>().pending)
        });
        for child in children {
            let (pid, member) = factory.spawn(parent, child)?;
            self.members.insert(pid, member);
            self.total += 1;
        }
        Ok(())
    }

    fn run_slice(
        &mut self,
        run: &mut Task<'_>,
        parked_root: Option<(i32, Task<'_>)>,
        factory: &mut Factory<'_>,
        end: Instant,
        ui: bool,
    ) -> Result<(Stop, Option<Option<u64>>), String> {
        let driver = run.with_services(|_, ext| ext.get::<Shared>().driver.clone());
        let (stop, sleep) = Peers::during(&driver, parked_root, &mut self.members, || {
            run.slice(end, ui)
        })?;
        if let Stop::Failed(error) = stop {
            return Err(error);
        }
        self.spawn(run, factory)?;
        if matches!(stop, Stop::Exited(_)) {
            if let Task::I386(m) = run
                && adv_nt::hotpatch::respawned(&m.ext)
                && let Some(exe) = &factory.settings.exe
                && let Err(error) =
                    hotpatch::save(&factory.settings.prefix, exe, &factory.settings.hotpatch)
            {
                log::warn!("hot-patch slack: {error}");
            }
            run.detach()?;
        }
        Ok((stop, sleep))
    }

    fn run(
        &mut self,
        mut root: Task<'_>,
        factory: &mut Factory<'_>,
        until: Option<Instant>,
        ui: bool,
    ) -> Result<Stop, String> {
        if let Some((_, error)) = &self.failure {
            return Err(error.clone());
        }
        if let Some(code) = self.done {
            return Ok(Stop::Exited(code));
        }
        self.spawn(&mut root, factory)?;
        let mut clock = root.with_services(|services, _| services.clock.clone());
        let mut idle: BTreeMap<i32, Option<u64>> = BTreeMap::new();
        let mut polling_peers: BTreeSet<i32> = BTreeSet::new();
        let mut standing = Standing::default();
        let settings = factory.settings;
        loop {
            factory.wake.take_interrupt();
            let now = Instant::now();
            if factory.wake.frontend_pending() || until.is_some_and(|end| now >= end) {
                return Ok(Stop::Paused);
            }
            let ids = self
                .members
                .keys()
                .copied()
                .chain(self.root_live.then_some(self.root));
            // A timed waiter already has its turn in this round. Running it
            // again could keep clearing its peers' indefinite waits.
            let id = ids
                .filter(|id| !idle.contains_key(id))
                .min_by_key(|id| (*id <= self.cursor, *id))
                .unwrap();
            self.cursor = id;
            let total = self.members.len() + usize::from(self.root_live);
            let single_process = total <= 1;
            let other_ready = total > idle.len() + 1;
            let mut child = self.members.remove(&id);
            let (mut run, parked_root) = match &mut child {
                Some(member) => (
                    member.task(),
                    self.root_live.then(|| (self.root, root.reborrow())),
                ),
                None => (root.reborrow(), None),
            };
            // Never let a single slice advance the shared clock while peers may
            // be runnable, woken during the slice, or waiting on async I/O.
            // When this is the sole live native process, let `Session64::select`
            // sleep and skip directly without bouncing out of `run_frame`.
            match &mut run {
                Task::I386(m) => m.set_time_skip_source(None),
                Task::Native(s) => {
                    s.family_slice = !single_process;
                    s.time_skip = if single_process {
                        settings.time_skip.clone()
                    } else {
                        None
                    };
                    s.held_input = settings.held_input.clone();
                }
            }
            let (pid, before, visible, server_gen_before) = run.with_services(|services, ext| {
                services.clock = clock.clone();
                (
                    services.pid,
                    ext.get::<SurfaceStore>().stats.presentations,
                    project::view(ext).top != 0,
                    ext.get::<Shared>().driver.borrow().generation,
                )
            });
            let ntsync_comp_before = adv_nt::ntsync::completions();
            let wake_gen_before = factory.wake.generation();
            let end = if single_process {
                until.unwrap_or_else(|| now + Duration::from_millis(100))
            } else if !other_ready {
                let limit = until.unwrap_or_else(|| now + Duration::from_millis(100));
                let peer_due = idle.values().flatten().copied().min();
                peer_due.map_or(limit, |at| {
                    let peer_end = now + Duration::from_micros(at.saturating_sub(clock.now_us()));
                    limit.min(peer_end)
                })
            } else {
                let slice = now + Duration::from_millis(10);
                until.map_or(slice, |limit| limit.min(slice))
            };
            let activity = clock.activity();
            let result = self.run_slice(&mut run, parked_root, factory, end, ui);
            let run_polling = run.is_polling();
            let native_reader = matches!(&run, Task::Native(s) if s.text.ready);
            let (presented, dialog, shown, respawned, reader_ready, server_gen_after) = run
                .with_services(|services, ext| {
                    clock = services.clock.clone();
                    let frame = ext.get::<SurfaceStore>().stats.presentations != before
                        && adv_drv::user::input::presented_window(ext).is_some();
                    let shown = project::view(ext).top != 0;
                    (
                        frame || (!visible && shown),
                        project::has_activatable_dialog(ext),
                        shown,
                        adv_nt::hotpatch::respawned(ext),
                        native_reader || ext.try_get::<probes::Provider>().is_some_and(|p| p.ready),
                        ext.get::<Shared>().driver.borrow().generation,
                    )
                });
            let sync_changed = server_gen_after != server_gen_before
                || adv_nt::ntsync::completions() != ntsync_comp_before;
            let wake_changed = factory.wake.generation() != wake_gen_before;
            if matches!(result, Ok((Stop::Exited(_), _))) {
                run.with_services(|_, ext| project::stopped(ext));
            }
            if let Some(child) = child {
                self.members.insert(id, child);
            }
            root.with_services(|services, _| services.clock = clock.clone());
            let (stop, sleep) =
                result.inspect_err(|error| self.failure = Some((pid, error.clone())))?;
            if let Stop::Exited(code) = stop {
                if id == self.root {
                    self.root_live = false;
                }
                let next = self
                    .members
                    .keys()
                    .copied()
                    .find(|&pid| pid != id)
                    .or(self.root_live.then_some(self.root));
                let last_window = shown
                    && self.foreground.id() == id
                    && !respawned
                    && !(self.root_live && root.with_services(|_, ext| has_window(ext)))
                    && !self
                        .members
                        .iter()
                        .any(|(&pid, member)| pid != id && member.with_ext(has_window));
                if next.is_none() || last_window {
                    self.done = Some(code);
                    if last_window {
                        if self.root_live {
                            root.detach()?;
                            self.root_live = false;
                        }
                        for (&pid, member) in &mut self.members {
                            if pid != id {
                                member.task().detach()?;
                            }
                        }
                        self.retired_fallbacks = self.fallbacks();
                        self.members.clear();
                    }
                    return Ok(Stop::Exited(code));
                }
                let reader =
                    self.handoff(&mut root, self.foreground.after_exit(id, next.unwrap()))?;
                if let Some(Member::Native(session)) = self.members.remove(&id) {
                    self.retired_fallbacks += session.machine.interpreter_fallbacks();
                }
                if reader {
                    return Ok(Stop::Paused);
                }
                idle.clear();
                polling_peers.clear();
                continue;
            }
            let reader = self.handoff(
                &mut root,
                self.foreground.after_slice(id, presented, dialog),
            )?;
            if reader || (id == self.foreground.id() && reader_ready) || (ui && presented) {
                return Ok(Stop::Paused);
            }
            let worked = clock.activity() != activity;
            if let Some(deadline) = sleep {
                idle.insert(id, deadline);
                if run_polling {
                    polling_peers.insert(id);
                } else {
                    polling_peers.remove(&id);
                }
                // Only members that are actively polling shared memory/objects
                // (`polling_peers`) need `Standing` re-polls when another
                // member works (PROC-CLOCK-6); genuinely blocked peers wake on
                // server/ntsync deliveries or their finite deadlines.
                let mut polling_idle: BTreeMap<i32, Option<u64>> = idle
                    .iter()
                    .filter(|&(&pid, _)| pid == id || polling_peers.contains(&pid))
                    .map(|(&pid, &d)| (pid, d))
                    .collect();
                standing.after_slice(&mut polling_idle, id, worked);
                idle.retain(|pid, _| {
                    *pid == id || !polling_peers.contains(pid) || polling_idle.contains_key(pid)
                });
            } else {
                polling_peers.remove(&id);
                let now_us = clock.now_us();
                idle.retain(|pid, deadline| {
                    !polling_peers.contains(pid) && deadline.is_none_or(|d| d > now_us)
                });
            }
            if wake_changed && !idle.is_empty() {
                // An asynchronous GPU, audio, media, or file delivery may belong
                // to an idle peer whose own service pump has not run yet.
                idle.clear();
            } else if sync_changed && !idle.is_empty() {
                if self.root_live && idle.contains_key(&self.root) && root.deliver()? {
                    idle.remove(&self.root);
                }
                for (&pid, member) in &mut self.members {
                    if idle.contains_key(&pid) && member.task().deliver()? {
                        idle.remove(&pid);
                    }
                }
            }
            let live_count = self.members.len() + usize::from(self.root_live);
            if idle.len() == live_count {
                if self.root_live && root.deliver()? {
                    idle.remove(&self.root);
                }
                for (&pid, member) in &mut self.members {
                    if member.task().deliver()? {
                        idle.remove(&pid);
                    }
                }
                if idle.len() != live_count {
                    continue;
                }
                if self.skip_idle(&mut root, &idle, &mut clock, factory) {
                    root.with_services(|services, _| services.clock = clock.clone());
                    idle.clear();
                    polling_peers.clear();
                    continue;
                }
                let server_deadline = root.with_services(|services, ext| {
                    ext.get::<Shared>()
                        .driver
                        .borrow()
                        .guest_deadline
                        .map(|ticks| services.timer_tick(ticks.div_ceil(10)))
                });
                let guest_or_server = idle
                    .values()
                    .flatten()
                    .copied()
                    .chain(server_deadline)
                    .min()
                    .map(|deadline| Duration::from_micros(deadline.saturating_sub(clock.now_us())));
                let limit = until.map(|end| end.saturating_duration_since(Instant::now()));
                let wait = guest_or_server.into_iter().chain(limit).min();
                clock.begin_wait(wait.map(|delay| clock.now_us() + delay.as_micros() as u64));
                let started = Instant::now();
                let result = factory.wake.wait(wait);
                let waited = started.elapsed();
                clock.begin_work();
                let signaled = result.map_err(|e| e.to_string())?;
                root.with_services(|services, _| services.observe_frame_idle(waited));
                if signaled {
                    idle.clear();
                } else {
                    let now_us = clock.now_us();
                    if server_deadline.is_some_and(|at| at <= now_us) {
                        if self.root_live {
                            root.step_server()?;
                        } else if let Some(member) = self.members.values_mut().next() {
                            member.task().step_server()?;
                        }
                    }
                    idle.retain(|_, deadline| deadline.is_none_or(|d| d > now_us));
                    if self.root_live && idle.contains_key(&self.root) && root.deliver()? {
                        idle.remove(&self.root);
                    }
                    for (&pid, member) in &mut self.members {
                        if idle.contains_key(&pid) && member.task().deliver()? {
                            idle.remove(&pid);
                        }
                    }
                    if idle.len() == live_count {
                        idle.clear();
                    }
                }
            }
        }
    }

    /// Advance the shared clock only after every live member is idle, `deliver()`
    /// saw no pending wakeups, and no member has runnable threads or in-flight
    /// async file I/O (PROC-CLOCK-2).
    fn skip_idle(
        &mut self,
        root: &mut Task<'_>,
        idle: &BTreeMap<i32, Option<u64>>,
        clock: &mut adv_machine::clock::Clock,
        factory: &Factory<'_>,
    ) -> bool {
        let Some(source) = &factory.settings.time_skip else {
            return false;
        };
        if factory.wake.frontend_pending()
            || factory
                .settings
                .held_input
                .as_ref()
                .is_some_and(|held| held())
        {
            return false;
        }
        let root_blocks = self.root_live
            && match root {
                Task::I386(m) => m.has_ready_context(),
                Task::Native(s) => s.blocks_skip(),
            };
        if root_blocks
            || self.members.values().any(|member| match member {
                Member::I386(m) => m.has_ready_context(),
                Member::Native(s) => s.blocks_skip(),
            })
        {
            return false;
        }
        let guest = idle.values().flatten().copied().min();
        let server = root.with_services(|_, ext| {
            ext.get::<Shared>()
                .driver
                .borrow()
                .guest_deadline
                .map(|ticks| ticks.div_ceil(10))
        });
        let Some(at) = guest.into_iter().chain(server).min() else {
            return false;
        };
        if at <= clock.now_us() {
            return false;
        }
        let fg_id = self.foreground.id();
        let held_input = factory.settings.held_input.as_ref();
        let authorize_i386 = |m: &Machine<Cpu>| -> Option<bool> {
            if m.sys.frame_pacer_input_held()
                || held_input.is_none() && adv_drv::user::input::held(&m.ext)
            {
                return None;
            }
            m.skip_authorization(at)
        };
        let startup_poll = if fg_id == self.root && self.root_live {
            match root {
                Task::I386(m) => authorize_i386(m),
                Task::Native(s) => s.skip_authorization(at, None),
            }
        } else if let Some(member) = self.members.get(&fg_id) {
            match member {
                Member::I386(m) => authorize_i386(m),
                Member::Native(s) => s.skip_authorization(at, None),
            }
        } else {
            None
        };
        let Some(startup_poll) = startup_poll else {
            return false;
        };
        if !source(startup_poll) {
            return false;
        }
        // Re-check live intent right at commit.
        if !source(startup_poll) {
            return false;
        }
        let advanced = clock.skip_to(at);
        if advanced == 0 {
            return false;
        }
        let record = |services: &mut adv_machine::Services, _: &mut adv_machine::Ext| {
            services.clock = clock.clone();
            services.record_time_skip(advanced);
        };
        if fg_id == self.root && self.root_live {
            root.with_services(record);
        } else if let Some(member) = self.members.get_mut(&fg_id) {
            member.with_services(record);
        }
        true
    }
}

impl Session {
    /// The process in front. It can be an AMD64 child of this i386 root.
    pub fn text_guest(&mut self) -> TextGuest<'_> {
        let dist = &self.settings.dist;
        match self.mixed.as_mut().and_then(|m| m.text_guest(dist)) {
            Some(guest) => guest,
            None => TextGuest::I386(TextMachine {
                machine: &mut self.machine,
                dist,
            }),
        }
    }

    pub(super) fn run_mixed(&mut self, until: Instant, ui: bool) -> Stop {
        let mixed = self.mixed.get_or_insert_with(|| {
            Mixed::new(&self.shared, self.foreground, self.processes_spawned)
        });
        let mut factory = Factory {
            settings: &self.settings,
            fonts: &self.fonts,
            system: &mut self.system,
            wake: &self.wake,
        };
        let stop = mixed.run(Task::I386(&mut self.machine), &mut factory, Some(until), ui);
        self.processes_spawned = mixed.total;
        stop.unwrap_or_else(Stop::Failed)
    }
}

impl Session64 {
    /// The process in front. It can be an i386 child of this AMD64 root.
    pub fn text_guest(&mut self) -> TextGuest<'_> {
        if self.mixed.as_ref().and_then(Mixed::front).is_none() {
            return TextGuest::Amd64(self);
        }
        let dist = &self.root.as_ref().unwrap().settings.dist;
        self.mixed.as_mut().unwrap().text_guest(dist).unwrap()
    }

    pub(super) fn run_mixed(&mut self, until: Option<Instant>) -> Stop {
        let mut root = self.root.take().unwrap();
        let mut mixed = self.mixed.take().unwrap_or_else(|| {
            Mixed::new(
                &self.shared,
                Foreground {
                    presenter: self.shared.id.get(),
                    dialog: None,
                },
                1,
            )
        });
        self.family_slice = true;
        let wake = self.wake.clone();
        let ui = self.pause_at.is_some();
        let mut factory = Factory {
            settings: &root.settings,
            fonts: &root.fonts,
            system: &mut root.system,
            wake: &wake,
        };
        let stop = mixed.run(Task::Native(self), &mut factory, until, ui);
        self.processes_spawned = mixed.total;
        self.mixed = Some(mixed);
        self.root = Some(root);
        stop.unwrap_or_else(Stop::Failed)
    }
}
