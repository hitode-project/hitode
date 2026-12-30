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
    for test in ["new_prefix", "unified_prefix"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("server::wow64::{test}"), "--ignored"])
            .status()
            .unwrap();
        assert!(status.success());
    }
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
                    Outcome::Return(code) => assert_eq!(code, crate::status::NOT_SUPPORTED),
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
