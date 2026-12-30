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
        let backup = migrate_prefix_to_win64(&prefix, &dist).unwrap();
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
