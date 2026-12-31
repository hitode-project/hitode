use super::*;
use crate::ddraw::{
    BUSY, CANT_DUPLICATE, DC_ALREADY_CREATED, EXPIRED, IID_DDRAW7, INVALID_OBJECT, MORE_DATA,
    NOT_FOUND, api, front,
};
use adv_abi::Registry;
use adv_cpu::{
    JitCpu,
    backend::{Guest, GuestExt, asm::Asm},
};
#[cfg(feature = "gpu")]
use adv_device::gpu::test_support::SurfaceCapture;
use adv_device::surface::{MemoryOperations, MemoryView, Snapshot};
use adv_machine::{Clock, Conv, Machine, Resume, RunResult, Wait, layout::PARK_ADDR};
use std::borrow::Cow;

const CODE: u32 = 0x400000;
const DATA: u32 = 0x410000;

#[test]
// spec: GFX-DDRAW-19
fn directdraw_create_matches_windows_selector_and_error_behavior() {
    let (mut m, _) = setup(false, false, Registry::default());
    m.cpu.write(DATA + 128, &IID_DDRAW7).unwrap();
    m.cpu.write(DATA + 256, &[0; 16]).unwrap();
    m.cpu.write(DATA + 272, &[0xa5; 16]).unwrap();

    for legacy in [true, false] {
        for (index, selector) in [0, 1, 2, DATA + 256].into_iter().enumerate() {
            let output = DATA + 512 + (legacy as u32) * 64 + index as u32 * 4;
            let (id, args) = if legacy {
                (api::DD_CREATE_OLD, vec![selector, output, 0])
            } else {
                (api::DD_CREATE, vec![selector, output, DATA + 128, 0])
            };
            assert!(
                matches!(front::call(&mut env(&mut m), id, &args), Outcome::Return(0)),
                "legacy={legacy}, selector=0x{selector:08x}"
            );
            assert_ne!(m.cpu.read_u32(output).unwrap(), 0);
        }
    }

    for legacy in [true, false] {
        let output = DATA + 640 + u32::from(legacy) * 8;
        let unknown = if legacy {
            (api::DD_CREATE_OLD, vec![DATA + 272, output, 0])
        } else {
            (api::DD_CREATE, vec![DATA + 272, output, DATA + 128, 0])
        };
        m.cpu.write_u32(output, 0xdead_beef).unwrap();
        assert!(matches!(
            front::call(&mut env(&mut m), unknown.0, &unknown.1),
            Outcome::Return(0x8876_0231)
        ));
        assert_eq!(m.cpu.read_u32(output).unwrap(), 0);
    }

    for (id, args) in [
        (api::DD_CREATE_OLD, vec![0, 0, 0]),
        (api::DD_CREATE, vec![0, 0, DATA + 128, 0]),
    ] {
        assert!(matches!(
            front::call(&mut env(&mut m), id, &args),
            Outcome::Return(INVALID)
        ));
    }

    m.cpu.write(DATA + 128, &[0xa5; 16]).unwrap();
    m.cpu.write_u32(DATA + 704, 0xdead_beef).unwrap();
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::DD_CREATE,
            &[0, DATA + 704, DATA + 128, 0]
        ),
        Outcome::Return(INVALID)
    ));
    assert_eq!(m.cpu.read_u32(DATA + 704).unwrap(), 0xdead_beef);

    m.cpu.write(DATA + 128, &IID_DDRAW7).unwrap();
    for (id, args, output) in [
        (api::DD_CREATE_OLD, vec![0, DATA + 720, 1], DATA + 720),
        (
            api::DD_CREATE,
            vec![0, DATA + 724, DATA + 128, 1],
            DATA + 724,
        ),
    ] {
        m.cpu.write_u32(output, 0xdead_beef).unwrap();
        assert!(matches!(
            front::call(&mut env(&mut m), id, &args),
            Outcome::Return(0x8004_0110)
        ));
        assert_eq!(m.cpu.read_u32(output).unwrap(), 0xdead_beef);
    }
    for (id, args) in [
        (api::DD_CREATE_OLD, vec![0, 0, 1]),
        (api::DD_CREATE, vec![0, 0, DATA + 128, 1]),
    ] {
        assert!(matches!(
            front::call(&mut env(&mut m), id, &args),
            Outcome::Return(0x8004_0110)
        ));
    }
}

#[test]
// spec: GFX-DDRAW-1 GFX-DDRAW-11
fn primary_blits_refresh_window_clipper_geometry_after_moves_without_reattachment() {
    #[derive(Clone, Copy)]
    struct WindowPoint(i32, i32);
    let (mut m, device) = setup(false, false, Registry::default());
    m.ext.insert(WindowPoint(100, 50));
    m.ext.get_mut::<front::State>().provider.window = |ext, _, hwnd| {
        let point = ext.get::<WindowPoint>();
        (hwnd == 0 || hwnd == 7).then_some(front::WindowGeometry {
            hwnd: 7,
            width: if hwnd == 0 { 8 } else { 4 },
            height: if hwnd == 0 { 6 } else { 2 },
            origin: (point.0, point.1),
        })
    };
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| {
        let result = match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored draw"),
        };
        #[cfg(feature = "gpu")]
        {
            let (capture, surfaces) = m.ext.get2_installed_mut::<SurfaceCapture, SurfaceStore>();
            capture.update(surfaces);
        }
        result
    };
    assert_eq!(call(&mut m, api::CREATE_CLIPPER, &[device, 0, DATA, 0]), 0);
    let clipper = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(call(&mut m, api::CLIPPER_SET_HWND, &[clipper, 0, 7]), 0);
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x200u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 64, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    m.cpu.write_u32(DATA + 8, 0x1234).unwrap();
    assert_eq!(
        call(&mut m, api::GET_CLIPPER, &[primary, DATA + 8]),
        0x88760238
    );
    assert_eq!(m.cpu.read_u32(DATA + 8).unwrap(), 0x1234);
    assert_eq!(call(&mut m, api::GET_CLIPPER, &[primary, 0]), 0x80070057);
    assert_eq!(call(&mut m, api::SET_CLIPPER, &[primary, clipper]), 0);
    assert_eq!(call(&mut m, api::GET_CLIPPER, &[primary, DATA + 8]), 0);
    assert_eq!(m.cpu.read_u32(DATA + 8).unwrap(), clipper);
    assert_eq!(call(&mut m, api::RELEASE, &[clipper]), 2);
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&2u32.to_le_bytes());
    desc[12..16].copy_from_slice(&4u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 64, DATA, 0]),
        0
    );
    let source = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call(&mut m, api::LOCK, &[source, 0, DATA + 64, 0x821, 0]),
        0
    );
    let pixels = m.cpu.read_u32(DATA + 100).unwrap();
    let expected: Vec<u8> = (0..32).collect();
    m.cpu.write(pixels, &expected).unwrap();
    assert_eq!(call(&mut m, api::UNLOCK, &[source, 0]), 0);
    for point in [WindowPoint(100, 50), WindowPoint(130, 81)] {
        m.ext.insert(point);
        for (index, value) in [point.0, point.1, point.0 + 4, point.1 + 2]
            .into_iter()
            .enumerate()
        {
            m.cpu
                .write_u32(DATA + index as u32 * 4, value as u32)
                .unwrap();
        }
        assert_eq!(call(&mut m, api::BLT, &[primary, DATA, source, 0, 0, 0]), 0);
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, expected);
    }
    // Clearing a clipper must not resolve the fallback window or resize a locked primary.
    assert_eq!(
        call(&mut m, api::LOCK, &[primary, 0, DATA + 64, 0x821, 0]),
        0
    );
    assert_eq!(call(&mut m, api::CLIPPER_SET_HWND, &[clipper, 0, 0]), 0);
    let store = m.ext.get::<SurfaceStore>();
    assert_eq!((store.width, store.height), (4, 2));
    assert_eq!(call(&mut m, api::UNLOCK, &[primary, 0]), 0);
    assert!(
        !m.ext
            .get::<front::State>()
            .draw
            .clipper_origins
            .contains_key(&clipper)
    );
}

#[test]
fn caps_report_nonlocal_video_memory_surfaces_that_create_succeeds_for() {
    let (mut m, device) = setup(false, false, Registry::default());
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    m.cpu.write_u32(DATA + 0x200, 0x17c).unwrap();
    assert_eq!(call(&mut m, api::GET_CAPS, &[device, DATA + 0x200, 0]), 0);
    assert_eq!(m.cpu.read_u32(DATA + 0x208).unwrap() & 0x200, 0x200);
    assert_eq!(m.cpu.read_u32(DATA + 0x200 + 60).unwrap(), 64 * 1024 * 1024);
    assert_eq!(m.cpu.read_u32(DATA + 0x200 + 88).unwrap(), 0);
    let surfaces = m.cpu.read_u32(DATA + 0x200 + 0x16c).unwrap();
    assert_eq!(surfaces & 0x3000_5000, 0x3000_5000);
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&2u32.to_le_bytes());
    desc[12..16].copy_from_slice(&4u32.to_le_bytes());
    desc[104..108].copy_from_slice(&(0x1000u32 | 0x4000 | 0x2000_0000).to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 64, DATA, 0]),
        0
    );
}

fn env(m: &mut Machine<JitCpu>) -> Env<'_> {
    Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    }
}

fn memory(cpu: &mut dyn Guest) -> MemoryView<'_, dyn Guest + '_> {
    MemoryView::new(
        cpu,
        MemoryOperations {
            read: |cpu, addr, len| {
                let mut bytes = vec![0; len];
                cpu.read(addr, &mut bytes).map_err(|e| e.to_string())?;
                Ok(Cow::Owned(bytes))
            },
            write: |cpu, addr, bytes| cpu.write(addr, bytes).map_err(|e| e.to_string()),
            writable: |cpu, addr, len| {
                adv_abi::guest::check_range(cpu, addr, len as u32, Prot::WRITE)
                    .map_err(|e| e.to_string())
            },
            copy: |cpu, src, dst, len| cpu.copy_memory(src, dst, len).map_err(|e| e.to_string()),
        },
    )
}

pub(in crate::ddraw) fn setup(
    jit: bool,
    legacy: bool,
    mut registry: Registry,
) -> (Machine<JitCpu>, u32) {
    front::register(&mut registry);
    assert!(registry.signature_conflicts().is_empty());
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, jit).unwrap(),
        registry,
        Clock::virtual_time(),
    )
    .unwrap();
    m.cpu.map(CODE, 4096, Prot::RX).unwrap();
    m.cpu.map(DATA, 4096, Prot::RW).unwrap();
    m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
    #[cfg(feature = "gpu")]
    m.ext.insert(SurfaceCapture::new().unwrap());
    m.ext
        .insert(SurfaceStore::new(800, 600, 0x500000, 65536, Snapshot::default()).unwrap());
    front::install(
        &mut m,
        front::Provider {
            dc: crate::interop::MemoryDc {
                create: |_, _, _| unreachable!(),
                flush: |_, _, _, _| unreachable!(),
                release: |_, _, _| unreachable!(),
                discard: |_, _| unreachable!(),
            },
            memory,
            window: |_, _, _| None,
            submitted: |_, _, _, _| {},
            completed: |_, _| None,
            released: |_, _| {},
            vsync: |_| None,
        },
    )
    .unwrap();
    m.cpu.write(DATA + 128, &IID_DDRAW7).unwrap();
    let args = if legacy {
        vec![0, DATA, 0]
    } else {
        vec![0, DATA, DATA + 128, 0]
    };
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            if legacy {
                api::DD_CREATE_OLD
            } else {
                api::DD_CREATE
            },
            &args
        ),
        Outcome::Return(0)
    ));
    let this = m.cpu.read_u32(DATA).unwrap();
    // Windows creates surfaces only after a cooperative level is set.
    assert!(matches!(
        front::call(&mut env(&mut m), api::COOPERATIVE, &[this, 0, 8]),
        Outcome::Return(0)
    ));
    let table = m.cpu.read_u32(this).unwrap();
    let thunk = m
        .resolve_import("ddraw.dll", "IDirectDraw7::EnumDisplayModes")
        .unwrap();
    assert_eq!(m.cpu.read_u32(table + 8 * 4).unwrap(), thunk);
    m.cpu.set_reg(Reg::Esp, DATA + 4096);
    (m, this)
}

#[derive(Default)]
struct Probe {
    rows: Vec<Descriptor>,
    after: bool,
}

#[test]
fn mode_callbacks_stop_continue_and_preserve_descriptors_across_nested_waits() {
    for jit in [false, true] {
        for legacy in [false, true] {
            for stop in [0, 1] {
                let mut registry = Registry::default();
                registry.add("test", "probe", Conv::Stdcall { argc: 2 }, |e| {
                    assert_eq!(e.arg(1), DATA);
                    let mut d = [0; 124];
                    let length = e.cpu.read_u32(e.arg(0)).unwrap() as usize;
                    e.cpu.read(e.arg(0), &mut d[..length]).unwrap();
                    let probe = e.ext.get_mut::<Probe>();
                    if probe.after {
                        assert_eq!(probe.rows.last(), Some(&d));
                    } else {
                        probe.rows.push(d);
                    }
                    probe.after = !probe.after;
                    Outcome::Return(0)
                });
                registry.add("test", "wait", Conv::Stdcall { argc: 0 }, |e| {
                    Outcome::block_then_return(Wait::Until(e.sys.clock.now_us() + 1000), 0)
                });
                registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
                    Outcome::ExitThread(0)
                });
                let (mut m, this) = setup(jit, legacy, registry);
                m.ext.insert(Probe::default());
                m.cpu.write_u32(DATA + 16, stop).unwrap();
                let api = m
                    .resolve_import("ddraw.dll", "IDirectDraw7::EnumDisplayModes")
                    .unwrap();
                let probe = m.resolve_import("test", "probe").unwrap();
                let wait = m.resolve_import("test", "wait").unwrap();
                let done = m.resolve_import("test", "done").unwrap();
                let callback = CODE + 256;
                let mut main = Asm::new(CODE);
                main.bytes.extend_from_slice(&[0x89, 0xe0]); // mov eax, esp
                main.mov_mem_eax(DATA + 20)
                    .push_imm(callback)
                    .push_imm(DATA)
                    .push_imm(0)
                    .push_imm(1)
                    .push_imm(this)
                    .call(api)
                    .mov_mem_eax(DATA + 12);
                main.bytes.extend_from_slice(&[0x89, 0xe0]);
                main.mov_mem_eax(DATA + 24).call(done).hlt();
                m.cpu.write(CODE, &main.bytes).unwrap();
                let mut cb = Asm::new(callback);
                cb.mov_eax_esp(8)
                    .push_eax()
                    .mov_eax_esp(8)
                    .push_eax()
                    .call(probe)
                    .push_imm(CODE + 512)
                    .push_imm(0)
                    .push_imm(0)
                    .push_imm(0)
                    .push_imm(this)
                    .call(api)
                    .call(wait)
                    .mov_eax_esp(8)
                    .push_eax()
                    .mov_eax_esp(8)
                    .push_eax()
                    .call(probe)
                    .mov_eax_mem(DATA + 16)
                    .ret_n(8);
                m.cpu.write(callback, &cb.bytes).unwrap();
                let mut inner = Asm::new(CODE + 512);
                inner.call(wait).ret_n(8); // wait returns CANCEL
                m.cpu.write(CODE + 512, &inner.bytes).unwrap();
                m.spawn("modes", CODE, &[], 65536).unwrap();
                loop {
                    match m.run() {
                        RunResult::Exited(_) => break,
                        RunResult::Idle {
                            next_deadline: Some(t),
                        } => m.sys.clock.advance_to(t),
                        other => panic!("unexpected mode result: {other:?}"),
                    }
                }
                assert_eq!(m.cpu.read_u32(DATA + 12).unwrap(), 0);
                assert_eq!(
                    m.cpu.read_u32(DATA + 20).unwrap(),
                    m.cpu.read_u32(DATA + 24).unwrap()
                );
                let rows = &m.ext.get::<Probe>().rows;
                if stop == 0 {
                    assert_eq!(rows.len(), 1);
                } else {
                    for bpp in [16, 32] {
                        assert!(rows.iter().any(|d| word(d, 12) == 800
                            && word(d, 8) == 600
                            && word(d, 84) == bpp));
                    }
                    let mut unique = rows.clone();
                    unique.sort();
                    unique.dedup();
                    assert_eq!(unique.len(), rows.len());
                }
                for d in rows {
                    assert_eq!(word(d, 0), if legacy { 108 } else { 124 });
                    assert_eq!(word(d, 24), if legacy { 0 } else { 60 });
                    assert_eq!(word(d, 36), 0); // modes do not lend pixels
                    assert!(matches!(word(d, 84), 16 | 32));
                }
                let store = m.ext.get::<SurfaceStore>();
                assert_eq!(
                    (store.width, store.height, store.primary_id()),
                    (800, 600, None)
                );
            }
        }
    }
}

fn collect(m: &mut Machine<JitCpu>, this: u32, flags: u32, filter: u32) -> (u32, Vec<Descriptor>) {
    let mut result = enum_modes(
        &mut env(m),
        GuestPtr::new(this),
        flags,
        GuestPtr::new(filter),
        GuestPtr::new(DATA),
        GuestPtr::new(CODE),
    );
    let mut rows = Vec::new();
    loop {
        match result {
            Outcome::Call { args, then, .. } => {
                assert_eq!(args[1], DATA);
                let mut d = [0; 124];
                let length = m.cpu.read_u32(args[0]).unwrap() as usize;
                m.cpu.read(args[0], &mut d[..length]).unwrap();
                rows.push(d);
                result = then(&mut env(m), Resume::Returned(1));
            }
            Outcome::Return(hr) => return (hr, rows),
            _ => panic!("unexpected mode outcome"),
        }
    }
}

#[test]
fn mode_filters_and_invalid_inputs_do_not_create_surfaces_or_call_guest() {
    let (mut m, this) = setup(false, false, Registry::default());
    let mut filter = [0; 124];
    for (offset, value) in [
        (0, 124u32),
        (4, HEIGHT | WIDTH | PIXEL_FORMAT | REFRESH),
        (8, 600),
        (12, 800),
        (24, 60),
        (72, 32),
        (76, 0x40),
        (84, 16),
    ] {
        filter[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    m.cpu.write(DATA + 256, &filter).unwrap();
    let (hr, rows) = collect(&mut m, this, 1, DATA + 256);
    assert_eq!(hr, 0);
    assert_eq!(rows.len(), 1);
    m.cpu.write_u32(DATA + 256 + 76, 0).unwrap();
    m.cpu.write_u32(DATA + 256 + 72, 0).unwrap();
    assert_eq!(collect(&mut m, this, 1, DATA + 256).1, rows);
    assert_eq!(
        (word(&rows[0], 88), word(&rows[0], 92), word(&rows[0], 96)),
        (0xf800, 0x7e0, 0x1f)
    );
    assert_eq!(word(&collect(&mut m, this, 0, DATA + 256).1[0], 24), 0);
    m.cpu.write_u32(DATA + 256 + 84, 8).unwrap();
    assert_eq!(collect(&mut m, this, 0, DATA + 256), (0, vec![]));
    assert_eq!(collect(&mut m, this, 4, 0), (INVALID, vec![]));
    assert_eq!(collect(&mut m, 0, 0, 0), (INVALID_OBJECT, vec![]));
    assert_eq!(collect(&mut m, this, 0, 0xdeadbeef), (INVALID, vec![]));
    m.cpu.write_u32(DATA + 256, 108).unwrap();
    assert_eq!(collect(&mut m, this, 0, DATA + 256), (INVALID, vec![]));
    for callback in [0, DATA] {
        assert!(matches!(
            enum_modes(
                &mut env(&mut m),
                GuestPtr::new(this),
                0,
                GuestPtr::new(0),
                GuestPtr::new(0),
                GuestPtr::new(callback)
            ),
            Outcome::Return(INVALID)
        ));
    }
    m.cpu.set_reg(Reg::Esp, 8);
    assert_eq!(collect(&mut m, this, 0, 0), (INVALID, vec![]));
    assert_eq!(m.ext.get::<SurfaceStore>().primary_id(), None);
    assert!(matches!(
        front::call(&mut env(&mut m), api::RELEASE, &[this]),
        Outcome::Return(0)
    ));
    assert_eq!(collect(&mut m, this, 0, 0), (INVALID_OBJECT, vec![]));
}

#[test]
// spec: GFX-DDRAW-2
fn activated_device_initialization_identity_and_release_share_the_function_owner() {
    let (mut m, created) = setup(false, false, Registry::default());
    assert!(matches!(
        front::call(&mut env(&mut m), api::RELEASE, &[created]),
        Outcome::Return(0)
    ));
    assert!(matches!(
        front::activate(&mut env(&mut m), IID_DDRAW7, 1, DATA),
        Outcome::Return(0x80040110)
    ));
    assert!(matches!(
        front::activate(&mut env(&mut m), [0xff; 16], 0, DATA),
        Outcome::Return(0x80004002)
    ));
    assert!(matches!(
        front::activate(&mut env(&mut m), IID_DDRAW7, 0, DATA),
        Outcome::Return(0)
    ));
    let this = m.cpu.read_u32(DATA).unwrap();
    assert!(matches!(
        front::call(&mut env(&mut m), api::GET_CAPS, &[this, 0, 0]),
        Outcome::Return(0x800401f0)
    ));
    assert!(matches!(
        front::call(&mut env(&mut m), api::INITIALIZE, &[this, 0]),
        Outcome::Return(0)
    ));
    assert!(matches!(
        front::call(&mut env(&mut m), api::INITIALIZE, &[this, 0]),
        Outcome::Return(0x88760005)
    ));
    m.cpu.write(DATA + 128, &adv_abi::com::IUNKNOWN).unwrap();
    assert!(matches!(
        front::call(&mut env(&mut m), api::QUERY, &[this, DATA + 128, DATA + 4]),
        Outcome::Return(0)
    ));
    let identity = m.cpu.read_u32(DATA + 4).unwrap();
    assert_eq!(identity, this);
    m.cpu.write_u32(DATA + 1200, 0xabcdef01).unwrap();
    assert!(matches!(
        front::get_device_identifier(
            &mut env(&mut m),
            GuestPtr::new(this),
            GuestPtr::new(DATA + 128),
            0
        ),
        Outcome::Return(0)
    ));
    assert_eq!(m.cpu.read_u32(DATA + 1200).unwrap(), 0xabcdef01);
    assert_eq!(m.cpu.read_u32(DATA + 128 + 1064).unwrap(), 0);
    assert_ne!(m.cpu.read_u32(DATA + 128 + 1048).unwrap(), 0);
    assert!(matches!(
        front::call(&mut env(&mut m), api::RELEASE, &[identity]),
        Outcome::Return(1)
    ));
    assert!(matches!(
        front::call(&mut env(&mut m), api::RELEASE, &[this]),
        Outcome::Return(0)
    ));
    assert!(matches!(
        front::call(&mut env(&mut m), api::INITIALIZE, &[this, 0]),
        Outcome::Return(INVALID)
    ));
}

#[test]
// spec: GFX-DDRAW-6
fn exclusive_mode_of_a_new_device_loses_a_primary_left_by_a_released_one() {
    let (mut m, first) = setup(false, false, Registry::default());
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x200u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(call(&mut m, api::COOPERATIVE, &[first, 0, 8]), 0);
    assert_eq!(call(&mut m, api::DISPLAY_MODE, &[first, 8, 8, 32, 0, 0]), 0);
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[first, DATA + 64, DATA, 0]),
        0
    );
    let leaked = m.cpu.read_u32(DATA).unwrap();
    // The surface keeps the DirectDraw7 interface that created it alive.
    assert_eq!(call(&mut m, api::RELEASE, &[first]), 1);
    assert_eq!(call(&mut m, api::IS_LOST, &[leaked]), 0);

    m.cpu.write(DATA + 256, &IID_DDRAW7).unwrap();
    assert_eq!(call(&mut m, api::DD_CREATE, &[0, DATA, DATA + 256, 0]), 0);
    let second = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(call(&mut m, api::COOPERATIVE, &[second, 7, 0x11]), 0);
    assert_eq!(call(&mut m, api::IS_LOST, &[leaked]), 0x887601c2);
    assert_eq!(
        call(&mut m, api::DISPLAY_MODE, &[second, 16, 8, 32, 0, 0]),
        0
    );
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[second, DATA + 64, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    assert_ne!(primary, leaked);
    assert_eq!(call(&mut m, api::IS_LOST, &[primary]), 0);
    // The owner entering exclusive mode again keeps its own primary.
    assert_eq!(call(&mut m, api::COOPERATIVE, &[second, 7, 0x11]), 0);
    assert_eq!(call(&mut m, api::IS_LOST, &[primary]), 0);
    assert_eq!(call(&mut m, api::RELEASE, &[leaked]), 0);
}

#[test]
// spec: GFX-DDRAW-7
fn clip_lists_limit_blits_and_fills_like_windows() {
    let (mut m, device) = setup(false, false, Registry::default());
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    let surface = |m: &mut Machine<JitCpu>, size: u32| {
        let mut desc = [0u8; 124];
        desc[..4].copy_from_slice(&124u32.to_le_bytes());
        desc[4..8].copy_from_slice(&7u32.to_le_bytes());
        desc[8..12].copy_from_slice(&size.to_le_bytes());
        desc[12..16].copy_from_slice(&size.to_le_bytes());
        desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
        m.cpu.write(DATA + 0x400, &desc).unwrap();
        assert_eq!(
            call(m, api::CREATE_SURFACE, &[device, DATA + 0x400, DATA, 0]),
            0
        );
        m.cpu.read_u32(DATA).unwrap()
    };
    let fill = |m: &mut Machine<JitCpu>, target: u32, rect: u32, color: u32| {
        let mut fx = [0u8; 100];
        fx[..4].copy_from_slice(&100u32.to_le_bytes());
        fx[80..84].copy_from_slice(&color.to_le_bytes());
        m.cpu.write(DATA + 0x500, &fx).unwrap();
        call(m, api::BLT, &[target, rect, 0, 0, 0x400, DATA + 0x500])
    };
    let rows = |m: &mut Machine<JitCpu>, target: u32| -> Vec<String> {
        m.cpu.write_u32(DATA + 0x400, 124).unwrap();
        assert_eq!(call(m, api::LOCK, &[target, 0, DATA + 0x400, 1, 0]), 0);
        let (pitch, pixels) = (
            m.cpu.read_u32(DATA + 0x400 + 16).unwrap(),
            m.cpu.read_u32(DATA + 0x400 + 36).unwrap(),
        );
        let rows = (0..8)
            .map(|y| {
                (0..8)
                    .map(
                        |x| match m.cpu.read_u32(pixels + y * pitch + x * 4).unwrap() & 0xffffff {
                            0 => '.',
                            0xff => 'B',
                            0xff0000 => 'R',
                            _ => '?',
                        },
                    )
                    .collect()
            })
            .collect();
        assert_eq!(call(m, api::UNLOCK, &[target, 0]), 0);
        rows
    };
    let rect = |m: &mut Machine<JitCpu>, at: u32, r: [i32; 4]| {
        for (i, v) in r.into_iter().enumerate() {
            m.cpu.write_u32(at + i as u32 * 4, v as u32).unwrap();
        }
    };
    let (dst, src, half) = (surface(&mut m, 8), surface(&mut m, 8), surface(&mut m, 4));
    assert_eq!(fill(&mut m, src, 0, 0xff), 0);
    assert_eq!(fill(&mut m, half, 0, 0xff0000), 0);
    assert_eq!(call(&mut m, api::CREATE_CLIPPER, &[device, 0, DATA, 0]), 0);
    let clipper = m.cpu.read_u32(DATA).unwrap();

    // RGNDATA with two rectangles.
    let region = DATA + 0x600;
    for (i, v) in [32u32, 1, 2, 32, 0, 0, 0, 0].into_iter().enumerate() {
        m.cpu.write_u32(region + i as u32 * 4, v).unwrap();
    }
    rect(&mut m, region + 32, [0, 0, 3, 8]);
    rect(&mut m, region + 48, [5, 2, 8, 4]);
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, region, 1]),
        0x80070057
    );
    m.cpu.write_u32(region + 4, 2).unwrap();
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, region, 0]),
        0x8876006e
    );
    m.cpu.write_u32(region + 4, 1).unwrap();
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, region, 0]),
        0
    );
    assert_eq!(call(&mut m, api::SET_CLIPPER, &[dst, clipper]), 0);

    let two = [
        "BBB.....", "BBB.....", "BBB..BBB", "BBB..BBB", "BBB.....", "BBB.....", "BBB.....",
        "BBB.....",
    ];
    assert_eq!(fill(&mut m, dst, 0, 0xff), 0);
    assert_eq!(rows(&mut m, dst), two);
    for (source, color) in [(src, 'B'), (half, 'R')] {
        let mut clear = [0u8; 100];
        clear[..4].copy_from_slice(&100u32.to_le_bytes());
        m.cpu.write(DATA + 0x500, &clear).unwrap();
        assert_eq!(call(&mut m, api::SET_CLIPPER, &[dst, 0]), 0);
        assert_eq!(fill(&mut m, dst, 0, 0), 0);
        assert_eq!(call(&mut m, api::SET_CLIPPER, &[dst, clipper]), 0);
        assert_eq!(call(&mut m, api::BLT, &[dst, 0, source, 0, 0, 0]), 0);
        let expected: Vec<String> = two
            .iter()
            .map(|row| row.replace('B', &color.to_string()))
            .collect();
        assert_eq!(rows(&mut m, dst), expected);
    }
    assert_eq!(
        call(&mut m, api::BLT_FAST, &[dst, 0, 0, src, 0, 0]),
        0x8876023e
    );
    for (flags, hr) in [(0, 0x80070057), (1, 0), (2, 0), (3, 0x80070057)] {
        assert_eq!(call(&mut m, api::GET_BLT_STATUS, &[dst, flags]), hr);
        assert_eq!(call(&mut m, api::GET_FLIP_STATUS, &[dst, flags]), hr);
    }

    // With a full-surface list a destination may extend past the surface.
    m.cpu.write_u32(region + 8, 1).unwrap();
    rect(&mut m, region + 32, [0, 0, 8, 8]);
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, region, 0]),
        0
    );
    assert_eq!(call(&mut m, api::SET_CLIPPER, &[dst, 0]), 0);
    assert_eq!(fill(&mut m, dst, 0, 0), 0);
    rect(&mut m, DATA + 0x700, [4, 4, 12, 12]);
    assert_eq!(
        call(&mut m, api::BLT, &[dst, DATA + 0x700, src, 0, 0, 0]),
        0x88760096
    );
    assert_eq!(call(&mut m, api::SET_CLIPPER, &[dst, clipper]), 0);
    assert_eq!(
        call(&mut m, api::BLT, &[dst, DATA + 0x700, src, 0, 0, 0]),
        0
    );
    assert_eq!(
        rows(&mut m, dst),
        [
            "........", "........", "........", "........", "....BBBB", "....BBBB", "....BBBB",
            "....BBBB"
        ]
    );

    // A window clipper cannot take a clip list.
    assert_eq!(call(&mut m, api::CLIPPER_SET_HWND, &[clipper, 0, 7]), 0);
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, region, 0]),
        0x88760237
    );
    assert_eq!(
        call(&mut m, api::CLIPPER_SET_CLIP_LIST, &[clipper, 0, 0]),
        0x88760237
    );
}

#[test]
// spec: GFX-DDRAW-8
fn flip_to_gdi_surface_shows_the_primary_memory_again() {
    let (mut m, device) = setup(false, false, Registry::default());
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    // The address of the surface's current memory, as Lock reports it.
    let lock = |m: &mut Machine<JitCpu>, surface: u32| {
        m.cpu.write_u32(DATA + 64, 124).unwrap();
        assert_eq!(call(m, api::LOCK, &[surface, 0, DATA + 64, 0x1, 0]), 0);
        let pixels = m.cpu.read_u32(DATA + 100).unwrap();
        assert_eq!(call(m, api::UNLOCK, &[surface, 0]), 0);
        pixels
    };
    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[device]), 0x887600ff);
    assert_eq!(call(&mut m, api::COOPERATIVE, &[device, 0, 0x11]), 0);
    assert_eq!(
        call(&mut m, api::DISPLAY_MODE, &[device, 8, 8, 32, 0, 0]),
        0
    );
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    // DDSD_CAPS | DDSD_BACKBUFFERCOUNT; primary, flip, complex.
    desc[4..8].copy_from_slice(&0x21u32.to_le_bytes());
    desc[20..24].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x218u32.to_le_bytes());
    m.cpu.write(DATA + 256, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 256, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    m.cpu.write_u32(DATA + 4, 4).unwrap();
    assert_eq!(
        call(&mut m, api::GET_ATTACHED, &[primary, DATA + 4, DATA + 8]),
        0
    );
    let back = m.cpu.read_u32(DATA + 8).unwrap();
    let gdi = lock(&mut m, primary);
    let other = lock(&mut m, back);
    assert_ne!(gdi, other);

    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[device]), 0);
    assert_eq!(lock(&mut m, primary), gdi);
    assert_eq!(call(&mut m, api::FLIP, &[primary, 0, 1]), 0);
    assert_eq!(lock(&mut m, primary), other);
    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[device]), 0);
    assert_eq!(lock(&mut m, primary), gdi);
    assert_eq!(lock(&mut m, back), other);
    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[device]), 0);
    assert_eq!(lock(&mut m, primary), gdi);
    // Two flips leave GDI's memory in front.
    assert_eq!(call(&mut m, api::FLIP, &[primary, 0, 1]), 0);
    assert_eq!(call(&mut m, api::FLIP, &[primary, back, 1]), 0);
    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[device]), 0);
    assert_eq!(lock(&mut m, primary), gdi);

    // Only the object that created the primary has a GDI surface.
    m.cpu.write(DATA + 512, &IID_DDRAW7).unwrap();
    assert_eq!(call(&mut m, api::DD_CREATE, &[0, DATA, DATA + 512, 0]), 0);
    let second = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(call(&mut m, api::FLIP_TO_GDI, &[second]), 0x887600ff);
}

#[test]
// spec: GFX-DDRAW-9
fn scan_line_guest_vtable_reports_progress_blank_and_invalid_outputs() {
    for jit in [false, true] {
        for legacy in [false, true] {
            for (time, output, expected_hr, expected_line) in [
                (0, DATA + 32, 0, Some(0)),
                (8_333, DATA + 32, 0, Some(300)),
                (16_650, DATA + 32, 0x88760219, None),
                (16_667, DATA + 32, 0, Some(0)),
                (0, 0, 0x80070057, None),
                (0, DATA + 4094, 0x80070057, None),
                (0, CODE, 0x80070057, None),
            ] {
                let mut registry = Registry::default();
                registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
                    Outcome::ExitThread(0)
                });
                let (mut m, this) = setup(jit, legacy, registry);
                let now = m.sys.clock.now_us();
                m.sys.clock.advance_to(now + time);
                let done = m.resolve_import("test", "done").unwrap();
                let table = m.cpu.read_u32(this).unwrap();
                let method = m.cpu.read_u32(table + 16 * 4).unwrap();
                m.cpu.write_u32(DATA + 32, 0xdeadbeef).unwrap();
                let mut code = Asm::new(CODE);
                code.bytes.extend_from_slice(&[0x89, 0xe0]);
                code.mov_mem_eax(DATA + 40)
                    .push_imm(output)
                    .push_imm(this)
                    .call(method)
                    .mov_mem_eax(DATA + 36);
                code.bytes.extend_from_slice(&[0x89, 0xe0]);
                code.mov_mem_eax(DATA + 44).call(done).hlt();
                m.cpu.write(CODE, &code.bytes).unwrap();
                m.spawn("scan line caller", CODE, &[], 65536).unwrap();
                let result = m.run();
                assert!(
                    matches!(result, RunResult::Exited(_)),
                    "scan-line guest call failed: {result:?}"
                );
                assert_eq!(m.cpu.read_u32(DATA + 36).unwrap(), expected_hr);
                assert_eq!(
                    m.cpu.read_u32(DATA + 32).unwrap(),
                    expected_line.unwrap_or(0xdeadbeef)
                );
                assert_eq!(
                    m.cpu.read_u32(DATA + 40).unwrap(),
                    m.cpu.read_u32(DATA + 44).unwrap()
                );
            }
        }
    }
}

#[test]
// spec: GFX-DDRAW-9
fn scan_line_polling_progresses_and_checks_device_state() {
    let (mut m, this) = setup(false, false, Registry::default());
    let query = |m: &mut Machine<JitCpu>, device| match front::get_scan_line(
        &mut env(m),
        GuestPtr::new(device),
        GuestPtr::new(DATA + 32),
    ) {
        Outcome::Return(hr) => hr,
        _ => panic!("scan line must return synchronously"),
    };
    m.cpu.write_u32(DATA + 32, 0xdeadbeef).unwrap();
    assert_eq!(query(&mut m, 0), 0x88760082);
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 0xdeadbeef);
    let com = m.ext.get::<front::State>().draw.com.unwrap();
    com.get_mut::<ComState>(&mut m.sys.objects, this.into())
        .unwrap()
        .initialized = false;
    assert_eq!(query(&mut m, this), 0x800401f0);
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 0xdeadbeef);
    com.get_mut::<ComState>(&mut m.sys.objects, this.into())
        .unwrap()
        .initialized = true;
    assert_eq!(query(&mut m, this), 0);
    let first = m.cpu.read_u32(DATA + 32).unwrap();
    for _ in 0..100 {
        assert_eq!(query(&mut m, this), 0);
    }
    assert!(m.cpu.read_u32(DATA + 32).unwrap() > first);
    m.ext.get_mut::<SurfaceStore>().height = 480;
    let epoch = m.sys.clock.epoch_us;
    m.sys.clock.advance_to(epoch + 8_333);
    assert_eq!(query(&mut m, this), 0);
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 240);
}

#[test]
// spec: GFX-DDRAW-10
fn windowed_primary_without_clipper_translates_screen_rectangles() {
    windowed_primary_screen_rectangles(7);
}

#[test]
// spec: GFX-DDRAW-10 GFX-DDRAW-11
fn windowed_primary_without_hwnd_uses_presented_window() {
    windowed_primary_screen_rectangles(0);
}

fn windowed_primary_screen_rectangles(cooperative_window: u32) {
    #[derive(Clone, Copy)]
    struct ClientOrigin(i32, i32);
    let (mut m, device) = setup(false, false, Registry::default());
    m.ext.insert(ClientOrigin(100, 50));
    m.ext.insert(std::cell::Cell::new(0u32));
    m.ext.get_mut::<front::State>().provider.submitted = |ext, hwnd, _, _| {
        ext.get::<std::cell::Cell<u32>>().set(hwnd);
    };
    m.ext.get_mut::<front::State>().provider.window = |ext, _, hwnd| {
        let origin = ext.get::<ClientOrigin>();
        (hwnd == 0 || hwnd == 7).then_some(front::WindowGeometry {
            hwnd: 7,
            width: 4,
            height: 2,
            origin: (origin.0, origin.1),
        })
    };
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| {
        let hr = match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
        #[cfg(feature = "gpu")]
        {
            let (capture, surfaces) = m.ext.get2_installed_mut::<SurfaceCapture, SurfaceStore>();
            capture.update(surfaces);
        }
        hr
    };
    assert_eq!(
        call(&mut m, api::COOPERATIVE, &[device, cooperative_window, 8]),
        0
    );
    let mut desc = [0u8; 124];
    for (offset, value) in [(0, 124u32), (4, 7), (8, 2), (12, 4), (104, 0x200)] {
        desc[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 64, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[device, DATA + 64, DATA, 0]),
        0
    );
    let source = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call(&mut m, api::LOCK, &[source, 0, DATA + 64, 0x821, 0]),
        0
    );
    let pixels = m.cpu.read_u32(DATA + 100).unwrap();
    assert_eq!(call(&mut m, api::UNLOCK, &[source, 0]), 0);
    // Match the optional DDBLTFX accepted by both ASYNC and WAIT calls.
    m.cpu.write(DATA + 256, &[0u8; 100]).unwrap();
    m.cpu.write_u32(DATA + 256, 100).unwrap();
    for (index, (origin, flags)) in [
        (ClientOrigin(100, 50), 0x200),
        (ClientOrigin(140, 75), 0x0100_0000),
        (ClientOrigin(-20, -10), 0x200),
    ]
    .into_iter()
    .enumerate()
    {
        m.ext.insert(origin);
        let mut expected = vec![0u8; 32];
        for pixel in expected.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[index as u8 + 1, 20, 30, 255]);
        }
        m.cpu.write(pixels, &expected).unwrap();
        for (offset, value) in [origin.0, origin.1, origin.0 + 4, origin.1 + 2]
            .into_iter()
            .enumerate()
        {
            m.cpu
                .write_u32(DATA + offset as u32 * 4, value as u32)
                .unwrap();
        }
        let before = m.ext.get::<SurfaceStore>().stats.presentations;
        assert_eq!(
            call(
                &mut m,
                api::BLT,
                &[primary, DATA, source, 0, flags, DATA + 256]
            ),
            0
        );
        assert!(m.ext.get::<SurfaceStore>().stats.presentations > before);
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, expected);
        assert_eq!(m.ext.get::<std::cell::Cell<u32>>().get(), 7);
    }
    // Offscreen destinations and exclusive-mode primaries retain local coordinates.
    for (offset, value) in [0u32, 0, 4, 2].into_iter().enumerate() {
        m.cpu.write_u32(DATA + offset as u32 * 4, value).unwrap();
    }
    assert_eq!(call(&mut m, api::BLT, &[source, DATA, primary, 0, 0, 0]), 0);
    assert_eq!(call(&mut m, api::COOPERATIVE, &[device, 7, 0x11]), 0);
    assert_eq!(call(&mut m, api::BLT, &[primary, DATA, source, 0, 0, 0]), 0);
}

#[test]
// spec: GFX-DDRAW-12
fn timing_memory_and_caps_match_virtual_display_profile() {
    let (mut m, device) = setup(false, false, Registry::default());
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    m.cpu.write_u32(DATA + 0x200, 0x17c).unwrap();
    assert_eq!(call(&mut m, api::GET_CAPS, &[device, DATA + 0x200, 0]), 0);
    assert_eq!(
        m.cpu.read_u32(DATA + 0x204).unwrap() & 0x0002_0000,
        0x0002_0000
    );

    // GetMonitorFrequency validation and output.
    m.cpu.write_u32(DATA + 16, 0xdeadbeef).unwrap();
    assert!(matches!(
        front::get_monitor_frequency(&mut env(&mut m), GuestPtr::new(0), GuestPtr::new(DATA + 16)),
        Outcome::Return(0x88760082)
    ));
    assert!(matches!(
        front::get_monitor_frequency(&mut env(&mut m), GuestPtr::new(device), GuestPtr::new(0),),
        Outcome::Return(0x80070057)
    ));
    assert!(matches!(
        front::get_monitor_frequency(&mut env(&mut m), GuestPtr::new(device), GuestPtr::new(CODE),),
        Outcome::Return(0x80070057)
    ));
    assert!(matches!(
        front::get_monitor_frequency(
            &mut env(&mut m),
            GuestPtr::new(device),
            GuestPtr::new(DATA + 16),
        ),
        Outcome::Return(0)
    ));
    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 60);

    // GetVerticalBlankStatus shares the virtual scan window and host vsync hook.
    let vblank = |m: &mut Machine<JitCpu>, out| match front::get_vertical_blank_status(
        &mut env(m),
        GuestPtr::new(device),
        GuestPtr::new(out),
    ) {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    assert_eq!(vblank(&mut m, 0), 0x80070057);
    let epoch = m.sys.clock.epoch_us;
    m.sys.clock.advance_to(epoch + 8_333);
    assert_eq!(vblank(&mut m, DATA + 16), 0);
    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 0);
    let epoch = m.sys.clock.epoch_us;
    m.sys.clock.advance_to(epoch + 16_650);
    assert_eq!(vblank(&mut m, DATA + 16), 0);
    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 1);
    m.ext.get_mut::<front::State>().provider.vsync = |_| {
        Some((
            std::time::Duration::from_millis(8),
            std::time::Duration::from_millis(16),
        ))
    };
    assert_eq!(vblank(&mut m, DATA + 16), 0);
    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 0);

    // GetAvailableVidMem validates caps and optional output pointers.
    let vidmem = |m: &mut Machine<JitCpu>, caps, total, free| match front::get_available_vid_mem(
        &mut env(m),
        GuestPtr::new(device),
        GuestPtr::new(caps),
        GuestPtr::new(total),
        GuestPtr::new(free),
    ) {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };
    m.cpu.write(DATA + 64, &[0u8; 16]).unwrap();
    assert_eq!(vidmem(&mut m, 0, DATA + 16, DATA + 20), 0x80070057);
    assert_eq!(vidmem(&mut m, DATA + 64, 0, 0), 0x80070057);
    m.cpu.write_u32(DATA + 64, 0x800).unwrap();
    assert_eq!(vidmem(&mut m, DATA + 64, DATA + 16, DATA + 20), 0x80070057);
    m.cpu.write_u32(DATA + 64, 0x4000).unwrap();
    assert_eq!(vidmem(&mut m, DATA + 64, DATA + 16, 0), 0);
    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 64 * 1024 * 1024);
    m.cpu.write_u32(DATA + 20, 0).unwrap();
    assert_eq!(vidmem(&mut m, DATA + 64, 0, DATA + 20), 0);
    assert_eq!(m.cpu.read_u32(DATA + 20).unwrap(), 32 * 1024 * 1024);
}

#[test]
// spec: GFX-DDRAW-12
fn cooperative_status_compact_and_restore_all_surfaces_follow_exclusive_ownership() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    let (mut m, first) = setup(false, false, registry);
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };

    // Normal mode rejects Compact and reports DD_OK cooperative status.
    assert_eq!(call(&mut m, api::COMPACT, &[first]), 0x887600e1);
    assert_eq!(call(&mut m, api::TEST_COOPERATIVE_LEVEL, &[first]), 0);
    assert_eq!(call(&mut m, api::RESTORE_ALL_SURFACES, &[first]), 0);

    // Invoke vtable slots 3 (Compact), 25 (RestoreAllSurfaces), 26 (TestCooperativeLevel) as guest.
    assert_eq!(call(&mut m, api::COOPERATIVE, &[first, 7, 0x11]), 0);
    let table = m.cpu.read_u32(first).unwrap();
    let compact = m.cpu.read_u32(table + 3 * 4).unwrap();
    let restore_all = m.cpu.read_u32(table + 25 * 4).unwrap();
    let test_coop = m.cpu.read_u32(table + 26 * 4).unwrap();
    let done = m.resolve_import("test", "done").unwrap();
    let mut code = Asm::new(CODE);
    code.push_imm(first)
        .call(compact)
        .mov_mem_eax(DATA + 32)
        .push_imm(first)
        .call(restore_all)
        .mov_mem_eax(DATA + 36)
        .push_imm(first)
        .call(test_coop)
        .mov_mem_eax(DATA + 40)
        .call(done)
        .hlt();
    m.cpu.write(CODE, &code.bytes).unwrap();
    m.spawn("ddraw status caller", CODE, &[], 65536).unwrap();
    assert!(matches!(m.run(), RunResult::Exited(_)));
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 0);
    assert_eq!(m.cpu.read_u32(DATA + 36).unwrap(), 0);
    assert_eq!(m.cpu.read_u32(DATA + 40).unwrap(), 0);

    // Create a primary on first, then create a second DirectDraw object.
    assert_eq!(call(&mut m, api::DISPLAY_MODE, &[first, 8, 8, 32, 0, 0]), 0);
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x200u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[first, DATA + 64, DATA, 0]),
        0
    );
    let first_primary = m.cpu.read_u32(DATA).unwrap();
    m.cpu.write(DATA + 128, &IID_DDRAW7).unwrap();
    assert_eq!(call(&mut m, api::DD_CREATE, &[0, DATA, DATA + 128, 0]), 0);
    let second = m.cpu.read_u32(DATA).unwrap();

    // Non-owner sees DDERR_EXCLUSIVEMODEALREADYSET while first owns exclusive mode.
    assert_eq!(
        call(&mut m, api::TEST_COOPERATIVE_LEVEL, &[second]),
        0x88760245
    );
    assert_eq!(
        call(&mut m, api::RESTORE_ALL_SURFACES, &[second]),
        0x88760245
    );

    // Second preempting exclusive mode loses first's exclusive status and primary.
    assert_eq!(call(&mut m, api::COOPERATIVE, &[second, 7, 0x11]), 0);
    assert_eq!(
        call(&mut m, api::TEST_COOPERATIVE_LEVEL, &[first]),
        0x887600e1
    );
    assert_eq!(call(&mut m, api::COMPACT, &[first]), 0x887600e1);
    assert_eq!(call(&mut m, api::IS_LOST, &[first_primary]), 0x887601c2);
    assert_eq!(
        call(&mut m, api::RESTORE_ALL_SURFACES, &[first]),
        0x88760245
    );
    assert_eq!(call(&mut m, api::RESTORE_ALL_SURFACES, &[second]), 0);
    assert_eq!(call(&mut m, api::IS_LOST, &[first_primary]), 0x887601c2);

    // Returning second to normal mode allows first to restore its own surfaces.
    assert_eq!(call(&mut m, api::COOPERATIVE, &[second, 0, 8]), 0);
    assert_eq!(call(&mut m, api::TEST_COOPERATIVE_LEVEL, &[second]), 0);
    assert_eq!(call(&mut m, api::RESTORE_ALL_SURFACES, &[first]), 0);
    assert_eq!(call(&mut m, api::IS_LOST, &[first_primary]), 0);
}

#[test]
// spec: GFX-DDRAW-13
fn clipper_dc_gdi_and_surface_metadata_queries_work_across_guest_vtables() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    let (mut m, dd) = setup(false, false, registry);
    {
        let provider = &mut m.ext.get_mut::<front::State>().provider;
        provider.window = |_, _, hwnd| {
            (hwnd == 7).then_some(front::WindowGeometry {
                hwnd,
                width: 16,
                height: 12,
                origin: (0, 0),
            })
        };
        provider.dc.create = |env, _, then| then(env, Ok(0x7001));
        provider.dc.flush = |env, _, _, then| then(env, Ok(()));
        provider.dc.release = |env, _, then| then(env, Ok(()));
    }
    let call = |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args)
    {
        Outcome::Return(hr) => hr,
        _ => panic!("synchronous authored call"),
    };

    // Standalone DirectDrawCreateClipper returns a usable clipper; flags != 0 fails.
    assert_eq!(call(&mut m, api::DD_CREATE_CLIPPER, &[1, DATA, 0]), INVALID);
    assert_eq!(call(&mut m, api::DD_CREATE_CLIPPER, &[0, DATA, 0]), 0);
    let clipper = m.cpu.read_u32(DATA).unwrap();
    assert_ne!(clipper, 0);

    // Unconfigured clipper has no clip list (DDERR_NOCLIPLIST); GetClipList measures and fills after SetHWnd.
    let get_clip_list = m
        .cpu
        .read_u32(m.cpu.read_u32(clipper).unwrap() + 3 * 4)
        .unwrap();
    let is_changed = m
        .cpu
        .read_u32(m.cpu.read_u32(clipper).unwrap() + 6 * 4)
        .unwrap();
    let done = m.resolve_import("test", "done").unwrap();
    let run_guest = |m: &mut Machine<JitCpu>, build: &dyn Fn(&mut Asm)| {
        let mut code = Asm::new(CODE);
        build(&mut code);
        code.call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw query", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
    };
    m.cpu.write_u32(DATA + 20, 0).unwrap();
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 20)
            .push_imm(0)
            .push_imm(0)
            .push_imm(clipper)
            .call(get_clip_list)
            .mov_mem_eax(DATA + 24)
            .push_imm(DATA + 28)
            .push_imm(clipper)
            .call(is_changed)
            .mov_mem_eax(DATA + 32);
    });
    assert_eq!(m.cpu.read_u32(DATA + 24).unwrap(), 0x887600cd);
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 0);
    assert_eq!(m.cpu.read_u32(DATA + 28).unwrap(), 0);

    // Bind window HWND to clipper: GetClipList reports size 48, REGIONTOOSMALL when <48, then populates RGNDATA.
    assert_eq!(call(&mut m, api::CLIPPER_SET_HWND, &[clipper, 0, 7]), 0);
    m.cpu.write_u32(DATA + 20, 16).unwrap();
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 20)
            .push_imm(DATA + 128)
            .push_imm(0)
            .push_imm(clipper)
            .call(get_clip_list)
            .mov_mem_eax(DATA + 24);
    });
    assert_eq!(m.cpu.read_u32(DATA + 24).unwrap(), 0x88760236);
    assert_eq!(m.cpu.read_u32(DATA + 20).unwrap(), 48);
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 20)
            .push_imm(DATA + 128)
            .push_imm(0)
            .push_imm(clipper)
            .call(get_clip_list)
            .mov_mem_eax(DATA + 24);
    });
    assert_eq!(m.cpu.read_u32(DATA + 24).unwrap(), 0);
    assert_eq!(m.cpu.read_u32(DATA + 128 + 8).unwrap(), 1);
    assert_eq!(m.cpu.read_u32(DATA + 128 + 40).unwrap(), 16);
    assert_eq!(m.cpu.read_u32(DATA + 128 + 44).unwrap(), 12);

    // GetGDISurface rejects before primary, returns primary after CreateSurface.
    assert_eq!(call(&mut m, api::GET_GDI_SURFACE, &[dd, DATA]), 0x887600ff);
    assert_eq!(call(&mut m, api::DISPLAY_MODE, &[dd, 8, 8, 32, 0, 0]), 0);
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x200u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    assert_eq!(
        call(&mut m, api::CREATE_SURFACE, &[dd, DATA + 64, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(call(&mut m, api::GET_GDI_SURFACE, &[dd, DATA + 4]), 0);
    assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), primary);

    // Surface metadata/uniqueness/lock helpers & GetSurfaceFromDC.
    assert_eq!(call(&mut m, api::GET_DD_INTERFACE, &[primary, DATA + 8]), 0);
    assert_eq!(m.cpu.read_u32(DATA + 8).unwrap(), dd);
    assert_eq!(call(&mut m, api::PAGE_LOCK, &[primary, 0]), 0);
    assert_eq!(call(&mut m, api::PAGE_UNLOCK, &[primary, 0]), 0);
    assert_eq!(call(&mut m, api::PAGE_UNLOCK, &[primary, 0]), 0x88760248);
    assert_eq!(call(&mut m, api::GET_UNIQUENESS, &[primary, DATA + 12]), 0);
    let u0 = m.cpu.read_u32(DATA + 12).unwrap();
    assert_eq!(call(&mut m, api::CHANGE_UNIQUENESS, &[primary]), 0);
    assert_eq!(call(&mut m, api::GET_UNIQUENESS, &[primary, DATA + 12]), 0);
    assert_ne!(m.cpu.read_u32(DATA + 12).unwrap(), u0);
    assert_eq!(call(&mut m, api::SURFACE_CAPS, &[primary, DATA + 200]), 0);
    // DDSCAPS_PRIMARYSURFACE | VISIBLE | VIDEOMEMORY | LOCALVIDMEM, as on Windows.
    assert_eq!(m.cpu.read_u32(DATA + 200).unwrap(), 0x1000_c200);
    assert_eq!(
        call(&mut m, api::SURFACE_INITIALIZE, &[primary, dd, DATA + 64]),
        0x88760005
    );

    let get_dc = m
        .cpu
        .read_u32(m.cpu.read_u32(primary).unwrap() + 17 * 4)
        .unwrap();
    let release_dc = m
        .cpu
        .read_u32(m.cpu.read_u32(primary).unwrap() + 26 * 4)
        .unwrap();
    let get_from_dc = m
        .cpu
        .read_u32(m.cpu.read_u32(dd).unwrap() + 24 * 4)
        .unwrap();
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 16)
            .push_imm(primary)
            .call(get_dc)
            .mov_mem_eax(DATA + 36);
    });
    assert_eq!(m.cpu.read_u32(DATA + 36).unwrap(), 0);
    let hdc = m.cpu.read_u32(DATA + 16).unwrap();
    assert_ne!(hdc, 0);
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 16)
            .push_imm(primary)
            .call(get_dc)
            .mov_mem_eax(DATA + 36);
    });
    assert_eq!(m.cpu.read_u32(DATA + 36).unwrap(), DC_ALREADY_CREATED);
    assert_eq!(
        call(&mut m, api::LOCK, &[primary, 0, DATA + 64, 0, 0]),
        BUSY
    );
    let from_dc = m.resolve_import("ddraw.dll", "GetSurfaceFromDC").unwrap();
    // hdc, surface and driver DC outputs: result, then what the outputs hold.
    for (dc, surface, driver, result, outputs) in [
        (hdc, DATA + 44, DATA + 48, 0, None),
        (0x1234, DATA + 44, DATA + 48, 0x887600ff, Some([0, 0])),
        (hdc, DATA + 44, 0, 0x80070057, Some([0, 0x22])),
        (hdc, 0, DATA + 48, 0x80070057, Some([0x11, 0x22])),
    ] {
        m.cpu.write_u32(DATA + 44, 0x11).unwrap();
        m.cpu.write_u32(DATA + 48, 0x22).unwrap();
        run_guest(&mut m, &|c| {
            c.push_imm(driver)
                .push_imm(surface)
                .push_imm(dc)
                .call(from_dc)
                .mov_mem_eax(DATA + 52);
        });
        assert_eq!(m.cpu.read_u32(DATA + 52).unwrap(), result);
        let written = [DATA + 44, DATA + 48].map(|at| m.cpu.read_u32(at).unwrap());
        if let Some(outputs) = outputs {
            assert_eq!(written, outputs);
            continue;
        }
        assert_eq!(written[1], hdc);
        // It is the interface that IID_IDirectDrawSurface names.
        m.cpu.write(DATA + 128, &crate::ddraw::IID_SURFACE).unwrap();
        assert_eq!(
            call(&mut m, api::QUERY, &[primary, DATA + 128, DATA + 56]),
            0
        );
        assert_eq!(written[0], m.cpu.read_u32(DATA + 56).unwrap());
    }
    run_guest(&mut m, &|c| {
        c.push_imm(DATA + 20)
            .push_imm(hdc)
            .push_imm(dd)
            .call(get_from_dc)
            .mov_mem_eax(DATA + 24)
            .push_imm(DATA + 28)
            .push_imm(0x1234)
            .push_imm(dd)
            .call(get_from_dc)
            .mov_mem_eax(DATA + 32)
            .push_imm(hdc)
            .push_imm(primary)
            .call(release_dc)
            .mov_mem_eax(DATA + 40);
    });
    assert_eq!(m.cpu.read_u32(DATA + 24).unwrap(), 0);
    assert_eq!(m.cpu.read_u32(DATA + 20).unwrap(), primary);
    assert_eq!(m.cpu.read_u32(DATA + 32).unwrap(), 0x887600ff);
    assert_eq!(m.cpu.read_u32(DATA + 40).unwrap(), 0);
}

#[test]
// spec: GFX-DDRAW-14
fn surfaces_beyond_the_first_store_mapping_grow_the_store() {
    let (mut m, device) = setup(false, false, Registry::default());
    let capacity = m.ext.get::<SurfaceStore>().arena_usage().capacity;
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&64u32.to_le_bytes());
    desc[12..16].copy_from_slice(&64u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 64, &desc).unwrap();
    // Eight 16 KiB surfaces do not fit the 64 KiB first mapping.
    let mut surfaces = Vec::new();
    for _ in 0..8 {
        let result = front::call(
            &mut env(&mut m),
            api::CREATE_SURFACE,
            &[device, DATA + 64, DATA, 0],
        );
        assert!(matches!(result, Outcome::Return(0)));
        surfaces.push(m.cpu.read_u32(DATA).unwrap());
    }
    let usage = m.ext.get::<SurfaceStore>().arena_usage();
    assert!(usage.capacity > capacity);
    assert_eq!(usage.pixel_bytes, 8 * 64 * 64 * 4);
    // Released storage is reused before the store maps more.
    for surface in surfaces {
        assert!(matches!(
            front::call(&mut env(&mut m), api::RELEASE, &[surface]),
            Outcome::Return(0)
        ));
    }
    let result = front::call(
        &mut env(&mut m),
        api::CREATE_SURFACE,
        &[device, DATA + 64, DATA, 0],
    );
    assert!(matches!(result, Outcome::Return(0)));
    assert_eq!(
        m.ext.get::<SurfaceStore>().arena_usage().capacity,
        usage.capacity
    );
}

#[test]
// spec: PERS-SCOPE-12
fn inaccessible_argument_pointers_answer_invalid_params() {
    let (mut m, device) = setup(false, false, Registry::default());
    for (id, args) in [
        (api::CREATE_SURFACE, [device, 0, DATA, 0]),
        (api::CREATE_SURFACE, [device, DATA + 64, 0x10, 0]),
        (api::GET_CAPS, [device, 0x10, 0, 0]),
    ] {
        if id == api::CREATE_SURFACE && args[1] != 0 {
            let mut desc = [0u8; 124];
            desc[..4].copy_from_slice(&124u32.to_le_bytes());
            desc[4..8].copy_from_slice(&7u32.to_le_bytes());
            desc[8..12].copy_from_slice(&8u32.to_le_bytes());
            desc[12..16].copy_from_slice(&8u32.to_le_bytes());
            desc[104..108].copy_from_slice(&0x840u32.to_le_bytes());
            m.cpu.write(DATA + 64, &desc).unwrap();
        }
        let arity = if id == api::GET_CAPS { 3 } else { 4 };
        assert!(matches!(
            front::call(&mut env(&mut m), id, &args[..arity]),
            Outcome::Return(0x80070057)
        ));
    }
    let diagnostics = m.ext.get::<adv_abi::ApiDiagnostics>();
    assert!(
        diagnostics
            .warnings
            .keys()
            .any(|(_, reason)| reason.contains("E_INVALIDARG"))
    );
}

mod blt;

// spec: WINE-GFX-11 DEV-FRAME-8
#[test]
fn exclusive_mode_completes_pending_frame_before_placing_window() {
    let (mut m, device) = setup(false, false, Registry::default());
    assert!(matches!(
        front::call(&mut env(&mut m), api::COOPERATIVE, &[device, 7, 0x11]),
        Outcome::Return(0)
    ));
    let (producer, _consumer) = surface::frame_mailbox();
    let store = m.ext.get_mut::<SurfaceStore>();
    store.set_frame_mailbox(producer, adv_sync::WakeEvent::new().unwrap());
    let mut mem = memory(&mut m.cpu);
    let source = store
        .create(4, 2, false, PixelFormat::Bgra32, &mut mem)
        .unwrap();
    store
        .present_from(0, source, &mem, store[source].rect())
        .unwrap();
    assert_eq!(store.stats.presentations, 0);
    let state = m.ext.get_mut::<front::State>();
    state.provider.completed = |env, serial| {
        env.sys.frame = serial as u32;
        None
    };
    state.set_window_rect_provider(|env, hwnd, rect, _| {
        assert_eq!((hwnd, rect), (7, [0, 0, 32, 24]));
        assert_eq!(env.sys.frame, 1);
        Outcome::Return(0)
    });
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::DISPLAY_MODE,
            &[device, 32, 24, 16, 60, 0]
        ),
        Outcome::Return(0)
    ));
    assert_eq!(m.ext.get::<SurfaceStore>().stats.presentations, 1);
    assert_eq!(m.sys.frame, 1);
}

#[test]
// spec: WINE-GFX-11 GFX-DDRAW-6 GFX-DDRAW-16
fn exclusive_mode_submits_non_shared_and_preserves_flip_chain_geometry() {
    use std::cell::RefCell;

    #[derive(Default)]
    struct Events {
        submitted: RefCell<Vec<(u32, u32, bool)>>,
        released: RefCell<Vec<u32>>,
    }

    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, false).unwrap(),
        Registry::default(),
        Clock::virtual_time(),
    )
    .unwrap();
    m.cpu.map(CODE, 4096, Prot::RX).unwrap();
    m.cpu.map(DATA, 4096, Prot::RW).unwrap();
    m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
    #[cfg(feature = "gpu")]
    m.ext.insert(SurfaceCapture::new().unwrap());
    m.ext
        .insert(SurfaceStore::new(800, 600, 0x500000, 65536, Snapshot::default()).unwrap());
    m.ext.insert(Events::default());
    front::install(
        &mut m,
        front::Provider {
            dc: crate::interop::MemoryDc {
                create: |_, _, _| unreachable!(),
                flush: |_, _, _, _| unreachable!(),
                release: |_, _, _| unreachable!(),
                discard: |_, _| unreachable!(),
            },
            memory,
            window: |_, _, hwnd| {
                (hwnd == 7).then_some(front::WindowGeometry {
                    hwnd: 7,
                    width: 64,
                    height: 48,
                    origin: (0, 0),
                })
            },
            submitted: |ext, hwnd, surface, shared| {
                ext.get::<Events>()
                    .submitted
                    .borrow_mut()
                    .push((hwnd, surface, shared));
            },
            completed: |_, _| None,
            released: |ext, surface| {
                ext.get::<Events>().released.borrow_mut().push(surface);
            },
            vsync: |_| None,
        },
    )
    .unwrap();
    m.cpu.write(DATA + 128, &IID_DDRAW7).unwrap();
    assert!(matches!(
        front::call(&mut env(&mut m), api::DD_CREATE, &[0, DATA, DATA + 128, 0]),
        Outcome::Return(0)
    ));
    let device = m.cpu.read_u32(DATA).unwrap();

    // Enter exclusive fullscreen mode and set a 16-bit 32×24 mode smaller than the 64×48 window.
    assert!(matches!(
        front::call(&mut env(&mut m), api::COOPERATIVE, &[device, 7, 0x11]),
        Outcome::Return(0)
    ));
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::DISPLAY_MODE,
            &[device, 32, 24, 16, 60, 0]
        ),
        Outcome::Return(0)
    ));
    assert!(m.ext.get::<SurfaceStore>().exclusive_display_mode());

    // A GDI window size sync before CreateSurface must not overwrite the exclusive mode.
    m.ext
        .get_mut::<SurfaceStore>()
        .sync_window_size(64, 48)
        .unwrap();
    assert_eq!(
        (
            m.ext.get::<SurfaceStore>().width,
            m.ext.get::<SurfaceStore>().height
        ),
        (32, 24)
    );

    // Create a primary + 1 backbuffer flip chain at 32×24×16.
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&(0x1u32 | 0x20).to_le_bytes()); // DDSD_CAPS | DDSD_BACKBUFFERCOUNT
    desc[20..24].copy_from_slice(&1u32.to_le_bytes());
    desc[104..108].copy_from_slice(&(0x200u32 | 0x10 | 0x8).to_le_bytes()); // PRIMARY | FLIP | COMPLEX
    m.cpu.write(DATA + 256, &desc).unwrap();
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::CREATE_SURFACE,
            &[device, DATA + 256, DATA + 4, 0]
        ),
        Outcome::Return(0)
    ));
    let primary = m.cpu.read_u32(DATA + 4).unwrap();
    let primary_sid = m.ext.get::<SurfaceStore>().primary_id().unwrap();

    // A color-fill Blt on the exclusive primary submits non-shared ownership.
    let mut fx = [0u8; 100];
    fx[..4].copy_from_slice(&100u32.to_le_bytes());
    fx[80..84].copy_from_slice(&0xf800u32.to_le_bytes());
    m.cpu.write(DATA + 512, &fx).unwrap();
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::BLT,
            &[primary, 0, 0, 0, 0x0100_0400, DATA + 512]
        ),
        Outcome::Return(0)
    ));
    assert_eq!(
        *m.ext.get::<Events>().submitted.borrow(),
        vec![(7, primary_sid, false)]
    );

    // A GDI window size sync after CreateSurface leaves primary and flip chain intact.
    m.ext
        .get_mut::<SurfaceStore>()
        .sync_window_size(64, 48)
        .unwrap();
    assert!(matches!(
        front::call(&mut env(&mut m), api::FLIP, &[primary, 0, 1]),
        Outcome::Return(0)
    ));
    {
        let store = m.ext.get::<SurfaceStore>();
        assert_eq!(
            (store[primary_sid].width, store[primary_sid].height),
            (32, 24)
        );
        assert_eq!(store[primary_sid].pitch, 64);
    }

    // Leaving exclusive mode clears the lock and releases non-shared front ownership.
    assert!(matches!(
        front::call(&mut env(&mut m), api::COOPERATIVE, &[device, 7, 8]),
        Outcome::Return(0)
    ));
    assert!(!m.ext.get::<SurfaceStore>().exclusive_display_mode());
    assert_eq!(*m.ext.get::<Events>().released.borrow(), vec![primary_sid]);

    // Windowed DirectDraw submissions continue to share content with GDI (WINE-GFX-11).
    m.ext.get::<Events>().submitted.borrow_mut().clear();
    assert!(matches!(
        front::call(
            &mut env(&mut m),
            api::BLT,
            &[primary, 0, 0, 0, 0x0100_0400, DATA + 512]
        ),
        Outcome::Return(0)
    ));
    assert_eq!(
        *m.ext.get::<Events>().submitted.borrow(),
        vec![(7, primary_sid, true)]
    );
}

#[test]
// spec: GFX-DDRAW-17
fn surface_private_data_bytes_volatile_and_validation() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    let (mut m, dd) = setup(false, false, registry);
    let done = m.resolve_import("test", "done").unwrap();
    let call_host =
        |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
    let run_guest = |m: &mut Machine<JitCpu>, build: &dyn Fn(&mut Asm)| {
        let mut code = Asm::new(CODE);
        build(&mut code);
        code.call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw private data", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
    };
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 0x100, &desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::CREATE_SURFACE, &[dd, DATA + 0x100, DATA, 0]),
        0
    );
    let a = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x100, DATA + 4, 0]
        ),
        0
    );
    let b = m.cpu.read_u32(DATA + 4).unwrap();
    // Query IDirectDrawSurface4 on surface `a` to verify shared storage across faces.
    m.cpu
        .write(DATA + 0x180, &crate::ddraw::IID_SURFACE4)
        .unwrap();
    assert_eq!(
        call_host(&mut m, api::QUERY, &[a, DATA + 0x180, DATA + 8]),
        0
    );
    let a4 = m.cpu.read_u32(DATA + 8).unwrap();
    assert_ne!(a4, a);

    let vtable = m.cpu.read_u32(a).unwrap();
    let set_private = m.cpu.read_u32(vtable + 40 * 4).unwrap();
    let get_private = m.cpu.read_u32(vtable + 41 * 4).unwrap();
    let free_private = m.cpu.read_u32(vtable + 42 * 4).unwrap();
    let call_vtable = |m: &mut Machine<JitCpu>, entry: u32, args: &[u32]| {
        run_guest(m, &|c| {
            for &arg in args.iter().rev() {
                c.push_imm(arg);
            }
            c.call(entry).mov_mem_eax(DATA + 0x40);
        });
        m.cpu.read_u32(DATA + 0x40).unwrap()
    };

    let guid1 = DATA + 0x200;
    let guid2 = DATA + 0x210;
    let src = DATA + 0x220;
    let out = DATA + 0x230;
    let size = DATA + 0x240;
    m.cpu.write(guid1, &[7u8; 16]).unwrap();
    m.cpu.write(guid2, &[8u8; 16]).unwrap();
    m.cpu.write(src, &[1u8, 2, 3, 4]).unwrap();
    m.cpu.write(out, &[9u8; 8]).unwrap();

    // Validation: unknown flags, null data, null guid, null size.
    assert_eq!(
        call_vtable(&mut m, set_private, &[a, guid1, src, 4, 4]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, set_private, &[a, guid1, 0, 0, 0]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, set_private, &[a, 0, src, 4, 0]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid1, out, 0]),
        INVALID
    );
    assert_eq!(call_vtable(&mut m, free_private, &[a, 0]), INVALID);

    // Store bytes, mutate caller buffer, then query size via NULL buffer and short buffer.
    assert_eq!(call_vtable(&mut m, set_private, &[a, guid1, src, 4, 0]), 0);
    m.cpu.write_u32(src, 0).unwrap();
    m.cpu.write_u32(size, 0).unwrap();
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid1, 0, size]),
        MORE_DATA
    );
    assert_eq!(m.cpu.read_u32(size).unwrap(), 4);
    // NULL buffer with size >= needed is invalid for non-empty payloads.
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid1, 0, size]),
        INVALID
    );
    m.cpu.write_u32(size, 2).unwrap();
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid1, out, size]),
        MORE_DATA
    );
    assert_eq!(m.cpu.read_u32(size).unwrap(), 4);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0x0909_0909);

    // Read via IDirectDrawSurface4 with oversized buffer, verify isolation on surface `b`.
    m.cpu.write_u32(size, 8).unwrap();
    assert_eq!(call_vtable(&mut m, get_private, &[a4, guid1, out, size]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0x0403_0201);
    assert_eq!(m.cpu.read_u32(size).unwrap(), 4);
    assert_eq!(
        call_vtable(&mut m, get_private, &[b, guid1, out, size]),
        NOT_FOUND
    );

    // Overwrite with shorter bytes, then free twice.
    m.cpu.write(src, &[0x5au8]).unwrap();
    assert_eq!(call_vtable(&mut m, set_private, &[a4, guid1, src, 1, 0]), 0);
    m.cpu.write_u32(size, 8).unwrap();
    assert_eq!(call_vtable(&mut m, get_private, &[a, guid1, out, size]), 0);
    assert_eq!(m.cpu.read_u32(size).unwrap(), 1);
    assert_eq!(m.cpu.read_u32(out).unwrap() & 0xff, 0x5a);
    assert_eq!(call_vtable(&mut m, free_private, &[a, guid1]), 0);
    assert_eq!(call_vtable(&mut m, free_private, &[a, guid1]), NOT_FOUND);

    // Volatile entry survives readonly lock/unlock, expires on surface mutation, non-volatile stays.
    m.cpu.write(src, &[0x11u8, 0x22, 0x33, 0x44]).unwrap();
    assert_eq!(call_vtable(&mut m, set_private, &[a, guid1, src, 4, 0]), 0);
    assert_eq!(call_vtable(&mut m, set_private, &[a, guid2, src, 4, 2]), 0);
    assert_eq!(
        call_host(&mut m, api::LOCK, &[a, 0, DATA + 0x100, 0x10, 0]),
        0
    );
    assert_eq!(call_host(&mut m, api::UNLOCK, &[a, 0]), 0);
    m.cpu.write_u32(size, 4).unwrap();
    assert_eq!(call_vtable(&mut m, get_private, &[a, guid2, out, size]), 0);
    assert_eq!(call_host(&mut m, api::CHANGE_UNIQUENESS, &[a]), 0);
    m.cpu.write_u32(size, 4).unwrap();
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid2, out, size]),
        EXPIRED
    );
    assert_eq!(
        call_vtable(&mut m, get_private, &[a, guid2, out, size]),
        EXPIRED
    );
    assert_eq!(call_vtable(&mut m, get_private, &[a, guid1, out, size]), 0);
    assert_eq!(call_vtable(&mut m, free_private, &[a, guid2]), 0);
    assert_eq!(call_vtable(&mut m, free_private, &[a, guid2]), NOT_FOUND);
}

#[test]
// spec: GFX-DDRAW-17
fn surface_private_data_iunknown_transfers_refs_and_releases_on_destroy() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    registry.add("test", "add_ref", Conv::Stdcall { argc: 1 }, |env| {
        let this = env.arg(0);
        let next = env.cpu.read_u32(this + 4).unwrap() + 1;
        env.cpu.write_u32(this + 4, next).unwrap();
        Outcome::Return(next)
    });
    registry.add("test", "release", Conv::Stdcall { argc: 1 }, |env| {
        let this = env.arg(0);
        let next = env.cpu.read_u32(this + 4).unwrap() - 1;
        env.cpu.write_u32(this + 4, next).unwrap();
        Outcome::Return(next)
    });
    let (mut m, dd) = setup(false, false, registry);
    let done = m.resolve_import("test", "done").unwrap();
    let add_ref = m.resolve_import("test", "add_ref").unwrap();
    let rel_unk = m.resolve_import("test", "release").unwrap();
    let call_host =
        |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
    let run_guest = |m: &mut Machine<JitCpu>, build: &dyn Fn(&mut Asm)| {
        let mut code = Asm::new(CODE);
        build(&mut code);
        code.call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw private unknown", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
    };
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 0x100, &desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::CREATE_SURFACE, &[dd, DATA + 0x100, DATA, 0]),
        0
    );
    let surface = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x100, DATA + 4, 0]
        ),
        0
    );
    let peer = m.cpu.read_u32(DATA + 4).unwrap();

    let vtable = m.cpu.read_u32(surface).unwrap();
    let release_surface = m.cpu.read_u32(vtable + 2 * 4).unwrap();
    let set_private = m.cpu.read_u32(vtable + 40 * 4).unwrap();
    let get_private = m.cpu.read_u32(vtable + 41 * 4).unwrap();
    let free_private = m.cpu.read_u32(vtable + 42 * 4).unwrap();
    let call_vtable = |m: &mut Machine<JitCpu>, entry: u32, args: &[u32]| {
        run_guest(m, &|c| {
            for &arg in args.iter().rev() {
                c.push_imm(arg);
            }
            c.call(entry).mov_mem_eax(DATA + 0x40);
        });
        m.cpu.read_u32(DATA + 0x40).unwrap()
    };

    let guid1 = DATA + 0x200;
    let guid2 = DATA + 0x210;
    let unk_vtable = DATA + 0x220;
    let unknown = DATA + 0x230;
    let out = DATA + 0x240;
    let size = DATA + 0x244;
    m.cpu.write(guid1, &[3u8; 16]).unwrap();
    m.cpu.write(guid2, &[4u8; 16]).unwrap();
    m.cpu.write_u32(unk_vtable, 0).unwrap();
    m.cpu.write_u32(unk_vtable + 4, add_ref).unwrap();
    m.cpu.write_u32(unk_vtable + 8, rel_unk).unwrap();
    m.cpu.write_u32(unknown, unk_vtable).unwrap();
    m.cpu.write_u32(unknown + 4, 1).unwrap();

    // DDSPD_IUNKNOWNPOINTER requires size == 4 and non-null interface.
    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid1, unknown, 8, 1]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid1, 0, 4, 1]),
        INVALID
    );
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 1);

    // Store adds a reference; insufficient GetPrivateData does not add one.
    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid1, unknown, 4, 1]),
        0
    );
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 2);
    m.cpu.write_u32(size, 0).unwrap();
    assert_eq!(
        call_vtable(&mut m, get_private, &[surface, guid1, out, size]),
        MORE_DATA
    );
    assert_eq!(m.cpu.read_u32(size).unwrap(), 4);
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 2);

    // Successful GetPrivateData writes pointer and AddRefs; self-replace keeps refcount steady.
    assert_eq!(
        call_vtable(&mut m, get_private, &[surface, guid1, out, size]),
        0
    );
    assert_eq!(m.cpu.read_u32(out).unwrap(), unknown);
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 3);
    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid1, unknown, 4, 1]),
        0
    );
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 3);
    assert_eq!(call_vtable(&mut m, free_private, &[surface, guid1]), 0);
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 2);

    // Store volatile IUnknown and a peer DirectDraw surface, then destroy owning surface.
    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid1, unknown, 4, 3]),
        0
    );
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 3);
    assert_eq!(call_host(&mut m, api::CHANGE_UNIQUENESS, &[surface]), 0);
    m.cpu.write_u32(size, 4).unwrap();
    assert_eq!(
        call_vtable(&mut m, get_private, &[surface, guid1, out, size]),
        EXPIRED
    );
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 3);

    assert_eq!(
        call_vtable(&mut m, set_private, &[surface, guid2, peer, 4, 1]),
        0
    );
    assert_eq!(call_vtable(&mut m, release_surface, &[peer]), 1);
    assert!(
        m.ext
            .get::<front::State>()
            .draw
            .surface_id(&m.sys.objects, peer)
            .is_some()
    );

    assert_eq!(call_vtable(&mut m, release_surface, &[surface]), 0);
    assert_eq!(m.cpu.read_u32(unknown + 4).unwrap(), 2);
    assert!(
        m.ext
            .get::<front::State>()
            .draw
            .surface_id(&m.sys.objects, peer)
            .is_none()
    );
    assert!(m.ext.get::<front::State>().draw.private_releases.is_empty());
}

#[test]
// spec: GFX-DDRAW-18
fn managed_texture_priority_and_lod_validate_and_clamp() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    let (mut m, dd) = setup(false, false, registry);
    let done = m.resolve_import("test", "done").unwrap();
    let call_host =
        |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
    let call_vtable = |m: &mut Machine<JitCpu>, entry: u32, args: &[u32]| {
        let mut code = Asm::new(CODE);
        for &arg in args.iter().rev() {
            code.push_imm(arg);
        }
        code.call(entry).mov_mem_eax(DATA + 0x40).call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw managed texture", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
        m.cpu.read_u32(DATA + 0x40).unwrap()
    };

    // Unmanaged offscreen surface.
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 0x100, &desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::CREATE_SURFACE, &[dd, DATA + 0x100, DATA, 0]),
        0
    );
    let plain = m.cpu.read_u32(DATA).unwrap();

    // Managed 3-level mipmap texture (DDSCAPS2_TEXTUREMANAGE = 0x10).
    let mut mip_desc = [0u8; 124];
    mip_desc[..4].copy_from_slice(&124u32.to_le_bytes());
    mip_desc[4..8].copy_from_slice(&(0x1u32 | 0x2 | 0x4 | 0x20000).to_le_bytes());
    mip_desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    mip_desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    mip_desc[24..28].copy_from_slice(&3u32.to_le_bytes());
    mip_desc[104..108].copy_from_slice(&(0x1000u32 | 0x40_0000 | 0x8).to_le_bytes());
    mip_desc[108..112].copy_from_slice(&0x10u32.to_le_bytes());
    m.cpu.write(DATA + 0x180, &mip_desc).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x180, DATA + 4, 0]
        ),
        0
    );
    let managed_mip = m.cpu.read_u32(DATA + 4).unwrap();
    // Fetch mipmap sublevel via GetAttachedSurface.
    m.cpu.write_u32(DATA + 0x200, 0x1000 | 0x40_0000).unwrap();
    m.cpu.write_u32(DATA + 0x204, 0).unwrap();
    m.cpu.write_u32(DATA + 0x208, 0).unwrap();
    m.cpu.write_u32(DATA + 0x20c, 0).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::GET_ATTACHED,
            &[managed_mip, DATA + 0x200, DATA + 8]
        ),
        0
    );
    let sublevel = m.cpu.read_u32(DATA + 8).unwrap();

    // Non-mipmapped D3D managed texture (DDSCAPS2_D3DTEXTUREMANAGE = 0x20000).
    let mut single_desc = [0u8; 124];
    single_desc[..4].copy_from_slice(&124u32.to_le_bytes());
    single_desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    single_desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    single_desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    single_desc[104..108].copy_from_slice(&0x1000u32.to_le_bytes());
    single_desc[108..112].copy_from_slice(&0x2_0000u32.to_le_bytes());
    m.cpu.write(DATA + 0x280, &single_desc).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x280, DATA + 12, 0]
        ),
        0
    );
    let managed_single = m.cpu.read_u32(DATA + 12).unwrap();

    let vtable = m.cpu.read_u32(plain).unwrap();
    let set_priority = m.cpu.read_u32(vtable + 45 * 4).unwrap();
    let get_priority = m.cpu.read_u32(vtable + 46 * 4).unwrap();
    let set_lod = m.cpu.read_u32(vtable + 47 * 4).unwrap();
    let get_lod = m.cpu.read_u32(vtable + 48 * 4).unwrap();
    let out = DATA + 0x300;

    // Non-managed surfaces and mipmap sublevels reject with DDERR_INVALIDOBJECT.
    for target in [plain, sublevel] {
        assert_eq!(
            call_vtable(&mut m, set_priority, &[target, 5]),
            INVALID_OBJECT
        );
        assert_eq!(
            call_vtable(&mut m, get_priority, &[target, out]),
            INVALID_OBJECT
        );
        assert_eq!(call_vtable(&mut m, set_lod, &[target, 1]), INVALID_OBJECT);
        assert_eq!(call_vtable(&mut m, get_lod, &[target, out]), INVALID_OBJECT);
    }
    assert_eq!(
        call_vtable(&mut m, get_priority, &[managed_mip, 0]),
        INVALID
    );
    assert_eq!(call_vtable(&mut m, get_lod, &[managed_mip, 0]), INVALID);

    // Managed root texture defaults to 0, stores priority and clamps LOD to levels - 1.
    assert_eq!(call_vtable(&mut m, get_priority, &[managed_mip, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0);
    assert_eq!(call_vtable(&mut m, set_priority, &[managed_mip, 42]), 0);
    assert_eq!(call_vtable(&mut m, get_priority, &[managed_mip, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 42);

    assert_eq!(call_vtable(&mut m, get_lod, &[managed_mip, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0);
    assert_eq!(call_vtable(&mut m, set_lod, &[managed_mip, 99]), 0);
    assert_eq!(call_vtable(&mut m, get_lod, &[managed_mip, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 2);
    assert_eq!(call_vtable(&mut m, set_lod, &[managed_mip, 1]), 0);
    assert_eq!(call_vtable(&mut m, get_lod, &[managed_mip, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 1);

    // Single-level managed texture clamps any LOD to 0.
    assert_eq!(call_vtable(&mut m, set_lod, &[managed_single, 4]), 0);
    assert_eq!(call_vtable(&mut m, get_lod, &[managed_single, out]), 0);
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0);
}

#[test]
// spec: GFX-DDRAW-18
fn duplicate_surface_shares_memory_and_lifetime_and_rejects_disallowed_types() {
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    let (mut m, dd) = setup(false, false, registry);
    let done = m.resolve_import("test", "done").unwrap();
    let call_host =
        |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
    let call_vtable = |m: &mut Machine<JitCpu>, entry: u32, args: &[u32]| {
        let mut code = Asm::new(CODE);
        for &arg in args.iter().rev() {
            code.push_imm(arg);
        }
        code.call(entry).mov_mem_eax(DATA + 0x40).call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw duplicate", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
        m.cpu.read_u32(DATA + 0x40).unwrap()
    };

    let dd_vtable = m.cpu.read_u32(dd).unwrap();
    let duplicate_entry = m.cpu.read_u32(dd_vtable + 7 * 4).unwrap();

    // Primary and 3D render-target surfaces cannot be duplicated.
    let mut primary_desc = [0u8; 124];
    primary_desc[..4].copy_from_slice(&124u32.to_le_bytes());
    primary_desc[4..8].copy_from_slice(&1u32.to_le_bytes());
    primary_desc[104..108].copy_from_slice(&0x200u32.to_le_bytes());
    m.cpu.write(DATA + 0x100, &primary_desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::CREATE_SURFACE, &[dd, DATA + 0x100, DATA, 0]),
        0
    );
    let primary = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call_vtable(&mut m, duplicate_entry, &[dd, primary, DATA + 0x80]),
        CANT_DUPLICATE
    );
    assert_eq!(m.cpu.read_u32(DATA + 0x80).unwrap(), 0);

    let mut rt_desc = [0u8; 124];
    rt_desc[..4].copy_from_slice(&124u32.to_le_bytes());
    rt_desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    rt_desc[8..12].copy_from_slice(&8u32.to_le_bytes());
    rt_desc[12..16].copy_from_slice(&8u32.to_le_bytes());
    rt_desc[104..108].copy_from_slice(&(0x40u32 | 0x2000).to_le_bytes());
    m.cpu.write(DATA + 0x180, &rt_desc).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x180, DATA + 4, 0]
        ),
        0
    );
    let rt = m.cpu.read_u32(DATA + 4).unwrap();
    assert_eq!(
        call_vtable(&mut m, duplicate_entry, &[dd, rt, DATA + 0x80]),
        CANT_DUPLICATE
    );

    // Offscreen plain surface duplicates cleanly, sharing pixel memory and surviving original Release.
    let mut desc = [0u8; 124];
    desc[..4].copy_from_slice(&124u32.to_le_bytes());
    desc[4..8].copy_from_slice(&7u32.to_le_bytes());
    desc[8..12].copy_from_slice(&4u32.to_le_bytes());
    desc[12..16].copy_from_slice(&4u32.to_le_bytes());
    desc[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 0x200, &desc).unwrap();
    assert_eq!(
        call_host(
            &mut m,
            api::CREATE_SURFACE,
            &[dd, DATA + 0x200, DATA + 8, 0]
        ),
        0
    );
    let src = m.cpu.read_u32(DATA + 8).unwrap();
    let sid = m
        .ext
        .get::<front::State>()
        .draw
        .surface_id(&m.sys.objects, src)
        .unwrap();

    assert_eq!(
        call_vtable(&mut m, duplicate_entry, &[dd, src, DATA + 12]),
        0
    );
    let dup = m.cpu.read_u32(DATA + 12).unwrap();
    assert_ne!(dup, 0);
    assert_ne!(dup, src);

    // Write pixel via `src`, observe via `dup`.
    m.cpu.write(DATA + 0x280, &desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::LOCK, &[src, 0, DATA + 0x280, 0, 0]),
        0
    );
    let src_pixels = m.cpu.read_u32(DATA + 0x280 + 36).unwrap();
    m.cpu.write_u32(src_pixels, 0x00ab_cdef).unwrap();
    assert_eq!(call_host(&mut m, api::UNLOCK, &[src, 0]), 0);

    // Release original; duplicate still owns the backing surface and sees the same pixels.
    assert_eq!(call_host(&mut m, api::RELEASE, &[src]), 0);
    assert!(m.ext.get::<SurfaceStore>().get(sid).is_some());
    m.cpu.write(DATA + 0x280, &desc).unwrap();
    assert_eq!(
        call_host(&mut m, api::LOCK, &[dup, 0, DATA + 0x280, 0x10, 0]),
        0
    );
    let dup_pixels = m.cpu.read_u32(DATA + 0x280 + 36).unwrap();
    assert_eq!(dup_pixels, src_pixels);
    assert_eq!(m.cpu.read_u32(dup_pixels).unwrap(), 0x00ab_cdef);
    assert_eq!(call_host(&mut m, api::UNLOCK, &[dup, 0]), 0);

    // Releasing the last duplicate deletes the underlying surface.
    assert_eq!(call_host(&mut m, api::RELEASE, &[dup]), 0);
    assert!(m.ext.get::<SurfaceStore>().get(sid).is_none());
}

#[test]
// spec: GFX-DDRAW-18
fn enum_surfaces_filters_existing_cancels_and_creates_candidates() {
    #[derive(Default)]
    struct Seen {
        items: std::cell::RefCell<Vec<(u32, u32, u32, u32)>>,
        stop_after: std::cell::Cell<usize>,
    }
    let mut registry = Registry::default();
    registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
        Outcome::ExitThread(0)
    });
    registry.add("test", "enum_cb", Conv::Stdcall { argc: 3 }, |env| {
        let surface = env.arg(0);
        let desc = env.arg(1);
        let ctx = env.arg(2);
        let width = env.cpu.read_u32(desc + 12).unwrap();
        let height = env.cpu.read_u32(desc + 8).unwrap();
        let seen = env.ext.get::<Seen>();
        seen.items.borrow_mut().push((surface, width, height, ctx));
        let count = seen.items.borrow().len();
        let keep = seen.stop_after.get() == 0 || count < seen.stop_after.get();
        // Callback owns the surface reference; release it immediately.
        let vtable = env.cpu.read_u32(surface).unwrap();
        let release = env.cpu.read_u32(vtable + 2 * 4).unwrap();
        Outcome::call(release, [surface], move |_, _| {
            Outcome::Return(u32::from(keep))
        })
    });
    let (mut m, dd) = setup(false, false, registry);
    m.ext.insert(Seen::default());
    let done = m.resolve_import("test", "done").unwrap();
    let cb = m.resolve_import("test", "enum_cb").unwrap();
    let call_host =
        |m: &mut Machine<JitCpu>, id, args: &[u32]| match front::call(&mut env(m), id, args) {
            Outcome::Return(hr) => hr,
            _ => panic!("synchronous authored call"),
        };
    let call_vtable = |m: &mut Machine<JitCpu>, entry: u32, args: &[u32]| {
        let mut code = Asm::new(CODE);
        for &arg in args.iter().rev() {
            code.push_imm(arg);
        }
        code.call(entry).mov_mem_eax(DATA + 0x40).call(done).hlt();
        m.cpu.write(CODE, &code.bytes).unwrap();
        m.spawn("ddraw enum surfaces", CODE, &[], 65536).unwrap();
        assert!(matches!(m.run(), RunResult::Exited(_)));
        m.cpu.read_u32(DATA + 0x40).unwrap()
    };

    let dd_vtable = m.cpu.read_u32(dd).unwrap();
    let enum_surfaces = m.cpu.read_u32(dd_vtable + 9 * 4).unwrap();

    // Create two distinct offscreen surfaces (8x6 and 16x12).
    let make = |m: &mut Machine<JitCpu>, w: u32, h: u32, slot: u32| {
        let mut d = [0u8; 124];
        d[..4].copy_from_slice(&124u32.to_le_bytes());
        d[4..8].copy_from_slice(&7u32.to_le_bytes());
        d[8..12].copy_from_slice(&h.to_le_bytes());
        d[12..16].copy_from_slice(&w.to_le_bytes());
        d[104..108].copy_from_slice(&0x40u32.to_le_bytes());
        m.cpu.write(DATA + 0x100, &d).unwrap();
        assert_eq!(
            call_host(m, api::CREATE_SURFACE, &[dd, DATA + 0x100, slot, 0]),
            0
        );
        m.cpu.read_u32(slot).unwrap()
    };
    let s1 = make(&mut m, 8, 6, DATA);
    let s2 = make(&mut m, 16, 12, DATA + 4);

    // Invalid flag combinations and descriptors return DDERR_INVALIDPARAMS.
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x10, 0, 0, cb]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x08 | 0x01, 0, 0, cb]),
        INVALID
    );
    assert_eq!(
        call_vtable(
            &mut m,
            enum_surfaces,
            &[dd, 0x10 | 0x01, DATA + 0x100, 0, cb]
        ),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x10 | 0x02, 0, 0, cb]),
        INVALID
    );
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x10 | 0x01, 0, 0, 0]),
        INVALID
    );

    // DOESEXIST | ALL enumerates both live surfaces and preserves caller references.
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x10 | 0x01, 0, 0x77, cb]),
        0
    );
    assert_eq!(
        *m.ext.get::<Seen>().items.borrow(),
        vec![(s1, 8, 6, 0x77), (s2, 16, 12, 0x77)]
    );

    // Returning DDENUMRET_CANCEL (0) stops after the first callback.
    m.ext.get::<Seen>().items.borrow_mut().clear();
    m.ext.get::<Seen>().stop_after.set(1);
    assert_eq!(
        call_vtable(&mut m, enum_surfaces, &[dd, 0x10 | 0x01, 0, 0x88, cb]),
        0
    );
    assert_eq!(m.ext.get::<Seen>().items.borrow().len(), 1);
    m.ext.get::<Seen>().stop_after.set(0);

    // DOESEXIST | MATCH and DOESEXIST | NOMATCH filter by descriptor fields.
    let mut filter = [0u8; 124];
    filter[..4].copy_from_slice(&124u32.to_le_bytes());
    filter[4..8].copy_from_slice(&4u32.to_le_bytes()); // DDSD_WIDTH
    filter[12..16].copy_from_slice(&16u32.to_le_bytes());
    m.cpu.write(DATA + 0x180, &filter).unwrap();
    m.ext.get::<Seen>().items.borrow_mut().clear();
    assert_eq!(
        call_vtable(
            &mut m,
            enum_surfaces,
            &[dd, 0x10 | 0x02, DATA + 0x180, 0x11, cb]
        ),
        0
    );
    assert_eq!(
        *m.ext.get::<Seen>().items.borrow(),
        vec![(s2, 16, 12, 0x11)]
    );

    m.ext.get::<Seen>().items.borrow_mut().clear();
    assert_eq!(
        call_vtable(
            &mut m,
            enum_surfaces,
            &[dd, 0x10 | 0x04, DATA + 0x180, 0x22, cb]
        ),
        0
    );
    assert_eq!(*m.ext.get::<Seen>().items.borrow(), vec![(s1, 8, 6, 0x22)]);

    // CANBECREATED | MATCH creates a candidate surface and hands it to the callback.
    let mut candidate = [0u8; 124];
    candidate[..4].copy_from_slice(&124u32.to_le_bytes());
    candidate[4..8].copy_from_slice(&7u32.to_le_bytes());
    candidate[8..12].copy_from_slice(&10u32.to_le_bytes());
    candidate[12..16].copy_from_slice(&12u32.to_le_bytes());
    candidate[104..108].copy_from_slice(&0x40u32.to_le_bytes());
    m.cpu.write(DATA + 0x200, &candidate).unwrap();
    m.ext.get::<Seen>().items.borrow_mut().clear();
    assert_eq!(
        call_vtable(
            &mut m,
            enum_surfaces,
            &[dd, 0x08 | 0x02, DATA + 0x200, 0x33, cb]
        ),
        0
    );
    let created = m.ext.get::<Seen>().items.borrow().clone();
    assert_eq!(created.len(), 1);
    assert_eq!((created[0].1, created[0].2, created[0].3), (12, 10, 0x33));
    // Callback released the created candidate, so it is no longer live.
    assert!(
        m.ext
            .get::<front::State>()
            .draw
            .surface_id(&m.sys.objects, created[0].0)
            .is_none()
    );

    // CANBECREATED with impossible caps skips the callback and still returns DD_OK.
    candidate[104..108].copy_from_slice(&0x80u32.to_le_bytes()); // DDSCAPS_OVERLAY
    m.cpu.write(DATA + 0x200, &candidate).unwrap();
    m.ext.get::<Seen>().items.borrow_mut().clear();
    assert_eq!(
        call_vtable(
            &mut m,
            enum_surfaces,
            &[dd, 0x08 | 0x02, DATA + 0x200, 0x44, cb]
        ),
        0
    );
    assert!(m.ext.get::<Seen>().items.borrow().is_empty());
}
