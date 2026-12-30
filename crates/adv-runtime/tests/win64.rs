//! Authored PE32+ executable, dispatcher and TLS directory.
#![cfg(unix)]
use adv_cpu::{GuestAbi, GuestVa};
use adv_machine::amd64::{Fault, Machine64, Placement, RSP, Stop64};
use adv_nt::{
    exception::amd64 as exception, image64::Images64, memory, process::amd64::Process64, status,
};
use adv_pe::{Pe64Image, dir};

const PREFERRED: u64 = 0x1_4000_0000;
const BASE: u64 = 0x2_4000_0000;

fn executable() -> Vec<u8> {
    let mut file = vec![0; 0x600];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"MZ");
    put(0x3c, &0x80u32.to_le_bytes());
    put(0x80, b"PE\0\0");
    put(0x84, &0x8664u16.to_le_bytes());
    put(0x86, &2u16.to_le_bytes());
    put(0x94, &240u16.to_le_bytes());
    let oh = 0x98;
    put(oh, &0x20bu16.to_le_bytes());
    put(oh + 24, &PREFERRED.to_le_bytes());
    for (offset, value) in [
        (16, 0x1000u32),
        (32, 4096),
        (36, 512),
        (56, 0x4000),
        (60, 512),
        (72, 0x10000),
        (80, 4096),
        (108, 16),
    ] {
        put(oh + offset, &value.to_le_bytes());
    }
    for (index, rva, size) in [
        (dir::TLS, 0x3000u32, 40u32),
        (dir::EXCEPTION, 0x3080, 12),
        (dir::BASERELOC, 0x30a0, 16),
    ] {
        put(oh + 112 + index * 8, &rva.to_le_bytes());
        put(oh + 116 + index * 8, &size.to_le_bytes());
    }
    for (i, name, rva, offset, flags) in [
        (0, b".text", 0x1000u32, 0x200u32, 0x6000_0020u32),
        (1, b".data", 0x3000, 0x400, 0xc000_0040),
    ] {
        let section = oh + 240 + i * 40;
        put(section, name);
        for (at, value) in [(8, 4096), (12, rva), (16, 512), (20, offset), (36, flags)] {
            put(section + at, &value.to_le_bytes());
        }
    }
    // Read TEB and PEB through GS, fault at address zero, then return 42.
    put(
        0x200,
        &[
            0x65, 0x48, 0x8b, 0x1c, 0x25, 0x30, 0, 0, 0, 0x65, 0x48, 0x8b, 0x34, 0x25, 0x60, 0, 0,
            0, 0x8b, 0, 0xb8, 42, 0, 0, 0, 0xc3,
        ],
    );
    // KiUserExceptionDispatcher skips the two-byte load in CONTEXT.Rip,
    // then calls the NtContinue service with R10 = CONTEXT.
    put(
        0x240,
        &[
            0x48, 0x83, 0x84, 0x24, 0xf8, 0, 0, 0, 2, 0x49, 0x89, 0xe2, 0xb8, 7, 0, 0, 0, 0x0f, 5,
        ],
    );
    for (at, rva) in [(0, 0x3040), (8, 0x3044), (16, 0x3050)] {
        put(0x400 + at, &(PREFERRED + rva).to_le_bytes());
    }
    put(0x420, &4u32.to_le_bytes());
    put(0x440, b"data");
    put(0x450, &u32::MAX.to_le_bytes());
    put(
        0x480,
        [0x1000u32, 0x101a, 0x3090]
            .map(u32::to_le_bytes)
            .as_flattened(),
    );
    put(0x4a0, [0x3000u32, 16].map(u32::to_le_bytes).as_flattened());
    put(
        0x4a8,
        [0xa000u16, 0xa008, 0xa010, 0]
            .map(u16::to_le_bytes)
            .as_flattened(),
    );
    file
}

fn word(m: &Machine64, at: u64) -> u64 {
    let mut bytes = [0; 8];
    m.vm.memory.read(at, &mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

// spec: NT-PROC-2, NT-SYS-7, WINE-THR-5
#[test]
fn pe32_plus_dispatches_a_guest_fault_and_continues_to_exit() {
    let file = executable();
    let image = Pe64Image::parse(&file).unwrap();
    for abi in [GuestAbi::MsX64, GuestAbi::SysV64] {
        let mut m = Machine64::new(32);
        let exit = m.vm.install_thunks(&[0]).unwrap();
        let mut images = Images64::default();
        let view = images
            .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
            .unwrap();
        assert_eq!(view.protection(GuestVa(BASE)), Some(memory::PAGE_READONLY));
        assert_eq!(view.protection(view.entry), Some(memory::PAGE_EXECUTE_READ));
        assert_eq!(
            view.protection(GuestVa(BASE + 0x3000)),
            Some(memory::PAGE_READWRITE)
        );
        assert_eq!(view.tls.unwrap().index_va, BASE + 0x3050);
        assert_eq!(word(&m, BASE + 0x3000), BASE + 0x3040);
        assert_eq!(word(&m, BASE + 0x3050), 0);
        assert!(m.vm.memory.write(BASE, &[1]).is_err());
        assert!(m.vm.memory.page_permissions(BASE + 0x2000).is_none());
        assert_eq!(
            images.lookup(GuestVa(BASE + 0x1012)).unwrap().1.unwind_data,
            0x3090
        );
        let process = Process64::new(&mut m.vm, images, GuestVa(BASE), 10, true).unwrap();
        assert_eq!(process.peb32.unwrap().0, process.peb.0 + 4096);
        let mut thread = process.start_thread(&mut m, 11, exit).unwrap();
        let teb = thread.teb.0;
        assert_eq!(
            word(&m, word(&m, word(&m, teb + 0x58))),
            u64::from_le_bytes(*b"data\0\0\0\0")
        );
        assert_eq!(word(&m, teb + 8), thread.stack.top.0);
        assert_eq!(word(&m, process.peb.0 + 16), BASE);
        let rsp = thread.stack.limit.0 + 512;
        m.state.regs[RSP] = rsp;
        m.vm.memory.write(rsp, &exit.0.to_le_bytes()).unwrap();
        m.abi = abi;
        let red = if abi == GuestAbi::SysV64 {
            thread.xstate = vec![0; 320];
            thread.xstate[0] = 4;
            m.vm.memory.write(rsp - 128, &[0x55; 128]).unwrap();
            128
        } else {
            0
        };
        let stop = m.run(8);
        assert!(matches!(stop, Stop64::Fault(Fault::Read(_))));
        assert_eq!((m.state.regs[3], m.state.regs[6]), (teb, process.peb.0));
        assert!(
            thread
                .deliver(&mut m, GuestVa(BASE + 0x1040), stop)
                .unwrap()
        );
        let frame = m.state.regs[RSP];
        assert_eq!(
            frame,
            (rsp - red - 0x5c0 - thread.xstate.len() as u64) & !63
        );
        assert_eq!(word(&m, teb + 16), frame & !4095);
        assert_eq!(
            word(&m, frame + exception::EXCEPTION_RECORD as u64),
            u64::from(status::ACCESS_VIOLATION)
        );
        assert_eq!(word(&m, frame + 0x590), BASE + 0x1012);
        if red != 0 {
            assert_eq!(word(&m, rsp - 128), u64::from_le_bytes([0x55; 8]));
        }
        assert_eq!(m.run(8), Stop64::Syscall(7));
        let context = GuestVa(m.state.regs[10]);
        assert_eq!(context.0, frame);
        let saved = m.state.clone();
        for (offset, bad) in [
            (0x3a, 0x10u64),
            (0x48, u64::MAX),
            (0x70, 1 << 40),
            (0x5c0, 1 << 17),
        ] {
            if offset == 0x5c0 && red == 0 {
                continue;
            }
            let original = word(&m, frame + offset);
            m.vm.memory
                .write(frame + offset, &bad.to_le_bytes())
                .unwrap();
            assert_eq!(
                thread.nt_continue(&mut m, context),
                Err(status::INVALID_PARAMETER)
            );
            assert_eq!(m.state, saved);
            m.vm.memory
                .write(frame + offset, &original.to_le_bytes())
                .unwrap();
        }
        let resume = if abi == GuestAbi::SysV64 {
            let copy = m.vm.allocate(Placement::TopDown, 4096).unwrap();
            let mut bytes = vec![0; exception::FRAME_SIZE + thread.xstate.len()];
            m.vm.memory.read(context.0, &mut bytes).unwrap();
            m.vm.memory.write(copy.0, &bytes).unwrap();
            copy
        } else {
            context
        };
        thread.nt_continue(&mut m, resume).unwrap();
        assert_eq!(
            (m.abi, m.state.regs[RSP], m.state.rip),
            (abi, rsp, BASE + 0x1014)
        );
        assert_eq!(m.run(5), Stop64::HostCall(0));
        assert_eq!(m.state.regs[0], 42);
    }
}

// spec: NT-PROC-2, NT-SYS-7
#[test]
fn nested_nt_continue_can_resume_the_outer_sysv_dispatch() {
    use adv_nt::context::amd64::{CONTEXT_ALL, CONTEXT_FLOATING_POINT, CONTEXT_INTEGER};

    let file = executable();
    let image = Pe64Image::parse(&file).unwrap();
    let mut m = Machine64::new(32);
    let mut images = Images64::default();
    images
        .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
        .unwrap();
    let process = Process64::new(&mut m.vm, images, GuestVa(BASE), 10, false).unwrap();
    let mut thread = process.start_thread(&mut m, 11, GuestVa(0)).unwrap();
    let dispatcher = GuestVa(BASE + 0x1040);
    let rsp = m.state.regs[RSP];
    m.abi = GuestAbi::SysV64;
    m.state.x87_tag = 0; // MMX aliases must retain their full physical tags.
    thread
        .deliver(&mut m, dispatcher, Stop64::Breakpoint)
        .unwrap();
    let outer = m.state.regs[RSP];
    assert_eq!(m.abi, GuestAbi::MsX64);
    m.state.x87_tag = 0xaaaa;
    thread
        .deliver(&mut m, dispatcher, Stop64::Breakpoint)
        .unwrap();
    let inner = GuestVa(m.state.regs[RSP]);
    assert!(inner.0 < outer);

    // Applying a register group from the outer frame must leave both
    // dispatches live. Their distinct full x87 tags identify each snapshot.
    m.state.regs[0] = 42;
    let flags = outer + 0x30;
    m.vm.memory
        .write(flags, &CONTEXT_INTEGER.to_le_bytes())
        .unwrap();
    thread.nt_continue(&mut m, GuestVa(outer)).unwrap();
    assert_eq!(m.state.regs[0], 0);
    assert_eq!(
        (m.abi, m.state.rip, m.state.regs[RSP], m.state.x87_tag),
        (GuestAbi::MsX64, dispatcher.0, inner.0, 0xaaaa)
    );

    m.vm.memory
        .write(flags, &CONTEXT_FLOATING_POINT.to_le_bytes())
        .unwrap();
    thread.nt_continue(&mut m, GuestVa(outer)).unwrap();
    assert_eq!(
        (m.abi, m.state.regs[RSP], m.state.x87_tag),
        (GuestAbi::MsX64, inner.0, 0)
    );
    m.vm.memory
        .write(flags, &CONTEXT_ALL.to_le_bytes())
        .unwrap();

    // Returning to the outer dispatcher's stack leaves it active.
    thread.nt_continue(&mut m, inner).unwrap();
    assert_eq!(
        (m.abi, m.state.regs[RSP], m.state.x87_tag),
        (GuestAbi::MsX64, outer, 0xaaaa)
    );
    thread
        .deliver(&mut m, dispatcher, Stop64::Breakpoint)
        .unwrap();
    let copy = m.vm.allocate(Placement::TopDown, 4096).unwrap();
    let mut bytes = [0; exception::FRAME_SIZE];
    m.vm.memory.read(outer, &mut bytes).unwrap();
    // Unwind one return slot in the copied outer CONTEXT.
    bytes[0x98..0xa0].copy_from_slice(&(rsp + 8).to_le_bytes());
    m.vm.memory.write(copy.0, &bytes).unwrap();
    thread.nt_continue(&mut m, copy).unwrap();
    assert_eq!(
        (m.abi, m.state.regs[RSP], m.state.x87_tag),
        (GuestAbi::SysV64, rsp + 8, 0)
    );

    // A later standalone continue must not find a stale outer dispatch.
    m.abi = GuestAbi::MsX64;
    thread.nt_continue(&mut m, GuestVa(outer)).unwrap();
    assert_eq!(m.abi, GuestAbi::MsX64);
}

// spec: NT-PROC-2, NT-SYS-2
#[test]
fn failed_guard_growth_and_thread_retirement_preserve_vm_ownership() {
    let file = executable();
    let image = Pe64Image::parse(&file).unwrap();
    let mut m = Machine64::new(10);
    let mut images = Images64::default();
    images
        .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
        .unwrap();
    let process = Process64::new(&mut m.vm, images, GuestVa(BASE), 10, false).unwrap();
    let mut previous = None;
    for tid in 1..=3 {
        let mut thread = process.start_thread(&mut m, tid, GuestVa(0)).unwrap();
        let vector = word(&m, thread.teb.0 + 0x58);
        let pages = [
            thread.stack.bottom.0,
            thread.teb.0,
            vector,
            word(&m, vector),
        ];
        if let Some(old) = previous {
            assert_eq!(pages, old);
        }
        previous = Some(pages);
        let limit = thread.stack.limit;
        let guard = limit.0 - 4096;
        let fault = m.vm.memory.write(guard, &[1]).unwrap_err();
        assert_eq!(
            thread
                .deliver(&mut m, GuestVa(0), Stop64::Fault(Fault::Write(fault)))
                .unwrap_err()
                .status,
            status::STACK_OVERFLOW
        );
        assert_eq!(thread.stack.limit, limit);
        assert_eq!(word(&m, thread.teb.0 + 16), limit.0);
        assert!(m.vm.is_guard(GuestVa(guard)));
        assert!(m.vm.memory.write(guard, &[1]).is_err());
        // A fault in the last guest page is an access violation, not a stack probe.
        let high = m.vm.memory.write(u64::MAX - 1, &[1]).unwrap_err();
        assert!(
            thread
                .deliver(&mut m, GuestVa(0), Stop64::Fault(Fault::Write(high)))
                .unwrap()
        );
        assert_eq!(
            word(&m, m.state.regs[RSP] + exception::EXCEPTION_RECORD as u64),
            u64::from(status::ACCESS_VIOLATION)
        );
        assert!(m.vm.is_guard(GuestVa(guard)));
        thread.retire(&mut m).unwrap();
        assert_eq!(m.state.gs_base, 0);
        assert!(
            pages
                .into_iter()
                .all(|at| m.vm.memory.page_permissions(at).is_none())
        );
    }
}

#[test]
fn ambiguous_runtime_functions_cannot_be_registered() {
    let mut m = Machine64::new(4);
    let mut images = Images64::default();
    for second in [0x1040, 0x1000] {
        let mut file = executable();
        let size = 0x98 + 116 + 8 * dir::EXCEPTION;
        file[size..size + 4].copy_from_slice(&24u32.to_le_bytes());
        file[0x480..0x498].copy_from_slice(
            [0x1000u32, 0x1100, 0x3090, second, 0x1050, 0x3090]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        let image = Pe64Image::parse(&file).unwrap();
        assert!(
            images
                .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
                .is_err()
        );
        assert!(images.lookup(GuestVa(BASE + 0x1040)).is_none());
    }
    m.vm.reserve(Placement::Fixed(GuestVa(BASE)), 4096).unwrap();
}

#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod offline {
    use adv_runtime::wine::session::migrate_prefix_to_win64;
    use std::{fs, os::unix::fs::symlink, path::Path};

    const MODULES: &str = "lib/wine/i386-windows";
    const MODULES64: &str = "lib/wine/x86_64-windows";
    const HIVES: [&str; 3] = ["system.reg", "user.reg", "userdef.reg"];

    // spec: WINE-SES-1, WINE-SES-3
    #[test]
    fn offline_cutover_preserves_data_links_and_the_original_after_failure() {
        let root = std::env::temp_dir().join(format!("adv-migrate-{}", std::process::id()));
        let dist = root.join("dist");
        let prefix = root.join("prefix");
        let drive = prefix.join("drive_c");
        let system = drive.join("windows/system32");
        let shared = [
            "Drivers/EtC/hosts",
            "Spool/file",
            "catroot/file",
            "CATROOT2/file",
            "LogFiles/file",
        ];
        for name in shared {
            let path = system.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, name).unwrap();
        }
        fs::write(system.join("Drivers/local.sys"), b"i386").unwrap();
        fs::create_dir_all(drive.join("users/Player")).unwrap();
        fs::write(drive.join("users/Player/save.dat"), b"save").unwrap();
        symlink("absent", drive.join("users/Player/link")).unwrap();
        let old =
            "WINE REGISTRY Version 2\n\n#arch=win32\n\n[Software\\\\Studio] 1\n\"Save\"=\"slot\"\n";
        for hive in HIVES {
            fs::write(prefix.join(hive), old).unwrap();
        }
        for d in [MODULES, MODULES64] {
            fs::create_dir_all(dist.join(d)).unwrap();
            fs::write(dist.join(d).join("ntdll.dll"), d).unwrap();
        }
        let devices = prefix.join("dosdevices");
        let external = root.join("outside");
        fs::create_dir(&external).unwrap();
        symlink("../drive_c", external.join("c:")).unwrap();
        symlink(&external, &devices).unwrap();
        assert!(
            migrate_prefix_to_win64(&prefix, &dist)
                .unwrap_err()
                .contains("dosdevices")
        );
        assert!(!root.join("prefix.win32").exists());
        fs::remove_file(&devices).unwrap();
        fs::create_dir(&devices).unwrap();
        symlink(&external, devices.join("c:")).unwrap();
        assert!(
            migrate_prefix_to_win64(&prefix, &dist)
                .unwrap_err()
                .contains("drive C")
        );
        fs::remove_file(devices.join("c:")).unwrap();
        symlink(&drive, devices.join("c:")).unwrap();
        assert!(
            migrate_prefix_to_win64(&prefix, &dist)
                .unwrap_err()
                .contains("drive C")
        );
        fs::remove_file(devices.join("c:")).unwrap();
        symlink("../drive_c", devices.join("c:")).unwrap();
        // The missing NLS tree fails after staging both module directories.
        assert!(migrate_prefix_to_win64(&prefix, &dist).is_err());
        assert!(!root.join("prefix.win32").exists());
        assert_eq!(fs::read_to_string(prefix.join("system.reg")).unwrap(), old);
        assert!(!drive.join("windows/syswow64").exists());
        fs::create_dir_all(dist.join("share/wine/nls")).unwrap();
        let barrier = std::sync::Barrier::new(8);
        let results = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        migrate_prefix_to_win64(&prefix, &dist)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut winners = results.into_iter().filter_map(Result::ok);
        let backup = winners.next().unwrap();
        assert!(winners.next().is_none());
        for hive in HIVES {
            let mut expected = old.replace("win32", "win64");
            if hive == "system.reg" {
                expected = expected.replace(r"Software\\Studio", r"Software\\Wow6432Node\\Studio");
            }
            assert_eq!(fs::read_to_string(prefix.join(hive)).unwrap(), expected);
            assert_eq!(fs::read_to_string(backup.join(hive)).unwrap(), old);
        }
        for (dir, modules) in [("system32", MODULES64), ("syswow64", MODULES)] {
            assert_eq!(
                fs::read_to_string(drive.join("windows").join(dir).join("ntdll.dll")).unwrap(),
                modules
            );
        }
        let wow = drive.join("windows/syswow64");
        for name in shared {
            assert_eq!(fs::read_to_string(system.join(name)).unwrap(), name);
            assert!(!wow.join(name).exists());
        }
        assert_eq!(fs::read(wow.join("Drivers/local.sys")).unwrap(), b"i386");
        assert_eq!(
            fs::canonicalize(backup.join("dosdevices/c:")).unwrap(),
            fs::canonicalize(backup.join("drive_c")).unwrap()
        );
        let save = "drive_c/users/Player/save.dat";
        assert_eq!(fs::read(prefix.join(save)).unwrap(), b"save");
        assert_eq!(
            fs::read_link(drive.join("users/Player/link")).unwrap(),
            Path::new("absent")
        );
        fs::write(prefix.join(save), b"new").unwrap();
        assert_eq!(fs::read(backup.join(save)).unwrap(), b"save");
        fs::remove_dir_all(root).unwrap();
    }
}

// ET_DYN with a constructor, a two-register SysV aggregate and variant-II TLS.
fn unix_object() -> Vec<u8> {
    let mut bytes = vec![0; 0x1200];
    let mut put = |at: usize, data: &[u8]| bytes[at..at + data.len()].copy_from_slice(data);
    put(0, b"\x7fELF\x02\x01\x01");
    put(16, &[3, 0, 62, 0, 1, 0, 0, 0]);
    put(32, &64u64.to_le_bytes());
    put(52, &[64, 0, 56, 0, 4, 0]);
    for (i, (kind, flags, at, size, mem, align)) in [
        (1u32, 5u32, 0u64, 0x400u64, 4096u64, 4096u64),
        (1, 6, 0x1000, 512, 4096, 4096),
        (2, 4, 0x180, 32, 32, 8),
        (7, 4, 0x1100, 8, 64, 16),
    ]
    .into_iter()
    .enumerate()
    {
        let ph = 64 + i * 56;
        put(ph, &kind.to_le_bytes());
        put(ph + 4, &flags.to_le_bytes());
        put(
            ph + 8,
            [at, at, 0, size, mem, align]
                .map(u64::to_le_bytes)
                .as_flattened(),
        );
    }
    put(0x180, [12u64, 0x200].map(u64::to_le_bytes).as_flattened());
    // Increment the module counter and return.
    put(0x200, &[0xff, 5, 0xfa, 0x0d, 0, 0, 0xc3]);
    // Return (RDI + FS:[-64], RSI + constructor counter).
    put(
        0x220,
        &[
            0x48, 0x89, 0xf8, 0x64, 0x48, 0x03, 0x04, 0x25, 0xc0, 0xff, 0xff, 0xff, 0x48, 0x89,
            0xf2, 0x48, 0x03, 0x15, 0xca, 0x0d, 0, 0, 0xc3,
        ],
    );
    put(0x1100, &23u64.to_le_bytes());
    bytes
}

// spec: NT-PROC-2, NT-PROC-4, NT-SYS-7, WINE-UNIX-1, WINE-THR-5
#[test]
fn parked_dispatch_survives_repeated_native_and_unix_thread_retirement() {
    use adv_unix::Elf64Session;
    let file = executable();
    let image = Pe64Image::parse(&file).unwrap();
    let mut m = Machine64::with_aperture(32, GuestVa(BASE), 1 << 20).unwrap();
    let mut images = Images64::default();
    images
        .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
        .unwrap();
    let mut elf = Elf64Session::default();
    let unix = elf
        .load(
            &mut m,
            "pair.so",
            &unix_object(),
            Placement::Fixed(GuestVa(BASE + 0x10000)),
            |_| None,
        )
        .unwrap();
    assert_eq!(word(&m, unix.0 + 0x1000), 1);
    let process = Process64::new(&mut m.vm, images, GuestVa(BASE), 42, true).unwrap();
    let exit = m.vm.install_thunks(&[55]).unwrap();
    let initial = m.vm.reservation_count();
    let mut active = process.start_thread(&mut m, 10, exit).unwrap();
    let main_tls = elf.init_thread(&mut m).unwrap();
    m.abi = GuestAbi::SysV64;
    m.state.x87_fip = BASE + 0x1012;
    m.state.x87_fdp = BASE + 0x3040;
    let dispatcher = GuestVa(BASE + 0x1040);
    active
        .deliver(&mut m, dispatcher, Stop64::Breakpoint)
        .unwrap();
    let outer = GuestVa(m.state.regs[RSP]);
    let saved = m.state.capture_architecture();
    let baseline = m.vm.reservation_count();
    for tid in 11..139 {
        let mut parked = process.create_thread(&mut m.vm, tid, exit).unwrap();
        let tls = elf.init_context(&mut m.vm, &mut parked).unwrap();
        assert!(elf.init_context(&mut m.vm, &mut parked).is_err());
        assert_eq!(m.state.capture_architecture(), saved);
        m.switch(&mut active, &mut parked).unwrap();
        // Probe a page and synchronize both TEB stack limits. A failed
        // publication must leave the guard in place and the CPU unchanged.
        let guard = GuestVa(active.stack.limit.0 - 4096);
        let error = m.vm.memory.write(guard.0, &[1]).unwrap_err();
        let probe = Stop64::Fault(Fault::Write(error));
        let companion = active.teb32.unwrap();
        m.vm.protect(companion, 4096, adv_machine::amd64::RX)
            .unwrap();
        let before = m.state.clone();
        assert_eq!(
            active
                .deliver(&mut m, dispatcher, probe)
                .unwrap_err()
                .status,
            status::ACCESS_VIOLATION
        );
        assert_eq!(m.state, before);
        assert!(m.vm.is_guard(guard));
        m.vm.protect(companion, 4096, adv_machine::amd64::RW)
            .unwrap();
        assert!(active.deliver(&mut m, dispatcher, probe).unwrap());
        assert_eq!(word(&m, active.teb.0 + 16), guard.0);
        assert_eq!(word(&m, companion.0 + 8) as u32, guard.0 as u32);
        let teb = active.teb.0;
        let teb32 = active.teb32.unwrap().0;
        assert_eq!(m.state.gs_base, teb);
        assert_eq!(word(&m, teb + 0x60), process.peb.0);
        assert_eq!(word(&m, teb + 0x48), u64::from(tid));
        assert_eq!(
            word(&m, teb32 + 0x30) as u32,
            process.peb32.unwrap().0 as u32
        );
        assert_eq!(word(&m, teb32 + 0x20), (u64::from(tid) << 32) | 42);
        assert_eq!(word(&m, teb + 0x180c) as u32, 0x2000);
        assert_eq!(word(&m, teb32 + 0xfdc) as i32, -0x2000);
        let block = word(&m, word(&m, teb + 0x58));
        assert_eq!(word(&m, block), u64::from_le_bytes(*b"data\0\0\0\0"));
        m.vm.memory.write(block, &[9]).unwrap();
        let fs = tls.fs.0;
        assert_eq!(m.state.fs_base, fs);
        assert_eq!(word(&m, word(&m, fs + 8) + 16), fs - 64);
        assert_eq!(word(&m, fs - 64), 23);
        m.vm.memory.write(fs - 64, &[7]).unwrap();
        let fault = m.run_until_exit();
        assert!(matches!(fault, Stop64::Fault(Fault::Read(_))));
        active.deliver(&mut m, dispatcher, fault).unwrap();
        assert_eq!(m.run_until_exit(), Stop64::Syscall(7));
        let address = GuestVa(m.state.regs[10]);
        active.nt_continue(&mut m, address).unwrap();
        assert_eq!(m.run_until_exit(), Stop64::HostCall(55));
        assert_eq!(m.state.regs[0], 42);
        m.switch(&mut active, &mut parked).unwrap();
        assert_eq!(m.state.capture_architecture(), saved);
        tls.retire(&mut m).unwrap();
        parked.thread.retire(&mut m).unwrap();
        assert_eq!(m.vm.reservation_count(), baseline);
        assert_eq!(word(&m, main_tls.fs.0 - 64), 23);
        for at in [teb, teb32, block, fs] {
            assert!(m.vm.memory.page_permissions(at).is_none());
        }
    }
    m.state.x87_fip = 0;
    m.state.x87_fdp = 0;
    active.nt_continue(&mut m, outer).unwrap();
    assert_eq!(
        (m.state.x87_fip, m.state.x87_fdp),
        (BASE + 0x1012, BASE + 0x3040)
    );
    assert_eq!(m.abi, GuestAbi::SysV64);
    main_tls.retire(&mut m).unwrap();
    active.retire(&mut m).unwrap();
    assert_eq!(m.vm.reservation_count(), initial);
}

#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod launch {
    use super::*;
    use adv_runtime::wine::session::{Config, Host, Session64, Stop};
    use adv_unix::sysv64::{Call, Class, Eightbyte};
    use std::time::{Duration, Instant};
    use std::{fs, os::unix::fs::symlink};

    #[allow(dead_code)]
    mod wine {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../adv-nt/tests/common/wine.rs"
        ));
    }

    fn service(name: &str) -> u32 {
        adv_nt::syscalls::SYSCALLS
            .iter()
            .position(|&(service, _)| service == name)
            .unwrap() as u32
    }

    fn native_ntdll() -> Vec<u8> {
        let mut file = executable();
        file[0x96..0x98].copy_from_slice(&0x2002u16.to_le_bytes());
        file[0xb0..0xb8].copy_from_slice(&(PREFERRED + 0x1000_0000).to_le_bytes());
        let tls = 0x98 + 112 + dir::TLS * 8;
        file[tls..tls + 8].fill(0);
        let exports = 0x98 + 112 + dir::EXPORT * 8;
        file[exports..exports + 8]
            .copy_from_slice([0x3100u32, 0x80].map(u32::to_le_bytes).as_flattened());
        file[0x510..0x528].copy_from_slice(
            [1u32, 1, 1, 0x3130, 0x3134, 0x3138]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        file[0x530..0x538]
            .copy_from_slice([0x1040u32, 0x3140].map(u32::to_le_bytes).as_flattened());
        let name = b"KiUserExceptionDispatcher\0";
        file[0x540..0x540 + name.len()].copy_from_slice(name);
        file[0x24d..0x251].copy_from_slice(&service("NtContinue").to_le_bytes());
        file[0x251..0x264].copy_from_slice(&[
            0xba, 0, 1, 0, 0, // mov edx, 100h (DL is zero, non-alertable)
            0xf6, 4, 0x25, 8, 3, 0xfe, 0x7f, 1, // test byte ptr [7ffe0308h], 1
            0x75, 2, 0x0f, 5, 0x0f, 0x0b, // jne ud2 / syscall / ud2
        ]);
        file
    }

    const DATA: u64 = PREFERRED + 0x3100;
    const IMPORTS: u64 = DATA + 0x100;
    const VTABLE: u64 = IMPORTS + 0x50;
    const RESULTS: u64 = DATA + 0x200;
    const FALLBACK: u64 = PREFERRED + 0x11f0;

    fn bind_imports(session: &mut Session64) {
        use adv_abi::guest::{
            GuestPtr64,
            ms_x64::{ReturnValue, direct},
        };
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};
        use std::{cell::RefCell, rc::Rc};

        let mut imports = Vec::new();
        for (id, name) in [
            "memset",
            "memcpy",
            "strlen",
            "EnterCriticalSection",
            "LeaveCriticalSection",
            "AcquireSRWLockExclusive",
            "ReleaseSRWLockExclusive",
        ]
        .into_iter()
        .enumerate()
        {
            let entry = session
                .register_direct(id as u32, direct::lookup(name).unwrap(), GuestVa(FALLBACK))
                .unwrap();
            imports.extend_from_slice(&entry.0.to_le_bytes());
        }
        let mut registry = adv_abi::Registry::default();
        adv_dx::dsound::register(&mut registry);
        let cpu = adv_cpu::Cpu::new(PARK_ADDR, false).unwrap();
        let mut owner = Machine::new(cpu, registry, Clock::real()).unwrap();
        owner.sys.set_process_identity(session.process.pid).unwrap();
        let mut heaps = adv_os::Heaps::default();
        heaps.process_heap = heaps.create(&mut owner.cpu, &mut owner.sys.vm).unwrap();
        owner.ext.insert(heaps);
        adv_dx::dsound::install(&mut owner).unwrap();
        owner.ext.get_mut::<adv_dx::dsound::Sound>().enabled = true;
        let fronts = Rc::new(RefCell::new(owner));
        for name in ["DirectSoundCreate8", "IDirectSound8::Release"] {
            let entry = session.register_dx(&fronts, "dsound.dll", name).unwrap();
            imports.extend_from_slice(&entry.0.to_le_bytes());
        }
        session.machine.vm.memory.write(IMPORTS, &imports).unwrap();

        // Only the final Release reaches this handler, with the caller's RCX.
        let edge = session
            .register_host_thunk(80, |call| {
                let this = call.state.regs[1];
                let header = GuestPtr64::<adv_abi::com::Header64>::new(this)
                    .read(call.space)
                    .unwrap();
                assert_eq!(header.vtable.addr(), VTABLE);
                assert_eq!(header.counter.read(call.space).unwrap(), 1);
                header.counter.write(call.space, 0).unwrap();
                call.finish(Some(ReturnValue::Rax(0)))
                    .map_err(|e| format!("{e:?}"))
            })
            .unwrap();
        session
            .machine
            .vm
            .memory
            .write(VTABLE + 16, &edge.0.to_le_bytes())
            .unwrap();
        session.bind_refcounts("d3d9.dll", GuestVa(VTABLE)).unwrap();
    }

    // Issue the native services from guest code, including the fifth and
    // sixth arguments above the four home slots. Store every returned status.
    fn vm_program() -> Vec<u8> {
        use iced_x86::code_asm::*;
        let mut file = executable();
        let mut a = CodeAssembler::new(64).unwrap();
        let mut stub = a.create_label();
        let call = |a: &mut CodeAssembler, name: &str, slot: i32| {
            a.mov(eax, service(name)).unwrap();
            a.call(stub).unwrap();
            a.mov(dword_ptr(rbx + slot), eax).unwrap();
        };
        a.sub(rsp, 56).unwrap();
        a.mov(rbx, DATA).unwrap();
        a.mov(rsi, IMPORTS).unwrap();
        a.mov(rdi, RESULTS).unwrap();
        a.mov(rax, qword_ptr(0x7ffe_0014u64)).unwrap();
        a.mov(qword_ptr(rbx + 0x78), rax).unwrap();
        a.mov(qword_ptr(rbx + 8), 4097i32).unwrap();
        a.mov(rdx, rbx).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.lea(r9, ptr(rbx + 8)).unwrap();
        a.mov(
            qword_ptr(rsp + 32),
            (memory::MEM_RESERVE | memory::MEM_COMMIT) as i32,
        )
        .unwrap();
        a.mov(qword_ptr(rsp + 40), memory::PAGE_READWRITE as i32)
            .unwrap();
        call(&mut a, "NtAllocateVirtualMemory", 0x60);

        // Build a Win64 interface in the allocation and call through its vtable.
        a.mov(rcx, qword_ptr(rbx)).unwrap();
        a.lea(rax, ptr(rsi + 0x50)).unwrap();
        a.mov(qword_ptr(rcx), rax).unwrap();
        a.lea(rax, ptr(rdi + 0x70)).unwrap();
        a.mov(qword_ptr(rcx + 8), rax).unwrap();
        a.mov(dword_ptr(rax), 1i32).unwrap();
        a.mov(dword_ptr(rax + 4), -1i32).unwrap();
        for (slot, result) in [(8, 0x60), (16, 0x64), (16, 0x68)] {
            a.mov(rcx, qword_ptr(rbx)).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + slot)).unwrap();
            a.mov(dword_ptr(rdi + result), eax).unwrap();
        }
        a.mov(rdx, rbx).unwrap();
        a.lea(r8, ptr(rbx + 8)).unwrap();
        a.mov(r9d, memory::PAGE_READONLY).unwrap();
        a.lea(rax, ptr(rbx + 16)).unwrap();
        a.mov(qword_ptr(rsp + 32), rax).unwrap();
        call(&mut a, "NtProtectVirtualMemory", 0x64);
        a.mov(rdx, qword_ptr(rbx)).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.lea(r9, ptr(rbx + 32)).unwrap();
        a.mov(qword_ptr(rsp + 32), 48i32).unwrap();
        a.lea(rax, ptr(rbx + 24)).unwrap();
        a.mov(qword_ptr(rsp + 40), rax).unwrap();
        call(&mut a, "NtQueryVirtualMemory", 0x68);
        a.mov(rdx, rbx).unwrap();
        a.lea(r8, ptr(rbx + 8)).unwrap();
        a.mov(r9d, memory::MEM_RELEASE).unwrap();
        call(&mut a, "NtFreeVirtualMemory", 0x6c);
        a.mov(edx, 1u32).unwrap();
        call(&mut a, "NtContinue", 0x70);
        // memset, memcpy and strlen, using their actual return values.
        a.mov(rcx, rdi).unwrap();
        a.mov(edx, 65u32).unwrap();
        a.mov(r8d, 5u32).unwrap();
        a.call(qword_ptr(rsi)).unwrap();
        a.mov(rdx, rax).unwrap();
        a.lea(rcx, ptr(rdi + 8)).unwrap();
        a.mov(r8d, 6u32).unwrap();
        a.call(qword_ptr(rsi + 8)).unwrap();
        a.mov(rcx, rax).unwrap();
        a.call(qword_ptr(rsi + 16)).unwrap();
        a.mov(qword_ptr(rdi + 16), rax).unwrap();

        // Read the owner while inside the critical section.
        a.mov(dword_ptr(rdi + 0x28), -1i32).unwrap();
        a.lea(rcx, ptr(rdi + 0x20)).unwrap();
        a.call(qword_ptr(rsi + 24)).unwrap();
        a.mov(rax, qword_ptr(rdi + 0x30)).unwrap();
        a.mov(qword_ptr(rdi + 0x18), rax).unwrap();
        a.lea(rcx, ptr(rdi + 0x20)).unwrap();
        a.call(qword_ptr(rsi + 32)).unwrap();

        // A second acquisition and a null strlen must reach the guest
        // fallback with RCX and the original return slot intact.
        for slot in [40, 40, 48] {
            a.lea(rcx, ptr(rdi + 0x48)).unwrap();
            a.call(qword_ptr(rsi + slot)).unwrap();
        }
        a.xor(ecx, ecx).unwrap();
        a.call(qword_ptr(rsi + 16)).unwrap();

        a.xor(ecx, ecx).unwrap();
        a.lea(rdx, ptr(rdi + 0x50)).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.call(qword_ptr(rsi + 56)).unwrap();
        a.mov(dword_ptr(rdi + 0x58), eax).unwrap();
        a.mov(rcx, qword_ptr(rdi + 0x50)).unwrap();
        a.call(qword_ptr(rsi + 64)).unwrap();
        a.mov(dword_ptr(rdi + 0x5c), eax).unwrap();

        a.mov(edx, 73u32).unwrap();
        call(&mut a, "NtTerminateProcess", 0x74);
        a.int3().unwrap();
        a.set_label(&mut stub).unwrap();
        a.mov(rcx, u64::MAX).unwrap(); // Current process.
        a.mov(r10, rcx).unwrap();
        a.test(byte_ptr(0x7ffe_0308u64), 1i32).unwrap();
        let mut unsupported = a.create_label();
        a.jnz(unsupported).unwrap();
        a.syscall().unwrap();
        a.ret().unwrap();
        a.set_label(&mut unsupported).unwrap();
        a.int3().unwrap();
        let code = a.assemble(PREFERRED + 0x1000).unwrap();
        let mut fallback = CodeAssembler::new(64).unwrap();
        fallback.inc(dword_ptr(rdi + 0x78)).unwrap();
        fallback.add(qword_ptr(rdi + 0x80), rcx).unwrap();
        fallback.ret().unwrap();
        let bytes = fallback.assemble(FALLBACK).unwrap();
        file[0x200..0x3f0][..code.len()].copy_from_slice(&code);
        file[0x3f0..0x400][..bytes.len()].copy_from_slice(&bytes);
        file
    }

    fn query_loop() -> Vec<u8> {
        use iced_x86::code_asm::*;
        let mut file = executable();
        let mut a = CodeAssembler::new(64).unwrap();
        let mut retry = a.create_label();
        let mut poll = a.create_label();
        a.mov(eax, dword_ptr(0x7ffe_0320u64)).unwrap();
        a.set_label(&mut poll).unwrap();
        a.cmp(eax, dword_ptr(0x7ffe_0320u64)).unwrap();
        a.je(poll).unwrap();
        a.mov(r10, u64::MAX).unwrap();
        a.mov(r8d, u32::MAX).unwrap(); // Invalid information class, no output buffer.
        a.set_label(&mut retry).unwrap();
        a.mov(eax, service("NtQueryVirtualMemory")).unwrap();
        a.syscall().unwrap();
        a.dec(edi).unwrap();
        a.jnz(retry).unwrap();
        a.ret().unwrap();
        let code = a.assemble(PREFERRED + 0x1000).unwrap();
        file[0x200..0x200 + code.len()].copy_from_slice(&code);
        file
    }

    // spec: WINE-SES-1, WINE-SES-3, WINE-SES-6, WINE-UNIX-1, WINE-SYS-9, WINE-TIME-1, NT-SYS-2, NT-SYS-7, A64-AMD64-1
    // spec: NAT-BODY-6, A64-CALL-6, PROC-MACH-8
    #[test]
    fn unified_native_entry_with_live_elf() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launch::native_server", "--ignored"])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "runs in a second process while the first has a live Wine server"]
    fn foreign_prefix() {
        let root = std::env::current_dir().unwrap();
        let config = Config {
            dist: &root.join("dist"),
            prefix: &root.join("prefix"),
            drive: Some(&root.join("other-drive")),
            locale: 0x409,
            fonts: "",
            exe: Some(&root.join("entry.exe")),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let result = Host::default().start_amd64(&config, |_, _| unreachable!());
        assert!(matches!(result, Err(message) if message.contains("Wine server lock")));
    }

    #[test]
    #[ignore = "one Wine server per process"]
    fn native_server() {
        let root = std::env::temp_dir().join(format!("adv-native-{}", std::process::id()));
        let dist = root.join("dist");
        let prefix = root.join("prefix");
        let template = dist.join("share/hitode/prefix");
        let exe = root.join("entry.exe");
        let config = Config {
            dist: &dist,
            prefix: &prefix,
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let mut host = Host::default();
        assert!(host.start_amd64(&config, |_, _| unreachable!()).is_err());
        // Boot the installed i386 Wine in a private unified distribution.
        let real = wine::dist();
        let native = dist.join("lib/wine/x86_64-windows");
        fs::create_dir_all(&native).unwrap();
        fs::write(native.join("ntdll.dll"), native_ntdll()).unwrap();
        fs::create_dir_all(&template).unwrap();
        for path in [
            "lib/wine/i386-windows",
            "lib/wine/i386-unix",
            "share/wine",
            "share/hitode/identity",
            "share/hitode/prefix/drive_c",
        ] {
            symlink(real.join(path), dist.join(path)).unwrap();
        }
        let actual = real.join("share/hitode/prefix");
        for hive in ["system.reg", "user.reg", "userdef.reg"] {
            fs::copy(actual.join(hive), template.join(hive)).unwrap();
        }
        let win32 = "WINE REGISTRY Version 2\n\n#arch=win32\n";
        let mut links = fs::read_to_string(actual.join("links.tsv")).unwrap();
        links.push_str(concat!(
            "drive_c/windows/system32/sub/legacy.dll\tntdll.dll\n",
            "drive_c/bin/native.dll\tx86_64-windows/ntdll.dll\n",
            "drive_c/bin/guest.dll\ti386-windows/ntdll.dll\n",
        ));
        fs::write(template.join("links.tsv"), links).unwrap();
        let mut file = executable();
        // The TLS callback seeds the exit code. The entry reads it through GS and PEB64.
        file[0x418..0x420].copy_from_slice(&(PREFERRED + 0x3068).to_le_bytes());
        file[0x468..0x470].copy_from_slice(&(PREFERRED + 0x1080).to_le_bytes());
        // Each guest entry touches the next guard then faults on a null load.
        // KiUserExceptionDispatcher skips the load with an edited NtContinue.
        file[0x280..0x297].copy_from_slice(&[
            0xc6, 0x84, 0x24, 0x00, 0xf0, 0xff, 0xff, 1, 0x31, 0xc0, 0x8b, 0, 0xc7, 0x81, 0x60,
            0x30, 0, 0, 42, 0, 0, 0, 0xc3,
        ]);
        file[0x200..0x220].copy_from_slice(&[
            0xc6, 0x84, 0x24, 0x00, 0xe0, 0xff, 0xff, 2, 0x31, 0xc0, 0x8b, 0, 0x65, 0x48, 0x8b, 4,
            0x25, 0x60, 0, 0, 0, 0x48, 0x8b, 0x40, 0x10, 0x8b, 0x80, 0x60, 0x30, 0, 0, 0xc3,
        ]);
        // Windows aggregate callee copies [RDX] to [RCX] and returns RCX.
        file[0x2a0..0x2b2].copy_from_slice(&[
            0x48, 0x8b, 2, 0x48, 0x89, 1, 0x48, 0x8b, 0x42, 8, 0x48, 0x89, 0x41, 8, 0x48, 0x89,
            0xc8, 0xc3,
        ]);
        fs::write(&exe, file).unwrap();
        fs::create_dir_all(&prefix).unwrap();
        fs::write(prefix.join("system.reg"), win32).unwrap();
        assert!(host.start_amd64(&config, |_, _| unreachable!()).is_err());
        assert_eq!(
            fs::read_to_string(prefix.join("system.reg")).unwrap(),
            win32
        );
        fs::remove_file(prefix.join("system.reg")).unwrap();
        let unix = GuestVa(PREFERRED + 0x10000);
        let mut session = host
            .start_amd64(&config, |m, elf| {
                elf.load(m, "pair.so", &unix_object(), Placement::Fixed(unix), |_| {
                    None
                })
                .map_err(|e| e.to_string())?;
                Ok(())
            })
            .unwrap();
        assert!(host.start_amd64(&config, |_, _| unreachable!()).is_err());
        let live_drive = prefix.join("dosdevices/c:");
        let before = fs::read_link(&live_drive).unwrap();
        let other_drive = root.join("other-drive");
        let other = Config {
            drive: Some(&other_drive),
            ..config
        };
        let result = Host::default().start_amd64(&other, |_, _| unreachable!());
        assert!(matches!(result, Err(message) if message.contains("already ran")));
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(&root)
                .args(["--exact", "launch::foreign_prefix", "--ignored"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read_link(&live_drive).unwrap(), before);
        assert!(!other_drive.exists());
        for hive in ["system.reg", "user.reg", "userdef.reg"] {
            assert!(
                fs::read_to_string(prefix.join(hive))
                    .unwrap()
                    .contains("#arch=win64")
            );
        }
        for (name, arch) in [
            ("bin/native.dll", "x86_64-windows"),
            ("bin/guest.dll", "i386-windows"),
            ("windows/system32/sub/legacy.dll", "x86_64-windows"),
            ("windows/syswow64/sub/legacy.dll", "i386-windows"),
        ] {
            assert_eq!(
                fs::canonicalize(prefix.join("drive_c").join(name)).unwrap(),
                fs::canonicalize(dist.join("lib/wine").join(arch).join("ntdll.dll")).unwrap()
            );
        }

        let m = &mut session.machine;
        let shared = u64::from(adv_nt::kuser::ADDRESS);
        assert_eq!(word(m, shared + 0x308), 0);
        assert_eq!(word(m, shared + 0x26c), 10);
        assert_eq!(word(m, shared + 0x26a) as u16, 9);
        assert_eq!(word(m, shared + 0x300), adv_machine::clock::QPC_FREQ);
        assert_ne!(word(m, shared + 0x14), 0);
        assert!(m.vm.memory.write(shared + 0x308, &[1]).is_err());
        assert_eq!(
            session
                .process
                .nt_protect_virtual_memory(&mut m.vm, shared, 1, memory::PAGE_READWRITE),
            Err(status::INVALID_PAGE_PROTECTION)
        );
        let aperture = m.vm.memory.aperture().unwrap();
        assert!(aperture.offset(GuestVa(m.state.rip), 20).is_some());
        assert!(aperture.offset(unix, 8192).is_some());
        let original = m.state.clone();
        let gate = m.vm.install_thunks(&[71]).unwrap();
        let pair = Class::Aggregate {
            size: 16,
            alignment: 8,
            eightbytes: &[Eightbyte::Integer, Eightbyte::Integer],
        };
        let out = PREFERRED + 0x3100;
        let input = PREFERRED + 0x3120;
        m.vm.memory
            .write(input, [19u64, 6].map(u64::to_le_bytes).as_flattened())
            .unwrap();
        m.state.regs[1] = out;
        m.state.regs[2] = input;
        let call = Call::enter_with_result(m, GuestVa(unix.0 + 0x220), gate, &[pair], false, pair)
            .unwrap();
        assert_eq!(m.run_until_exit(), Stop64::HostCall(71));
        call.finish(m).unwrap();
        assert_eq!((word(m, out), word(m, out + 8)), (42, 7));
        assert_eq!(m.state.regs[0], out);
        m.state = original.clone();
        m.abi = GuestAbi::SysV64;
        m.state.regs[7] = 11;
        m.state.regs[6] = 17;
        let call =
            Call::enter_with_result(m, GuestVa(PREFERRED + 0x10a0), gate, &[pair], false, pair)
                .unwrap();
        assert_eq!(m.run_until_exit(), Stop64::HostCall(71));
        call.finish(m).unwrap();
        assert_eq!((m.state.regs[0], m.state.regs[2]), (11, 17));
        m.state = original;
        let stack = session.thread.stack;
        assert_eq!(stack.top.0 - stack.limit.0, 2 * 4096);
        let frame = (m.state.regs[RSP] - exception::FRAME_SIZE as u64) & !63;
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(42)), "{stop:?}");
        assert_eq!(
            word(&session.machine, frame + exception::MACHINE_FRAME as u64),
            PREFERRED + 0x100a
        );
        assert_eq!(session.thread.stack.limit.0, stack.top.0 - 3 * 4096);
        assert_eq!(
            word(&session.machine, session.thread.teb.0 + 16),
            session.thread.stack.limit.0
        );
        assert!(matches!(session.run(), Stop::Exited(42)));
        drop(session);

        fs::write(&exe, vm_program()).unwrap();
        let mut session = host.start_amd64(&config, |_, _| Ok(())).unwrap();
        bind_imports(&mut session);
        let entry = session.machine.state.rip;
        let rsp = session.machine.state.regs[RSP];
        assert_eq!(session.warm_entries(&[entry, entry, DATA]), 1);
        assert!(session.observed_entries().is_empty());
        let count = session.machine.vm.reservation_count();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(73)), "{stop:?}");
        assert!(session.observed_entries().contains(&(entry, 1)));
        assert_eq!(session.machine.vm.reservation_count(), count);
        let m = &session.machine;
        assert_eq!(m.state.regs[RSP], rsp - 56 - 8);
        assert_ne!(word(m, DATA + 0x78), 0);
        assert_eq!(word(m, RESULTS + 8), u64::from_le_bytes(*b"AAAAA\0\0\0"));
        assert_eq!(word(m, RESULTS + 16), 5);
        assert_eq!(
            word(m, RESULTS + 0x18),
            word(m, session.thread.teb.0 + 0x48)
        );
        assert_eq!(word(m, RESULTS + 0x28), u64::from(u32::MAX));
        assert_eq!(word(m, RESULTS + 0x30), 0);
        assert_eq!(word(m, RESULTS + 0x48), 0);
        assert_ne!(word(m, RESULTS + 0x50), 0);
        assert_eq!(word(m, RESULTS + 0x58), 0);
        assert_eq!(word(m, RESULTS + 0x60), (1 << 32) | 2);
        assert_eq!(word(m, RESULTS + 0x68), 0);
        assert_eq!(word(m, RESULTS + 0x70) as u32, 0);
        assert_eq!(word(m, RESULTS + 0x78), 2);
        assert_eq!(word(m, RESULTS + 0x80), RESULTS + 0x48);
        assert_eq!(word(m, DATA + 0x10), u64::from(memory::PAGE_READWRITE));
        assert_eq!(word(m, DATA + 0x18), 48);
        assert_eq!(word(m, DATA + 0x20), word(m, DATA));
        assert_eq!(word(m, DATA + 0x38), 8192);
        assert_eq!(word(m, DATA + 0x44) as u32, memory::PAGE_READONLY);
        assert_eq!(word(m, DATA + 0x60), 0);
        assert_eq!(word(m, DATA + 0x68), 0);
        assert_eq!(word(m, DATA + 0x70), u64::from(status::NOT_SUPPORTED));
        drop(session);

        fs::write(&exe, query_loop()).unwrap();
        let mut session = host.start_amd64(&config, |_, _| Ok(())).unwrap();
        let budget = Duration::from_millis(30);
        session.machine.set_execution_budget(Some(budget));
        session.machine.state.regs[7] = 100_000;
        let start = Instant::now();
        assert!(matches!(session.run(), Stop::Paused));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!((1..100_000).contains(&session.machine.state.regs[7]));
        assert_eq!(session.machine.execution_budget(), Some(budget));
        session.machine.state.regs[7] = 1;
        assert!(matches!(
            session.run(),
            Stop::Exited(status::INVALID_INFO_CLASS)
        ));
        drop(session);
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }
}

// spec: NT-SYS-1, NT-SYS-2
#[test]
fn nt_operations_respect_sparse_holes_guard_ranges_and_target_identity() {
    use adv_machine::amd64::{GRANULE, PAGE, USER_END};
    use memory::{
        MEM_COMMIT, MEM_RESERVE, MEM_TOP_DOWN, PAGE_GUARD_READWRITE, PAGE_READONLY, PAGE_READWRITE,
    };
    let mut m = Machine64::new(8);
    let mut images = Images64::default();
    let file = executable();
    let image = Pe64Image::parse(&file).unwrap();
    let base = GuestVa(0x6000_0000);
    images
        .map(&mut m.vm, &image, Placement::Fixed(base))
        .unwrap();
    let mut p = Process64::new(&mut m.vm, images, base, 11, true).unwrap();
    assert_eq!(word(&m, p.peb32.unwrap().0 + 8), base.0);
    let vm = &mut m.vm;
    assert_eq!(
        p.nt_query_virtual_memory(vm, USER_END),
        Err(status::INVALID_PARAMETER)
    );
    assert_eq!(
        p.nt_query_virtual_memory(&Machine64::new(1).vm, base.0),
        Err(status::INVALID_HANDLE)
    );
    let reserve = MEM_RESERVE | MEM_TOP_DOWN;
    let alloc = p
        .nt_allocate_virtual_memory(vm, 0, GRANULE - 1, 0x1_0000_0000, reserve, PAGE_READWRITE)
        .unwrap();
    assert_eq!(alloc.end, 2 << 32);
    let at = alloc.start;
    assert_eq!(
        p.nt_allocate_virtual_memory(vm, 0, GRANULE, 1, reserve, PAGE_READWRITE)
            .unwrap()
            .end,
        1 << 31
    );
    assert_eq!(
        p.nt_allocate_virtual_memory(vm, 0, GRANULE, 22, reserve, PAGE_READWRITE),
        Err(0xc000_00f1)
    );
    assert_eq!(
        p.nt_allocate_virtual_memory(vm, 0, GRANULE, 0x1ffff, reserve, PAGE_READWRITE),
        Err(status::NO_MEMORY)
    );
    assert_eq!(
        p.nt_allocate_virtual_memory(vm, at + 1, 1, 0, MEM_RESERVE, PAGE_READONLY),
        Err(status::CONFLICTING_ADDRESSES)
    );
    p.nt_allocate_virtual_memory(vm, at + 1, PAGE, 0, MEM_COMMIT, PAGE_READWRITE)
        .unwrap();
    vm.memory.write(at, &[37]).unwrap();
    let before = p.nt_query_virtual_memory(vm, at + 1).unwrap();
    assert_eq!(before.size, 2 * PAGE);
    assert_eq!(before.encode()[24..32], (2 * PAGE).to_le_bytes());
    assert_eq!(
        p.nt_protect_virtual_memory(vm, at + PAGE, PAGE + 1, PAGE_READONLY),
        Err(status::NOT_COMMITTED)
    );
    assert_eq!(p.nt_query_virtual_memory(vm, at).unwrap(), before);
    assert_eq!(
        p.nt_protect_virtual_memory(vm, at + PAGE - 1, 2, PAGE_GUARD_READWRITE),
        Ok((at..at + 2 * PAGE, PAGE_READWRITE))
    );
    assert_eq!(
        p.nt_query_virtual_memory(vm, at).unwrap().protection,
        PAGE_GUARD_READWRITE
    );
    assert!(vm.take_guard(GuestVa(at)).unwrap());
    let mut data = [0];
    vm.memory.read(at, &mut data).unwrap();
    assert_eq!(data, [37]);
    assert_eq!(p.nt_query_virtual_memory(vm, at).unwrap().size, PAGE);
    assert!(vm.is_guard(GuestVa(at + PAGE)));
    assert_eq!(
        p.nt_protect_virtual_memory(vm, u64::MAX, 2, PAGE_READONLY),
        Err(status::INVALID_PARAMETER)
    );
    assert_eq!(
        p.nt_unmap_view_of_section(vm, GuestVa(at + 1)),
        Err(status::NOT_MAPPED_VIEW)
    );
    let count = vm.reservation_count();
    assert_eq!(
        p.nt_allocate_virtual_memory(vm, 0, 4 * PAGE, 0, reserve | MEM_COMMIT, PAGE_READWRITE),
        Err(status::NO_MEMORY)
    );
    assert_eq!(vm.reservation_count(), count);
    p.release_private(vm, GuestVa(at)).unwrap();
    assert!(!vm.is_guard(GuestVa(at + PAGE)));
    assert_eq!(
        p.nt_query_virtual_memory(vm, at).unwrap().allocation_base,
        GuestVa(0)
    );
    p.nt_unmap_view_of_section(vm, GuestVa(base.0 + 0x2000))
        .unwrap();
    assert!(p.images.lookup(GuestVa(base.0 + 0x1000)).is_none());
    assert!(vm.memory.page_permissions(base.0).is_none());
    assert_eq!(
        p.nt_unmap_view_of_section(vm, base),
        Err(status::NOT_MAPPED_VIEW)
    );
}

// spec: NT-SYS-1, NT-PROC-4
#[test]
fn failed_shared_image_mapping_releases_private_and_provider_pages() {
    use adv_machine::amd64::{MemoryError, PAGE, RW};
    let mut file = executable();
    let section = 0x98 + 240 + 40;
    let tls = 0x98 + 112 + dir::TLS * 8;
    file[tls..tls + 8].fill(0);
    file[section + 36..section + 40].copy_from_slice(&0xd000_0040u32.to_le_bytes());
    file[section + 8..section + 12].copy_from_slice(&0x2000u32.to_le_bytes());
    file[0x98 + 56..0x98 + 60].copy_from_slice(&0x5000u32.to_le_bytes());
    let image = Pe64Image::parse(&file).unwrap();
    let mut images = Images64::default();
    let mut m = Machine64::with_aperture(4, GuestVa(PREFERRED), 1 << 20).unwrap();
    let placement = Placement::Fixed(GuestVa(PREFERRED));
    assert!(matches!(
        images.map(&mut m.vm, &image, placement),
        Err(adv_nt::image64::Error::MissingSharedBacking)
    ));
    assert_eq!(m.vm.reservation_count(), 0);
    for fail in [true, false] {
        let result = images.map_with_shared(&mut m.vm, &image, placement, |memory, at, section| {
            assert_eq!(
                (section.rva, section.offset, section.size),
                (0x3000, 0, 8192)
            );
            assert_eq!(section.protection, memory::PAGE_READWRITE);
            memory.map_zeroed(at.0, PAGE, RW)?;
            if fail {
                return Err(MemoryError::HostMapping);
            }
            memory.map_zeroed(at.0 + PAGE, PAGE, RW)?;
            memory.write(at.0, &37u64.to_le_bytes())
        });
        if fail {
            assert!(result.is_err());
            assert_eq!(m.vm.reservation_count(), 0);
            assert!(images.view(GuestVa(PREFERRED)).is_none());
            for page in 0..5 {
                assert!(
                    m.vm.memory
                        .page_permissions(PREFERRED + page * PAGE)
                        .is_none()
                );
            }
        } else {
            assert_eq!(
                result.unwrap().protection(GuestVa(PREFERRED + 0x3000)),
                Some(memory::PAGE_READWRITE)
            );
            assert_eq!(word(&m, PREFERRED + 0x3000), 37);
            images
                .unmap(&mut m.vm, GuestVa(PREFERRED + 0x4001))
                .unwrap();
            assert_eq!(m.vm.reservation_count(), 0);
        }
    }
}

// spec: WINE-SYS-3
#[test]
fn packed_shared_offsets_follow_header_order_even_for_reversed_rvas() {
    use adv_machine::amd64::{PAGE, Permissions, RW};
    let mut file = executable();
    let headers = 0x98 + 240;
    let tls = 0x98 + 112 + dir::TLS * 8;
    file[tls..tls + 8].fill(0);
    for (i, flags) in [0xf000_0020u32, 0xd000_0040].into_iter().enumerate() {
        let at = headers + i * 40 + 36;
        file[at..at + 4].copy_from_slice(&flags.to_le_bytes());
    }
    file[headers..headers + 80].rotate_left(40);
    let image = Pe64Image::parse(&file).unwrap();
    let mut images = Images64::default();
    let mut m = Machine64::new(3);
    let view = images
        .map_with_shared(
            &mut m.vm,
            &image,
            Placement::Fixed(GuestVa(PREFERRED)),
            |memory, at, section| {
                let perm = Permissions {
                    execute: section.protection == memory::PAGE_EXECUTE_READWRITE,
                    ..RW
                };
                memory.map_zeroed(at.0, PAGE, perm)?;
                let value = [42u64, 97][(section.offset / PAGE) as usize];
                memory.write(at.0, &value.to_le_bytes())
            },
        )
        .unwrap();
    assert_eq!(
        view.protection(GuestVa(PREFERRED + 0x1000)),
        Some(memory::PAGE_EXECUTE_READWRITE)
    );
    assert_eq!(word(&m, PREFERRED + 0x1000), 97);
    assert_eq!(word(&m, PREFERRED + 0x3000), 42);
}
