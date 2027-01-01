//! One native connection and its WoW64 child on the same server.
use super::*;
use crate::protocol::*;
use adv_wineserver::{Clock, Config, PrefixArch, Server, State, Tracing};

struct Frozen;
impl Clock for Frozen {
    fn monotonic(&self) -> u64 {
        0
    }
    fn unix(&self) -> u64 {
        0
    }
}

#[derive(Default)]
struct Writes(Vec<(i32, u64, Vec<u8>)>);
impl Tracing for Writes {
    fn signal(&mut self, _: i32, _: i32, _: i32) -> bool {
        true
    }
    fn read_memory(&mut self, _: i32, _: u64, _: &mut [u8]) -> u32 {
        0xc000_0022
    }
    fn write_memory(&mut self, pid: i32, address: u64, data: &[u8]) -> u32 {
        self.0.push((pid, address, data.to_vec()));
        0
    }
}

struct Runtime(Server, Writes);
impl Progress for Runtime {
    fn run_server(&mut self, _: Time) {
        assert!(matches!(
            self.0.step_with_tracing(&Frozen, &mut self.1),
            State::Waiting(_)
        ));
    }
}

fn call<R: Request>(
    runtime: &mut Runtime,
    conn: &mut Connection,
    mut req: R,
    data: &[u8],
) -> R::Reply {
    conn.request(runtime, Time::default(), &mut req, &[data], &mut [])
        .unwrap()
        .0
}

fn open(runtime: &mut Runtime, conn: &mut Connection, path: &str, view: u32) -> bool {
    let name: Vec<_> = format!(r"\Registry\Machine\Software\{path}")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let reply = call(
        runtime,
        conn,
        OpenKeyRequest {
            attributes: 0x40,
            access: 1 | view,
            ..Default::default()
        },
        &name,
    );
    reply.header.error == 0
}

// spec: WINE-SRV-1, NT-PROC-1, NT-SYS-4
#[test]
fn native_and_wow64_clients() {
    for test in ["new_prefix", "unified_prefix", "native_services"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("server::wow64::{test}"), "--ignored"])
            .status()
            .unwrap();
        assert!(status.success());
    }
}

// spec: WINE-SYS-4, NT-SYS-2
#[test]
#[ignore = "subprocess fixture: one Wine server per process"]
fn native_services() {
    use crate::dispatch::amd64::{Action, NtCtx, syscall};
    use crate::{memory, status};
    use adv_machine::amd64::{Machine64, PAGE, RSP};

    let (root, config) = fixture();
    let server = Server::start_with_arch(&config, &Frozen, PrefixArch::Win64).unwrap();
    let socket = server.socket_dir().unwrap();
    let mut rt = Runtime(server, Writes::default());
    let (mut conn, first) = Connection::connect(&socket, &mut rt, Time::default()).unwrap();
    let opened = call(
        &mut rt,
        &mut conn,
        OpenProcessRequest {
            pid: first.pid,
            access: 1, // PROCESS_TERMINATE without query rights
            ..Default::default()
        },
        &[],
    );
    assert_eq!(opened.header.error, 0);
    let (mut m, mut process, mut thread) = crate::process::amd64::tests::syscall_fixture(first.pid);
    // Neither the services nor the calls need an i386 machine.
    let mut services = adv_machine::Services::with_pid(adv_machine::Clock::real(), first.pid);
    let mut ext = adv_machine::Ext::default();
    ext.insert(Link::new(
        conn,
        Box::new(rt),
        Time::default(),
        0,
        first.tid,
        &mut services,
    ));
    let mut env = NtCtx {
        context: 0,
        services: &mut services,
        ext: &mut ext,
    };
    native_io(&root, &mut env, first.pid);
    native_files(&root, &mut env, first.pid);
    let mut invoke = |m: &mut Machine64, name: &str| {
        let number = crate::syscalls::SYSCALLS
            .iter()
            .position(|&(n, _)| n == name)
            .unwrap();
        syscall(m, &mut process, &mut thread, number as u32, &mut env)
    };
    // The output and its nested pointers all live above the 32-bit boundary.
    let buffer = m.state.regs[RSP] + 0x800;
    m.state.regs[10] = u64::MAX;
    m.state.regs[8] = buffer;
    m.state.regs[9] = 48;
    m.vm.memory
        .write(m.state.regs[RSP] + 40, &(buffer + 48).to_le_bytes())
        .unwrap();
    assert!(matches!(
        invoke(&mut m, "NtQueryInformationProcess"),
        Ok(Action::Resume)
    ));
    assert_eq!(m.state.regs[0], 0);
    let mut fields = [0; 20];
    m.vm.memory.read(buffer + 32, &mut fields).unwrap();
    assert_eq!(&fields[..8], &u64::from(first.pid).to_le_bytes());
    assert_eq!(&fields[16..], &48u32.to_le_bytes());
    m.state.regs[2] = 1;
    assert!(matches!(invoke(&mut m, "NtContinue"), Ok(Action::Resume)));
    assert_eq!(m.state.regs[0], u64::from(status::ACCESS_VIOLATION));
    assert!(matches!(
        invoke(&mut m, "NtCreateUserProcess"),
        Ok(Action::Resume)
    ));
    assert_eq!(m.state.regs[0] as u32, status::NOT_SUPPORTED);

    let stack = m.state.regs[RSP];
    m.state.regs[10] = u64::MAX - 1;
    for (class, len, status) in [
        (38, 15, status::BUFFER_TOO_SMALL),
        (38, 16, 0),
        (9, 3, 0),
        (30, 3, 0),
        (35, 5, status::INFO_LENGTH_MISMATCH),
        (35, 4, 0),
    ] {
        m.vm.memory.write(buffer, &[0xcc; 52]).unwrap();
        m.state.regs[2] = class;
        m.state.regs[9] = len;
        assert!(matches!(
            invoke(&mut m, "NtQueryInformationThread"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0] as u32, status, "query {class} / {len}");
        let mut bytes = [0; 52];
        m.vm.memory.read(buffer, &mut bytes).unwrap();
        if class == 38 && status == 0 {
            assert_eq!(&bytes[8..16], &(buffer + 16).to_le_bytes());
        }
        if matches!(class, 9 | 30) {
            assert_eq!(bytes[3], 0xcc);
            assert_eq!(&bytes[48..], &3u32.to_le_bytes());
        }
    }
    for class in [4, 5, 9] {
        m.state.regs[2] = class;
        m.state.regs[9] = 4;
        assert!(matches!(
            invoke(&mut m, "NtSetInformationThread"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0] as u32, status::INVALID_PARAMETER);
    }
    m.state.regs[10] = buffer;
    m.state.regs[2] = 0;
    m.state.regs[8] = 0;
    m.state.regs[9] = u64::MAX;
    m.vm.memory.write(stack + 40, &[0; 56]).unwrap();
    for bits in [22u64, 31] {
        m.vm.memory.write(stack + 64, &bits.to_le_bytes()).unwrap();
        assert!(matches!(
            invoke(&mut m, "NtCreateThreadEx"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0], 0xc000_00f1);
    }

    let old = stack + 80;
    m.vm.memory.write(stack + 40, &old.to_le_bytes()).unwrap();
    m.vm.memory.write(stack + 56, &PAGE.to_le_bytes()).unwrap();
    m.vm.memory.write(stack + 64, &PAGE.to_le_bytes()).unwrap();
    m.vm.memory
        .write(old, &0xaaaa_aaaau32.to_le_bytes())
        .unwrap();
    m.state.regs[10] = u64::MAX;
    m.state.regs[2] = stack + 56;
    m.state.regs[8] = stack + 64;
    m.state.regs[9] = memory::PAGE_READONLY.into();
    assert!(matches!(
        invoke(&mut m, "NtProtectVirtualMemory"),
        Ok(Action::Resume)
    ));
    assert_eq!(m.state.regs[0] as u32, status::INVALID_PARAMETER);
    let mut bytes = [0; 4];
    m.vm.memory.read(old, &mut bytes).unwrap();
    assert_eq!(u32::from_le_bytes(bytes), memory::PAGE_NOACCESS);

    // The rounded view would disable a write to one of the three outputs.
    // Include a BaseAddress slot that straddles its first page boundary.
    let page = stack + PAGE;
    for (base_ptr, size_ptr, old_ptr, protection) in [
        (stack + 56, stack + 64, page, memory::PAGE_READONLY),
        (page - 4, stack + 64, old, memory::PAGE_NOACCESS),
        (stack + 56, page, old, memory::PAGE_GUARD_READWRITE),
    ] {
        m.vm.memory
            .write(base_ptr, &(page + 1).to_le_bytes())
            .unwrap();
        m.vm.memory.write(size_ptr, &1u64.to_le_bytes()).unwrap();
        m.vm.memory
            .write(stack + 40, &old_ptr.to_le_bytes())
            .unwrap();
        m.state.regs[2] = base_ptr;
        m.state.regs[8] = size_ptr;
        m.state.regs[9] = protection.into();
        assert!(matches!(
            invoke(&mut m, "NtProtectVirtualMemory"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0] as u32, status::ACCESS_VIOLATION);
        m.vm.memory.write(page, &[42]).unwrap();
    }

    // OldProtect aliases the upper half of RegionSize and must be written last.
    m.vm.memory
        .write(stack + 40, &(stack + 68).to_le_bytes())
        .unwrap();
    m.vm.memory
        .write(stack + 56, &(page + 1).to_le_bytes())
        .unwrap();
    m.vm.memory.write(stack + 64, &1u64.to_le_bytes()).unwrap();
    m.state.regs[2] = stack + 56;
    m.state.regs[8] = stack + 64;
    m.state.regs[9] = memory::PAGE_READONLY.into();
    assert!(matches!(
        invoke(&mut m, "NtProtectVirtualMemory"),
        Ok(Action::Resume)
    ));
    assert_eq!(m.state.regs[0], 0);
    let mut outputs = [0; 16];
    m.vm.memory.read(stack + 56, &mut outputs).unwrap();
    assert_eq!(outputs[..8], page.to_le_bytes());
    assert_eq!(outputs[8..12], (PAGE as u32).to_le_bytes());
    assert_eq!(outputs[12..], memory::PAGE_READWRITE.to_le_bytes());

    // A native HANDLE array has an eight-byte stride. The second auto-reset
    // event is initially signaled and must be acquired exactly once.
    for index in 0..2u64 {
        m.state.regs[10] = buffer + index * 8;
        m.state.regs[2] = 0x1f0003;
        m.state.regs[8] = 0;
        m.state.regs[9] = 1;
        m.vm.memory.write(stack + 40, &index.to_le_bytes()).unwrap();
        assert!(matches!(
            invoke(&mut m, "NtCreateEvent"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0], 0);
    }
    m.vm.memory.write(buffer + 16, &0u64.to_le_bytes()).unwrap();
    m.vm.memory
        .write(stack + 40, &(buffer + 16).to_le_bytes())
        .unwrap();
    m.state.regs[10] = 2;
    m.state.regs[2] = buffer;
    m.state.regs[8] = 1;
    m.state.regs[9] = 0;
    for expected in [1, 0x102] {
        assert!(matches!(
            invoke(&mut m, "NtWaitForMultipleObjects"),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0], expected);
    }
    for index in 0..2u64 {
        let mut slot = [0; 8];
        m.vm.memory.read(buffer + index * 8, &mut slot).unwrap();
        m.state.regs[10] = u64::from_le_bytes(slot);
        assert!(matches!(invoke(&mut m, "NtClose"), Ok(Action::Resume)));
        assert_eq!(m.state.regs[0], 0);
    }

    m.state.regs[2] = 73;
    m.state.regs[10] = 0;
    assert!(matches!(
        invoke(&mut m, "NtTerminateProcess"),
        Ok(Action::ExitOthers)
    ));
    assert_eq!(m.state.regs[0], 0);
    for handle in [u64::from(opened.handle), u64::MAX] {
        m.state.regs[10] = handle;
        assert!(matches!(
            invoke(&mut m, "NtTerminateProcess"),
            Ok(Action::Terminate(73))
        ));
    }
    drop(ext);
    std::fs::remove_dir_all(root).unwrap();
}

// spec: NT-FILE-1, NT-FILE-6, NT-SYS-2, WINE-SYS-20
fn native_io(root: &std::path::Path, env: &mut crate::dispatch::amd64::NtCtx<'_>, pid: u32) {
    use crate::dispatch::amd64::{
        Action, FlushScope, NtCtx, syscall,
        views::{Backing, View},
    };
    use crate::journal::{self, JournalEvent, SharedJournal};
    use adv_cpu::GuestVa;
    use adv_machine::amd64::{PAGE, RSP};
    use std::{io::Write, os::fd::AsRawFd, sync::Arc};

    let (mut m, mut process, mut thread) = crate::process::amd64::tests::syscall_fixture(pid);
    let stack = m.state.regs[RSP];
    let (io, data, offset) = (stack + 256, stack + 288, stack + 320);
    let path = root.join("transfer");
    let file = Arc::new(std::fs::File::create_new(&path).unwrap());
    let (first, alias) = (stack, stack + 0x10000);
    for at in [first, alias] {
        let mut v = View::new(crate::memory::PAGE_READWRITE, 0, 0, PAGE);
        v.files
            .push(Backing::new(at, file.clone(), 0, vec![0; 8], false, true));
        process.views.insert(GuestVa(at), v);
    }
    let number = |name: &str| {
        crate::syscalls::SYSCALLS
            .iter()
            .position(|&(n, _)| n == name)
            .unwrap() as u32
    };
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"pipe").unwrap();
    let pipe = fd_to_handle(env, reader.as_raw_fd(), 0x100001).unwrap();
    m.state.regs[10] = pipe.into();
    // A status block that cannot be written fails the read before it takes data.
    m.vm.memory
        .write(
            stack + 40,
            [1, first, 8, 0, 0].map(u64::to_le_bytes).as_flattened(),
        )
        .unwrap();
    assert!(matches!(
        syscall(&mut m, &mut process, &mut thread, number("NtReadFile"), env),
        Ok(Action::Resume)
    ));
    assert_eq!(m.state.regs[0] as u32, crate::status::ACCESS_VIOLATION);
    m.vm.memory
        .write(
            stack + 40,
            [io, first, 8, 0, 0].map(u64::to_le_bytes).as_flattened(),
        )
        .unwrap();
    assert!(matches!(
        syscall(&mut m, &mut process, &mut thread, number("NtReadFile"), env),
        Ok(Action::Resume)
    ));
    assert!(matches!(m.state.regs[0], 0 | 0x103));
    let mut bytes = [0; 8];
    m.vm.memory.read(alias, &mut bytes).unwrap();
    assert_eq!(&bytes, b"pipe\0\0\0\0");
    close(env, pipe).unwrap();
    // One worker has captured "pipe". A second boundary must still see
    // stores made before the first worker's completion is acknowledged.
    let w1 = process.view_writes(&m.vm).unwrap().unwrap();
    process
        .write_guest(&mut m.vm.memory, first, b"next")
        .unwrap();
    process.acknowledge(w1());
    m.state.regs[2] = first;
    let scope = FlushScope::for_syscall(&m, env, number("NtUnmapViewOfSection"));
    assert!(matches!(scope,FlushScope::View(GuestVa(n)) if n==first));
    assert_eq!(scope.reported_status(0xc000007f), 0xc000007f);
    let w2 = process.view_writes_for(&m.vm, scope).unwrap().unwrap();
    process.acknowledge(w2());
    assert_eq!(std::fs::read(&path).unwrap(), b"next");
    for name in ["NtReadFile", "NtTerminateProcess"] {
        assert_eq!(
            FlushScope::for_syscall(&m, env, number(name)).reported_status(0xc000007f),
            0
        );
    }
    let (event, _) = request(
        env,
        &mut CreateEventRequest {
            access: 0x1f0003,
            manual_reset: 1,
            initial_state: 1,
            ..Default::default()
        },
        &[],
        &mut [],
    )
    .unwrap();
    assert_eq!(event.header.error, 0);
    let event = event.handle;
    m.state.regs[2] = event.into();
    m.vm.memory.write(io, &[0xcc; 16]).unwrap();
    m.vm.memory.write(data, b"save").unwrap();
    m.vm.memory.write(offset, &(-2i64).to_le_bytes()).unwrap();
    let h = fd_to_handle(env, file.as_raw_fd(), 0x100004).unwrap();
    handle_fd(env, h).unwrap();
    let set_options = |env: &mut NtCtx<'_>, h, value| {
        env.ext.get_mut::<Link>().fds.get_mut(&h).unwrap().options = value
    };
    set_options(env, h, 0);
    m.state.regs[10] = h.into();
    for off in [0, offset] {
        m.vm.memory
            .write(
                stack + 40,
                [io, data, 4, off, 0].map(u64::to_le_bytes).as_flattened(),
            )
            .unwrap();
        assert!(matches!(
            syscall(
                &mut m,
                &mut process,
                &mut thread,
                number("NtWriteFile"),
                env
            ),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0] as u32, crate::status::INVALID_PARAMETER);
        assert_eq!(crate::sync::signal(env, event, 1).unwrap(), 0);
    }
    close(env, h).unwrap();
    let h = fd_to_handle(env, file.as_raw_fd(), 0x100002).unwrap();
    handle_fd(env, h).unwrap();
    m.state.regs[10] = h.into();
    m.vm.memory.write(offset, &0u64.to_le_bytes()).unwrap();
    m.vm.memory
        .write(
            stack + 40,
            [io, 1, 4, offset, 0].map(u64::to_le_bytes).as_flattened(),
        )
        .unwrap();
    for options in [0, 0x20] {
        set_options(env, h, options);
        assert!(matches!(
            syscall(
                &mut m,
                &mut process,
                &mut thread,
                number("NtWriteFile"),
                env
            ),
            Ok(Action::Resume)
        ));
        assert_eq!(m.state.regs[0], 0xc00000e8);
        assert_eq!(crate::sync::signal(env, event, 1).unwrap(), 0);
    }
    let journal = SharedJournal::default();
    env.ext.insert(journal.clone());
    journal::on_open(env, h, &path, 1, 2, 0);
    m.vm.memory
        .write(
            stack + 40,
            [io, data, 4, offset, 0]
                .map(u64::to_le_bytes)
                .as_flattened(),
        )
        .unwrap();
    let Action::File(req) = syscall(
        &mut m,
        &mut process,
        &mut thread,
        number("NtWriteFile"),
        env,
    )
    .unwrap() else {
        panic!("expected queued write")
    };
    let (target, _) = req.begin();
    let failure = crate::dispatch::amd64::file::Completion::failed(0xc000007f);
    assert_eq!(
        target
            .finish(env, &mut m.vm.memory, &mut process, failure)
            .unwrap(),
        0xc000007f
    );
    assert_eq!(crate::sync::signal(env, event, 1).unwrap(), 0);
    assert!(journal.borrow().events.is_empty());
    let Action::File(req) = syscall(
        &mut m,
        &mut process,
        &mut thread,
        number("NtWriteFile"),
        env,
    )
    .unwrap() else {
        panic!("expected queued write")
    };
    let (target, job) = req.begin();
    let _ = crate::object::close_handle(env, h);
    target
        .finish_detached(env, &mut m.vm.memory, &mut process, job())
        .unwrap();
    assert!(
        matches!(journal.borrow().events.last(),Some(JournalEvent::Written{path:p}) if *p==path)
    );
    m.vm.memory.read(alias, &mut bytes).unwrap();
    assert_eq!(&bytes[..4], b"save");
    let mut iosb = [0; 16];
    m.vm.memory.read(io, &mut iosb).unwrap();
    assert_eq!(iosb, [0xcc; 16]);

    // ReadFile passes its OVERLAPPED as the context. On a synchronous handle
    // that posts nothing, and the read starts at the given offset.
    let h = fd_to_handle(
        env,
        std::fs::File::open(&path).unwrap().as_raw_fd(),
        0x100001,
    )
    .unwrap();
    handle_fd(env, h).unwrap();
    set_options(env, h, 0x20);
    m.state.regs[10] = h.into();
    m.state.regs[2] = 0;
    m.state.regs[9] = io;
    m.vm.memory.write(offset, &1u64.to_le_bytes()).unwrap();
    m.vm.memory
        .write(
            stack + 40,
            [io, data, 3, offset, 0]
                .map(u64::to_le_bytes)
                .as_flattened(),
        )
        .unwrap();
    let Action::File(req) =
        syscall(&mut m, &mut process, &mut thread, number("NtReadFile"), env).unwrap()
    else {
        panic!("expected queued read")
    };
    let (target, job) = req.begin();
    let code = target.finish(env, &mut m.vm.memory, &mut process, job());
    assert_eq!(code.unwrap(), 0);
    m.vm.memory.read(data, &mut bytes).unwrap();
    assert_eq!(&bytes[..4], b"avee");
    m.vm.memory.read(io, &mut iosb).unwrap();
    assert_eq!(iosb[..4], [0; 4]);
    assert_eq!(iosb[8..], 3u64.to_le_bytes());
    close(env, h).unwrap();

    // Another thread may run the completion of a request whose thread ended.
    m.vm.memory.write(io, &[0xcc; 16]).unwrap();
    let mut done = [0; 64];
    done[..4].copy_from_slice(&2u32.to_le_bytes());
    done[8..16].copy_from_slice(&io.to_le_bytes());
    done[16..24].copy_from_slice(&io.to_le_bytes());
    for (ended, expected) in [(true, [0xcc; 8]), (false, [0; 8])] {
        crate::file::note_pending(env, io);
        if ended {
            crate::file::abandon(env, 0);
        }
        env.within(&mut process, &mut m.vm, |env| {
            crate::file::complete_async(env, &done)
        })
        .unwrap();
        m.vm.memory.read(io, &mut iosb).unwrap();
        assert_eq!(iosb[..4], expected[..4]);
        assert_eq!(iosb[8..], expected);
    }
    close(env, event).unwrap();
}

/// System calls of an AMD64 process, whose memory holds their operands.
struct Calls<'a, 'b> {
    env: &'a mut crate::dispatch::amd64::NtCtx<'b>,
    m: adv_machine::amd64::Machine64,
    process: crate::process::amd64::Process64,
    thread: crate::process::amd64::Thread64,
}

impl Calls<'_, '_> {
    fn call(&mut self, name: &str, args: &[u64]) -> u32 {
        use crate::dispatch::amd64::{Action, syscall};
        let number = crate::syscalls::SYSCALLS
            .iter()
            .position(|&(n, _)| n == name)
            .unwrap();
        for (&register, &value) in [10, 2, 8, 9].iter().zip(args) {
            self.m.state.regs[register] = value;
        }
        let stack = self.m.state.regs[adv_machine::amd64::RSP] + 40;
        self.words(stack, args.get(4..).unwrap_or_default());
        let (m, process) = (&mut self.m, &mut self.process);
        let action = syscall(m, process, &mut self.thread, number as u32, self.env);
        let action = action.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(matches!(action, Action::Resume), "{name}");
        self.m.state.regs[0] as u32
    }

    fn write(&mut self, at: u64, bytes: &[u8]) {
        self.m.vm.memory.write(at, bytes).unwrap();
    }

    fn words(&mut self, at: u64, words: &[u64]) {
        for (at, word) in (at..).step_by(8).zip(words) {
            self.write(at, &word.to_le_bytes());
        }
    }

    fn read(&self, at: u64) -> [u8; 32] {
        let mut bytes = [0; 32];
        self.m.vm.memory.read(at, &mut bytes).unwrap();
        bytes
    }

    /// The system APC that ends the directory notification `user`.
    fn notified(&mut self, user: u64, io: u64) -> u32 {
        let mut done = [0; 64];
        done[..4].copy_from_slice(&2u32.to_le_bytes());
        done[4..8].copy_from_slice(&0x101u32.to_le_bytes());
        done[8..16].copy_from_slice(&user.to_le_bytes());
        done[16..24].copy_from_slice(&io.to_le_bytes());
        let result = self
            .env
            .within(&mut self.process, &mut self.m.vm, |env| {
                crate::file::complete_async(env, &done)
            })
            .unwrap();
        u32::from_le_bytes(result[4..8].try_into().unwrap())
    }
}

// spec: NT-SEC-2, NT-FILE-1, WINE-SYS-20
fn native_files(root: &std::path::Path, env: &mut crate::dispatch::amd64::NtCtx<'_>, pid: u32) {
    use crate::status;
    use std::os::unix::fs::PermissionsExt;
    const UNTOUCHED: [u8; 32] = [0xcc; 32];
    const CANCELLED: u32 = 0xc000_0120;

    let (m, process, thread) = crate::process::amd64::tests::syscall_fixture(pid);
    let stack = m.state.regs[adv_machine::amd64::RSP];
    let c = &mut Calls {
        env,
        m,
        process,
        thread,
    };
    let (handle, io, attributes, string) = (stack + 256, stack + 272, stack + 320, stack + 384);
    let (descriptor, acl, text) = (stack + 448, stack + 512, stack + 1024);

    c.env.ext.insert(crate::file::Files {
        dosdevices: root.join("prefix/dosdevices"),
    });

    // Everyone may read: a DACL with one ACE for S-1-1-0.
    let mut list = vec![2, 0, 28, 0, 1, 0, 0, 0, 0, 0, 20, 0];
    list.extend(0x12_0089u32.to_le_bytes());
    list.extend([1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
    c.write(acl, &list);
    c.words(descriptor, &[1 | 4 << 16, 0, 0, 0, acl]);
    let name = |c: &mut Calls<'_, '_>, path: &std::path::Path, security: u64| {
        let path = path.to_str().unwrap().replace('/', "\\");
        let name: Vec<u8> = format!(r"\??\unix{path}")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        c.write(text, &name);
        let length = name.len() as u64;
        c.words(string, &[length | length << 16, text]);
        c.words(attributes, &[48, 0, string, 0x40, security, 0]);
    };
    // GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE, FILE_CREATE,
    // FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE
    let create = [
        handle,
        0xc010_0000,
        attributes,
        io,
        0,
        0x80,
        7,
        2,
        0x60,
        0,
        0,
    ];
    let (plain, secured, refused) = (root.join("plain"), root.join("secured"), root.join("bad"));
    for (path, security, expected) in [
        (&plain, 0, 0),
        (&secured, descriptor, 0),
        (&refused, 8, status::ACCESS_VIOLATION),
    ] {
        name(c, path, security);
        assert_eq!(c.call("NtCreateFile", &create), expected, "{path:?}");
        if expected == 0 {
            close(c.env, c.read(handle)[0].into()).unwrap();
        }
    }
    let writable = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o222 != 0;
    assert!(writable(&plain));
    assert!(!writable(&secured));
    assert!(!refused.exists());
    // Opening takes no descriptor.
    name(c, &secured, 8);
    let open = [handle, 0x8010_0000, attributes, io, 7, 0x60];
    assert_eq!(c.call("NtOpenFile", &open), 0);

    // An EA query checks its status block before it clears the buffer.
    let file = u32::from_le_bytes(c.read(handle)[..4].try_into().unwrap());
    let buffer = stack + 2048;
    c.write(buffer, &UNTOUCHED);
    let query = |io| [file.into(), io, buffer, 16, 0, 0, 0, 0, 0];
    assert_eq!(c.call("NtQueryEaFile", &query(8)), status::ACCESS_VIOLATION);
    assert_eq!(c.read(buffer), UNTOUCHED);
    assert_eq!(c.call("NtQueryEaFile", &query(io)), 0xc000_0052);
    assert_eq!(c.read(buffer)[..16], [0; 16]);
    assert_eq!(c.read(buffer)[16..], UNTOUCHED[16..]);
    close(c.env, file).unwrap();

    // Two requests of one thread share a status block. When it ends, neither
    // may write, in whatever order another thread runs their completions.
    name(c, root, 0);
    let open = [handle, 0x10_0001, attributes, io, 7, 1];
    assert_eq!(c.call("NtOpenFile", &open), 0);
    let directory = u32::from_le_bytes(c.read(handle)[..4].try_into().unwrap());
    let buffers = [stack + 2048, stack + 2560];
    let watch = |c: &mut Calls<'_, '_>, buffer| {
        let args = [directory.into(), 0, 0, 0, io, buffer, 256, 1, 0];
        assert_eq!(
            c.call("NtNotifyChangeDirectoryFile", &args),
            status::PENDING
        );
    };
    // The requests have consecutive tokens above the user addresses.
    let mut token = 1 << 63;
    for swapped in [false, true] {
        for at in [io, buffers[0], buffers[1]] {
            c.write(at, &UNTOUCHED);
        }
        for buffer in buffers {
            watch(c, buffer);
        }
        crate::file::abandon(c.env, 0);
        // A later request on the same block belongs to a live thread.
        watch(c, 0);
        let mut ended = [token, token + 1];
        if swapped {
            ended.reverse();
        }
        for user in ended {
            assert_eq!(c.notified(user, io), CANCELLED);
            for at in [io, buffers[0], buffers[1]] {
                assert_eq!(c.read(at), UNTOUCHED);
            }
        }
        assert_eq!(c.notified(token + 2, io), 0x10c);
        assert_eq!(c.read(io)[..4], 0x10cu32.to_le_bytes());
        token += 3;
    }
    close(c.env, directory).unwrap();
}

fn fixture() -> (std::path::PathBuf, Config) {
    let root = std::env::temp_dir().join(format!("adv-wow64-{}", std::process::id()));
    let config = Config {
        prefix: root.join("prefix"),
        server_dir: root.join("server"),
        install: root.join("install"),
        debug: 0,
    };
    let nls = config.install.join("share/wine/nls");
    std::fs::create_dir_all(&nls).unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/wine/nls/l_intl.nls"
        ),
        nls.join("l_intl.nls"),
    )
    .unwrap();
    std::fs::create_dir_all(config.prefix.join("drive_c")).unwrap();
    (root, config)
}

#[test]
#[ignore = "subprocess fixture: one Wine server per process"]
fn new_prefix() {
    let (root, config) = fixture();
    let server = Server::start_with_arch(&config, &Frozen, PrefixArch::Win64).unwrap();
    drop(server);
    let hive = std::fs::read_to_string(config.prefix.join("system.reg")).unwrap();
    assert!(hive.lines().any(|line| line == "#arch=win64"));
    assert!(config.prefix.join("drive_c/windows/syswow64").is_dir());
    assert!(!config.prefix.join("drive_c/windows/sysarm32").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "subprocess fixture: one Wine server per process"]
fn unified_prefix() {
    const AMD64: u16 = 0x8664;
    const PEB: u64 = 0x7ffd_0000;
    let (root, config) = fixture();
    std::fs::write(
        config.prefix.join("system.reg"),
        r"WINE REGISTRY Version 2

#arch=win64

[Software\\Native] 1

[Software\\Wow6432Node\\Guest] 1
",
    )
    .unwrap();
    let server = Server::start(&config, &Frozen).unwrap();
    let socket = server.socket_dir().unwrap();
    let mut runtime = Runtime(server, Writes::default());
    let rt = &mut runtime;
    let (mut parent, first) = Connection::connect(&socket, rt, Time::default()).unwrap();
    assert_eq!(first.machines, [AMD64, MACHINE_I386]);
    let info = call(
        rt,
        &mut parent,
        GetProcessInfoRequest {
            handle: u32::MAX,
            ..Default::default()
        },
        &[],
    );
    assert_eq!(info.machine, AMD64);
    assert!(open(rt, &mut parent, r"Classes\Wow6432Node", 0));
    assert!(open(rt, &mut parent, "Native", 0));
    assert!(!open(rt, &mut parent, "Guest", 0));

    let attributes = [0; 16];
    let debug = call(
        rt,
        &mut parent,
        CreateDebugObjRequest {
            access: 0x1f000f,
            ..Default::default()
        },
        &attributes,
    );
    assert_eq!(debug.header.error, 0);
    let (client, other) = UnixStream::pair().unwrap();
    send_fd(&parent.socket, first.tid, other.as_raw_fd()).unwrap();
    let process = call(
        rt,
        &mut parent,
        NewProcessRequest {
            debug: debug.handle,
            socket_fd: other.as_raw_fd(),
            access: 0x1fffff,
            machine: MACHINE_I386,
            ..Default::default()
        },
        &attributes,
    );
    assert_eq!(process.header.error, 0);
    let thread = call(
        rt,
        &mut parent,
        NewThreadRequest {
            process: process.handle,
            request_fd: -1,
            ..Default::default()
        },
        &attributes,
    );
    assert_eq!(thread.header.error, 0);
    let (mut child, second) = Connection::from_socket(client, rt, Time::default()).unwrap();
    assert_eq!(second.machines, first.machines);
    assert_eq!((second.pid, second.tid), (process.pid, thread.tid));
    let done = call(
        rt,
        &mut child,
        InitProcessDoneRequest {
            peb: PEB,
            ..Default::default()
        },
        &[],
    );
    assert_eq!(done.header.error, 0);
    let info = call(
        rt,
        &mut child,
        GetProcessInfoRequest {
            handle: u32::MAX,
            ..Default::default()
        },
        &[],
    );
    assert_eq!((info.machine, info.peb), (MACHINE_I386, PEB));
    // Wine writes BeingDebugged to both PEBs when the child finishes startup.
    assert_eq!(
        rt.1.0,
        [
            (second.unix_pid, PEB + 0x1000 + 2, vec![1]),
            (second.unix_pid, PEB + 2, vec![1])
        ]
    );
    assert!(open(rt, &mut child, "Guest", 0));
    assert!(!open(rt, &mut child, "Native", 0));
    assert!(open(rt, &mut child, "Native", 0x100)); // KEY_WOW64_64KEY
    failed_child_creation_preserves_handles(&config.prefix, runtime, child, second.tid);
    drop(parent);
    std::fs::remove_dir_all(root).unwrap();
}

// Drive NtCreateUserProcess through the i386 client's actual server mapping.
fn failed_child_creation_preserves_handles(
    prefix: &Path,
    runtime: Runtime,
    conn: Connection,
    tid: u32,
) {
    use crate::process::{Children, create_user_process};
    use adv_cpu::backend::{GuestExt, Prot};
    use adv_machine::{Machine, Outcome, layout::PARK_ADDR};

    let mut pe = [0u8; 512];
    pe[..2].copy_from_slice(b"MZ");
    pe[0x3c] = 0x80;
    pe[0x80..0x82].copy_from_slice(b"PE");
    pe[0x84..0x86].copy_from_slice(&crate::section::MACHINE_AMD64.to_le_bytes());
    pe[0x86] = 1;
    pe[0x94] = 240;
    pe[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
    pe[0x98 + 32..0x98 + 36].copy_from_slice(&4096u32.to_le_bytes());
    pe[0x98 + 56..0x98 + 60].copy_from_slice(&4096u32.to_le_bytes());
    std::fs::write(prefix.join("drive_c/wide.exe"), pe).unwrap();
    pe[0x84..0x86].copy_from_slice(&MACHINE_I386.to_le_bytes());
    pe[0x94] = 224;
    pe[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
    std::fs::write(prefix.join("drive_c/test.exe"), pe).unwrap();
    let dosdevices = prefix.join("dosdevices");
    std::fs::create_dir_all(&dosdevices).unwrap();
    if !dosdevices.join("c:").exists() {
        std::os::unix::fs::symlink("../drive_c", dosdevices.join("c:")).unwrap();
    }
    let mut machine = Machine::new(
        adv_cpu::Cpu::new(PARK_ADDR, false).unwrap(),
        crate::dispatch::Platform,
        adv_machine::Clock::virtual_time(),
    )
    .unwrap();
    let main = machine.spawn("main", PARK_ADDR, &[], 0x10000).unwrap();
    machine.ext.insert(Link::new(
        conn,
        Box::new(runtime),
        Time::default(),
        main,
        tid,
        &mut machine.sys,
    ));
    machine.ext.insert(crate::file::Files { dosdevices });
    machine.ext.insert(Children::default());
    machine
        .visit_context(Some(main), |env| {
            let base = env.sys.vm.alloc(env.cpu, 4096, Prot::RW).unwrap();
            let set_image = |env: &mut Env<'_>, path: &str| {
                let path: Vec<_> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
                env.cpu.write_u32(base + 0x38, path.len() as u32).unwrap();
                env.cpu.write_u32(base + 0x3c, base + 1024).unwrap();
                env.cpu.write(base + 1024, &path).unwrap();
            };
            set_image(env, r"C:\wide.exe");
            let handles = |env: &mut Env<'_>| {
                let (reply, _) = request(
                    env,
                    &mut GetSystemHandlesRequest::default(),
                    &[],
                    &mut [0; 4096],
                )
                .unwrap();
                assert_eq!(reply.header.error, 0);
                reply.count
            };
            let before = handles(env);
            let mut args = [
                base + 768,
                base + 772,
                0,
                0,
                0,
                0,
                0,
                0,
                base,
                0,
                base + 776,
            ];
            for _ in 0..130 {
                match create_user_process(env, &args) {
                    Outcome::Return(code) => {
                        assert_eq!(code, crate::status::INVALID_IMAGE_WIN_64);
                    }
                    _ => panic!("unexpected child startup"),
                }
            }
            // With inherited handles Wine retains the invalid console error
            // even though it allocates both process and startup-info handles.
            set_image(env, r"C:\test.exe");
            env.cpu.write_u32(base + 0x10, 0x7fff_fffc).unwrap();
            args[6] = 4; // PROCESS_CREATE_FLAGS_INHERIT_HANDLES
            match create_user_process(env, &args) {
                Outcome::Return(code) => assert_eq!(code, crate::status::INVALID_HANDLE),
                _ => panic!("unexpected child startup"),
            }
            assert!(env.ext.get::<Children>().pending.is_empty());
            assert_eq!(handles(env), before);
        })
        .unwrap();
}
