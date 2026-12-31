//! What the drivers ask the wineserver for, against the server itself. A
//! process can run it once, so one test takes every step.
use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adv_nt::protocol::{REQUEST_NAMES, SetQueueFdRequest};
use adv_nt::server::{self, Connection, Link, Progress, Time};
use adv_wineserver::{Config, Server, State};

use super::*;

struct Stopped(Cell<u64>);

impl adv_wineserver::Clock for Stopped {
    fn monotonic(&self) -> u64 {
        self.0.get()
    }
    fn unix(&self) -> u64 {
        17_672_256_000_000_000 + self.0.get()
    }
}

struct Stepper(Rc<RefCell<Server>>, Rc<Stopped>);

impl Progress for Stepper {
    fn run_server(&mut self, _: Time) {
        let state = self.0.borrow_mut().step(self.1.as_ref());
        assert!(matches!(state, State::Waiting(_)));
    }
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Connect the process's first thread, and give its id.
fn connect(world: &mut World, root: &Path) -> u32 {
    let nls = root.join("install/share/wine/nls");
    std::fs::create_dir_all(root.join("prefix")).unwrap();
    std::fs::create_dir_all(&nls).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/wine/nls/l_intl.nls");
    std::fs::copy(source, nls.join("l_intl.nls")).unwrap();
    let clock = Rc::new(Stopped(Cell::new(0)));
    let config = Config {
        prefix: root.join("prefix"),
        server_dir: root.join("server"),
        install: root.join("install"),
        debug: 0,
    };
    let server = Server::start(&config, clock.as_ref()).unwrap();
    let socket = server.socket_dir().unwrap();
    let mut progress = Stepper(Rc::new(RefCell::new(server)), clock);
    let (connection, first) = Connection::connect(&socket, &mut progress, Time::default()).unwrap();
    let services = &mut world.services;
    services.pid = first.pid;
    let progress = Box::new(progress);
    let link = Link::new_in(
        connection,
        progress,
        Time::default(),
        0,
        first.tid,
        services,
    );
    world.ext.insert(link);
    first.tid
}

/// Make server request `name`, and give the first word of its answer.
fn request(world: &mut World, name: &str, words: &[u32], data: &str) -> u32 {
    let number = REQUEST_NAMES.iter().position(|&request| request == name);
    let mut fixed = [0; 64];
    fixed[..4].copy_from_slice(&(number.unwrap() as u32).to_ne_bytes());
    for (index, word) in words.iter().enumerate() {
        fixed[12 + 4 * index..16 + 4 * index].copy_from_slice(&word.to_ne_bytes());
    }
    let data: Vec<u8> = data.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let link = world.ext.get_mut::<Link>();
    link.call_raw_service(0, &mut fixed, &[&data], &mut [])
        .unwrap();
    let word = |at: usize| u32::from_ne_bytes(fixed[at..at + 4].try_into().unwrap());
    assert_eq!(word(0), 0, "{name}");
    word(8)
}

// spec: WINE-IN-1 WINE-AUD-1
#[test]
fn amd64_drivers_share_the_processs_server() {
    let name = format!("adv-drv-win64-{}", std::process::id());
    let root = Directory(std::env::temp_dir().join(name));
    let mut world = World::without_queue();
    let tid = connect(&mut world, &root.0);
    a_threads_first_window_registers_its_queue(&mut world, tid);
    a_released_stream_waits_for_its_timer_thread(&mut world);
}

fn a_threads_first_window_registers_its_queue(world: &mut World, tid: u32) {
    let table = world.attach();
    let station = r"\Windows\WindowStations\DriverStation";
    let station = request(world, "create_winstation", &[0, 0x1000_0000, 0, 0], station);
    request(world, "set_process_winstation", &[station], "");
    let desktop = [0x8000_0000, 0x1000_0000, 0];
    let desktop = request(world, "create_desktop", &desktop, "DriverDesktop");
    request(world, "set_thread_desktop", &[desktop], "");
    assert!(!adv_wineserver::has_queue(tid));

    assert_eq!(world.driver(table, "CreateWindow", &[HWND]), 1);
    assert!(adv_wineserver::has_queue(tid));
    let window = crate::user::window(&world.ext, HWND as u32);
    assert!(window.is_some());
    // The server watches the driver's end: a queue takes one descriptor.
    let (read, _write) = std::io::pipe().unwrap();
    let mut env = ServiceEnv {
        context: 0,
        vm: &mut world.guest.vm,
        services: &mut world.services,
        ext: &mut world.ext,
        thunk: 0,
    };
    let handle = server::fd_to_handle_service(&mut env, read.as_raw_fd(), 0x8010_0000).unwrap();
    let mut again = SetQueueFdRequest {
        handle,
        ..Default::default()
    };
    let (reply, _) = server::request_service(&mut env, &mut again, &[], &mut []).unwrap();
    const ACCESS_DENIED: u32 = 0xc000_0022;
    assert_eq!(reply.header.error, ACCESS_DENIED);
    server::close_service(&mut env, handle).unwrap();
    // The thread's next window needs no other.
    assert_eq!(world.driver(table, "CreateWindow", &[HWND + 2]), 1);
}

fn a_released_stream_waits_for_its_timer_thread(world: &mut World) {
    const TIMER: CtxId = 1;
    let (args, out, format) = (world.data, world.data + 0x200, world.data + 0x100);
    world.write_words(format, &[3 | 2 << 16, 44100, 44100 * 8, 8 | 32 << 16, 0]);
    let create = [
        (32, 300_000),
        (40, 100_000),
        (48, format),
        (64, out),
        (72, out + 8),
    ];
    world.write_fields(args, &create);
    world.audio(4, args);
    assert_eq!(world.u32(args + 56), 0);
    let stream = world.u64(out + 8);
    world.write_fields(args, &[(0, stream), (8, 441), (16, out + 16)]);
    world.audio(10, args);
    let data = world.u64(out + 16);
    let readable = |world: &World| world.guest.vm.memory.read(data, &mut [0]).is_ok();
    assert!(readable(world));

    // timer_loop, on a thread of its own, sleeps until the next period.
    let timer_args = world.data + 0x400;
    world.write_fields(timer_args, &[(0, stream)]);
    let stack = Stack64::new(&mut world.guest.vm, 0x2_0000, 0x1_0000).unwrap();
    let rsp = stack.top.0 - 0x108;
    world.write_u64(rsp, world.returned.0);
    let entries = world.drivers.audio_table.0;
    let mut state = Amd64State::new(world.u64(entries + 8 * 9));
    (state.regs[7], state.regs[RSP]) = (timer_args, rsp);
    state.abi = GuestAbi::SysV64;
    state.gs_base = world.guest.state.gs_base;
    let releasing = std::mem::replace(&mut world.guest.state, state);
    assert_eq!(world.guest.run(10), Stop64::HostCall(TRAP));
    let flow = handle(&mut world.guest, &mut world.services, &mut world.ext, TIMER)
        .unwrap()
        .unwrap();
    assert!(matches!(flow, Flow::Block { .. }), "{flow:?}");
    let timer = std::mem::replace(&mut world.guest.state, releasing);

    // release_stream { stream, timer_thread, result }. The server only needs
    // to know the handle, so a pipe's stands for the thread's.
    let (read, _write) = std::io::pipe().unwrap();
    let thread = {
        let mut env = ServiceEnv {
            context: 0,
            vm: &mut world.guest.vm,
            services: &mut world.services,
            ext: &mut world.ext,
            thunk: 0,
        };
        server::fd_to_handle_service(&mut env, read.as_raw_fd(), 0x8010_0000).unwrap()
    };
    world.write_fields(args, &[(0, stream), (8, thread.into()), (16, 5)]);
    let rsp = world.stack.top.0 - 0x208;
    world.write_u64(rsp, world.returned.0);
    let state = &mut world.guest.state;
    (state.regs[7], state.regs[RSP]) = (args, rsp);
    state.abi = GuestAbi::SysV64;
    state.rip = pointer(&world.guest.vm.memory, entries + 8 * 5).unwrap();
    assert_eq!(world.guest.run(10), Stop64::HostCall(TRAP));
    let flow = handle(&mut world.guest, &mut world.services, &mut world.ext, 0);
    assert_eq!(flow, Ok(Some(Flow::Run)));
    let wait = fakes().position(|name| name == "NtWaitForSingleObject");
    let wait = Stop64::HostCall(FAKE + wait.unwrap() as u32);
    assert_eq!(world.guest.run(100), wait);
    // While it waits, the stream outlives the timer's last turn.
    assert!(readable(world));
    let releasing = std::mem::replace(&mut world.guest.state, timer);
    let flow = resume(
        &mut world.guest,
        &mut world.services,
        &mut world.ext,
        TIMER,
        WakeReason::Timeout,
    );
    assert_eq!(flow, Ok(Flow::Run));
    assert_eq!(world.guest.state.regs[0], 0);
    assert_eq!(world.guest.run(10), Stop64::HostCall(RETURNED));
    assert!(readable(world));

    world.guest.state = releasing;
    world.calls();
    world.stand_in("NtWaitForSingleObject");
    assert_eq!(world.calls()[0].1[..3], [thread.into(), 0, 0]);
    world.finish();
    assert_eq!(world.guest.state.regs[0], 0);
    assert_eq!(world.u32(args + 16), 0);
    assert!(!readable(world));
    // The thread's handle went with the stream.
    let mut env = ServiceEnv {
        context: 0,
        vm: &mut world.guest.vm,
        services: &mut world.services,
        ext: &mut world.ext,
        thunk: 0,
    };
    assert!(server::close_service(&mut env, thread).is_err());
}
