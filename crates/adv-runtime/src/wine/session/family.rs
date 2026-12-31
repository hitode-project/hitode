//! A single execution owner for Wine processes of either machine type.
use super::*;

struct Factory<'a> {
    settings: &'a Settings,
    fonts: &'a fonts::Fonts,
    system: &'a mut locale::SystemState,
    wake: &'a WakeEvent,
}

fn inherit(parent: &Machine<Cpu>, machine: &mut Machine<Cpu>) {
    fn copy<T: Clone + 'static>(parent: &Machine<Cpu>, machine: &mut Machine<Cpu>) {
        if let Some(value) = parent.ext.try_get::<T>() {
            machine.ext.insert(value.clone());
        }
    }
    copy::<Rc<RefCell<adv_nt::exception::StubGaps>>>(parent, machine);
    copy::<Rc<RefCell<adv_nt::unix::WineLogCounts>>>(parent, machine);
    copy::<super::wide::Refused>(parent, machine);
    copy::<Rc<RefCell<adv_nt::unix::Links>>>(parent, machine);
    copy::<adv_nt::journal::SharedJournal>(parent, machine);
}

impl Factory<'_> {
    fn spawn(
        &mut self,
        parent: &mut Machine<Cpu>,
        child: process::Child,
    ) -> Result<(i32, Member), String> {
        let shared_parent = parent.ext.get::<Shared>().clone();
        let shared = shared_parent.process();
        let native = child.machine != adv_nt::server::MACHINE_I386;
        let image = child.image;
        let (connection, registered) = Connection::from_socket(
            child.socket,
            &mut shared.clone(),
            Time::now(&mut parent.sys.clock),
        )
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
        let mut machine = new_machine(
            &config,
            &c.drive,
            parent.sys.clock.clone(),
            self.wake,
            parent.ext.get::<adv_device::AudioControl>(),
            registered.pid,
        )?;
        self.fonts.configure(&mut machine)?;
        adv_drv::codec::install(&mut machine.ext, adv_drv::codec::mode(&parent.ext));
        machine.inherit_policy(parent);
        if parent.cpu.executor().tier1_only() {
            machine.cpu.executor_mut().use_tier1_only();
        }
        if let Some(vsync) = parent
            .ext
            .try_get::<std::sync::Arc<adv_sync::vsync::Vsync>>()
        {
            machine.ext.insert(vsync.clone());
        }
        machine
            .ext
            .insert(shared_parent.driver.borrow().mounts.clone());
        let workers = if native {
            Some(fronts64::Workers::start(&mut machine, self.wake, false)?)
        } else {
            machine
                .cpu
                .set_background_sender(parent.cpu.background_sender()?)?;
            None
        };
        #[cfg(feature = "gpu")]
        {
            adv_dx::d3d9::fork_host_state(&parent.ext, &mut machine.ext)?;
            adv_dx::d3d11::fork_gpu(&parent.ext, &mut machine, self.wake.clone())?;
        }
        // Captures read the foreground machine's frames through the host GPU.
        #[cfg(feature = "gpu")]
        if let Some(waker) = parent.ext.try_get::<adv_device::frame::Waker>() {
            machine.ext.insert(waker.clone());
        }
        // Until foreground handoff, a child queues frames for the session's
        // consumer; Snapshot cannot present native GPU frames directly.
        machine
            .ext
            .get_mut::<SurfaceStore>()
            .set_deferred_presentation(true)?;
        let milestones = parent
            .ext
            .get::<std::sync::Arc<adv_device::Milestones>>()
            .clone();
        machine.ext.insert(milestones.clone());
        machine.ext.get_mut::<SurfaceStore>().milestones = Some(milestones);
        machine.ext.insert(c.hotpatch.clone());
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
        machine
            .ext
            .insert(parent.ext.get::<process::Children>().fork());
        machine.ext.insert(shared.clone());
        if let Some(workers) = workers {
            let mounts = machine.ext.get::<adv_nt::file::volume::Mounts>();
            let devices = c.prefix.join("dosdevices");
            let name = format!(r"\??\{image}").encode_utf16().collect::<Vec<_>>();
            let lookup = mounts
                .lookup(&devices, &name)
                .unwrap_or_else(|| adv_nt::path::lookup(&devices, &name));
            let Ok(adv_nt::path::Lookup::Found(path)) = lookup else {
                return Err(format!("cannot open child image {image}"));
            };
            let file = std::fs::File::open(mounts.replacement(&path).unwrap_or(path))
                .map_err(|e| e.to_string())?;
            let bytes =
                adv_nt::file::volume::read_all(mounts, std::os::fd::AsRawFd::as_raw_fd(&file))
                    .map_err(|e| e.to_string())?;
            let mut session = Box::new(Host::native_process(
                &config,
                &c.drive,
                &c.prefix,
                &bytes,
                &startup,
                (connection, registered),
                machine,
                workers,
                self.wake.clone(),
                true,
                None,
                |_, _| Ok(()),
            )?);
            {
                let mut services = session.services.borrow_mut();
                self.system.apply_process(&mut services, &image)?;
                inherit(parent, &mut services);
            }
            session.family_slice = true;
            return Ok((shared.id.get(), Member::Native(session)));
        }
        adv_drv::codec::vorbisfile::prepare(
            &mut machine.ext,
            &c.prefix.join("dosdevices"),
            startup.image,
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
        inherit(parent, &mut machine);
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
            let (pid, Member::I386(machine)) = factory.spawn(&mut self.machine, child)? else {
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
            Self::Native(session) => f(&session.services.borrow().ext),
        }
    }

    pub(super) fn services<T>(&mut self, f: impl FnOnce(&mut Machine<Cpu>) -> T) -> T {
        self.task().services(f)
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

    pub(super) fn query(
        &mut self,
        pid: u32,
        address: u64,
    ) -> Option<Result<adv_nt::memory::amd64::BasicInformation64, u32>> {
        let parked = self.parked()?;
        let mut target = parked
            .root
            .iter_mut()
            .map(|(_, root)| root.reborrow())
            .chain(parked.members.values_mut().map(Member::task))
            .find(|task| match task {
                Task::I386(m) => m.sys.pid == pid,
                Task::Native(s) => s.process.pid == pid,
            })?;
        Some(match &mut target {
            Task::I386(m) => adv_nt::memory::basic_information64(&mut service_env(m, 0), address),
            Task::Native(s) => s.process.nt_query_virtual_memory(&s.machine.vm, address),
        })
    }
}

enum Task<'a> {
    I386(&'a mut Machine<Cpu>),
    Native(&'a mut Session64),
}

impl Task<'_> {
    fn services<T>(&mut self, f: impl FnOnce(&mut Machine<Cpu>) -> T) -> T {
        match self {
            Self::I386(machine) => f(machine),
            Self::Native(session) => f(&mut session.services.borrow_mut()),
        }
    }

    fn reborrow(&mut self) -> Task<'_> {
        match self {
            Self::I386(m) => Task::I386(m),
            Self::Native(s) => Task::Native(s),
        }
    }

    fn deliver(&mut self) -> Result<bool, String> {
        match self {
            Self::I386(m) => {
                let delivered = m.visit_context(None, adv_nt::server::deliver)?;
                Ok(deliver_signals(m)? || delivered)
            }
            Self::Native(s) => {
                let mut services = s.services.borrow_mut();
                let mut env = service_env(&mut services, s.current as u32);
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
        let transfer_lines = self.services(|source| {
            let enabled = super::super::text_records::lines_only(&source.ext);
            if enabled {
                set_records(source, false);
            }
            enabled
        });
        target.services(|target| {
            if transfer_lines {
                super::super::text_records::start_lines(&mut target.ext);
            }
            let target = target.ext.get_mut::<SurfaceStore>();
            match self {
                Self::I386(machine) => {
                    let memory = crate::graphics::guest_memory(&mut machine.cpu);
                    machine
                        .ext
                        .get_mut::<SurfaceStore>()
                        .transfer_frame_mailbox_to(target, &memory)?;
                }
                Self::Native(session) => {
                    adv_drv::win64::with_pixels(
                        &mut session.machine.vm,
                        &mut service_env(
                            &mut session.services.borrow_mut(),
                            session.current as u32,
                        ),
                        |ext, _, memory| {
                            ext.get_mut::<SurfaceStore>()
                                .transfer_frame_mailbox_to(target, memory)
                        },
                    )?;
                }
            }
            Ok(transfer_lines)
        })
    }

    fn detach(&mut self) -> Result<(), String> {
        match self {
            Self::I386(m) => {
                m.visit_context(None, adv_nt::server::disconnect_process)?;
            }
            Self::Native(s) => {
                if s.finished.is_none() {
                    s.finish_process(0)?;
                }
            }
        }
        self.services(|m| {
            m.ext.get::<process::Children>().exited();
            m.ext
                .get::<adv_device::AudioControl>()
                .remove_owner(m.sys.pid);
        });
        Ok(())
    }

    fn slice(&mut self, end: Instant, ui: bool) -> Result<(Stop, Option<Option<u64>>), String> {
        match self {
            Self::I386(machine) => {
                machine.visit_context(None, adv_nt::server::run)?;
                deliver_signals(machine)?;
                probes::refresh(machine);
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

    pub(super) fn visit(&self, visit: &mut impl FnMut(&Machine<Cpu>)) {
        for member in self.members.values() {
            match member {
                Member::I386(machine) => visit(machine),
                Member::Native(session) => visit(&session.services.borrow()),
            }
        }
    }

    pub(super) fn front(&self) -> Option<&Member> {
        self.members.get(&self.foreground.id())
    }
    pub(super) fn front_mut(&mut self) -> Option<&mut Member> {
        self.members.get_mut(&self.foreground.id())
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
            member.services(|machine| {
                if paused {
                    machine.sys.clock.pause()
                } else {
                    machine.sys.clock.resume()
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
        parent.services(|machine| {
            let children = std::mem::take(&mut machine.ext.get_mut::<process::Children>().pending);
            for child in children {
                let (pid, member) = factory.spawn(machine, child)?;
                self.members.insert(pid, member);
                self.total += 1;
            }
            Ok(())
        })
    }

    fn run_slice(
        &mut self,
        run: &mut Task<'_>,
        parked_root: Option<(i32, Task<'_>)>,
        factory: &mut Factory<'_>,
        end: Instant,
        ui: bool,
    ) -> Result<(Stop, Option<Option<u64>>), String> {
        let driver = run.services(|m| m.ext.get::<Shared>().driver.clone());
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
        let mut clock = root.services(|m| m.sys.clock.clone());
        let mut idle = BTreeMap::new();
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
            let id = ids.min_by_key(|id| (*id <= self.cursor, *id)).unwrap();
            self.cursor = id;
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
            match &mut run {
                Task::I386(m) => m.set_time_skip_source(None),
                Task::Native(s) => {
                    s.time_skip = None;
                    s.held_input = settings.held_input.clone();
                }
            }
            let (pid, before, visible) = run.services(|m| {
                m.sys.clock = clock.clone();
                (
                    m.sys.pid,
                    m.ext.get::<SurfaceStore>().stats.presentations,
                    project::view(&m.ext).top != 0,
                )
            });
            let end = now + Duration::from_millis(10);
            let end = until.map_or(end, |limit| limit.min(end));
            let result = self.run_slice(&mut run, parked_root, factory, end, ui);
            let (presented, dialog, shown, respawned, reader_ready) = run.services(|m| {
                clock = m.sys.clock.clone();
                let frame = m.ext.get::<SurfaceStore>().stats.presentations != before
                    && adv_drv::user::input::presented_window(&m.ext).is_some();
                let shown = project::view(&m.ext).top != 0;
                (
                    frame || (!visible && shown),
                    project::has_activatable_dialog(&m.ext),
                    shown,
                    adv_nt::hotpatch::respawned(&m.ext),
                    m.ext.try_get::<probes::Provider>().is_some_and(|p| p.ready),
                )
            });
            if matches!(result, Ok((Stop::Exited(_), _))) {
                run.services(|m| project::stopped(&mut m.ext));
            }
            if let Some(child) = child {
                self.members.insert(id, child);
            }
            root.services(|m| m.sys.clock = clock.clone());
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
                    && !(self.root_live && root.services(|m| has_window(&m.ext)))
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
                continue;
            }
            let reader = self.handoff(
                &mut root,
                self.foreground.after_slice(id, presented, dialog),
            )?;
            if reader || (id == self.foreground.id() && reader_ready) || (ui && presented) {
                return Ok(Stop::Paused);
            }
            if let Some(deadline) = sleep {
                idle.insert(id, deadline);
            } else {
                idle.clear();
            }
            if idle.len() == self.members.len() + usize::from(self.root_live) {
                if self.root_live && root.deliver()? {
                    idle.remove(&self.root);
                }
                for (&pid, member) in &mut self.members {
                    if member.task().deliver()? {
                        idle.remove(&pid);
                    }
                }
                if idle.len() != self.members.len() + usize::from(self.root_live) {
                    continue;
                }
                if self.skip_idle(&mut root, &idle, &mut clock, factory) {
                    root.services(|m| m.sys.clock = clock.clone());
                    idle.clear();
                    continue;
                }
                let guest = idle.values().flatten().min().map(|&deadline| {
                    Duration::from_micros(deadline.saturating_sub(clock.now_us()))
                });
                let server = root.services(|m| m.ext.get::<Shared>().driver.borrow().deadline);
                let limit = until
                    .into_iter()
                    .chain(server)
                    .min()
                    .map(|end| end.saturating_duration_since(Instant::now()));
                let wait = guest.into_iter().chain(limit).min();
                clock.begin_wait(wait.map(|delay| clock.now_us() + delay.as_micros() as u64));
                let result = factory.wake.wait(wait);
                clock.begin_work();
                result.map_err(|e| e.to_string())?;
                idle.clear();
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
        let server = root.services(|m| {
            m.ext
                .get::<Shared>()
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
        let record = |m: &mut Machine<Cpu>| {
            m.sys.clock = clock.clone();
            m.record_time_skip(advanced);
        };
        if fg_id == self.root && self.root_live {
            root.services(record);
        } else if let Some(member) = self.members.get_mut(&fg_id) {
            member.services(record);
        }
        true
    }
}

impl Session {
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
