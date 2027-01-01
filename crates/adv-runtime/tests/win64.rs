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

fn managed_executable() -> Vec<u8> {
    let mut file = executable();
    let oh = 0x98;
    file[oh + 16..oh + 20].fill(0);
    let directory = oh + 112 + 8 * dir::CLR;
    file[directory..directory + 4].copy_from_slice(&0x3100u32.to_le_bytes());
    file[directory + 4..directory + 8].copy_from_slice(&72u32.to_le_bytes());
    file[0x500..0x504].copy_from_slice(&72u32.to_le_bytes());
    file[0x504..0x508].copy_from_slice(&[2, 0, 5, 0]);
    file[0x510] = 1; // COMIMAGE_FLAGS_ILONLY
    file
}

// spec: WINE-SYS-3
#[test]
fn only_managed_pe32_sections_can_use_the_native_clr_loader() {
    let mut file = managed_executable();
    let oh = 0x98;
    file[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
    file[0x94..0x96].copy_from_slice(&224u16.to_le_bytes());
    file[oh..oh + 2].copy_from_slice(&0x10bu16.to_le_bytes());
    file[oh + 28..oh + 32].copy_from_slice(&0x400000u32.to_le_bytes());
    file.copy_within(oh + 108..oh + 320, oh + 92);
    file[0x506] = 0; // Older IL-only libraries use runtime 2.0.
    let image = Pe64Image::parse_il_only_pe32(&file).unwrap();
    let mut machine = Machine64::new(32);
    let mut images = Images64::default();
    let view = images
        .map(&mut machine.vm, &image, Placement::Fixed(GuestVa(BASE)))
        .unwrap();
    assert!(view.il_only);
    assert_eq!(word(&machine, BASE + oh as u64) as u16, 0x10b);
    file[0x510] = 0;
    assert!(Pe64Image::parse_il_only_pe32(&file).is_err());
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
    let mut m = Machine64::new(14);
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
    // Identical [begin, end) records emitted by MSVC /OPT:ICF collapse cleanly.
    let mut folded = executable();
    let size = 0x98 + 116 + 8 * dir::EXCEPTION;
    folded[size..size + 4].copy_from_slice(&24u32.to_le_bytes());
    folded[0x480..0x498].copy_from_slice(
        [0x1000u32, 0x1100, 0x3090, 0x1000, 0x1100, 0x3098]
            .map(u32::to_le_bytes)
            .as_flattened(),
    );
    let image = Pe64Image::parse(&folded).unwrap();
    images
        .map(&mut m.vm, &image, Placement::Fixed(GuestVa(BASE)))
        .unwrap();
    assert_eq!(
        images.lookup(GuestVa(BASE + 0x1040)).unwrap().1.begin_rva,
        0x1000
    );
    images.unmap(&mut m.vm, GuestVa(BASE)).unwrap();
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
            let converted = fs::read_to_string(prefix.join(hive)).unwrap();
            assert!(converted.starts_with(&expected), "{converted}");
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
        assert_eq!(word(&m, fs + 64), teb);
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

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn isolated(test: &str) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success(), "{test}: {status}");
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn native_wine() -> Option<(std::path::PathBuf, u32)> {
        let dist = wine::dist();
        let modules = dist.join("lib/wine/x86_64-windows");
        if !modules.try_exists().unwrap() {
            eprintln!("skipped Win64 loader probes for i386-only Wine distribution");
            return None;
        }
        let bytes =
            fs::read(modules.join("ntdll.dll")).expect("Win64 distribution needs ntdll.dll");
        let ntdll = Pe64Image::parse(&bytes).unwrap();
        let exports = ntdll.exports().unwrap();
        let loader = exports
            .iter()
            .find(|e| e.name.as_deref() == Some("LdrInitializeThunk"))
            .expect("Win64 ntdll.dll must export LdrInitializeThunk");
        let adv_pe::ExportTarget::Rva(rva) = loader.target else {
            panic!("forwarded LdrInitializeThunk")
        };
        Some((dist, rva))
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn compile(name: &str, arch: &str, exe: &std::path::Path) {
        let mut cc = std::process::Command::new(format!("{arch}-w64-mingw32-gcc"));
        cc.arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/{name}.c")))
            .arg("-o")
            .arg(exe)
            .arg("-lgdi32")
            .arg("-mwindows");
        if cfg!(feature = "gpu") && name == "win64_window" {
            cc.args(["-DPROBE_D3D9", "-ld3d9"]);
        }
        if name == "win64_parts" {
            cc.args(["-ld3d9", "-lole32", "-lstrmiids", "-luuid"]);
        }
        if name == "win64_bcrypt" {
            cc.arg("-lbcrypt");
        }
        assert!(cc.status().unwrap().success(), "compiling {name}");
    }

    // spec: WINE-SYS-4, WINE-SES-12, NT-PROC-2, PROC-ISO-1, PROC-MEM-1, PROC-CLOCK-2, A64-AMD64-1
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn mixed_process_startup() {
        isolated("launch::mixed_process_startup_child");
    }

    // spec: WINE-SYS-4, WINE-SES-12, NT-PROC-2, PROC-ISO-1, PROC-MEM-1, PROC-CLOCK-2, A64-AMD64-1
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn mixed_process_startup_child() {
        use adv_runtime::wine::session::SessionOptions;
        let Some((dist, _)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-family64-{}", std::process::id()));
        let game = root.join("game");
        fs::create_dir_all(game.join("work")).unwrap();
        let mut host = Host::default();
        compile("win64_family", "i686", &game.join("probe32.exe"));
        compile("win64_family", "x86_64", &game.join("probe64.exe"));
        for (parent, args, expected) in [
            (64, "32", 0),
            (32, "64", 0),
            (64, "64", 0),
            (64, "32 handoff", 73),
            (32, "launcher", 75),
            (32, "sysnative", 0),
            (32, "siblings", 0),
            (64, "sync32", 0),
            (64, "high", 0),
        ] {
            if args == "sysnative" {
                fs::copy(
                    game.join("probe64.exe"),
                    root.join("prefix/drive_c/windows/system32/wideprobe.exe"),
                )
                .unwrap();
            }
            let exe = game.join(format!("probe{parent}.exe"));
            let config = Config {
                dist: &dist,
                prefix: &root.join("prefix"),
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
            let options = SessionOptions {
                main_arguments: args.into(),
                ..Default::default()
            };
            let budget = Duration::from_secs(180);
            let (stop, count, fallbacks) = if parent == 64 {
                let mut session = host
                    .start_amd64_with_options(&config, options, |_, _| Ok(()))
                    .unwrap();
                session.machine.set_execution_budget(Some(budget));
                (
                    session.run(),
                    session.processes_spawned,
                    session.interpreter_fallbacks(),
                )
            } else {
                let mut session = host
                    .start(
                        &config,
                        adv_sync::WakeEvent::new().unwrap(),
                        &options,
                        |_| Ok(()),
                    )
                    .unwrap();
                (
                    session.run(Instant::now() + budget),
                    session.processes_spawned,
                    session.interpreter_fallbacks(),
                )
            };
            assert!(
                matches!(stop,Stop::Exited(code) if code==expected),
                "{parent} -> {args}: {stop:?} count {count}"
            );
            assert_eq!(count, if args == "siblings" { 3 } else { 2 });
            assert_eq!(fallbacks, 0);
            if matches!(args, "32" | "64" | "32 handoff" | "sysnative") {
                assert_eq!(fs::read(game.join("result")).unwrap(), b"child");
                fs::remove_file(game.join("result")).unwrap();
            }
        }

        // A timed delay can skip only after the host releases its input, and
        // single-process Session64 must clear INTERRUPT before consulting the
        // real WakeEvent + KeyState skip predicate.
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let held = Arc::new(AtomicBool::new(true));
        let wake = adv_sync::WakeEvent::new().unwrap();
        let keys = Arc::new(adv_sync::input::KeyState::default());
        keys.set(0x11, true);
        wake.signal();
        let mut options = adv_runtime::wine::session::Win64Options::from(SessionOptions {
            main_arguments: "delay".into(),
            ..Default::default()
        });
        let pending_input = wake.interrupt_flag();
        let skip_keys = keys.clone();
        options.wake = Some(wake);
        options.time_skip = Some(Arc::new(move |startup_poll| {
            pending_input.load(Ordering::Acquire) & adv_sync::pending::INTERRUPT == 0
                && (startup_poll
                    || [0x11, 0xa2, 0xa3]
                        .iter()
                        .any(|key| skip_keys.get(*key) & 0x80 != 0))
        }));
        let state = held.clone();
        options.held_input = Some(Arc::new(move || state.load(Ordering::Acquire)));
        let config = Config {
            dist: &dist,
            prefix: &root.join("prefix"),
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(&game.join("probe64.exe")),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let mut session = host
            .start_amd64_with_options(&config, options, |_, _| Ok(()))
            .unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(2)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        held.store(false, Ordering::Release);
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "time skip: {stop:?}");
        assert_eq!(session.interpreter_fallbacks(), 0);
        drop(session);
        // Hand off to the only remaining process. Its 30-second delay must
        // use the same live host intent regardless of which loader it used.
        for (parent, child) in [(64, 32), (32, 64), (64, 64)] {
            let exe = game.join(format!("probe{parent}.exe"));
            let config = Config {
                exe: Some(&exe),
                ..config
            };
            let options = SessionOptions {
                main_arguments: format!("delay{child}"),
                ..Default::default()
            };
            let budget = Duration::from_secs(8);
            held.store(true, Ordering::Release);
            let state = held.clone();
            let input = Arc::new(move || state.load(Ordering::Acquire));
            let stop = if parent == 64 {
                let mut options = adv_runtime::wine::session::Win64Options::from(options);
                options.time_skip = Some(Arc::new(|_| true));
                options.held_input = Some(input);
                let mut session = host
                    .start_amd64_with_options(&config, options, |_, _| Ok(()))
                    .unwrap();
                session
                    .machine
                    .set_execution_budget(Some(Duration::from_secs(2)));
                assert!(matches!(session.run(), Stop::Paused));
                held.store(false, Ordering::Release);
                session.machine.set_execution_budget(Some(budget));
                session.run()
            } else {
                let mut session = host
                    .start(
                        &config,
                        adv_sync::WakeEvent::new().unwrap(),
                        &options,
                        |_| Ok(()),
                    )
                    .unwrap();
                session.set_time_skip_source(Some(Arc::new(|_| true)), Some(input));
                assert!(matches!(
                    session.run(Instant::now() + Duration::from_secs(2)),
                    Stop::Paused
                ));
                held.store(false, Ordering::Release);
                session.run(Instant::now() + budget)
            };
            assert!(
                matches!(stop, Stop::Exited(0)),
                "{parent} -> {child}: {stop:?}"
            );
        }
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    /// The i386 half of an installation, as the app bundles it. The bundled
    /// one has a win32 template, which `ADV_WINE_BUNDLED_DIST` can supply.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn bundled(unified: &std::path::Path) -> std::path::PathBuf {
        std::env::var_os("ADV_WINE_BUNDLED_DIST").map_or_else(|| unified.to_owned(), Into::into)
    }

    /// Make `view` an installation of `bundled`'s i386 half and, if given, the
    /// 64-bit half of `layer`, out of links as the app does.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn assemble(
        view: &std::path::Path,
        bundled: &std::path::Path,
        layer: Option<&std::path::Path>,
    ) {
        for folder in ["lib/wine", "share/hitode/identity"] {
            fs::create_dir_all(view.join(folder)).unwrap();
        }
        let link = |from: &std::path::Path, name: &str| {
            symlink(from.join(name), view.join(name)).unwrap();
        };
        for name in ["lib/wine/i386-windows", "lib/wine/i386-unix"] {
            link(bundled, name);
        }
        let template = layer.unwrap_or(bundled);
        link(template, "share/wine");
        link(template, "share/hitode/prefix");
        for entry in fs::read_dir(bundled.join("share/hitode/identity")).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                let name = entry.file_name().into_string().unwrap();
                link(bundled, &format!("share/hitode/identity/{name}"));
            }
        }
        if let Some(layer) = layer {
            for name in [
                "lib/wine/x86_64-windows",
                "lib/wine/x86_64-unix",
                "share/hitode/identity/x86_64-windows",
            ] {
                link(layer, name);
            }
        }
    }

    /// Run the program at `exe`, of the given width, to its exit code.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn exit_code(host: &mut Host, config: &Config<'_>, wide: bool, args: &str) -> (u32, u32) {
        use adv_runtime::wine::session::SessionOptions;
        let options = SessionOptions {
            main_arguments: args.into(),
            ..Default::default()
        };
        let budget = Duration::from_secs(90);
        let (stop, refused) = if wide {
            let mut session = host
                .start_amd64_with_options(config, options.with_graphics(), |_, _| Ok(()))
                .unwrap();
            session.machine.set_execution_budget(Some(budget));
            (session.run(), None)
        } else {
            let mut session = host
                .start(
                    config,
                    adv_sync::WakeEvent::new().unwrap(),
                    &options,
                    |_| Ok(()),
                )
                .unwrap();
            let stop = session.run(Instant::now() + budget);
            (stop, session.frames_since_refused_child())
        };
        let Stop::Exited(code) = stop else {
            panic!("{:?} {args}: {stop:?}", config.exe);
        };
        (code, u32::from(refused.is_some()))
    }

    // spec: WINE-SES-1, WINE-SES-3, WINE-SES-10, PROC-CREATE-6
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn the_64_bit_half_comes_and_goes_between_sessions() {
        isolated("launch::the_64_bit_half_comes_and_goes_child");
    }

    // spec: WINE-SES-1, WINE-SES-3, WINE-SES-10, PROC-CREATE-6
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn the_64_bit_half_comes_and_goes_child() {
        let Some((layer, _)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-hot64-{}", std::process::id()));
        let (game, prefix) = (root.join("game"), root.join("wine"));
        fs::create_dir_all(game.join("work")).unwrap();
        compile("win64_parts", "i686", &game.join("parts32.exe"));
        compile("win64_parts", "x86_64", &game.join("parts64.exe"));
        compile("win64_family", "i686", &game.join("probe32.exe"));
        compile("win64_family", "x86_64", &game.join("probe64.exe"));
        let (narrow, view) = (root.join("bundled"), root.join("unified"));
        assemble(&narrow, &bundled(&layer), None);
        let mut host = Host::default();
        let run = |host: &mut Host, dist: &std::path::Path, name: &str, args: &str| {
            let exe = game.join(name);
            let config = Config {
                dist,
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
            exit_code(host, &config, name.contains("64"), args)
        };
        let system = prefix.join("drive_c/windows/system32");
        let save = prefix.join("drive_c/users/save.dat");

        // The bundled half alone: 32-bit programs run and 64-bit ones do not.
        assert_eq!(run(&mut host, &narrow, "parts32.exe", ""), (101, 0));
        fs::write(&save, b"slot").unwrap();
        let (code, refused) = run(&mut host, &narrow, "probe32.exe", "64");
        assert!(code != 0 && refused == 1, "{code}");
        assert!(!system.join("ntdll.dll").exists());

        // The same process, prefix and launcher, once the layer is there.
        assemble(&view, &narrow, Some(&layer));
        assert_eq!(run(&mut host, &view, "probe32.exe", "64"), (0, 0));
        assert_eq!(run(&mut host, &view, "parts64.exe", ""), (101, 0));
        assert_eq!(run(&mut host, &view, "probe64.exe", "32"), (0, 0));
        assert_eq!(run(&mut host, &view, "parts32.exe", ""), (102, 0));

        // Without the layer again, whose files are gone.
        fs::remove_dir_all(&view).unwrap();
        assert_eq!(run(&mut host, &narrow, "parts32.exe", ""), (103, 0));
        assert!(system.join("ntdll.dll").symlink_metadata().is_err());
        let (code, refused) = run(&mut host, &narrow, "probe32.exe", "64");
        assert!(code != 0 && refused == 1, "{code}");

        // Another build of the layer at the same path.
        let newer = root.join("newer");
        let modules = newer.join("lib/wine/x86_64-windows");
        fs::create_dir_all(&modules).unwrap();
        for entry in fs::read_dir(layer.join("lib/wine/x86_64-windows")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), modules.join(entry.file_name())).unwrap();
        }
        symlink(
            layer.join("lib/wine/x86_64-unix"),
            newer.join("lib/wine/x86_64-unix"),
        )
        .unwrap();
        symlink(layer.join("share"), newer.join("share")).unwrap();
        for (runs, source) in [(2, &layer), (3, &newer), (4, &layer)] {
            assemble(&view, &narrow, Some(source));
            let config_runs = run(&mut host, &view, "parts64.exe", "");
            assert_eq!(config_runs, (100 + runs, 0));
            assert_eq!(
                fs::canonicalize(system.join("ntdll.dll")).unwrap(),
                fs::canonicalize(source.join("lib/wine/x86_64-windows/ntdll.dll")).unwrap()
            );
            fs::remove_dir_all(&view).unwrap();
        }

        // The Wine programs of the layer run on the prefix as well.
        assemble(&view, &narrow, Some(&layer));
        if layer.join("share/wine/mono").is_dir() {
            managed_threads(
                &mut host,
                &Config {
                    dist: &view,
                    prefix: &prefix,
                    drive: None,
                    locale: 0x409,
                    fonts: "",
                    exe: None,
                    width: 640,
                    height: 480,
                    jit: true,
                    debug: "",
                    stdout: None,
                },
            );
        }
        assert_eq!(fs::read(&save).unwrap(), b"slot");
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SES-1, WINE-SES-3
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn an_older_prefix_becomes_win64_with_its_saves() {
        for test in ["inside", "outside"] {
            isolated(&format!("launch::an_older_prefix_{test}"));
        }
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn an_older_prefix_inside() {
        older_prefix(false);
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn an_older_prefix_outside() {
        older_prefix(true);
    }

    /// A win32 prefix of the bundled installation, with drive C: inside it or
    /// elsewhere, runs its game after the upgrade as before.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn older_prefix(outside: bool) {
        let dist = bundled(&wine::dist());
        let template = dist.join("share/hitode/prefix");
        let hive = fs::read_to_string(template.join("system.reg")).unwrap();
        if !hive.contains("#arch=win32") {
            eprintln!("skipped: the installation's template is a win64 one");
            return;
        }
        let root = std::env::temp_dir().join(format!("adv-older-{}", std::process::id()));
        let (game, prefix) = (root.join("game"), root.join("wine"));
        let inside = prefix.join("drive_c");
        let drive = if outside {
            root.join("C")
        } else {
            inside.clone()
        };
        let system = drive.join("windows/system32");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&system).unwrap();
        fs::create_dir_all(prefix.join("dosdevices")).unwrap();
        let link = if outside { "../../C" } else { "../drive_c" };
        symlink(link, prefix.join("dosdevices/c:")).unwrap();
        for module in fs::read_dir(dist.join("lib/wine/i386-windows")).unwrap() {
            let module = module.unwrap();
            symlink(module.path(), system.join(module.file_name())).unwrap();
        }
        fs::write(system.join("plugin.dll"), b"installed").unwrap();
        fs::create_dir_all(drive.join("Program Files/Studio")).unwrap();
        fs::write(drive.join("Program Files/Studio/save.dat"), b"slot").unwrap();
        for name in ["user.reg", "userdef.reg"] {
            fs::copy(template.join(name), prefix.join(name)).unwrap();
        }
        let save = "\n[Software\\\\Studio\\\\Parts] 1\n\"Runs\"=dword:00000007\n";
        fs::write(prefix.join("system.reg"), hive + save).unwrap();
        compile("win64_parts", "i686", &game.join("parts32.exe"));
        let exe = game.join("parts32.exe");
        let config = Config {
            dist: &dist,
            prefix: &prefix,
            drive: outside.then_some(drive.as_path()),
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
        assert_eq!(exit_code(&mut host, &config, false, ""), (108, 0));
        assert_eq!(exit_code(&mut host, &config, false, ""), (109, 0));
        drop(host);
        let system = fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(system.contains("#arch=win64"));
        for (path, expected) in [
            ("Program Files/Studio/save.dat", "slot"),
            ("windows/syswow64/plugin.dll", "installed"),
        ] {
            assert_eq!(fs::read_to_string(drive.join(path)).unwrap(), expected);
        }
        let backup = fs::read_to_string(root.join("wine.win32/system.reg")).unwrap();
        assert!(backup.contains("#arch=win32") && backup.contains(save));
        assert_eq!(inside.exists(), !outside);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-UNIX-9
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn bcrypt_keys_and_ciphers_use_the_host() {
        isolated("launch::bcrypt_keys_and_ciphers_use_the_host_child");
    }

    // spec: WINE-UNIX-9
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn bcrypt_keys_and_ciphers_use_the_host_child() {
        use adv_runtime::wine::session::SessionOptions;
        let Some((dist, _)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-bcrypt-{}", std::process::id()));
        let game = root.join("game");
        fs::create_dir_all(&game).unwrap();
        let mut host = Host::default();
        for (width, arch) in [(64, "x86_64"), (32, "i686")] {
            let exe = game.join(format!("probe{width}.exe"));
            compile("win64_bcrypt", arch, &exe);
            let config = Config {
                dist: &dist,
                prefix: &root.join("prefix"),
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
            let budget = Duration::from_secs(60);
            let (stop, fallbacks) = if width == 64 {
                let mut session = host.start_amd64(&config, |_, _| Ok(())).unwrap();
                session.machine.set_execution_budget(Some(budget));
                (session.run(), session.interpreter_fallbacks())
            } else {
                let wake = adv_sync::WakeEvent::new().unwrap();
                let options = SessionOptions::default();
                let mut session = host.start(&config, wake, &options, |_| Ok(())).unwrap();
                let stop = session.run(Instant::now() + budget);
                (stop, session.interpreter_fallbacks())
            };
            assert!(
                matches!(stop, Stop::Exited(0)),
                "{arch}: win64_bcrypt.c line {stop:?}"
            );
            assert_eq!(fallbacks, 0, "{arch}");
        }
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: PROC-CREATE-6
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn a_prefix_without_the_64_bit_half_reports_its_refused_child() {
        isolated("launch::a_prefix_without_the_64_bit_half_reports_its_refused_child_child");
    }

    // spec: PROC-CREATE-6
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn a_prefix_without_the_64_bit_half_reports_its_refused_child_child() {
        use adv_runtime::wine::session::SessionOptions;
        let dist = wine::dist();
        if dist.join("lib/wine/x86_64-windows").try_exists().unwrap() {
            eprintln!("skipped: a unified Wine distribution runs 64-bit children");
            return;
        }
        let root = std::env::temp_dir().join(format!("adv-refused64-{}", std::process::id()));
        let game = root.join("game");
        fs::create_dir_all(game.join("work")).unwrap();
        compile("win64_family", "i686", &game.join("probe32.exe"));
        compile("win64_family", "x86_64", &game.join("probe64.exe"));
        let exe = game.join("probe32.exe");
        let config = Config {
            dist: &dist,
            prefix: &root.join("prefix"),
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
        for (args, refused) in [("32", None), ("64", Some(0))] {
            let options = SessionOptions {
                main_arguments: args.into(),
                ..Default::default()
            };
            let mut session = host
                .start(
                    &config,
                    adv_sync::WakeEvent::new().unwrap(),
                    &options,
                    |_| Ok(()),
                )
                .unwrap();
            let stop = session.run(Instant::now() + Duration::from_secs(120));
            let Stop::Exited(code) = stop else {
                panic!("{args}: {stop:?}");
            };
            assert_eq!(code == 0, refused.is_none(), "{args}: exit {code}");
            assert_eq!(session.frames_since_refused_child(), refused, "{args}");
        }
        // A disc's setup is a guest path, whose width only the server learns.
        let options = SessionOptions {
            program: Some(adv_runtime::wine::session::Program::new(
                adv_runtime::wine::session::Image::Guest("probe64.exe".into()),
            )),
            ..Default::default()
        };
        let error = host
            .start(
                &config,
                adv_sync::WakeEvent::new().unwrap(),
                &options,
                |_| Ok(()),
            )
            .err();
        assert!(
            error
                .as_deref()
                .is_some_and(adv_runtime::wine::session::is_wide_image_error),
            "{error:?}"
        );
        // The server serves one prefix for the life of its process.
        let other = Config {
            prefix: &root.join("prefix64"),
            ..config
        };
        let error = host
            .start(
                &other,
                adv_sync::WakeEvent::new().unwrap(),
                &SessionOptions::default(),
                |_| Ok(()),
            )
            .err()
            .unwrap();
        assert!(error.contains("another Wine prefix"), "{error}");
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-GFX-4, WINE-GFX-5, WINE-GFX-6, WINE-GFX-7, WINE-IN-1, WINE-IN-2, NT-FILE-3, WINE-UNIX-6, WINE-UNIX-8, HOST-OVL-10, A64-AMD64-1
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn native_window_input() {
        isolated("launch::native_window_input_child");
    }

    // spec: WINE-GFX-4, WINE-GFX-5, WINE-GFX-6, WINE-GFX-7, WINE-IN-1, WINE-IN-2, NT-FILE-3, WINE-UNIX-6, WINE-UNIX-8, HOST-OVL-10, A64-AMD64-1
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn native_window_input_child() {
        use adv_runtime::wine::text_records::{Code, TextRecord};

        let Some((dist, _)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-window64-{}", std::process::id()));
        let game = root.join("game");
        fs::create_dir_all(&game).unwrap();
        let exe = game.join("window.exe");
        compile("win64_window", "x86_64", &exe);
        let config = Config {
            dist: &dist,
            prefix: &root.join("prefix"),
            drive: None,
            locale: 0x409,
            fonts: adv_runtime::wine::session::HOST_FONTS,
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let mut host = Host::default();
        let options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        #[cfg(feature = "gpu")]
        let display = adv_device::gpu::test_support::request(false).unwrap();
        #[cfg(feature = "gpu")]
        let options = {
            let mut options = options;
            options.gpu = Some(display.fork().unwrap());
            options
        };
        let mut session = host
            .start_amd64_with_options(&config, options, |_, _| Ok(()))
            .unwrap();
        let drawing_thread = session.thread.tid;
        session.set_text_lines(true);
        session
            .machine
            .set_execution_budget(Some(Duration::from_millis(150)));
        let until = Instant::now() + Duration::from_secs(180);
        loop {
            let stop = session.run_ui();
            assert!(matches!(stop, Stop::Paused), "{stop:?}");
            if session.frames_presented() != 0
                && session
                    .capture(|frame| {
                        frame
                            .bgra
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .any(|p| p[..3] == [133, 87, 42])
                    })
                    .unwrap()
            {
                break;
            }
            assert!(
                Instant::now() < until,
                "no painted frame, threads={} planes={:?} pc={:#x}",
                session.thread_count(),
                session.window_planes64(),
                session.machine.state.rip
            );
        }
        let batch = session.take_text_records();
        let [
            TextRecord::Line(text),
            TextRecord::Line(indices),
            TextRecord::Line(transformed),
            TextRecord::Line(window),
        ] = batch.records.as_slice()
        else {
            panic!("{batch:?}");
        };
        assert_eq!(text.thread, drawing_thread);
        assert_eq!(transformed.dc, text.dc);
        assert_eq!(transformed.glyphs[0].origin, [9, 30]);
        assert_ne!(window.dc, text.dc);
        assert_eq!(window.glyphs[0].code, Code::Unicode('W' as u32));
        assert_eq!(
            (text.thread, text.font, text.dc),
            (indices.thread, indices.font, indices.dc)
        );
        assert!(text.plane.is_none() && indices.plane.is_none());
        assert_eq!(text.clip, Some([0, 0, 30, 32]));
        assert_eq!(text.glyphs[0].code, Code::Unicode('A' as u32));
        assert_eq!(indices.glyphs.len(), 2);
        for (glyph, (ch, origin)) in indices.glyphs.iter().zip([('A', [1, 25]), ('B', [16, 22])]) {
            let Code::Index(index) = glyph.code else {
                panic!("{glyph:?}")
            };
            assert_eq!(glyph.origin, origin);
            assert!(
                session
                    .glyph_characters(indices.font, index)
                    .contains(&(ch as u32))
            );
        }
        session.set_text_lines(false);
        assert!(session.thread_count() >= 2);
        assert!(
            session
                .window_planes64()
                .iter()
                .any(|plane| plane.pixels > u32::MAX as u64)
        );
        assert!(
            session
                .elf
                .unix_tables()
                .any(|(name, _)| name == "win32u.so")
        );
        session.input(0x100, 0x11, 0x001d0001).unwrap();
        session.input(0x101, 0x11, 0xc01d0001).unwrap();
        assert_eq!(session.text("Z"), 1);
        session.input(0x200, 0, 17 << 16 | 13).unwrap();
        session.input(0x201, 1, 17 << 16 | 13).unwrap();
        session.input(0x202, 0, 17 << 16 | 13).unwrap();
        session.input(0x20a, 120 << 16, 17 << 16 | 13).unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(30)));
        #[cfg(feature = "gpu")]
        loop {
            let stop = session.run_ui();
            assert!(
                matches!(stop, Stop::Paused),
                "before Direct3D present: {stop:?}"
            );
            if session
                .capture(|frame| {
                    frame.bgra.as_chunks::<4>().0.windows(3).any(|p| {
                        p[0][..3] == [103, 29, 165]
                            && p[1][..3] == [221, 93, 17]
                            && p[2][..3] == [103, 29, 165]
                    })
                })
                .unwrap()
            {
                break;
            }
            assert!(Instant::now() < until);
        }
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        assert_eq!(session.interpreter_fallbacks(), 0);
        drop(session);

        for name in ["wineadv.drv", "wineadvaudio.drv"] {
            for (directory, kind) in [("system32", 0x20bu16), ("syswow64", 0x10bu16)] {
                let path = config
                    .prefix
                    .join("drive_c/windows")
                    .join(directory)
                    .join(name);
                let bytes = fs::read(path).unwrap();
                let pe = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
                assert_eq!(&bytes[pe + 24..pe + 26], &kind.to_le_bytes());
                assert_eq!(&bytes[0x40..0x51], b"Wine builtin DLL\0");
            }
        }

        // A WoW64 launcher can leave a native GUI as the only live process.
        fs::create_dir_all(game.join("work")).unwrap();
        fs::rename(&exe, game.join("probe64.exe")).unwrap();
        compile("win64_family", "i686", &exe);
        let wake = adv_sync::WakeEvent::new().unwrap();
        let options = adv_runtime::wine::session::SessionOptions {
            main_arguments: "64 handoff".into(),
            ..Default::default()
        };
        let mut launcher = host
            .start(&config, wake.clone(), &options, |machine| {
                #[cfg(feature = "gpu")]
                {
                    machine.ext.insert(display.waker());
                    adv_runtime::wine::session::Session::attach_gpu(
                        machine,
                        display.fork().unwrap(),
                        wake,
                    )?;
                }
                #[cfg(not(feature = "gpu"))]
                let _ = machine;
                Ok(())
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(180);
        loop {
            let stop = launcher.run_ui(until);
            assert!(matches!(stop, Stop::Paused), "{stop:?}");
            if launcher.presented_frames() > 0 {
                launcher.capture().unwrap();
                if launcher
                    .frame()
                    .bgra
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[..3] == [133, 87, 42])
                {
                    break;
                }
            }
            assert!(Instant::now() < until, "missing child frame");
        }
        assert_eq!(launcher.processes_spawned, 3);
        assert_ne!(launcher.input_view().top, 0);
        launcher.input(0x100, 0x11, 0x001d0001).unwrap();
        launcher.input(0x101, 0x11, 0xc01d0001).unwrap();
        assert_eq!(launcher.text("Z"), 1);
        launcher.input(0x200, 0, 17 << 16 | 13).unwrap();
        launcher.input(0x201, 1, 17 << 16 | 13).unwrap();
        launcher.input(0x202, 0, 17 << 16 | 13).unwrap();
        launcher.input(0x20a, 120 << 16, 17 << 16 | 13).unwrap();
        let stop = launcher.run(until);
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        assert_eq!(launcher.interpreter_fallbacks(), 0);
        drop(launcher);
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-GFX-10
    #[cfg(all(feature = "gpu", not(any(target_os = "ios", target_os = "android"))))]
    #[test]
    fn direct3d_shows_windows_nothing_has_painted() {
        isolated("launch::unpainted_windows_child");
    }

    // spec: WINE-GFX-10
    #[cfg(all(feature = "gpu", not(any(target_os = "ios", target_os = "android"))))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn unpainted_windows_child() {
        let Some((dist, _)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-unpainted64-{}", std::process::id()));
        let exe = root.join("game/window.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        compile("win64_window", "x86_64", &exe);
        let config = Config {
            dist: &dist,
            prefix: &root.join("prefix"),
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
        let display = adv_device::gpu::test_support::request(false).unwrap();
        let mut options = adv_runtime::wine::session::SessionOptions {
            main_arguments: "unpainted".into(),
            ..Default::default()
        }
        .with_graphics();
        options.gpu = Some(display.fork().unwrap());
        let mut session = host
            .start_amd64_with_options(&config, options, |_, _| Ok(()))
            .unwrap();
        let until = Instant::now() + Duration::from_secs(120);
        let mut shown = false;
        loop {
            match session.run_ui() {
                Stop::Paused => assert!(Instant::now() < until),
                // The probe checks what each Present returns.
                Stop::Exited(0) => break,
                stop => panic!("{stop:?}"),
            }
            if session.frames_presented() != 0 {
                shown |= session
                    .capture(|frame| {
                        let mut pixels = frame.bgra.as_chunks::<4>().0.iter();
                        pixels.any(|p| p[..3] == [103, 29, 165])
                    })
                    .unwrap();
            }
        }
        assert!(shown);
        // The second window shows as a plane of a frame of its own.
        assert_eq!(session.frames_presented(), 2);
        drop(session);
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SYS-4, WINE-SES-12
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn clr_entry_starts_in_ntdll_without_executing_the_image_headers() {
        isolated("launch::clr_entry_child");
    }

    // spec: WINE-SYS-4, WINE-SES-12
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn clr_entry_child() {
        let Some((dist, loader)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-clr64-{}", std::process::id()));
        let exe = root.join("game/probe.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let config = Config {
            dist: &dist,
            prefix: &root.join("prefix"),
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
        let mut file = managed_executable();
        fs::write(&exe, &file).unwrap();
        let session = host.start_amd64(&config, |_, _| Ok(())).unwrap();
        let pc = GuestVa(session.machine.state.rip);
        assert_eq!(
            pc.0,
            session.machine.vm.region(pc).0.unwrap().0 + u64::from(loader)
        );
        let view = session.process.images.view(GuestVa(PREFERRED)).unwrap();
        assert!(view.il_only);
        assert_eq!(view.entry, view.base);
        assert_eq!(view.protection(view.entry), Some(memory::PAGE_READONLY));
        drop(session);
        file[0x510] = 0;
        fs::write(&exe, file).unwrap();
        assert!(matches!(host.start_amd64(&config, |_, _| Ok(())), Err(e) if e.contains("entry")));
        if fs::read_dir(dist.join("share/wine/mono"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.path().join("lib/mono/4.5/mcs.exe").is_file())
        {
            managed_threads(&mut host, &config);
        }
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SYS-4, WINE-SES-9, WINE-SES-12, NT-PROC-2, NT-FILE-1, NAT-BODY-1
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn managed_threads(host: &mut Host, config: &Config<'_>) {
        use adv_runtime::wine::session::{Image, Program, SessionOptions};
        let drive = config.prefix.join("drive_c");
        fs::write(
            drive.join("probe.cs"),
            r#"
            using System;
            using System.Threading;
            class Program {
                public static int Main() {
                    var ready = new ManualResetEvent(false);
                    var worker = new Thread(() => ready.Set());
                    worker.Start();
                    if (!ready.WaitOne(5000)) return 1;
                    worker.Join();
                    var bytes = new byte[16640];
                    for (int i = 0; i < bytes.Length; ++i) bytes[i] = (byte)i;
                    using (var h = new System.Security.Cryptography.SHA256Managed()) {
                        var expected = "A9-D5-C9-8B-EF-D3-B5-E2-16-45-54-93-48-71-49-3C-" +
                                       "BE-5A-BA-1B-27-9E-07-9C-04-A1-A5-51-AA-72-06-82";
                        using (var s = new System.IO.MemoryStream(bytes, 3, 16391))
                            if (BitConverter.ToString(h.ComputeHash(s)) != expected) return 2;
                        if (BitConverter.ToString(h.ComputeHash(bytes, 3, 16391)) != expected) return 3;
                        h.TransformBlock(bytes, 3, 17, null, 0);
                        h.TransformFinalBlock(bytes, 20, 16374);
                        if (BitConverter.ToString(h.Hash) != expected) return 4;
                        using (var f = System.IO.File.Create(@"C:\probe.dat"))
                            f.Write(bytes, 3, 16391);
                        using (var f = System.IO.File.OpenRead(@"C:\probe.dat")) {
                            if (BitConverter.ToString(h.ComputeHash(f)) != expected) return 5;
                            if (f.Position != 16391 || f.ReadByte() != -1) return 6;
                        }
                    }
                    return 40 + IntPtr.Size;
                }
            }
        "#,
        )
        .unwrap();
        let budget = Duration::from_secs(180);
        for (platform, expected) in [("anycpu", 44), ("x64", 48)] {
            let mut compiler = Program::new(Image::Guest(
                r"C:\windows\mono\mono-2.0\lib\mono\4.5\mcs.exe".into(),
            ));
            compiler.arguments =
                format!(r"-nologo -platform:{platform} -out:C:\{platform}.exe C:\probe.cs");
            let options = SessionOptions {
                program: Some(compiler),
                ..Default::default()
            };
            let mut compiler = host
                .start(
                    &Config {
                        exe: None,
                        ..*config
                    },
                    adv_sync::WakeEvent::new().unwrap(),
                    &options,
                    |_| Ok(()),
                )
                .unwrap();
            let stop = compiler.run(Instant::now() + budget);
            assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
            drop(compiler);

            let exe = drive.join(format!("{platform}.exe"));
            let config = Config {
                exe: Some(&exe),
                ..*config
            };
            let stop = if platform == "x64" {
                // mcs emits a native stub even on AMD64. Exercise pure IL startup.
                let mut bytes = fs::read(&exe).unwrap();
                let entry =
                    Pe64Image::parse(&bytes).unwrap().headers().nt_headers as usize + 24 + 16;
                bytes[entry..entry + 4].fill(0);
                fs::write(&exe, bytes).unwrap();
                let mut session = host.start_amd64(&config, |_, _| Ok(())).unwrap();
                session.machine.set_execution_budget(Some(budget));
                session.run()
            } else {
                let mut session = host
                    .start(
                        &config,
                        adv_sync::WakeEvent::new().unwrap(),
                        &SessionOptions::default(),
                        |_| Ok(()),
                    )
                    .unwrap();
                session.run(Instant::now() + budget)
            };
            assert!(
                matches!(stop, Stop::Exited(code) if code == expected),
                "{platform}: {stop:?}"
            );
        }
    }

    // spec: NT-PROC-2, WINE-THR-3, WINE-SES-1, WINE-UNIX-1, WINE-UNIX-2, WINE-UNIX-3, WINE-SYS-9, A64-AMD64-1, GFX-DDRAW-15, WINE-GFX-1, GFX-DDRAW-13, GFX-DXGI-5, WINE-SES-4
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn wine_loader_runs_native_threads_messages_and_directx() {
        isolated("launch::wine_loader_child");
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn wine_loader_child() {
        use adv_runtime::wine::session::SessionOptions;
        use std::path::Path;
        let Some((dist, rva)) = native_wine() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("adv-loader64-{}", std::process::id()));
        let game = root.join("game");
        fs::create_dir_all(&game).unwrap();
        let mut host = Host::default();
        for name in [
            "win64_wine",
            "win64_messages",
            "win64_ddraw",
            #[cfg(feature = "gpu")]
            "win64_dc",
        ] {
            let exe = game.join(format!("{name}.exe"));
            let mut compiler = std::process::Command::new("x86_64-w64-mingw32-gcc");
            compiler
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/{name}.c")))
                .arg("-o")
                .arg(&exe);
            if name == "win64_ddraw" {
                compiler.args(["-lddraw", "-lgdi32"]);
            } else if name == "win64_dc" {
                compiler.args(["-ld3d11", "-lgdi32", "-ldxguid"]);
            }
            assert!(compiler.status().unwrap().success(), "compiling {name}");
            let config = Config {
                dist: &dist,
                prefix: &root.join("prefix"),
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
            let options = SessionOptions::default().with_graphics();
            #[cfg(feature = "gpu")]
            let display = (name == "win64_dc")
                .then(|| adv_device::gpu::test_support::request(false).unwrap());
            #[cfg(feature = "gpu")]
            let options = {
                let mut options = options;
                options.gpu = display.as_ref().map(|gpu| gpu.fork().unwrap());
                options
            };
            let mut session = host
                .start_amd64_with_options(&config, options, |_, _| Ok(()))
                .unwrap();
            let pc = GuestVa(session.machine.state.rip);
            assert_eq!(
                pc.0,
                session.machine.vm.region(pc).0.unwrap().0 + u64::from(rva)
            );
            session
                .machine
                .set_execution_budget(Some(Duration::from_secs(90)));
            let stop = session.run();
            assert!(matches!(stop, Stop::Exited(0)), "{name}: {stop:?}");
            assert_eq!(session.interpreter_fallbacks(), 0, "{name}");
            assert!(
                session
                    .elf
                    .unix_tables()
                    .any(|(name, _)| name == "win32u.so")
            );
        }
        assert_eq!(fs::read(game.join("wine64-probe.txt")).unwrap(), b"ok");
        assert_eq!(fs::read(game.join("wine64-ddraw.txt")).unwrap(), b"dd");
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    fn service(name: &str) -> u32 {
        adv_nt::syscalls::SYSCALLS
            .iter()
            .position(|&(service, _)| service == name)
            .unwrap() as u32
    }

    // spec: A64-AMD64-2, NT-PROC-2
    #[test]
    fn two_gib_startup_places_relocated_ntdll_below_shared_data() {
        let mut m = Machine64::with_aperture(64, GuestVa(0), 1 << 31).unwrap();
        let mut images = Images64::default();
        let file = executable();
        let exe = Pe64Image::parse(&file).unwrap();
        images
            .map(&mut m.vm, &exe, Placement::Fixed(GuestVa(PREFERRED)))
            .unwrap();
        let time = adv_nt::server::Time::now(&mut adv_machine::Clock::real());
        adv_nt::kuser::SharedData64::map(&mut m.vm, 0x409, time).unwrap();
        let mut dll = native_ntdll();
        dll[0xd0..0xd4].copy_from_slice(&0x30000u32.to_le_bytes()); // SizeOfImage
        let ntdll = Pe64Image::parse(&dll).unwrap();
        let view = images
            .map(&mut m.vm, &ntdll, Placement::ApertureTopDown)
            .unwrap();
        let shared = u64::from(adv_nt::kuser::ADDRESS);
        assert_eq!(view.base.0 + u64::from(ntdll.mapped_size()), shared);
        assert_eq!(word(&m, view.base.0 + 0xb0), view.base.0);
        assert_eq!(word(&m, shared + 0x26c), 10);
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
            [1u32, 4, 4, 0x3130, 0x3140, 0x3150]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        let mut pos = 0x560;
        for (i, (rva, name)) in [
            (0x1080u32, "KiUserApcDispatcher"),
            (0x10e0, "KiUserCallbackDispatcher"),
            (0x1040, "KiUserExceptionDispatcher"),
            (0x3200, "__wine_unixlib_handle"),
        ]
        .iter()
        .enumerate()
        {
            file[0x530 + i * 4..][..4].copy_from_slice(&rva.to_le_bytes());
            file[0x540 + i * 4..][..4].copy_from_slice(&(0x2c00 + pos as u32).to_le_bytes());
            file[0x550 + i * 2..][..2].copy_from_slice(&(i as u16).to_le_bytes());
            file[pos..][..name.len()].copy_from_slice(name.as_bytes());
            pos += name.len() + 1;
        }
        {
            use iced_x86::code_asm::*;
            let mut a = CodeAssembler::new(64).unwrap();
            a.mov(rdi, RESULTS + 64).unwrap();
            for i in [0, 8, 16, 24] {
                a.mov(rax, qword_ptr(rsp + i)).unwrap();
                a.mov(qword_ptr(rdi + i), rax).unwrap();
            }
            a.mov(qword_ptr(rdi + 32), rsp).unwrap();
            a.mov(rax, qword_ptr(rsp + 0x510)).unwrap();
            a.mov(qword_ptr(rdi + 40), rax).unwrap();
            a.mov(rax, qword_ptr(rsp + 0x518)).unwrap();
            a.mov(qword_ptr(rdi + 48), rax).unwrap();
            a.mov(r10, rsp).unwrap();
            a.mov(edx, 1).unwrap();
            a.mov(eax, service("NtContinue")).unwrap();
            a.syscall().unwrap();
            let bytes = a.assemble(PREFERRED + 0x1000_1080).unwrap();
            file[0x280..][..bytes.len()].copy_from_slice(&bytes);
        }
        {
            use iced_x86::code_asm::*;
            let mut a = CodeAssembler::new(64).unwrap();
            a.mov(r10, qword_ptr(rsp + 0x20)).unwrap();
            a.mov(edx, dword_ptr(rsp + 0x28)).unwrap();
            a.mov(r8d, dword_ptr(rsp + 0x2c)).unwrap();
            a.mov(qword_ptr(0u64).gs(), r10).unwrap();
            a.mov(eax, service("NtCallbackReturn")).unwrap();
            a.syscall().unwrap();
            a.ud2().unwrap();
            let bytes = a.assemble(PREFERRED + 0x1000_10e0).unwrap();
            file[0x2e0..][..bytes.len()].copy_from_slice(&bytes);
        }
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
        for name in ["DirectSoundCreate8", "IDirectSound8::Release"] {
            let entry = session.register_dx("dsound.dll", name).unwrap();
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

    fn program(mut code: iced_x86::code_asm::CodeAssembler) -> Vec<u8> {
        let mut file = executable();
        let text = 0x98 + 240;
        file[text + 16..text + 20].copy_from_slice(&4096u32.to_le_bytes());
        file[text + 20..text + 24].copy_from_slice(&0x600u32.to_le_bytes());
        let bytes = code.assemble(PREFERRED + 0x1000).unwrap();
        file.resize(0x1600, 0);
        file[0x600..][..bytes.len()].copy_from_slice(&bytes);
        file
    }

    // The fixture uses a full-width immediate or the handle in a guest slot.
    fn invoke(
        a: &mut iced_x86::code_asm::CodeAssembler,
        name: &str,
        args: &[u64],
        handles: &[usize],
    ) {
        use iced_x86::code_asm::*;
        for (i, &value) in args.iter().enumerate() {
            a.mov(rax, value).unwrap();
            if handles.contains(&i) {
                a.mov(rax, qword_ptr(rax)).unwrap();
            }
            if i < 4 {
                a.mov([r10, rdx, r8, r9][i], rax).unwrap();
            } else {
                a.mov(qword_ptr(rsp + 8 + i as i32 * 8), rax).unwrap();
            }
        }
        a.mov(eax, service(name)).unwrap();
        a.syscall().unwrap();
        let mut ok = a.create_label();
        a.test(eax, eax).unwrap();
        a.jns(ok).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        a.set_label(&mut ok).unwrap();
    }

    fn object_name(m: &mut Machine64, at: u64, name: &str) {
        let bytes: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mem = &mut m.vm.memory;
        mem.write(at, &48u32.to_le_bytes()).unwrap();
        mem.write(at + 16, &(at + 48).to_le_bytes()).unwrap();
        mem.write(at + 24, &0x40u32.to_le_bytes()).unwrap();
        mem.write(at + 48, &((bytes.len() as u32) * 0x10001).to_le_bytes())
            .unwrap();
        mem.write(at + 56, &(at + 64).to_le_bytes()).unwrap();
        mem.write(at + 64, &bytes).unwrap();
    }

    // spec: NT-FILE-1, NT-PROC-1, WINE-SYS-3, WINE-SES-1
    fn storage(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let (file, key, section, io, offset) = (DATA, DATA + 8, DATA + 16, DATA + 24, DATA + 40);
        let (base, len, output) = (DATA + 48, DATA + 56, DATA + 64);
        let (path, reg, value) = (DATA + 0x300, DATA + 0x400, DATA + 0x500);
        invoke(
            &mut a,
            "NtCreateFile",
            &[file, 0xc0100000, path, io, 0, 0, 7, 5, 0x60, 0, 0],
            &[],
        );
        invoke(
            &mut a,
            "NtWriteFile",
            &[file, 0, 0, 0, io, RESULTS, 8, offset, 0],
            &[0],
        );
        invoke(&mut a, "NtFlushBuffersFile", &[file, io], &[0]);
        invoke(
            &mut a,
            "NtReadFile",
            &[file, 0, 0, 0, io, output, 8, offset, 0],
            &[0],
        );
        invoke(
            &mut a,
            "NtCreateSection",
            &[section, 0xf001f, 0, 0, 4, 0x8000000, file],
            &[6],
        );
        invoke(
            &mut a,
            "NtMapViewOfSection",
            &[section, u64::MAX, base, 0, 0, 0, len, 1, 0, 4],
            &[0],
        );
        let other = DATA + 0x100;
        invoke(
            &mut a,
            "NtQuerySection",
            &[section, 0, other + 16, 24, other + 40],
            &[0],
        );
        invoke(
            &mut a,
            "NtMapViewOfSectionEx",
            &[section, u64::MAX, other, 0, other + 8, 0, 2, 0, 0],
            &[0],
        );
        let copy = DATA + 0x1b0;
        invoke(
            &mut a,
            "NtMapViewOfSection",
            &[section, u64::MAX, copy, 0, 0, 0, copy + 8, 1, 0, 8],
            &[0],
        );
        invoke(&mut a, "NtClose", &[section], &[0]);
        a.mov(rax, base).unwrap();
        a.mov(rax, qword_ptr(rax)).unwrap();
        a.mov(rbx, qword_ptr(rax)).unwrap();
        let direct = DATA + 0x1e0;
        a.mov(r12, direct).unwrap();
        a.mov(rcx, rax).unwrap();
        a.mov(edx, 0x42).unwrap();
        a.mov(r8d, 1).unwrap();
        a.call(qword_ptr(r12)).unwrap();
        // The copy sees the shared store before its own first write.
        a.mov(rsi, copy).unwrap();
        a.mov(rdi, qword_ptr(rsi)).unwrap();
        a.mov(rdx, qword_ptr(rdi)).unwrap();
        a.mov(qword_ptr(rsi + 16), rdx).unwrap();
        a.mov(r13, rax).unwrap();
        a.mov(rcx, rdi).unwrap();
        a.mov(edx, 0x43).unwrap();
        a.mov(r8d, 1).unwrap();
        a.call(qword_ptr(r12)).unwrap();
        a.mov(rax, r13).unwrap();
        a.mov(byte_ptr(rax), 0x44).unwrap();
        a.mov(rdx, qword_ptr(rdi)).unwrap();
        a.mov(qword_ptr(rsi + 24), rdx).unwrap();
        a.mov(byte_ptr(rax), 0x42).unwrap();
        // No intervening syscall before a load from the read-only alias.
        a.mov(rax, other).unwrap();
        a.mov(rcx, qword_ptr(rax)).unwrap();
        a.mov(rdx, qword_ptr(rcx)).unwrap();
        a.mov(qword_ptr(rax + 56), rdx).unwrap();
        invoke(
            &mut a,
            "NtReadFile",
            &[file, 0, 0, 0, io, other + 48, 8, offset, 0],
            &[0],
        );
        // The overlapped path runs through the shared file service.
        let asynchronous = DATA + 0x1f0;
        invoke(
            &mut a,
            "NtOpenFile",
            &[asynchronous, 0x100002, path, io, 7, 0x40],
            &[],
        );
        for src in [RESULTS, other + 48] {
            invoke(
                &mut a,
                "NtWriteFile",
                &[asynchronous, 0, 0, 0, io, src, 8, offset, 0],
                &[0],
            );
            if src == RESULTS {
                for (i, slot) in [base, other, copy].into_iter().enumerate() {
                    a.mov(rax, slot).unwrap();
                    a.mov(rax, qword_ptr(rax)).unwrap();
                    a.mov(rdx, qword_ptr(rax)).unwrap();
                    a.mov(rax, RESULTS + 8 + i as u64 * 8).unwrap();
                    a.mov(qword_ptr(rax), rdx).unwrap();
                }
            }
        }
        invoke(&mut a, "NtClose", &[asynchronous], &[0]);
        invoke(&mut a, "NtUnmapViewOfSection", &[u64::MAX, copy], &[1]);
        invoke(&mut a, "NtUnmapViewOfSection", &[u64::MAX, other], &[1]);
        invoke(&mut a, "NtUnmapViewOfSection", &[u64::MAX, base], &[1]);
        invoke(&mut a, "NtClose", &[file], &[0]);
        // FILE_APPEND_DATA ignores an explicit zero offset. The native
        // IO_STATUS_BLOCK padding belongs to the caller.
        let append = DATA + 0x190;
        invoke(
            &mut a,
            "NtOpenFile",
            &[file, 0x100004, path, append, 7, 0x60],
            &[],
        );
        invoke(
            &mut a,
            "NtWriteFile",
            &[file, 0, 0, 0, append, RESULTS, 1, offset, 0],
            &[0],
        );
        invoke(&mut a, "NtClose", &[file], &[0]);
        // A reserved section shares its committed ranges across views.
        let reserve = other + 64;
        invoke(
            &mut a,
            "NtCreateSection",
            &[section, 0xf001f, 0, reserve, 4, 0x4000000, 0],
            &[],
        );
        for slot in [reserve + 8, reserve + 24] {
            invoke(
                &mut a,
                "NtMapViewOfSection",
                &[section, u64::MAX, slot, 0, 0, 0, slot + 8, 1, 0, 4],
                &[0],
            );
        }
        invoke(&mut a, "NtClose", &[section], &[0]);
        invoke(
            &mut a,
            "NtAllocateVirtualMemory",
            &[u64::MAX, reserve + 8, 0, reserve + 40, 0x1000, 4],
            &[],
        );
        a.mov(rsi, reserve).unwrap();
        a.mov(rax, qword_ptr(rsi + 8)).unwrap();
        a.mov(dword_ptr(rax), 99).unwrap();
        a.mov(rax, qword_ptr(rsi + 24)).unwrap();
        a.mov(eax, dword_ptr(rax)).unwrap();
        a.mov(dword_ptr(rsi + 48), eax).unwrap();
        for slot in [reserve + 8, reserve + 24] {
            invoke(&mut a, "NtUnmapViewOfSection", &[u64::MAX, slot], &[1]);
        }
        invoke(&mut a, "NtCreateKey", &[key, 0xf003f, reg, 0, 0, 0, 0], &[]);
        invoke(
            &mut a,
            "NtSetValueKey",
            &[key, value + 48, 0, 4, RESULTS, 4],
            &[0],
        );
        invoke(
            &mut a,
            "NtQueryValueKey",
            &[key, value + 48, 2, output + 8, 16, output + 24],
            &[0],
        );
        invoke(&mut a, "NtClose", &[key], &[0]);
        // Named pipe and mailslot creation bridge their 64-bit pointer slots.
        let (pipe, slot, pipe_io, slot_io, timeout) = (
            DATA + 0x240,
            DATA + 0x248,
            DATA + 0x250,
            DATA + 0x260,
            DATA + 0x270,
        );
        let (pipe_path, slot_path) = (DATA + 0x600, DATA + 0x700);
        a.sub(rsp, 16).unwrap();
        invoke(
            &mut a,
            "NtCreateNamedPipeFile",
            &[
                pipe,
                0xc010_0000,
                pipe_path,
                pipe_io,
                3,
                2,
                0x20,
                0,
                0,
                0,
                4,
                4096,
                4096,
                timeout,
            ],
            &[],
        );
        a.add(rsp, 16).unwrap();
        invoke(&mut a, "NtClose", &[pipe], &[0]);
        invoke(
            &mut a,
            "NtCreateMailslotFile",
            &[slot, 0x8010_0000, slot_path, slot_io, 0x20, 0, 0, timeout],
            &[],
        );
        invoke(&mut a, "NtClose", &[slot], &[0]);
        a.mov(eax, 77).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        let entry = session
            .win64_import("msvcrt.dll", "memset", None)
            .unwrap()
            .unwrap();
        let m = &mut session.machine;
        m.vm.memory.write(direct, &entry.0.to_le_bytes()).unwrap();
        object_name(m, path, r"\??\C:\native.sav");
        object_name(m, reg, r"\Registry\Machine\Software\NativeSession");
        object_name(m, value, "Slot");
        object_name(m, pipe_path, r"\??\pipe\native_pipe");
        object_name(m, slot_path, r"\??\mailslot\native_slot");
        m.vm.memory
            .write(timeout, &(-500_000i64).to_le_bytes())
            .unwrap();
        m.vm.memory.write(pipe_io, &[0xcc; 16]).unwrap();
        m.vm.memory.write(slot_io, &[0xdd; 16]).unwrap();
        m.vm.memory.write(RESULTS, b"Adventur").unwrap();
        m.vm.memory.write(append, &[0xcc; 16]).unwrap();
        m.vm.memory.write(reserve, &8192u64.to_le_bytes()).unwrap();
        m.vm.memory
            .write(reserve + 40, &4096u64.to_le_bytes())
            .unwrap();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(77)), "{stop:?}");
        let m = &session.machine;
        assert_eq!(session.interpreter_fallbacks(), 0);
        assert_eq!(word(m, RESULTS + 8), word(m, RESULTS));
        assert_eq!(word(m, RESULTS + 16), word(m, RESULTS));
        assert_eq!(word(m, RESULTS + 24), u64::from_le_bytes(*b"Cdventur"));
        assert_eq!(word(m, reserve + 48), 99);
        assert_eq!(word(m, append), 0xcccccccc_00000000);
        assert_eq!(word(m, append + 8), 1);
        assert_ne!(word(m, pipe), 0);
        assert_eq!(word(m, pipe_io), 0xcccccccc_00000000);
        assert_eq!(word(m, pipe_io + 8), 2);
        assert_ne!(word(m, slot), 0);
        assert_eq!(word(m, slot_io), 0xdddddddd_dddddddd);
        assert_eq!(word(m, slot_io + 8), 0xdddddddd_dddddddd);
        assert_eq!(word(m, output), u64::from_le_bytes(*b"Adventur"));
        assert_eq!(word(m, io + 8), 8);
        assert_eq!(m.state.regs[3], word(m, output));
        assert_eq!(word(m, len), 4096);
        assert_eq!(word(m, copy + 16), u64::from_le_bytes(*b"Bdventur"));
        assert_eq!(word(m, copy + 24), u64::from_le_bytes(*b"Cdventur"));
        assert_eq!(word(m, other + 32), 8);
        assert_eq!(word(m, other + 40), 24);
        assert_eq!(word(m, other + 48), u64::from_le_bytes(*b"Bdventur"));
        assert_eq!(word(m, other + 56), word(m, other + 48));
        assert_eq!(word(m, output + 20) as u32, u32::from_le_bytes(*b"Adve"));
        assert_eq!(word(m, output + 24), 16);
        assert_eq!(
            fs::read(config.prefix.join("drive_c/native.sav")).unwrap(),
            b"BdventurA"
        );
        // A snapshot leaves the writes for the end.
        assert!(session.clone_save_journal().is_some());
        assert!(session.take_save_journal().is_some());
        assert!(session.take_save_journal().is_none());
    }

    // spec: NT-PROC-1
    fn system_info_ex(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let (sys_q, sys_ret) = (DATA + 0x100, DATA + 0x110);
        let (sys_buf73, sys_buf107, sys_buf175, sys_buf181) =
            (DATA + 0x120, DATA + 0x320, DATA + 0x620, DATA + 0x720);
        invoke(
            &mut a,
            "NtQuerySystemInformation",
            &[73, sys_buf73, 512, sys_ret],
            &[],
        );
        invoke(
            &mut a,
            "NtQuerySystemInformationEx",
            &[107, sys_q, 4, sys_buf107, 768, sys_ret + 4],
            &[],
        );
        invoke(
            &mut a,
            "NtQuerySystemInformationEx",
            &[175, sys_q + 8, 8, sys_buf175, 256, sys_ret + 8],
            &[],
        );
        invoke(
            &mut a,
            "NtQuerySystemInformationEx",
            &[181, sys_q + 8, 8, sys_buf181, 32, sys_ret + 12],
            &[],
        );
        a.mov(eax, 78).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        let m = &mut session.machine;
        m.vm.memory.write(sys_q, &0xffffu32.to_le_bytes()).unwrap();
        m.vm.memory
            .write(sys_q + 8, &u64::MAX.to_le_bytes())
            .unwrap();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(78)), "{stop:?}");
        let m = &session.machine;
        assert_eq!(word(m, sys_ret) as u32 % 32, 0);
        assert_eq!(word(m, sys_buf73), 1);
        assert_eq!(word(m, sys_buf73 + 8) as u32, 0);
        assert_eq!(word(m, sys_buf107), 48u64 << 32);
        assert_eq!(word(m, sys_buf107 + 32), 1);
        assert_eq!(word(m, sys_ret + 8) as u32, adv_cpu::PROCESSORS * 32);
        assert_eq!(word(m, sys_buf175) as u32, 32);
        assert_eq!(word(m, sys_ret + 12) as u32, 12);
        assert_eq!(word(m, sys_buf181) as u32 & 0xffff, 0x8664);
    }

    // spec: NT-FILE-1, NT-SYS-2, WINE-THR-1
    fn concurrent_writeback(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let (file, section, view, size, io, worker) =
            (DATA, DATA + 8, DATA + 16, DATA + 24, DATA + 32, DATA + 48);
        let name = DATA + 0x300;
        let path = config.prefix.join("drive_c/concurrent.sav");
        let initial = [0u8, 1].repeat(4096);
        fs::write(&path, vec![0; initial.len()]).unwrap();
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        invoke(
            &mut a,
            "NtOpenFile",
            &[file, 0xc0100000, name, io, 7, 0x60],
            &[],
        );
        invoke(
            &mut a,
            "NtCreateSection",
            &[section, 0xf001f, 0, 0, 4, 0x8000000, file],
            &[6],
        );
        invoke(
            &mut a,
            "NtMapViewOfSection",
            &[section, u64::MAX, view, 0, 0, 0, size, 1, 0, 4],
            &[0],
        );
        // Separate dirty runs keep the first flush in flight as the second
        // thread stores a byte outside its snapshot and unmaps the view.
        invoke(
            &mut a,
            "NtWriteVirtualMemory",
            &[u64::MAX, view, BASE, initial.len() as u64, 0],
            &[1],
        );
        invoke(
            &mut a,
            "NtCreateThreadEx",
            &[
                worker,
                0x1fffff,
                0,
                u64::MAX,
                PREFERRED + 0x1800,
                DATA,
                0,
                0,
                0,
                0,
                0,
            ],
            &[],
        );
        invoke(&mut a, "NtFlushBuffersFile", &[file, io], &[0]);
        invoke(&mut a, "NtWaitForSingleObject", &[worker, 0, 0], &[0]);
        invoke(&mut a, "NtTerminateProcess", &[u64::MAX, 94], &[]);
        a.ud2().unwrap();
        let mut image = program(a);
        let mut b = CodeAssembler::new(64).unwrap();
        b.sub(rsp, 104).unwrap();
        b.mov(rax, qword_ptr(rcx + 16)).unwrap();
        b.mov(byte_ptr(rax), 0x58).unwrap();
        invoke(&mut b, "NtUnmapViewOfSection", &[u64::MAX, view], &[1]);
        b.mov(rax, DATA + 56).unwrap();
        b.mov(dword_ptr(rax), 1).unwrap();
        b.add(rsp, 104).unwrap();
        b.ret().unwrap();
        let bytes = b.assemble(PREFERRED + 0x1800).unwrap();
        image[0xe00..][..bytes.len()].copy_from_slice(&bytes);
        fs::write(config.exe.unwrap(), image).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        let m = &mut session.machine;
        object_name(m, name, r"\??\C:\concurrent.sav");
        m.vm.allocate(Placement::Fixed(GuestVa(BASE)), initial.len() as u64)
            .unwrap();
        m.vm.memory.write(BASE, &initial).unwrap();
        m.set_execution_budget(Some(Duration::from_secs(3)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(94)), "{stop:?}");
        assert_eq!(word(&session.machine, DATA + 56), 1);
        let data = fs::read(path).unwrap();
        assert_eq!(data[0], 0x58);
        assert_eq!(&data[1..], &initial[1..]);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-THR-1, WINE-THR-2, PROC-MACH-2
    fn terminate_suspended(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        invoke(
            &mut a,
            "NtCreateThreadEx",
            &[
                DATA,
                0x1fffff,
                0,
                u64::MAX,
                PREFERRED + 0x1800,
                DATA,
                0x44,
                0,
                0,
                0,
                0,
            ],
            &[],
        );
        invoke(
            &mut a,
            "NtQueryInformationThread",
            &[u64::MAX - 1, 12, DATA + 8, 4, 0],
            &[],
        );
        invoke(&mut a, "NtSuspendThread", &[DATA, 0], &[0]);
        invoke(&mut a, "NtYieldExecution", &[], &[]);
        invoke(&mut a, "NtTerminateThread", &[DATA, 0], &[0]);
        invoke(&mut a, "NtYieldExecution", &[], &[]);
        invoke(
            &mut a,
            "NtQueryInformationThread",
            &[u64::MAX - 1, 12, DATA + 12, 4, 0],
            &[],
        );
        a.mov(eax, 93).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        file[0xe00..0xe02].copy_from_slice(&[0xeb, 0xfe]);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(2)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(93)), "{stop:?}");
        assert_eq!(word(&session.machine, DATA + 8) as u32, 0);
        assert_eq!(word(&session.machine, DATA + 12) as u32, 1);
        assert_eq!(session.thread_count(), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-THR-1, WINE-THR-2, PROC-MACH-2
    fn short_slices(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let worker = PREFERRED + 0x1800;
        invoke(
            &mut a,
            "NtCreateThreadEx",
            &[DATA, 0x1fffff, 0, u64::MAX, worker, DATA, 0, 0, 0, 0, 0],
            &[],
        );
        // Only a switch at the next run() can interrupt this busy thread
        // when every slice is shorter than a scheduler quantum.
        a.mov(rbx, DATA).unwrap();
        let mut spin = a.create_label();
        a.set_label(&mut spin).unwrap();
        a.cmp(dword_ptr(rbx + 8), 0).unwrap();
        a.je(spin).unwrap();
        invoke(&mut a, "NtWaitForSingleObject", &[DATA, 0, 0], &[0]);
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        let mut worker_code = CodeAssembler::new(64).unwrap();
        worker_code.mov(dword_ptr(rcx + 8), 1).unwrap();
        worker_code.xor(eax, eax).unwrap();
        worker_code.ret().unwrap();
        let body = worker_code.assemble(worker).unwrap();
        file[0xe00..][..body.len()].copy_from_slice(&body);
        let callback = PREFERRED + 0x1900;
        file[0x418..0x420].copy_from_slice(&(PREFERRED + 0x3068).to_le_bytes());
        file[0x468..0x470].copy_from_slice(&callback.to_le_bytes());
        let mut tls = CodeAssembler::new(64).unwrap();
        tls.mov(rax, DATA).unwrap();
        tls.inc(dword_ptr(rax + rdx * 4 + 16)).unwrap();
        tls.ret().unwrap();
        let body = tls.assemble(callback).unwrap();
        file[0xf00..][..body.len()].copy_from_slice(&body);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        session
            .machine
            .set_execution_budget(Some(adv_machine::scheduling::DEFAULT_QUANTUM / 2));
        let start = Instant::now();
        loop {
            match session.run() {
                Stop::Paused if start.elapsed() < Duration::from_secs(2) => continue,
                Stop::Exited(0) => break,
                stop => panic!("native slices: {stop:?}"),
            }
        }
        assert_eq!(word(&session.machine, DATA + 16), 1 << 32); // process attach
        assert_eq!(word(&session.machine, DATA + 24), 1 << 32 | 1); // thread attach and detach
        assert_eq!(session.thread_count(), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-THR-1, WINE-THR-2, WINE-THR-4, NT-PROC-2, SRV-SYNC-2, A64-AMD64-1
    fn worker_event(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        const WORKER: u64 = PREFERRED + 0x1800;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, DATA).unwrap();
        a.mov(rax, qword_ptr(0x48u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 72), rax).unwrap();
        invoke(&mut a, "NtCreateEvent", &[DATA, 0x1f0003, 0, 1, 0], &[]);
        invoke(
            &mut a,
            "NtCreateThreadEx",
            &[DATA + 8, 0x1fffff, 0, u64::MAX, WORKER, DATA, 1, 0, 0, 0, 0],
            &[],
        );
        a.mov(rdi, DATA + 0x400).unwrap();
        a.mov(dword_ptr(rdi + 0x30), 0x100002).unwrap();
        a.mov(qword_ptr(rdi + 0xf8), rbx).unwrap();
        invoke(
            &mut a,
            "NtGetContextThread",
            &[DATA + 8, DATA + 0x400],
            &[0],
        );
        a.mov(qword_ptr(0x1480u64).gs(), rbx).unwrap();
        invoke(&mut a, "NtResumeThread", &[DATA + 8, DATA + 80], &[0]);
        invoke(&mut a, "NtWaitForSingleObject", &[DATA, 0, 0], &[0]);
        a.mov(rax, qword_ptr(0x30u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 16), rax).unwrap();
        a.mov(rax, qword_ptr(0x1480u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 104), rax).unwrap();
        a.mov(rax, qword_ptr(0u64).fs()).unwrap();
        a.mov(qword_ptr(rbx + 24), rax).unwrap();
        a.mov(rax, qword_ptr(0x58u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 32), rax).unwrap();
        // GetMessage blocks until the worker posts the matching WM_APP.
        a.mov(r10, RESULTS).unwrap();
        a.xor(edx, edx).unwrap();
        a.mov(r8d, 0x8000).unwrap();
        a.mov(r9d, 0x8000).unwrap();
        a.mov(eax, 0x141b).unwrap();
        a.syscall().unwrap();
        invoke(&mut a, "NtWaitForSingleObject", &[DATA + 8, 0, 0], &[0]);
        a.mov(eax, dword_ptr(rbx + 64)).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, rcx).unwrap();
        a.mov(rax, qword_ptr(0x30u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 40), rax).unwrap();
        a.mov(rax, qword_ptr(0u64).fs()).unwrap();
        a.mov(qword_ptr(rbx + 48), rax).unwrap();
        a.mov(rax, qword_ptr(0x58u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 56), rax).unwrap();
        a.mov(qword_ptr(0x1480u64).gs(), rbx).unwrap();
        invoke(
            &mut a,
            "NtSetInformationThread",
            &[u64::MAX - 1, 10, DATA + 96, 4],
            &[],
        );
        a.mov(rax, qword_ptr(0x1480u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 112), rax).unwrap();
        invoke(
            &mut a,
            "NtQueueApcThread",
            &[u64::MAX - 1, WORKER, DATA, DATA + 8, DATA + 16],
            &[],
        );
        invoke(&mut a, "NtTestAlert", &[], &[]);
        a.mov(rax, RESULTS + 64).unwrap();
        a.mov(rdx, qword_ptr(rax + 8)).unwrap();
        a.mov(qword_ptr(rax + 56), rdx).unwrap();
        invoke(
            &mut a,
            "NtQueueApcThreadEx2",
            &[u64::MAX - 1, 0, 0x10000, WORKER, DATA, DATA + 8, DATA + 16],
            &[],
        );
        invoke(&mut a, "NtTestAlert", &[], &[]);
        invoke(
            &mut a,
            "NtQueryVirtualMemory",
            &[u64::MAX, PREFERRED + 0x1000_0000, 1000, DATA + 120, 8, 0],
            &[],
        );
        a.mov(dword_ptr(rbx + 64), 91).unwrap();
        invoke(&mut a, "NtSetEvent", &[DATA, 0], &[0]);
        invoke(&mut a, "NtYieldExecution", &[], &[]);
        a.mov(r10, qword_ptr(rbx + 72)).unwrap();
        a.mov(edx, 0x8000).unwrap();
        a.mov(r8, DATA).unwrap();
        a.mov(r9, WORKER).unwrap();
        a.mov(eax, 0x14d2).unwrap(); // NtUserPostThreadMessage
        a.syscall().unwrap();
        invoke(&mut a, "NtTerminateThread", &[u64::MAX - 1, 0], &[]);
        a.ud2().unwrap();
        let bytes = a.assemble(WORKER).unwrap();
        file[0xe00..][..bytes.len()].copy_from_slice(&bytes);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(2)));
        let before = session.thread.teb.0;
        let main_fs = session.tls.fs.0;
        assert_eq!(session.thread_count(), 1);
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(91)), "{stop:?}");
        assert_eq!(session.thread_count(), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
        let m = &session.machine;
        assert_eq!(word(m, DATA + 80), 1);
        assert_eq!(word(m, DATA + 0x480), DATA);
        assert_eq!(word(m, DATA + 0x4f8), DATA);
        assert_eq!(word(m, DATA + 104), 0);
        assert_eq!(word(m, DATA + 112), 0);
        assert_eq!(word(m, DATA + 120), 1);
        assert_eq!(word(m, PREFERRED + 0x1000_3200), 1);
        let context = word(m, RESULTS + 96);
        assert_eq!(word(m, RESULTS + 120), DATA + 8);
        assert_eq!(word(m, RESULTS + 104), DATA + 8);
        assert_eq!(word(m, RESULTS + 112), context);
        for (i, value) in [DATA, context + 0x510, DATA + 16, WORKER]
            .iter()
            .enumerate()
        {
            assert_eq!(word(m, RESULTS + 64 + i as u64 * 8), *value);
        }

        assert_eq!(word(m, RESULTS + 8), 0x8000);
        assert_eq!(word(m, RESULTS + 16), DATA);
        assert_eq!(word(m, RESULTS + 24), WORKER);
        assert_eq!(word(m, DATA + 16), before);
        assert_eq!(word(m, DATA + 24), main_fs);
        for offset in [16, 24, 32] {
            let first = word(m, DATA + offset);
            let second = word(m, DATA + offset + 24);
            assert_ne!(first, second);
            for ptr in [first, second] {
                assert_ne!(ptr, 0);
                assert!(m.vm.memory.page_permissions(ptr).is_none());
            }
        }
    }

    // spec: WINE-UNIX-3
    fn inspected_messages(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, RESULTS).unwrap();
        a.xor(r10d, r10d).unwrap();
        a.mov(eax, 0x13eb).unwrap(); // GetDC(NULL)
        a.syscall().unwrap();
        a.mov(rdx, rax).unwrap();
        a.xor(r10d, r10d).unwrap();
        a.mov(eax, 0x1509).unwrap(); // ReleaseDC(NULL, dc)
        a.syscall().unwrap();
        a.mov(qword_ptr(rbx + 64), rax).unwrap();
        a.xor(r10d, r10d).unwrap();
        a.mov(edx, 0x8001).unwrap();
        a.mov(eax, 0x14d0).unwrap();
        a.syscall().unwrap();
        a.mov(r10, rbx).unwrap();
        a.xor(edx, edx).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.xor(r9d, r9d).unwrap();
        a.mov(qword_ptr(rsp + 40), 0).unwrap(); // PM_NOREMOVE
        a.mov(eax, 0x14ca).unwrap();
        a.syscall().unwrap();
        a.mov(qword_ptr(rbx + 72), rax).unwrap();
        a.mov(eax, 0x15fb).unwrap(); // WaitMessage
        a.syscall().unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_millis(50)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        assert_eq!(word(&session.machine, RESULTS + 64), 1);
        assert_eq!(word(&session.machine, RESULTS + 72), 1);
        assert_eq!(word(&session.machine, RESULTS + 8), 0x8001);
    }

    // spec: WINE-UNIX-3
    fn native_win32k(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, DATA).unwrap();
        a.mov(rdi, rbx).unwrap();
        a.mov(edx, 1).unwrap();
        a.lea(rcx, ptr(rbx + 8)).unwrap();
        a.mov(r8d, 1).unwrap();
        a.call(qword_ptr(rbx + 16)).unwrap(); // KeAddSystemServiceTable
        a.mov(qword_ptr(rbx + 32), rax).unwrap();
        a.mov(qword_ptr(0u64).gs(), rbx).unwrap();
        a.mov(r10, 83u64).unwrap();
        a.mov(rdx, rbx).unwrap();
        a.mov(r8d, 8).unwrap();
        a.lea(r9, ptr(rbx + 40)).unwrap();
        a.lea(rax, ptr(rbx + 48)).unwrap();
        a.mov(qword_ptr(rsp + 40), rax).unwrap();
        a.mov(eax, 0x1000).unwrap();
        a.syscall().unwrap();
        a.mov(rdx, qword_ptr(0u64).gs()).unwrap();
        a.mov(qword_ptr(rbx + 56), rdx).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        let mut handler = CodeAssembler::new(64).unwrap();
        handler.sub(rsp, 8).unwrap();
        handler.call(qword_ptr(rbx + 24)).unwrap(); // KeUserModeCallback
        handler.mov(rcx, qword_ptr(rbx + 40)).unwrap();
        handler.mov(rdx, qword_ptr(rcx)).unwrap();
        handler.mov(qword_ptr(rbx + 64), rdx).unwrap();
        handler.add(rsp, 8).unwrap();
        handler.ret().unwrap();
        let entry = PREFERRED + 0x1800;
        let bytes = handler.assemble(entry).unwrap();
        file[0xe00..][..bytes.len()].copy_from_slice(&bytes);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut session = host
            .start_amd64(config, |m, elf| {
                let table = [
                    entry,
                    40,
                    elf.export(b"KeAddSystemServiceTable").unwrap().0,
                    elf.export(b"KeUserModeCallback").unwrap().0,
                ];
                m.vm.memory
                    .write(DATA, table.map(u64::to_le_bytes).as_flattened())
                    .unwrap();
                Ok(())
            })
            .unwrap();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(83)), "{stop:?}");
        for (offset, value) in [(32, 1), (48, 8), (56, DATA), (64, entry)] {
            assert_eq!(word(&session.machine, DATA + offset), value);
        }
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-THR-2, WINE-THR-3, PROC-MACH-2
    fn paused_wait(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        invoke(&mut a, "NtCreateEvent", &[DATA, 0x1f0003, 0, 1, 0], &[]);
        invoke(&mut a, "NtWaitForSingleObject", &[DATA, 0, DATA + 8], &[0]);
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        session
            .machine
            .vm
            .memory
            .write(DATA + 8, &(-500000i64).to_le_bytes())
            .unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_millis(5)));
        assert!(matches!(session.run(), Stop::Paused));
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(1)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0x102)), "{stop:?}");
    }

    /// Tells whether the host may move the clock on.
    type Skip = std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>;

    // The loops below count their laps here, and may keep a worker's handle,
    // the flag it sets and the start and end of their time in ticks of 100 ns.
    const LAPS: u64 = DATA;
    const FLAG: u64 = DATA + 8;
    const WORKER: u64 = DATA + 16;
    const MAIN: u64 = DATA + 24;
    const TIMES: u64 = DATA + 32;
    /// 50 ms, which a loop that does not wait laps thousands of times.
    const DELAY: u64 = DATA + 48;
    const WORKER_CODE: u64 = PREFERRED + 0x1800;

    /// Run `main` beside `worker` until it returns 0.
    fn polled(
        host: &mut Host,
        config: &Config<'_>,
        skip: Option<Skip>,
        main: impl FnOnce(&mut iced_x86::code_asm::CodeAssembler),
        worker: impl FnOnce(&mut iced_x86::code_asm::CodeAssembler),
    ) -> Session64 {
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, DATA).unwrap();
        main(&mut a);
        a.xor(eax, eax).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, DATA).unwrap();
        worker(&mut a);
        invoke(&mut a, "NtTerminateThread", &[u64::MAX - 1, 0], &[]);
        a.ud2().unwrap();
        let body = a.assemble(WORKER_CODE).unwrap();
        file[0xe00..][..body.len()].copy_from_slice(&body);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        options.time_skip = skip;
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        let delay = (-500_000i64).to_le_bytes();
        session.machine.vm.memory.write(DELAY, &delay).unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(20)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        assert_eq!(session.interpreter_fallbacks(), 0);
        session
    }

    /// Check a loop of at least 200 laps and 50 ms. Returns its laps that did
    /// not wait.
    fn rested(session: &Session64, what: &str) -> u64 {
        let laps = word(&session.machine, LAPS);
        let rounds = session.scheduling().polling_rounds;
        // A lap per millisecond, those that prove the loop idle and some for
        // wakes, however slow the host is.
        assert!(laps < 500, "{what}: {laps} laps, {rounds} rounds");
        assert!(
            laps >= 200 && rounds > 0,
            "{what}: {laps} laps, {rounds} rounds"
        );
        laps - rounds.min(laps)
    }

    // spec: PROC-CLOCK-5, PROC-CLOCK-6, PROC-CLOCK-7, PROC-CLOCK-1, PROC-MACH-2
    fn polling_loops(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let thread = |a: &mut CodeAssembler| {
            let args = [
                WORKER,
                0x1fffff,
                0,
                u64::MAX,
                WORKER_CODE,
                DATA,
                0,
                0,
                0,
                0,
                0,
            ];
            invoke(a, "NtCreateThreadEx", &args, &[]);
        };
        let now = |a: &mut CodeAssembler, slot: u64| {
            invoke(a, "NtQueryPerformanceCounter", &[slot, 0], &[]);
        };
        let rest = |a: &mut CodeAssembler| {
            invoke(a, "NtDelayExecution", &[0, DELAY], &[]);
        };
        // Sleep until the other thread lapped often enough to prove its loop.
        let rest_laps = |a: &mut CodeAssembler| {
            let mut again = a.create_label();
            a.set_label(&mut again).unwrap();
            rest(a);
            a.cmp(qword_ptr(rbx), 200).unwrap();
            a.jb(again).unwrap();
        };
        // Yield until the flag is set, after `observe` in each lap.
        let wait_flag = |a: &mut CodeAssembler, observe: &dyn Fn(&mut CodeAssembler)| {
            let mut lap = a.create_label();
            a.nop().unwrap(); // `invoke` ends in a label
            a.set_label(&mut lap).unwrap();
            a.inc(qword_ptr(rbx)).unwrap();
            observe(a);
            invoke(a, "NtYieldExecution", &[], &[]);
            a.cmp(dword_ptr(rbx + 8), 0).unwrap();
            a.je(lap).unwrap();
        };
        let clock_poll = |a: &mut CodeAssembler| {
            now(a, TIMES);
            let mut lap = a.create_label();
            a.nop().unwrap(); // `invoke` ends in a label
            a.set_label(&mut lap).unwrap();
            a.inc(qword_ptr(rbx)).unwrap();
            now(a, TIMES + 8);
            invoke(a, "NtYieldExecution", &[], &[]);
            a.mov(rax, qword_ptr(rbx + 40)).unwrap();
            a.sub(rax, qword_ptr(rbx + 32)).unwrap();
            a.cmp(rax, 500_000).unwrap();
            a.jl(lap).unwrap();
            a.cmp(qword_ptr(rbx), 200).unwrap();
            a.jb(lap).unwrap();
        };
        let idle = |_: &mut CodeAssembler| ();

        // A loop that reads the clock rests until the next tick in each lap,
        // and its clock keeps the time of the host.
        let start = Instant::now();
        let session = polled(host, config, None, clock_poll, idle);
        assert!(start.elapsed() >= Duration::from_millis(50));
        rested(&session, "clock");
        drop(session);

        // With a skip requested it needs the full proof, rests all the same
        // and never moves the clock on itself.
        let skip: Skip = std::sync::Arc::new(|_| true);
        let start = Instant::now();
        let session = polled(host, config, Some(skip), clock_poll, idle);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(rested(&session, "skipping") >= 64);
        assert_eq!(session.scheduling().active_time_skips, 0);
        drop(session);

        // Each lap computes longer than the one before, so none waits.
        let compute = |a: &mut CodeAssembler| {
            let (mut lap, mut spin) = (a.create_label(), a.create_label());
            a.set_label(&mut lap).unwrap();
            a.inc(qword_ptr(rbx)).unwrap();
            a.mov(rcx, qword_ptr(rbx)).unwrap();
            a.set_label(&mut spin).unwrap();
            a.dec(rcx).unwrap();
            a.jnz(spin).unwrap();
            invoke(a, "NtYieldExecution", &[], &[]);
            a.cmp(qword_ptr(rbx), 2000).unwrap();
            a.jb(lap).unwrap();
        };
        let session = polled(host, config, None, compute, idle);
        assert_eq!(word(&session.machine, LAPS), 2000);
        assert_eq!(session.scheduling().polling_rounds, 0);
        drop(session);

        // While a worker computes, a loop on its flag never holds it up, even
        // with a proof of its own.
        let session = polled(
            host,
            config,
            None,
            |a| {
                thread(a);
                wait_flag(a, &|_| ());
            },
            |a| {
                let mut spin = a.create_label();
                a.mov(ecx, 100_000_000).unwrap();
                a.set_label(&mut spin).unwrap();
                a.dec(ecx).unwrap();
                a.jnz(spin).unwrap();
                a.mov(dword_ptr(rbx + 8), 1).unwrap();
            },
        );
        assert_eq!(session.scheduling().polling_rounds, 0);
        drop(session);

        // A flag in guest memory, which no host call reports.
        let session = polled(
            host,
            config,
            None,
            |a| {
                thread(a);
                wait_flag(a, &|_| ());
            },
            |a| {
                rest_laps(a);
                a.mov(dword_ptr(rbx + 8), 1).unwrap();
            },
        );
        rested(&session, "memory");
        drop(session);

        // An APC that arrives while its thread polls with alerts.
        let session = polled(
            host,
            config,
            None,
            |a| {
                let me = [u64::MAX, u64::MAX - 1, u64::MAX, MAIN, 0, 0, 2];
                invoke(a, "NtDuplicateObject", &me, &[]);
                thread(a);
                wait_flag(a, &|a| {
                    invoke(a, "NtTestAlert", &[], &[]);
                    a.mov(rax, RESULTS + 64).unwrap();
                    a.mov(rax, qword_ptr(rax)).unwrap();
                    a.mov(dword_ptr(rbx + 8), eax).unwrap();
                });
            },
            |a| {
                rest_laps(a);
                let apc = [MAIN, WORKER_CODE, FLAG, 0, 0];
                invoke(a, "NtQueueApcThread", &apc, &[0]);
            },
        );
        rested(&session, "APC");
        assert_eq!(word(&session.machine, RESULTS + 64), FLAG);
        drop(session);

        // A message that is posted while its thread peeks.
        let session = polled(
            host,
            config,
            None,
            |a| {
                a.mov(rax, qword_ptr(0x48u64).gs()).unwrap();
                a.mov(qword_ptr(rbx + 24), rax).unwrap();
                thread(a);
                wait_flag(a, &|a| {
                    a.mov(r10, RESULTS).unwrap();
                    a.xor(edx, edx).unwrap();
                    a.xor(r8d, r8d).unwrap();
                    a.xor(r9d, r9d).unwrap();
                    a.mov(qword_ptr(rsp + 40), 1).unwrap(); // PM_REMOVE
                    a.mov(eax, 0x14ca).unwrap(); // NtUserPeekMessage
                    a.syscall().unwrap();
                    a.mov(dword_ptr(rbx + 8), eax).unwrap();
                });
            },
            |a| {
                rest_laps(a);
                a.mov(r10, qword_ptr(rbx + 24)).unwrap();
                a.mov(edx, 0x8003).unwrap();
                a.xor(r8d, r8d).unwrap();
                a.xor(r9d, r9d).unwrap();
                a.mov(eax, 0x14d2).unwrap(); // NtUserPostThreadMessage
                a.syscall().unwrap();
            },
        );
        rested(&session, "messages");
        assert_eq!(word(&session.machine, RESULTS + 8) as u32, 0x8003);
        drop(session);

        // A wait of 0.1 ms ends on a whole millisecond.
        let session = polled(
            host,
            config,
            None,
            |a| {
                a.mov(qword_ptr(rbx + 48), -1000).unwrap();
                now(a, TIMES);
                rest(a);
                now(a, TIMES + 8);
            },
            idle,
        );
        let [start, end] = [0, 8].map(|at| word(&session.machine, TIMES + at));
        let tick = (start + 1000).next_multiple_of(10_000);
        assert!(end >= tick, "{start} to {end}");
    }

    // spec: PROC-CLOCK-6, PROC-CLOCK-7, PROC-MACH-2
    fn standing_loops(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        // The worker rests this often before it ends the loop, so that ticks
        // would give the loop 500 rounds and its own deadlines give it few.
        const RESTS: u64 = 10;
        const COUNT: u64 = DATA + 56;
        const EVENT: u64 = DATA + 64;
        // `observe` leaves what it found in EAX. Nothing counts the laps.
        let stand = |a: &mut CodeAssembler, observe: &dyn Fn(&mut CodeAssembler)| {
            let args = [
                WORKER,
                0x1fffff,
                0,
                u64::MAX,
                WORKER_CODE,
                DATA,
                0,
                0,
                0,
                0,
                0,
            ];
            invoke(a, "NtCreateThreadEx", &args, &[]);
            let mut lap = a.create_label();
            a.nop().unwrap(); // `invoke` ends in a label
            a.set_label(&mut lap).unwrap();
            observe(a);
            a.mov(edi, eax).unwrap();
            invoke(a, "NtYieldExecution", &[], &[]);
            a.test(edi, edi).unwrap();
            a.jz(lap).unwrap();
        };
        let rest = |a: &mut CodeAssembler| {
            let mut again = a.create_label();
            a.mov(qword_ptr(rbx + 56), RESTS as i32).unwrap();
            a.set_label(&mut again).unwrap();
            invoke(a, "NtDelayExecution", &[0, DELAY], &[]);
            a.dec(qword_ptr(rbx + 56)).unwrap();
            a.jnz(again).unwrap();
        };
        let flag = |a: &mut CodeAssembler| {
            a.mov(eax, dword_ptr(rbx + 8)).unwrap();
        };
        let set = |a: &mut CodeAssembler| {
            a.mov(dword_ptr(rbx + 8), 1).unwrap();
        };
        let rested = |session: &Session64, start: Instant, what: &str| {
            let elapsed = start.elapsed().as_millis() as u64;
            let stats = session.scheduling();
            let (rounds, events, steps) = (
                stats.polling_rounds,
                stats.event_rounds,
                stats.witnessed_instructions,
            );
            let report = format!(
                "{what}: {elapsed} ms, {rounds} rounds, {events} without a tick, \
                 {steps} witnessed instructions"
            );
            println!("{report}");
            assert_eq!(word(&session.machine, COUNT), 0, "{report}");
            assert!(elapsed >= 50 * RESTS, "{report}");
            assert!(events >= RESTS / 2, "{report}");
            assert!(rounds < 25 * RESTS, "{report}");
            assert!(steps / events < 1 << 14, "{report}");
        };

        let start = Instant::now();
        let session = polled(
            host,
            config,
            None,
            |a| stand(a, &flag),
            |a| {
                rest(a);
                set(a);
            },
        );
        rested(&session, start, "memory");
        drop(session);

        // The try of an object that the worker signals.
        let start = Instant::now();
        let session = polled(
            host,
            config,
            None,
            |a| {
                invoke(a, "NtCreateEvent", &[EVENT, 0x1f0003, 0, 1, 0], &[]);
                stand(a, &|a| {
                    a.mov(qword_ptr(rbx + 72), 0).unwrap();
                    invoke(a, "NtWaitForSingleObject", &[EVENT, 0, DATA + 72], &[0]);
                    a.xor(eax, 0x102).unwrap(); // STATUS_TIMEOUT
                    a.cmp(eax, 1).unwrap();
                    a.sbb(eax, eax).unwrap();
                    a.inc(eax).unwrap();
                });
            },
            |a| {
                rest(a);
                invoke(a, "NtSetEvent", &[EVENT, 0], &[0]);
            },
        );
        rested(&session, start, "object");
        drop(session);

        let start = Instant::now();
        let session = polled(
            host,
            config,
            None,
            |a| {
                a.mov(rax, qword_ptr(0x48u64).gs()).unwrap();
                a.mov(qword_ptr(rbx + 24), rax).unwrap();
                stand(a, &|a| {
                    a.mov(r10, RESULTS).unwrap();
                    a.xor(edx, edx).unwrap();
                    a.xor(r8d, r8d).unwrap();
                    a.xor(r9d, r9d).unwrap();
                    a.mov(qword_ptr(rsp + 40), 1).unwrap(); // PM_REMOVE
                    a.mov(eax, 0x14ca).unwrap(); // NtUserPeekMessage
                    a.syscall().unwrap();
                });
            },
            |a| {
                rest(a);
                a.mov(r10, qword_ptr(rbx + 24)).unwrap();
                a.mov(edx, 0x8003).unwrap();
                a.xor(r8d, r8d).unwrap();
                a.xor(r9d, r9d).unwrap();
                a.mov(eax, 0x14d2).unwrap(); // NtUserPostThreadMessage
                a.syscall().unwrap();
            },
        );
        rested(&session, start, "messages");
        assert_eq!(word(&session.machine, RESULTS + 8) as u32, 0x8003);
        drop(session);

        // No delivery ends the loops below. Sleeping for one would hang them.
        let ticks = |session: &Session64, start: Instant, what: &str| {
            let stats = session.scheduling();
            let (elapsed, rounds) = (start.elapsed().as_millis(), stats.polling_rounds);
            println!("{what}: {elapsed} ms, {rounds} rounds");
            assert_eq!(stats.event_rounds, 0, "{what}");
            assert!(stats.polling_rounds >= 50, "{what}");
        };
        let idle = |_: &mut CodeAssembler| ();
        // The interrupt time, which the host stores to the shared page.
        let shared = u64::from(adv_nt::kuser::ADDRESS) + 8;
        let start = Instant::now();
        let session = polled(
            host,
            config,
            None,
            |a| {
                let mut lap = a.create_label();
                a.mov(rsi, shared).unwrap();
                a.mov(r12, qword_ptr(rsi)).unwrap();
                a.add(r12, 1_000_000).unwrap();
                a.set_label(&mut lap).unwrap();
                invoke(a, "NtYieldExecution", &[], &[]);
                a.cmp(qword_ptr(rsi), r12).unwrap();
                a.jb(lap).unwrap();
            },
            idle,
        );
        ticks(&session, start, "shared clock");
        drop(session);

        // The time-stamp counter.
        let start = Instant::now();
        let session = polled(
            host,
            config,
            None,
            |a| {
                let mut lap = a.create_label();
                let now = |a: &mut CodeAssembler| {
                    a.rdtsc().unwrap();
                    a.shl(rdx, 32).unwrap();
                    a.or(rax, rdx).unwrap();
                };
                now(a);
                a.mov(r12, rax).unwrap();
                a.mov(r13, adv_cpu::TSC_FREQ / 10).unwrap();
                a.set_label(&mut lap).unwrap();
                invoke(a, "NtYieldExecution", &[], &[]);
                now(a);
                a.sub(rax, r12).unwrap();
                a.cmp(rax, r13).unwrap();
                a.jb(lap).unwrap();
            },
            idle,
        );
        ticks(&session, start, "time-stamp counter");
        drop(session);

        // Bounded tries of an event, counted in a register and in memory.
        for (memory, tries) in [(false, 50), (false, 300), (true, 300)] {
            let start = Instant::now();
            let session = polled(
                host,
                config,
                None,
                |a| {
                    invoke(a, "NtCreateEvent", &[EVENT, 0x1f0003, 0, 1, 0], &[]);
                    let mut lap = a.create_label();
                    a.mov(r12d, tries).unwrap();
                    a.mov(dword_ptr(rbx + 80), tries).unwrap();
                    a.set_label(&mut lap).unwrap();
                    a.mov(qword_ptr(rbx + 72), 0).unwrap();
                    invoke(a, "NtWaitForSingleObject", &[EVENT, 0, DATA + 72], &[0]);
                    invoke(a, "NtYieldExecution", &[], &[]);
                    if memory {
                        a.dec(dword_ptr(rbx + 80)).unwrap();
                    } else {
                        a.dec(r12d).unwrap();
                    }
                    a.jnz(lap).unwrap();
                },
                idle,
            );
            if tries == 50 {
                assert_eq!(session.scheduling().polling_rounds, 0);
            } else {
                ticks(&session, start, "bounded tries");
            }
        }
    }

    /// Where the fronts' COM interface headers live below 4 GiB.
    const INTERFACES: std::ops::Range<u64> = 0x1_0000..0x1_0000_0000;

    // spec: WINE-SES-1, A64-AMD64-1
    fn automatic_fronts(host: &mut Host, config: &Config<'_>) {
        use adv_runtime::wine::session::SessionOptions;
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, IMPORTS).unwrap();
        a.mov(rcx, RESULTS).unwrap();
        a.mov(edx, 0x41).unwrap();
        a.mov(r8d, 5).unwrap();
        a.call(qword_ptr(rbx)).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.mov(rdx, RESULTS + 8).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.call(qword_ptr(rbx + 16)).unwrap();
        a.mov(qword_ptr(rbx + 0x110), rax).unwrap();
        // An unrelated 64-bit address with identical low bits cannot retain the device.
        a.mov(rcx, qword_ptr(rbx + 0x108)).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.mov(rdx, 1u64 << 32).unwrap();
        a.xor(rcx, rdx).unwrap();
        a.call(qword_ptr(rax + 8)).unwrap();
        a.mov(qword_ptr(rbx + 0x178), rax).unwrap();
        // Lock a wrapping secondary buffer, write through both returned
        // addresses, unlock it, then lock again to see the service's bytes.
        a.mov(rcx, qword_ptr(rbx + 0x108)).unwrap();
        a.mov(rdx, RESULTS + 128).unwrap();
        a.mov(r8, RESULTS + 64).unwrap();
        a.xor(r9d, r9d).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.call(qword_ptr(rax + 24)).unwrap();
        let mut failed = a.create_label();
        a.test(eax, eax).unwrap();
        a.jnz(failed).unwrap();
        a.mov(rdi, RESULTS).unwrap();
        for first in [true, false] {
            a.mov(rcx, qword_ptr(rdi + 64)).unwrap();
            a.mov(edx, 252).unwrap();
            a.mov(r8d, 8).unwrap();
            a.lea(r9, ptr(rdi + 72)).unwrap();
            for i in 0..3 {
                a.lea(rax, ptr(rdi + 80 + 8 * i)).unwrap();
                a.mov(qword_ptr(rsp + 32 + 8 * i), rax).unwrap();
            }
            a.mov(qword_ptr(rsp + 56), 0).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 11 * 8)).unwrap();
            a.test(eax, eax).unwrap();
            a.jnz(failed).unwrap();
            a.mov(rcx, qword_ptr(rdi + 64)).unwrap();
            a.mov(rdx, qword_ptr(rdi + 72)).unwrap();
            a.mov(r8d, dword_ptr(rdi + 80)).unwrap();
            a.mov(r9, qword_ptr(rdi + 88)).unwrap();
            a.mov(eax, dword_ptr(rdi + 96)).unwrap();
            a.mov(qword_ptr(rsp + 32), rax).unwrap();
            if first {
                a.mov(dword_ptr(rdx), 0x10203040).unwrap();
                a.mov(dword_ptr(r9), 0x50607080).unwrap();
            } else {
                a.mov(eax, dword_ptr(rdx)).unwrap();
                a.mov(dword_ptr(rdi + 104), eax).unwrap();
                a.mov(eax, dword_ptr(r9)).unwrap();
                a.mov(dword_ptr(rdi + 108), eax).unwrap();
            }
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 19 * 8)).unwrap();
            a.test(eax, eax).unwrap();
            a.jnz(failed).unwrap();
        }
        // Release Notify first and Play/Stop the buffer. Query it again,
        // release the buffer first, then clear notifications and release Notify.
        let (buffer, notify) = (64, 208);
        for calls in [
            [(notify, 2), (buffer, 12), (buffer, 18)],
            [(buffer, 2), (notify, 3), (notify, 2)],
        ] {
            a.mov(rcx, qword_ptr(rdi + buffer)).unwrap();
            a.lea(rdx, ptr(rdi + 192)).unwrap();
            a.lea(r8, ptr(rdi + notify)).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax)).unwrap(); // QueryInterface(IID_IDirectSoundNotify)
            a.test(eax, eax).unwrap();
            a.jnz(failed).unwrap();
            for (this, slot) in calls {
                a.mov(rcx, qword_ptr(rdi + this)).unwrap();
                a.xor(edx, edx).unwrap();
                a.xor(r8d, r8d).unwrap();
                a.xor(r9d, r9d).unwrap();
                a.mov(rax, qword_ptr(rcx)).unwrap();
                a.call(qword_ptr(rax + slot * 8)).unwrap();
                a.test(eax, eax).unwrap();
                a.jnz(failed).unwrap();
            }
        }
        a.mov(rcx, qword_ptr(rbx + 0x108)).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.call(qword_ptr(rax + 16)).unwrap(); // IUnknown::Release
        a.mov(qword_ptr(rbx + 0x118), rax).unwrap();
        a.mov(rcx, DATA).unwrap();
        a.xor(edx, edx).unwrap();
        a.mov(r8, RESULTS).unwrap();
        a.call(qword_ptr(rbx + 32)).unwrap();
        a.mov(qword_ptr(rbx + 0x120), rax).unwrap();
        #[cfg(feature = "gpu")]
        {
            a.mov(ecx, 32).unwrap();
            a.call(qword_ptr(rbx + 48)).unwrap();
            a.mov(rsi, rax).unwrap();
            a.mov(rcx, rsi).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 32)).unwrap(); // IDirect3D9::GetAdapterCount
            a.mov(qword_ptr(rbx + 0x128), rax).unwrap();
            a.mov(rcx, rsi).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 16)).unwrap();
            a.mov(qword_ptr(rbx + 0x130), rax).unwrap();
        }
        a.xor(r10d, r10d).unwrap();
        a.mov(edx, 9).unwrap(); // NtUserCallOneParam_GetSystemMetrics
        a.mov(eax, 0x133d).unwrap();
        a.syscall().unwrap();
        a.set_label(&mut failed).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        file[0xe00..0xe04].copy_from_slice(&[0x48, 0x89, 0xf8, 0xc3]); // SysV return RDI
        let data = 0x98 + 240 + 40;
        file[data + 16..data + 20].copy_from_slice(&4096u32.to_le_bytes());
        file[data + 20..data + 24].copy_from_slice(&0x1600u32.to_le_bytes());
        file.resize(0x2600, 0);
        file.copy_within(0x400..0x600, 0x1600);
        let imports = 0x98 + 112 + dir::IMPORT * 8;
        file[imports..imports + 8]
            .copy_from_slice([0x3400u32, 100].map(u32::to_le_bytes).as_flattened());
        for (i, (module, name)) in [
            ("msvcrt.dll", "memset"),
            ("dsound.dll", "DirectSoundCreate8"),
            ("ntdll.dll", "__wine_unix_call"),
            #[cfg(feature = "gpu")]
            ("d3d9.dll", "Direct3DCreate9"),
        ]
        .into_iter()
        .enumerate()
        {
            let desc = 0x1a00 + 20 * i;
            let names = 0x3500 + i as u32 * 64;
            let entry = 0x3480 + i as u32 * 16;
            file[desc..desc + 20].copy_from_slice(
                [entry, 0, 0, names, 0x3200 + i as u32 * 16]
                    .map(u32::to_le_bytes)
                    .as_flattened(),
            );
            file[entry as usize - 0x1a00..][..4].copy_from_slice(&(names + 16).to_le_bytes());
            let start = names as usize - 0x1a00;
            file[start..][..module.len()].copy_from_slice(module.as_bytes());
            file[start + 18..][..name.len()].copy_from_slice(name.as_bytes());
        }
        fs::write(config.exe.unwrap(), file).unwrap();
        {
            let session = host.start_amd64(config, |_, _| Ok(())).unwrap();
            let entry = word(&session.machine, IMPORTS);
            assert!(
                session
                    .machine
                    .vm
                    .memory
                    .page_permissions(entry)
                    .unwrap()
                    .execute
            );
            assert_eq!(
                word(&session.machine, IMPORTS + 32),
                session.unix_call_thunk().0
            );
            assert_eq!(word(&session.machine, IMPORTS + 16), 0);
        }
        let (frames, _consumer) = adv_runtime::frame_mailbox();
        let options = SessionOptions::default()
            .with_frame_producer(frames, adv_sync::WakeEvent::new().unwrap());
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        session
            .machine
            .vm
            .memory
            .write(DATA, &(PREFERRED + 0x1800).to_le_bytes())
            .unwrap();
        let mem = &mut session.machine.vm.memory;
        mem.write(
            RESULTS + 128,
            [24u32, 0x100, 256, 0].map(u32::to_le_bytes).as_flattened(),
        )
        .unwrap();
        mem.write(RESULTS + 144, &(RESULTS + 160).to_le_bytes())
            .unwrap();
        mem.write(
            RESULTS + 192,
            &adv_abi::com::parse_guid("{b0210783-89cd-11d0-af08-00a0c925cd16}").unwrap(),
        )
        .unwrap();
        mem.write(
            RESULTS + 160,
            [0x00010001u32, 22050, 44100, 0x00100002, 0]
                .map(u32::to_le_bytes)
                .as_flattened(),
        )
        .unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(2)));
        let parameters = word(&session.machine, session.process.peb.0 + 0x20);
        assert_ne!(word(&session.machine, parameters + 0x68), 0);
        assert_ne!(word(&session.machine, parameters + 0x78), 0);
        assert_ne!(word(&session.machine, parameters + 0x80), 0);
        assert_eq!(
            word(&session.machine, IMPORTS + 32),
            session.unix_call_thunk().0
        );
        #[cfg(feature = "gpu")]
        for (module, name) in [
            ("d3d9.dll", "Direct3DCreate9"),
            ("dxgi.dll", "CreateDXGIFactory1"),
            ("d3d11.dll", "D3D11CreateDevice"),
        ] {
            assert!(session.win64_import(module, name, None).unwrap().is_some());
        }
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(640)), "{stop:?}");
        assert_eq!(word(&session.machine, RESULTS), 0x41_4141_4141);
        let device = word(&session.machine, RESULTS + 8);
        let buffer = word(&session.machine, RESULTS + 64);
        assert!(INTERFACES.contains(&device) && INTERFACES.contains(&buffer));
        assert!(buffer.abs_diff(device) >= 16);
        assert_eq!(word(&session.machine, RESULTS + 120), 0x80070057);
        assert_eq!(word(&session.machine, RESULTS + 104), 0x5060708010203040);
        for offset in [72, 88] {
            assert!(word(&session.machine, RESULTS + offset) > u64::from(u32::MAX));
        }
        assert_eq!(word(&session.machine, RESULTS + 16), 0);
        assert_eq!(word(&session.machine, RESULTS + 24), 0);
        assert_eq!(word(&session.machine, RESULTS + 32), RESULTS);
        #[cfg(feature = "gpu")]
        {
            assert_eq!(word(&session.machine, RESULTS + 40), 1);
            assert_eq!(word(&session.machine, RESULTS + 48), 0);
        }
        assert_eq!(session.frames_presented(), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-SES-1, A64-CALL-6
    #[cfg(feature = "gpu")]
    fn native_device(host: &mut Host, config: &Config<'_>) {
        use adv_runtime::wine::session::SessionOptions;
        use iced_x86::code_asm::*;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        a.mov(rbx, DATA).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.mov(edx, 1).unwrap(); // D3D_DRIVER_TYPE_HARDWARE
        a.xor(r8d, r8d).unwrap();
        a.xor(r9d, r9d).unwrap();
        for (i, value) in [0, 0, 7, DATA + 8, DATA + 40, DATA + 16]
            .into_iter()
            .enumerate()
        {
            a.mov(rax, value).unwrap();
            a.mov(qword_ptr(rsp + 32 + 8 * i as i32), rax).unwrap();
        }
        a.call(qword_ptr(rbx)).unwrap();
        let mut done = a.create_label();
        a.test(eax, eax).unwrap();
        a.jnz(done).unwrap();
        a.mov(rcx, qword_ptr(rbx + 8)).unwrap();
        a.lea(rdx, ptr(rbx + 24)).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.call(qword_ptr(rax + 40 * 8)).unwrap(); // GetImmediateContext
        // ID3D11Device::CreateBuffer and CreateTexture2D
        for (slot, desc, out) in [(3, 64, 32), (5, 128, 48)] {
            a.mov(rcx, qword_ptr(rbx + 8)).unwrap();
            a.lea(rdx, ptr(rbx + desc)).unwrap();
            a.xor(r8d, r8d).unwrap();
            a.lea(r9, ptr(rbx + out)).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + slot * 8)).unwrap();
            a.test(eax, eax).unwrap();
            a.jnz(done).unwrap();
        }
        // The surface owns a second COM face of the same texture.
        a.mov(rcx, qword_ptr(rbx + 48)).unwrap();
        a.lea(rdx, ptr(rbx + 192)).unwrap();
        a.lea(r8, ptr(rbx + 56)).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.call(qword_ptr(rax)).unwrap();
        a.test(eax, eax).unwrap();
        a.jnz(done).unwrap();
        for (offset, result) in [(56, 216), (48, 224)] {
            a.mov(rcx, qword_ptr(rbx + offset)).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 16)).unwrap();
            a.mov(qword_ptr(rbx + result), rax).unwrap();
        }
        a.mov(rcx, qword_ptr(rbx + 8)).unwrap();
        a.lea(rdx, ptr(rbx + 64)).unwrap();
        a.xor(r8d, r8d).unwrap();
        a.lea(r9, ptr(rbx + 208)).unwrap();
        a.mov(rax, qword_ptr(rcx)).unwrap();
        a.call(qword_ptr(rax + 3 * 8)).unwrap();
        a.test(eax, eax).unwrap();
        a.jnz(done).unwrap();
        for offset in [208, 32, 24, 16, 8] {
            a.mov(rcx, qword_ptr(rbx + offset)).unwrap();
            a.mov(rax, qword_ptr(rcx)).unwrap();
            a.call(qword_ptr(rax + 16)).unwrap();
        }
        a.xor(eax, eax).unwrap();
        a.set_label(&mut done).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut options = SessionOptions::default().with_graphics();
        options.gpu = Some(adv_device::gpu::Gpu::request(false).unwrap());
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        let entry = session
            .win64_import("d3d11.dll", "D3D11CreateDevice", None)
            .unwrap()
            .unwrap();
        let m = &mut session.machine;
        m.vm.memory.write(DATA, &entry.0.to_le_bytes()).unwrap();
        m.vm.memory
            .write(
                DATA + 64,
                [256u32, 0, 1, 0, 0, 0].map(u32::to_le_bytes).as_flattened(),
            )
            .unwrap();
        m.vm.memory
            .write(
                DATA + 128,
                [8u32, 8, 1, 1, 28, 1, 0, 0, 8, 0, 0]
                    .map(u32::to_le_bytes)
                    .as_flattened(),
            )
            .unwrap();
        // IID_IDXGISurface
        m.vm.memory
            .write(
                DATA + 192,
                &[
                    0x6c, 0xb5, 0xfc, 0xca, 0xc3, 0x6a, 0x89, 0x48, 0xbf, 0x47, 0x9e, 0x23, 0xbb,
                    0xd2, 0x60, 0xec,
                ],
            )
            .unwrap();
        m.set_execution_budget(Some(Duration::from_secs(3)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        let m = &session.machine;
        assert_eq!(word(m, DATA + 16), word(m, DATA + 24));
        assert_eq!(word(m, DATA + 216), 1);
        assert_eq!(word(m, DATA + 224), 0);
        assert_eq!(word(m, word(m, DATA + 208)), word(m, word(m, DATA + 32)));
        // A released interface's address can serve the next one, so only those
        // that lived together are apart.
        for together in [&[8, 16, 32, 48, 56][..], &[8, 16, 32, 208]] {
            let mut pointers: Vec<_> = together.iter().map(|at| word(m, DATA + at)).collect();
            pointers.sort_unstable();
            assert!(pointers.iter().all(|at| INTERFACES.contains(at)));
            assert!(pointers.windows(2).all(|pair| pair[1] - pair[0] >= 16));
        }
        for at in [8, 16, 32, 48, 56, 208] {
            let ptr = word(m, DATA + at);
            let vtable = word(m, ptr);
            assert!(
                m.vm.memory
                    .page_permissions(word(m, vtable + 16))
                    .unwrap()
                    .execute
            );
        }
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: WINE-DLL-1, GFX-METAL-1, GFX-VK-1, A64-AMD64-1
    #[cfg(feature = "gpu")]
    fn native_vulkan(host: &mut Host, config: &Config<'_>) {
        use adv_runtime::wine::session::SessionOptions;
        use iced_x86::code_asm::*;
        use naga::{back::spv, valid};
        let shader = naga::front::wgsl::parse_str(
            "
            @vertex fn vs(@location(0) xy:vec2f)->@builtin(position) vec4f {
                return vec4f(xy,0.5,1.0);
            }
            // The block stride does not divide a power-of-two upload offset.
            struct Tint { blue: array<f32,1>, rg: vec2f, alpha: array<f32,2> }
            var<immediate> tint: Tint;
            @fragment fn fs()->@location(0) vec4f {
                return vec4f(tint.rg,tint.blue[0],tint.alpha[0]);
            }
        ",
        )
        .unwrap();
        let info = valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
            .validate(&shader)
            .unwrap();
        let mut words = spv::write_vec(&shader, &info, &Default::default(), None).unwrap();
        // SPIR-V OpMemberDecorate Offset. Pack the vec2 at byte 4 as
        // permitted by Vulkan relaxed block layout.
        let mut at = 5;
        let mut adjusted = 0;
        while at < words.len() {
            if words[at] == (5 << 16 | 72)
                && words[at + 3] == 35
                && matches!((words[at + 2], words[at + 4]), (1, 8) | (2, 16))
            {
                words[at + 4] -= 4;
                adjusted += 1;
            }
            at += (words[at] >> 16) as usize;
        }
        assert_eq!(adjusted, 2);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let mut imports = Vec::new();
        let h = DATA + 384;
        let p = DATA + 640;
        let code = 0x2_8000_0000u64;
        macro_rules! call {
            ($name:literal, $args:expr, $slots:expr) => {{
                let slot = DATA + imports.len() as u64 * 8;
                imports.push((slot, "vulkan-1.dll", $name));
                call_front(&mut a, Target::Import(slot), $args, $slots, h + 192);
            }};
        }
        call!("vkGetInstanceProcAddr", &[0, p + 1280], &[]);
        a.mov(rbx, h).unwrap();
        a.mov(qword_ptr(rbx + 96), rax).unwrap();
        call_front(&mut a, Target::Import(h + 96), &[p, 0, h], &[], h + 192);
        call!("vkEnumeratePhysicalDevices", &[h, h + 8, h + 16], &[0]);
        call!(
            "vkGetPhysicalDeviceFormatProperties",
            &[h + 16, 51, p + 1632],
            &[0]
        );
        call!("vkCreateDevice", &[h + 16, p, 0, h + 24], &[0]);
        call!("vkGetDeviceQueue", &[h + 24, 0, 0, h + 32], &[0]);
        call!("vkCreateWin32SurfaceKHR", &[h, p, 0, p + 88], &[0]);
        call!("vkCreateSwapchainKHR", &[h + 24, p + 64, 0, h + 40], &[0]);
        call!(
            "vkGetSwapchainImagesKHR",
            &[h + 24, h + 40, h + 48, h + 104],
            &[0, 1]
        );
        call!("vkCreateSemaphore", &[h + 24, p, 0, h + 168], &[0]);
        call!("vkCreateSemaphore", &[h + 24, p, 0, h + 176], &[0]);
        call!(
            "vkAcquireNextImageKHR",
            &[h + 24, h + 40, u64::MAX, h + 168, 0, h + 56],
            &[0, 1, 3]
        );
        a.mov(eax, dword_ptr(rbx + 56)).unwrap();
        a.mov(rax, qword_ptr(rbx + rax * 8 + 104)).unwrap();
        a.mov(qword_ptr(rbx + 440), rax).unwrap();
        call!("vkCreateImageView", &[h + 24, p + 160, 0, p + 1040], &[0]);
        call!("vkCreateShaderModule", &[h + 24, p + 240, 0, p + 312], &[0]);
        a.mov(rbx, p).unwrap();
        a.mov(rax, qword_ptr(rbx + 312)).unwrap();
        a.mov(qword_ptr(rbx + 360), rax).unwrap();
        call!("vkCreatePipelineLayout", &[h + 24, p, 0, p + 504], &[0]);
        call!(
            "vkCreateGraphicsPipelines",
            &[h + 24, 0, 1, p + 400, 0, h + 72],
            &[0]
        );
        call!("vkAllocateMemory", &[h + 24, p + 1320, 0, h + 120], &[0]);
        call!(
            "vkMapMemory",
            &[h + 24, h + 120, 0, u64::MAX, 0, h + 128],
            &[0, 1]
        );
        a.mov(rbx, h).unwrap();
        a.mov(rcx, qword_ptr(rbx + 128)).unwrap();
        for (i, value) in [-0.8f32, -0.8, 0.8, -0.8, 0., -0.8].into_iter().enumerate() {
            a.mov(dword_ptr(rcx + i as i32 * 4), value.to_bits())
                .unwrap();
        }
        for (slot, offset) in [(h + 136, 0), (h + 144, 256)] {
            call!("vkCreateBuffer", &[h + 24, p + 1360, 0, slot], &[0]);
            call!(
                "vkBindBufferMemory",
                &[h + 24, slot, h + 120, offset],
                &[0, 1, 2]
            );
        }
        call!("vkCreateFence", &[h + 24, p, 0, h + 152], &[0]);
        call!("vkCreateCommandPool", &[h + 24, p, 0, p + 864], &[0]);
        call!("vkAllocateCommandBuffers", &[h + 24, p + 848, h + 80], &[0]);
        call!("vkBeginCommandBuffer", &[h + 80, p], &[0]);
        call!(
            "vkCmdCopyBuffer",
            &[h + 80, h + 136, h + 144, 1, p + 1424],
            &[0, 1, 2]
        );
        // Record the last coordinate, then overwrite its source before submit.
        call!(
            "vkCmdUpdateBuffer",
            &[h + 80, h + 144, 20, 4, p + 1624],
            &[0, 1]
        );
        a.mov(rax, p + 1624).unwrap();
        a.mov(dword_ptr(rax), (-0.8f32).to_bits()).unwrap();
        call!("vkCmdBindVertexBuffers", &[h + 80, 0, 1, h + 144, p], &[0]);
        call!("vkCmdBeginRenderingKHR", &[h + 80, p + 928], &[0]);
        call!("vkCmdBindPipeline", &[h + 80, 0, h + 72], &[0, 2]);
        // Populate upper 32 bits of 32-bit register and stack arguments with
        // non-zero junk, as Win64 callers are allowed to do.
        call!(
            "vkCmdPushConstants",
            &[
                h + 80,
                p + 504,
                0xdead_beef_0000_0010,
                0xdead_beef_0000_0000,
                0xdead_beef_0000_0010,
                p + 1600,
            ],
            &[0, 1]
        );
        call!("vkCmdDraw", &[h + 80, 3, 1, 0, 0], &[0]);
        call!("vkCmdEndRenderingKHR", &[h + 80], &[0]);
        call!("vkEndCommandBuffer", &[h + 80], &[0]);
        call!("vkQueueSubmit", &[h + 32, 1, p + 1104, h + 152], &[0, 3]);
        call!(
            "vkWaitForFences",
            &[h + 24, 1, h + 152, 1, 5_000_000_000],
            &[0]
        );
        a.mov(rbx, h).unwrap();
        a.mov(qword_ptr(rbx + 160), rax).unwrap();
        call!("vkGetDeviceProcAddr", &[h + 24, p + 1552], &[0]);
        a.mov(qword_ptr(rbx + 184), rax).unwrap();
        call_front(
            &mut a,
            Target::Import(h + 184),
            &[h + 32, p + 1184],
            &[0],
            h + 192,
        );
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut options = SessionOptions::default().with_graphics();
        options.gpu = Some(adv_device::gpu::test_support::request(false).unwrap());
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        import_fronts(&mut session, &imports);
        let m = &mut session.machine;
        m.vm.allocate(Placement::Fixed(GuestVa(code)), 65536)
            .unwrap();
        write_words(m, code, &words);
        m.vm.memory.write(p + 1280, b"vkCreateInstance\0").unwrap();
        m.vm.memory.write(p + 1552, b"vkQueuePresentKHR\0").unwrap();
        write_words(m, h + 8, &[1]);
        write_words(m, h + 48, &[2]);
        write_words(m, p + 1624, &[0.8f32.to_bits()]);
        write_words(m, p + 1600, &[0, 1f32.to_bits(), 0, 1f32.to_bits()]);
        write_words(m, p + 96, &[2, 44, 0, 32, 32, 1, 16]);
        write_words(m, p + 192, &[1, 44]);
        write_words(m, p + 216, &[1, 0, 1, 0, 1]);
        for (offset, value) in [
            (264, (words.len() * 4) as u64),
            (272, code),
            (320, p + 384),
            (368, p + 392),
            (424, p + 288),
            (432, p + 1456),
            (1480, p + 1504),
            (1496, p + 1520),
            (1336, 4096),
            (1384, 24),
            (1440, 24),
            (440, p + 544),
            (456, p + 576),
            (464, p + 672),
            (488, p + 736),
            (600, p + 624),
            (616, p + 648),
            (768, p + 792),
            (976, p + 1024),
            // VkSubmitInfo waits on acquisition and signals the present wait.
            (1128, h + 168),
            (1136, p + 1264),
            (1152, h + 80),
            (1168, h + 176),
            (1208, h + 176),
            (1224, h + 40),
            (1232, h + 56),
        ] {
            m.vm.memory.write(p + offset, &value.to_le_bytes()).unwrap();
        }
        for (offset, value) in [
            (1344, 1),
            (1392, 0x83),
            (1476, 1),
            (1488, 1),
            (1508, 8),
            (1528, 103),
            (308, 1),
            (356, 16),
            (420, 2),
            (564, 3),
            (596, 1),
            (608, 1),
            (764, 1),
            (820, 15),
            (876, 1),
            (972, 1),
            (1068, 1),
            (1120, 1),
            (1264, 0x400),
            (1144, 1),
            (1160, 1),
            (1200, 1),
            (1216, 1),
        ] {
            write_words(m, p + offset, &[value]);
        }
        m.vm.memory.write(p + 384, b"vs\0").unwrap();
        m.vm.memory.write(p + 392, b"fs\0").unwrap();
        write_words(
            m,
            p + 624,
            &[0, 0, 32f32.to_bits(), 32f32.to_bits(), 0, 1f32.to_bits()],
        );
        write_words(m, p + 648, &[0, 0, 32, 32]);
        write_words(m, p + 948, &[0, 0, 32, 32, 1]);
        write_words(m, p + 1076, &[0, 0, 1f32.to_bits(), 1f32.to_bits()]);
        m.set_execution_budget(Some(Duration::from_secs(5)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        assert_eq!(session.interpreter_fallbacks(), 0);
        assert_eq!(word(&session.machine, h + 160), 0);
        // Packed ABGR must be usable as a sampled color attachment.
        assert_eq!(word(&session.machine, p + 1636) & 0x81, 0x81);
        assert_eq!(
            word(&session.machine, word(&session.machine, h + 128) + 256),
            word(&session.machine, word(&session.machine, h + 128))
        );
        assert_eq!(session.frames_presented(), 1);
        session
            .capture(|s| {
                assert_eq!((s.width, s.height), (32, 32));
                assert_eq!(&s.bgra[..4], &[255, 0, 0, 255]);
                let center = (16 * 32 + 16) * 4;
                assert_eq!(&s.bgra[center..center + 4], &[0, 0, 255, 255]);
            })
            .unwrap();
    }

    /// What guest code calls: the function whose address is in a slot, or a
    /// method by its place in the vtable of the interface in one.
    #[derive(Clone, Copy)]
    enum Target {
        Import(u64),
        Method(u64, i32),
    }

    /// Call `target` as a compiler would and keep EAX at `result`. An argument in
    /// `slots` is what a guest slot holds, any other a full-width immediate.
    fn call_front(
        a: &mut iced_x86::code_asm::CodeAssembler,
        target: Target,
        args: &[u64],
        slots: &[usize],
        result: u64,
    ) {
        use iced_x86::code_asm::*;
        let first = usize::from(matches!(target, Target::Method(..)));
        for (i, &value) in args.iter().enumerate() {
            a.mov(rax, value).unwrap();
            if slots.contains(&i) {
                a.mov(rax, qword_ptr(rax)).unwrap();
            }
            match first + i {
                at @ 0..4 => a.mov([rcx, rdx, r8, r9][at], rax).unwrap(),
                at => a.mov(qword_ptr(rsp + at as i32 * 8), rax).unwrap(),
            }
        }
        match target {
            Target::Import(slot) => {
                a.mov(rax, slot).unwrap();
                a.call(qword_ptr(rax)).unwrap();
            }
            Target::Method(this, slot) => {
                a.mov(rcx, this).unwrap();
                a.mov(rcx, qword_ptr(rcx)).unwrap();
                a.mov(rax, qword_ptr(rcx)).unwrap();
                a.call(qword_ptr(rax + slot * 8)).unwrap();
            }
        }
        a.mov(r11, result).unwrap();
        a.mov(dword_ptr(r11), eax).unwrap();
    }

    fn write_words(m: &mut Machine64, at: u64, words: &[u32]) {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        m.vm.memory.write(at, &bytes).unwrap();
    }

    /// Put the entries of DirectX exports where the program finds them.
    fn import_fronts(session: &mut Session64, imports: &[(u64, &str, &str)]) {
        for &(slot, module, name) in imports {
            let entry = session.win64_import(module, name, None).unwrap().unwrap();
            let memory = &mut session.machine.vm.memory;
            memory.write(slot, &entry.0.to_le_bytes()).unwrap();
        }
    }

    /// Dynamic Win64 fronts reserve no fixed guest address ranges up front:
    /// guest allocations can freely claim addresses across low and high user
    /// space, and the fronts allocate around them when first called.
    fn front_addresses_are_kept(session: &mut Session64) {
        use memory::{MEM_COMMIT, MEM_RESERVE, MEM_TOP_DOWN, PAGE_READWRITE};
        let (process, vm) = (&mut session.process, &mut session.machine.vm);
        let count = vm.reservation_count();
        let mut found = Vec::new();
        for (kind, bits) in [
            (MEM_TOP_DOWN, 0xffff_ffff),
            (MEM_TOP_DOWN, 0x5000_ffff_ffff),
            (0, 0),
        ] {
            let kind = kind | MEM_RESERVE | MEM_COMMIT;
            let given = process
                .nt_allocate_virtual_memory(vm, 0, 0x20_0000, bits, kind, PAGE_READWRITE)
                .unwrap();
            found.push(given);
        }
        for placement in [
            Placement::BottomUp,
            Placement::ApertureTopDown,
            Placement::TopDown,
        ] {
            let at = vm.allocate(placement, 0x20_0000).unwrap().0;
            found.push(at..at + 0x20_0000);
        }
        assert_eq!(vm.reservation_count(), count + found.len());
    }

    // spec: GFX-DDRAW-19, A64-CALL-6, WINE-SES-1
    fn native_surfaces(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        const CALLBACKS: u64 = PREFERRED + 0x1c00;
        let (create, enumerate, dd, surface) = (DATA, DATA + 8, DATA + 16, DATA + 24);
        let (description, pixels) = (DATA + 0x100, DATA + 0x100 + 40);
        let (iid, key) = (DATA + 0x1a0, DATA + 0x1b0);
        // An interface of the guest's own, its vtable and its counts.
        let (unknown, methods, counts) = (DATA + 0x1c0, DATA + 0x1d0, DATA + 0x1f0);
        let (screen, primary) = (DATA + 32, DATA + 0x300);
        let codes = DATA + 0x40;
        let read = DATA + 0xa0;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let mut next = codes;
        let mut call = |a: &mut CodeAssembler, target, args: &[u64], slots: &[usize]| {
            call_front(a, target, args, slots, next);
            next += 4;
        };
        let import = Target::Import;
        call(
            &mut a,
            import(enumerate),
            &[CALLBACKS + 64, counts + 8],
            &[],
        );
        call(&mut a, import(create), &[0, dd, iid, 0], &[]);
        let draw = |slot| Target::Method(dd, slot);
        let on_surface = |slot| Target::Method(surface, slot);
        call(&mut a, draw(20), &[0, 8], &[]); // SetCooperativeLevel(DDSCL_NORMAL)
        call(&mut a, draw(6), &[description, surface, 0], &[]); // CreateSurface
        for first in [true, false] {
            call(&mut a, on_surface(25), &[0, description, 1, 0], &[]); // Lock
            a.mov(rdx, pixels).unwrap();
            a.mov(rdx, qword_ptr(rdx)).unwrap();
            a.mov(rcx, read).unwrap();
            if first {
                a.mov(qword_ptr(rcx + 8), rdx).unwrap();
                a.mov(dword_ptr(rdx + 28), 0x1234_5678).unwrap();
            } else {
                a.mov(eax, dword_ptr(rdx + 28)).unwrap();
                a.mov(dword_ptr(rcx), eax).unwrap();
            }
            call(&mut a, on_surface(32), &[0], &[]); // Unlock
        }
        // The surface takes and gives back a reference in guest code.
        call(&mut a, on_surface(40), &[key, unknown, 8, 1], &[]); // SetPrivateData
        call(&mut a, on_surface(2), &[], &[]);
        // Unlocking the screen's own surface presents what changed.
        let on_screen = |slot| Target::Method(screen, slot);
        call(&mut a, draw(6), &[primary, screen, 0], &[]);
        for color in [0x20_4060, 0x60_4020] {
            call(&mut a, on_screen(25), &[0, description, 1, 0], &[]);
            a.mov(rdx, pixels).unwrap();
            a.mov(rdx, qword_ptr(rdx)).unwrap();
            a.mov(dword_ptr(rdx), color).unwrap();
            call(&mut a, on_screen(32), &[0], &[]);
        }
        call(&mut a, on_screen(2), &[], &[]);
        call(&mut a, draw(2), &[], &[]);
        a.mov(eax, 45).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        for (at, by) in [(16, 1), (32, -1)] {
            let mut a = CodeAssembler::new(64).unwrap();
            a.mov(eax, dword_ptr(rcx + 48)).unwrap();
            a.add(eax, by).unwrap();
            a.mov(dword_ptr(rcx + 48), eax).unwrap();
            a.inc(dword_ptr(rcx + 52)).unwrap();
            a.ret().unwrap();
            let bytes = a.assemble(CALLBACKS + at).unwrap();
            file[(0x1200 + at) as usize..][..bytes.len()].copy_from_slice(&bytes);
        }
        // Each driver's callback gets the full-width context.
        file[0x1240..0x1249].copy_from_slice(&[0x41, 0xff, 1, 0xb8, 1, 0, 0, 0, 0xc3]);
        fs::write(config.exe.unwrap(), file).unwrap();

        let options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        import_fronts(
            &mut session,
            &[
                (create, "ddraw.dll", "DirectDrawCreateEx"),
                (enumerate, "ddraw.dll", "DirectDrawEnumerateA"),
            ],
        );
        let plain = session.win64_import("ddraw.dll", "DirectDrawCreate", None);
        assert!(plain.unwrap().is_some());
        // Builds that cannot draw leave these to the guest's own modules.
        let factory = session.win64_import("dxgi.dll", "CreateDXGIFactory1", None);
        assert_eq!(factory.unwrap().is_some(), cfg!(feature = "gpu"));
        front_addresses_are_kept(&mut session);
        let m = &mut session.machine;
        write_words(m, description, &[136, 0x1007, 4, 8]);
        let format = [32, 0x40, 0, 32, 0xff_0000, 0xff00, 0xff, 0];
        write_words(m, description + 80, &format);
        write_words(m, description + 112, &[0x840]);
        write_words(m, primary, &[136, 1]);
        write_words(m, primary + 112, &[0x200]);
        let guid = adv_abi::com::parse_guid("{15e65ec0-3b9c-11d2-b92f-00609797ea5b}").unwrap();
        m.vm.memory.write(iid, &guid).unwrap();
        m.vm.memory.write(unknown, &methods.to_le_bytes()).unwrap();
        for (slot, at) in [(1, 16), (2, 32)] {
            let code = CALLBACKS + at;
            m.vm.memory
                .write(methods + slot * 8, &code.to_le_bytes())
                .unwrap();
        }
        m.set_execution_budget(Some(Duration::from_secs(3)));
        for frame in 1..=2 {
            let stop = session.run_ui();
            assert!(matches!(stop, Stop::Paused), "{stop:?}");
            assert_eq!(session.frames_presented(), frame);
        }
        #[cfg(not(feature = "gpu"))]
        {
            let shown = session.capture(|frame| frame.bgra[..4].to_vec()).unwrap();
            assert_eq!(shown[..3], [0x20, 0x40, 0x60]);
        }
        let stop = session.run_ui();
        assert!(matches!(stop, Stop::Exited(45)), "{stop:?}");
        let m = &session.machine;
        for at in (codes..next).step_by(4) {
            assert_eq!(word(m, at) as u32, 0, "call {}", (at - codes) / 4);
        }
        assert!(INTERFACES.contains(&word(m, dd)) && INTERFACES.contains(&word(m, surface)));
        assert!(word(m, read + 8) > u64::from(u32::MAX));
        assert_eq!(word(m, read) as u32, 0x1234_5678);
        // One AddRef and one Release, which left nothing.
        assert_eq!(word(m, counts), 2 << 32);
        assert_ne!(word(m, counts + 8), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: A64-CALL-6, WINE-SES-1, WINE-THR-5
    #[cfg(feature = "gpu")]
    fn native_vblank(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        const WORKER: u64 = PREFERRED + 0x1c00;
        let (create, factory, adapter, output) = (DATA, DATA + 8, DATA + 16, DATA + 24);
        let (iid, thread, turns, codes) = (DATA + 32, DATA + 48, DATA + 56, DATA + 64);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let mut next = codes;
        let mut call = |a: &mut CodeAssembler, target, args: &[u64]| {
            call_front(a, target, args, &[], next);
            next += 4;
        };
        call(&mut a, Target::Import(create), &[iid, factory]);
        call(&mut a, Target::Method(factory, 7), &[0, adapter]); // EnumAdapters
        call(&mut a, Target::Method(adapter, 7), &[0, output]); // EnumOutputs
        // The worker waits as well, and is ended in the middle of one wait.
        invoke(
            &mut a,
            "NtCreateThreadEx",
            &[thread, 0x1fffff, 0, u64::MAX, WORKER, 0, 0, 0, 0, 0, 0],
            &[],
        );
        for _ in 0..3 {
            call(&mut a, Target::Method(output, 10), &[]); // WaitForVBlank
        }
        invoke(&mut a, "NtTerminateThread", &[thread, 0], &[0]);
        for this in [output, adapter, factory] {
            call(&mut a, Target::Method(this, 2), &[]);
        }
        a.mov(eax, 46).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let mut again = a.create_label();
        a.set_label(&mut again).unwrap();
        a.mov(rax, turns).unwrap();
        a.inc(qword_ptr(rax)).unwrap();
        call_front(&mut a, Target::Method(output, 10), &[], &[], turns + 0x80);
        a.jmp(again).unwrap();
        let bytes = a.assemble(WORKER).unwrap();
        file[0x1200..][..bytes.len()].copy_from_slice(&bytes);
        fs::write(config.exe.unwrap(), file).unwrap();

        // Threads wait for the display's grid, which the host keeps.
        let vsync = std::sync::Arc::new(adv_sync::vsync::Vsync::default());
        let period = Duration::from_micros(16_667);
        vsync.publish(Instant::now(), period);
        for finishes in [true, false] {
            let mut options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
            let grid = vsync.clone();
            options.configure = Some(Box::new(move |services| {
                services.ext.insert(grid);
                Ok(())
            }));
            let mut session = host
                .start_amd64_with_options(config, options, |_, _| Ok(()))
                .unwrap();
            import_fronts(&mut session, &[(create, "dxgi.dll", "CreateDXGIFactory1")]);
            let guid = adv_abi::com::parse_guid("{770aae78-f26f-4dba-a829-253c83d1b387}").unwrap();
            session.machine.vm.memory.write(iid, &guid).unwrap();
            // Every slice ends while the threads wait.
            let slice = Duration::from_millis(3);
            session.machine.set_execution_budget(Some(slice));
            let start = Instant::now();
            let mut pauses = 0;
            let stop = loop {
                match session.run() {
                    Stop::Paused if start.elapsed() < Duration::from_secs(3) => pauses += 1,
                    stop => break stop,
                }
                if !finishes && word(&session.machine, turns) != 0 {
                    break Stop::Paused;
                }
            };
            assert_ne!(pauses, 0, "{stop:?}");
            assert_eq!(session.interpreter_fallbacks(), 0);
            if !finishes {
                // Both calls end with the process, in the middle of a wait.
                assert!(matches!(stop, Stop::Paused), "{stop:?}");
                assert_eq!(session.thread_count(), 2);
                continue;
            }
            assert!(matches!(stop, Stop::Exited(46)), "{stop:?}");
            assert!(start.elapsed() > 2 * period);
            let m = &session.machine;
            for at in (codes..next).step_by(4) {
                assert_eq!(word(m, at) as u32, 0, "call {}", (at - codes) / 4);
            }
            assert!(word(m, turns) >= 2);
        }
    }

    // spec: A64-CALL-6, WINE-SES-1
    #[cfg(feature = "gpu")]
    fn native_buffers(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let (create, device, context) = (DATA, DATA + 8, DATA + 16);
        let (source, target) = (DATA + 24, DATA + 32);
        let (mapped, read, codes) = (DATA + 40, DATA + 56, DATA + 72);
        let (dynamic, staging) = (DATA + 0x100, DATA + 0x120);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        let mut next = codes;
        let mut call = |a: &mut CodeAssembler, target, args: &[u64], slots: &[usize]| {
            call_front(a, target, args, slots, next);
            next += 4;
        };
        let arguments = [0, 1, 0, 0, 0, 0, 7, device, 0, context];
        call(&mut a, Target::Import(create), &arguments, &[]);
        let on_device = |slot| Target::Method(device, slot);
        let on_context = |slot| Target::Method(context, slot);
        for (description, out) in [(dynamic, source), (staging, target)] {
            call(&mut a, on_device(3), &[description, 0, out], &[]); // CreateBuffer
        }
        let first = [source, 0, 4, 0, mapped]; // Map(D3D11_MAP_WRITE_DISCARD)
        call(&mut a, on_context(14), &first, &[0]);
        a.mov(rdx, mapped).unwrap();
        a.mov(rdx, qword_ptr(rdx)).unwrap();
        a.mov(rax, 0x1122_3344_5566_7788u64).unwrap();
        a.mov(qword_ptr(rdx + 248), rax).unwrap();
        // Unmap and CopyResource answer nothing.
        let ignored = DATA + 0xf0;
        call_front(&mut a, on_context(15), &[source, 0], &[0], ignored);
        call_front(&mut a, on_context(47), &[target, source], &[0, 1], ignored);
        // Map(D3D11_MAP_READ) waits for the copy.
        call(&mut a, on_context(14), &[target, 0, 1, 0, mapped], &[0]);
        a.mov(rdx, mapped).unwrap();
        a.mov(rdx, qword_ptr(rdx)).unwrap();
        a.mov(rax, qword_ptr(rdx + 248)).unwrap();
        a.mov(rcx, read).unwrap();
        a.mov(qword_ptr(rcx), rax).unwrap();
        call_front(&mut a, on_context(15), &[target, 0], &[0], ignored);
        for this in [target, source, context, device] {
            call_front(&mut a, Target::Method(this, 2), &[], &[], ignored);
        }
        a.mov(eax, 47).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let mut options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        options.gpu = Some(adv_device::gpu::Gpu::request(false).unwrap());
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        import_fronts(&mut session, &[(create, "d3d11.dll", "D3D11CreateDevice")]);
        let m = &mut session.machine;
        write_words(m, dynamic, &[256, 2, 4, 0x1_0000, 0, 0]);
        write_words(m, staging, &[256, 3, 0, 0x2_0000, 0, 0]);
        m.set_execution_budget(Some(Duration::from_secs(3)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(47)), "{stop:?}");
        let m = &session.machine;
        for at in (codes..next).step_by(4) {
            assert_eq!(word(m, at) as u32, 0, "call {}", (at - codes) / 4);
        }
        for at in [device, context, source, target] {
            assert!(INTERFACES.contains(&word(m, at)));
        }
        assert!(word(m, mapped) > u64::from(u32::MAX));
        assert_eq!(word(m, read), 0x1122_3344_5566_7788);
        assert_eq!(word(m, ignored) as u32, 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: A64-CALL-6, NAT-BODY-6
    #[cfg(feature = "gpu")]
    fn native_render_state(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        let (create, set, factory, codes) = (DATA, DATA + 8, DATA + 16, DATA + 32);
        let get = DATA + 24;
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        // The process enters its first front through a method whose faster form
        // declines, GetTransform(D3DTS_VIEW) on no device. Stubs lead there.
        call_front(&mut a, Target::Import(get), &[0, 2, 0], &[], codes + 12);
        call_front(&mut a, Target::Import(create), &[32], &[], codes);
        a.mov(r11, factory).unwrap();
        a.mov(qword_ptr(r11), rax).unwrap();
        // SetRenderState(D3DRS_CULLMODE) on what is no device, twice, so that
        // the second finds what the first left.
        for i in 0..2 {
            call_front(
                &mut a,
                Target::Import(set),
                &[factory, 22, 3],
                &[0],
                codes + 4 * i,
            );
        }
        // GetAdapterCount and Release, which ignore the rest of the registers. That
        // faster form would refuse RDX as no transform, whatever the object.
        for (slot, at) in [(4, 16), (2, 8)] {
            let ignored = [0xdead, 0];
            let target = Target::Method(factory, slot);
            call_front(&mut a, target, &ignored, &[], codes + at);
        }
        a.mov(eax, 49).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        // Methods with a faster form have traps of their own before any vtable
        // lists them, two bytes apart and all from one reservation, even for a
        // process that asks for one of them first.
        let before = session.machine.vm.reservation_count();
        import_fronts(
            &mut session,
            &[(set, "d3d9.dll", "IDirect3DDevice9::SetRenderState")],
        );
        let count = session.machine.vm.reservation_count();
        assert_eq!(count, before + 1);
        import_fronts(
            &mut session,
            &[(get, "d3d9.dll", "IDirect3DDevice9::GetTransform")],
        );
        let other = "IDirect3DDevice9::GetRenderState";
        let other = session.win64_import("d3d9.dll", other, None).unwrap();
        assert_ne!(other.unwrap().0, word(&session.machine, set));
        assert_eq!(session.machine.vm.reservation_count(), count);
        import_fronts(&mut session, &[(create, "d3d9.dll", "Direct3DCreate9")]);
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(49)), "{stop:?}");
        let m = &session.machine;
        assert!(INTERFACES.contains(&word(m, factory)));
        // D3DERR_INVALIDCALL
        assert_eq!(word(m, codes), 0x8876_086c_8876_086c);
        assert_eq!(word(m, codes + 8), 0x8876_086c_0000_0000);
        assert_eq!(word(m, codes + 16) as u32, 1);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: A64-CALL-6, WINE-SES-1, WINE-THR-5
    /// What the host waits for can happen as a DirectX call wakes: the run ends
    /// before the thread that made the call goes on.
    fn native_wake_pauses(host: &mut Host, config: &Config<'_>) {
        use adv_device::surface::SurfaceStore;
        use adv_machine::Wait;
        use iced_x86::code_asm::*;
        struct Woken(adv_sync::WakeEvent, u32);
        let (create, dd, iid, codes) = (DATA, DATA + 8, DATA + 16, DATA + 32);
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        call_front(&mut a, Target::Import(create), &[0, dd, iid, 0], &[], codes);
        // SetCooperativeLevel(DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN)
        call_front(&mut a, Target::Method(dd, 20), &[7, 0x11], &[], codes + 4);
        for (width, height, at) in [(640, 480, 8), (800, 600, 12)] {
            let mode = [width, height, 32, 0, 0];
            call_front(&mut a, Target::Method(dd, 21), &mode, &[], codes + at);
        }
        a.mov(eax, 50).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        fs::write(config.exe.unwrap(), program(a)).unwrap();
        let wake = adv_sync::WakeEvent::new().unwrap();
        let woken = Woken(wake.clone(), 0);
        let mut options = adv_runtime::wine::session::SessionOptions::default().with_graphics();
        options.wake = Some(wake.clone());
        options.configure = Some(Box::new(move |services| {
            services.ext.insert(woken);
            // Placing the window of a display mode waits. The first wait ends
            // with a frame, the second as the front end has an event.
            let ddraw = services.ext.get_mut::<adv_dx::ddraw::front::State>();
            ddraw.set_window_rect_provider(|env, _, _, _| {
                let until = env.services.clock.now_us() + 2000;
                adv_machine::ServiceOutcome::block(Wait::Until(until), |env, _| {
                    let woken = env.ext.get_mut::<Woken>();
                    woken.1 += 1;
                    if woken.1 == 1 {
                        let surfaces = env.ext.get_mut::<SurfaceStore>();
                        surfaces.stats.presentations += 1;
                    } else {
                        woken.0.signal_frontend();
                    }
                    adv_machine::ServiceOutcome::Return(0)
                })
            });
            Ok(())
        }));
        let mut session = host
            .start_amd64_with_options(config, options, |_, _| Ok(()))
            .unwrap();
        import_fronts(&mut session, &[(create, "ddraw.dll", "DirectDrawCreateEx")]);
        let guid = adv_abi::com::parse_guid("{15e65ec0-3b9c-11d2-b92f-00609797ea5b}").unwrap();
        session.machine.vm.memory.write(iid, &guid).unwrap();
        write_words(&mut session.machine, codes, &[u32::MAX; 4]);
        wake.clear_frontend();
        let stop = session.run_ui();
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        assert_eq!(session.frames_presented(), 1);
        assert_eq!(word(&session.machine, codes), 0);
        assert_eq!(word(&session.machine, codes + 8), u64::MAX);
        let stop = session.run();
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        assert!(wake.frontend_pending());
        assert_eq!(word(&session.machine, codes + 8), 0xffff_ffff_0000_0000);
        wake.clear_frontend();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(50)), "{stop:?}");
        assert_eq!(word(&session.machine, codes + 8), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
    }

    // spec: NAT-BODY-6, A64-CALL-6
    fn shared_exports(host: &mut Host, config: &Config<'_>) {
        use iced_x86::code_asm::*;
        const GUEST: u64 = PREFERRED + 0x1c00;
        let (imports, lock, codes) = (DATA, DATA + 0x80, DATA + 0x90);
        let (left, right) = (DATA + 0x100, DATA + 0x120);
        let compared = [
            ("ucrtbase.dll", "strcmp"),
            ("ucrtbase.dll", "strncmp"),
            ("ucrtbase.dll", "wcscmp"),
            ("ntdll.dll", "strcmp"),
            ("ntdll.dll", "strncmp"),
            ("ntdll.dll", "wcscmp"),
        ];
        let locks = [
            ("kernel32.dll", "AcquireSRWLockShared"),
            ("kernel32.dll", "TryAcquireSRWLockShared"),
            ("kernel32.dll", "TryAcquireSRWLockExclusive"),
            ("ntdll.dll", "RtlReleaseSRWLockShared"),
            ("kernel32.dll", "ReleaseSRWLockShared"),
            ("kernel32.dll", "TryAcquireSRWLockExclusive"),
            ("kernelbase.dll", "ReleaseSRWLockExclusive"),
        ];
        let mut a = CodeAssembler::new(64).unwrap();
        a.sub(rsp, 104).unwrap();
        for i in 0..compared.len() as u64 {
            let import = Target::Import(imports + 8 * i);
            call_front(&mut a, import, &[left, right, 2], &[], codes + 4 * i);
        }
        for i in 0..locks.len() as u64 {
            let i = compared.len() as u64 + i;
            let import = Target::Import(imports + 8 * i);
            call_front(&mut a, import, &[lock], &[], codes + 4 * i);
        }
        a.mov(eax, 48).unwrap();
        a.add(rsp, 104).unwrap();
        a.ret().unwrap();
        let mut file = program(a);
        file[0x1200..0x1206].copy_from_slice(&[0xb8, 0xfe, 0xff, 0xff, 0xff, 0xc3]);
        fs::write(config.exe.unwrap(), file).unwrap();
        let mut session = host.start_amd64(config, |_, _| Ok(())).unwrap();
        let guest = GuestVa(GUEST);
        for (i, &(module, name)) in compared.iter().chain(&locks).enumerate() {
            let entry = session.win64_import(module, name, Some(guest)).unwrap();
            let entry = entry.unwrap();
            // Wine 11's ntdll answers with the difference of the characters.
            let own = module == "ntdll.dll" && matches!(name, "strncmp" | "wcscmp");
            assert_eq!(entry == guest, own, "{module}!{name}");
            let memory = &mut session.machine.vm.memory;
            memory
                .write(imports + 8 * i as u64, &entry.0.to_le_bytes())
                .unwrap();
        }
        let memory = &mut session.machine.vm.memory;
        memory.write(left, b"a\0\0\0").unwrap();
        memory.write(right, b"c\0\0\0").unwrap();
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(48)), "{stop:?}");
        let code = |i: u64| word(&session.machine, codes + 4 * i) as i32;
        assert_eq!([0, 1, 2, 3, 4, 5].map(code), [-1, -1, -1, -1, -2, -2]);
        // Shared twice: an exclusive try is the guest's until both are back.
        assert_eq!([7, 8, 11].map(|i| code(i) as u8), [1, 0xfe, 1]);
        assert_eq!(word(&session.machine, lock), 0);
        assert_eq!(session.interpreter_fallbacks(), 0);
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
    // spec: NAT-BODY-6, A64-CALL-6, PROC-MACH-8, A64-AMD64-2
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
        // Exercise a relocatable DLL whose preferred base is outside the direct view.
        let mut dll = native_ntdll();
        dll[0xb0..0xb8].copy_from_slice(&0x7ff0_0000_0000u64.to_le_bytes());
        fs::write(native.join("ntdll.dll"), dll).unwrap();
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
        // Keep the exception return PC and new stack limit across stack retirement.
        file[0x21f..0x22e].copy_from_slice(&[
            0x48, 0x8b, 0x54, 0x24, 0xb8, 0x65, 0x48, 0x8b, 0x1c, 0x25, 0x10, 0, 0, 0, 0xc3,
        ]);
        // Windows aggregate callee copies [RDX] to [RCX] and returns RCX.
        file[0x2a0..0x2b2].copy_from_slice(&[
            0x48, 0x8b, 2, 0x48, 0x89, 1, 0x48, 0x8b, 0x42, 8, 0x48, 0x89, 0x41, 8, 0x48, 0x89,
            0xc8, 0xc3,
        ]);
        fs::write(&exe, file).unwrap();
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
        let heap = m.vm.allocate(Placement::BottomUp, 0x10000).unwrap();
        let aperture = m.vm.memory.aperture().unwrap();
        assert_eq!(aperture.guest_base(), GuestVa(0));
        let dll = GuestVa(aperture.width() as u64 - adv_machine::amd64::GRANULE);
        assert_eq!(
            session.process.images.view(dll).unwrap().entry.0,
            dll.0 + 0x1000
        );
        assert_eq!(word(m, dll.0 + 0xb0), dll.0);
        for address in [
            GuestVa(m.state.regs[RSP]),
            session.thread.teb,
            session.process.peb,
            GuestVa(shared),
            session.process.image_base,
            dll,
            heap,
        ] {
            assert!(aperture.offset(address, 8).is_some(), "{address:?}");
            assert!(m.vm.memory.page_permissions(address.0).is_some());
        }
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
        assert_eq!(session.machine.state.regs[2], PREFERRED + 0x100a);
        assert_eq!(session.thread.stack.limit.0, stack.top.0 - 3 * 4096);
        assert!(session.machine.vm.memory.page_permissions(frame).is_none());
        assert_eq!(session.machine.state.regs[3], session.thread.stack.limit.0);
        assert!(matches!(session.run(), Stop::Exited(42)));
        drop(session);

        // Force the same fixed-page conflict on a desktop-sized view.
        let mut dll = native_ntdll();
        dll[0xb0..0xb8].copy_from_slice(&shared.to_le_bytes());
        fs::write(native.join("ntdll.dll"), dll).unwrap();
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
        // The stack, TEB, PE vector and template, and ELF TLS were released (-5),
        // while DirectSoundCreate8 lazily initialized the Win64 COM arena (+3:
        // RX stub region, vtable page, low COM header page).
        assert_eq!(session.machine.vm.reservation_count() + 2, count);
        let m = &session.machine;
        assert_eq!(m.state.regs[RSP], rsp - 56 - 8);
        assert_ne!(word(m, DATA + 0x78), 0);
        assert_eq!(word(m, RESULTS + 8), u64::from_le_bytes(*b"AAAAA\0\0\0"));
        assert_eq!(word(m, RESULTS + 16), 5);
        assert_eq!(word(m, RESULTS + 0x18), u64::from(session.thread.tid));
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
        // NtAllocateVirtualMemory supplied the guest's COM header.
        let aperture = m.vm.memory.aperture().unwrap();
        assert!(aperture.offset(GuestVa(word(m, DATA)), 8192).is_some());
        assert!(aperture.offset(GuestVa(VTABLE), 24).is_some());
        assert_eq!(word(m, DATA + 0x38), 8192);
        assert_eq!(word(m, DATA + 0x44) as u32, memory::PAGE_READONLY);
        assert_eq!(word(m, DATA + 0x60), 0);
        assert_eq!(word(m, DATA + 0x68), 0);
        assert_eq!(word(m, DATA + 0x70), u64::from(status::ACCESS_VIOLATION));
        drop(session);

        fs::write(native.join("ntdll.dll"), native_ntdll()).unwrap();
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
        let mut bad = executable();
        bad[0x200..0x202].copy_from_slice(&[0x0f, 0x05]);
        fs::write(&exe, bad).unwrap();
        let mut failed = host.start_amd64(&config, |_, _| Ok(())).unwrap();
        failed.machine.state.regs[0] = 0xfff;
        let Stop::Failed(reason) = failed.run() else {
            panic!("unrecognized service should fail")
        };
        assert_eq!(failed.thread_count(), 0);
        assert_eq!(failed.machine.state.gs_base, 0);
        assert_eq!(failed.machine.state.fs_base, 0);
        assert!(matches!(failed.run(),Stop::Failed(e) if e==reason));
        drop(failed);
        terminate_suspended(&mut host, &config);
        short_slices(&mut host, &config);
        storage(&mut host, &config);
        system_info_ex(&mut host, &config);
        concurrent_writeback(&mut host, &config);
        worker_event(&mut host, &config);
        paused_wait(&mut host, &config);
        polling_loops(&mut host, &config);
        standing_loops(&mut host, &config);
        inspected_messages(&mut host, &config);
        native_win32k(&mut host, &config);
        automatic_fronts(&mut host, &config);
        #[cfg(feature = "gpu")]
        native_device(&mut host, &config);
        #[cfg(feature = "gpu")]
        native_vulkan(&mut host, &config);
        #[cfg(feature = "gpu")]
        native_buffers(&mut host, &config);
        #[cfg(feature = "gpu")]
        native_vblank(&mut host, &config);
        #[cfg(feature = "gpu")]
        native_render_state(&mut host, &config);
        native_surfaces(&mut host, &config);
        native_wake_pauses(&mut host, &config);
        shared_exports(&mut host, &config);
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
