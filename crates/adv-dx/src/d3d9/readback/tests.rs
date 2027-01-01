//! Guest-only lock publication and shared COM rollback, with no host GPU.
use super::*;
use adv_cpu::{JitCpu, backend::Guest};
use adv_machine::{ObjectLimits, Objects};

// spec: GFX-COPY-4
#[test]
fn planar_upload_reads_chroma_across_a_win64_chunk_boundary() {
    use adv_cpu::amd64::SparseMemory;
    let boundary = 0x1_0010_0000;
    let mut memory = SparseMemory::new(2);
    memory
        .map_zeroed(boundary - 4096, 8192, Prot::RW.into())
        .unwrap();
    let address = boundary - 8;
    let nv12 = u32::from_le_bytes(*b"NV12");
    let planes = [81, 81, 41, 41, 81, 81, 41, 41, 90, 240, 240, 110];
    memory.write(address, &planes).unwrap();
    assert!(memory.shared_bytes(address, planes.len()).is_none());
    assert_eq!(
        planar_pixels(&memory, &mut Vec::new(), address, nv12, 4, 2).unwrap(),
        crate::dshow::yuv420_to_bgra(nv12, 4, 2, &planes).unwrap()
    );
}

fn fixture(env: &mut Env<'_>) -> (u32, Id, u32, Id) {
    let (device, owner, pointer, id) = super::super::tests::setup(env);
    if let Some(Payload::Device(d)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, owner)
    {
        d.chain.parameters.Flags = 1;
        d.chain.back_buffer = Some(id);
    }
    if let Some(Payload::Resource(r)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        r.desc.Pool = 0;
        r.desc.Usage = 1;
        r.desc.Format = 21;
        r.desc.Width = 8;
        r.desc.Height = 6;
        r.back_buffer = Some(resources::BackBuffer::Implicit);
    }
    (device, owner, pointer, id)
}
fn env(machine: &mut Machine<JitCpu>) -> Env<'_> {
    Env {
        context: machine.sys.current,
        cpu: &mut machine.cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        thunk: 0,
    }
}
fn pending(rectangle: Rect, flags: u32) -> Lock {
    Lock {
        rectangle,
        flags,
        ready: false,
    }
}

// spec: GFX-REC-10
#[test]
fn blocked_readback_keeps_pixels_from_before_a_later_write() {
    for busy in [false, true] {
        let mut f = super::super::stretch::tests::Fixture::new();
        f.m.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let src = f.render_target(4, 3, 21);
        let source = {
            let surface =
                f.m.with_service_env(|e| resources::resource(e, src).unwrap().surface.unwrap());
            (f.m.ext.get::<State>().provider.target)(&f.m.ext, surface).unwrap()
        };
        let output = f.packet(0u32);
        let dst = if busy {
            f.okay(
                "IDirect3DDevice9::CreateOffscreenPlainSurface",
                &[f.device, 4, 3, 21, 2, output, 0],
            );
            f.m.cpu.read_u32(output).unwrap()
        } else {
            f.okay(
                "IDirect3DDevice9::CreateTexture",
                &[f.device, 4, 3, 1, 0, 21, 2, output, 0],
            );
            let texture = f.m.cpu.read_u32(output).unwrap();
            f.okay("IDirect3DTexture9::GetSurfaceLevel", &[texture, 0, output]);
            f.m.cpu.read_u32(output).unwrap()
        };
        let gpu = f.m.ext.get_mut::<State>().gpu.as_mut().unwrap();
        gpu.clear(&source, Some([1., 0., 0., 1.]), None).unwrap();
        let pause = busy.then(|| adv_device::gpu::test_support::pause_submissions(gpu).unwrap());
        let outcome = f.call(
            "IDirect3DDevice9::GetRenderTargetData",
            &[f.device, src, dst],
        );
        assert!(matches!(outcome, Outcome::Block { .. }));
        drop(pause);
        // Another guest context can submit a write before the first wait is serviced.
        let gpu = f.m.ext.get_mut::<State>().gpu.as_mut().unwrap();
        gpu.clear(&source, Some([0., 1., 0., 1.]), None).unwrap();
        gpu.flush().unwrap();
        assert_eq!(f.finish(outcome), 0);
        let locked = f.lock(dst, 0, 0x10);
        assert_eq!(
            f.m.cpu.read_u32(locked.pBits).unwrap(),
            0xffff0000,
            "busy={busy}"
        );
        f.okay("IDirect3DSurface9::UnlockRect", &[dst]);
    }
}

// spec: GFX-REC-10, GFX-COPY-3
#[test]
fn readback_uses_the_latest_full_upload_until_the_target_changes() {
    for (format, expected) in [(21, 0x12345678), (22, 0xff345678)] {
        let mut f = super::super::stretch::tests::Fixture::new();
        let device = f.device;
        let target = f.render_target(4, 3, format);
        let system = f.surface(4, 3, format, 2);
        let locked = f.lock(system, 0, 0);
        f.m.cpu.write_u32(locked.pBits, 0x12345678).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[system]);
        f.okay(
            "IDirect3DDevice9::UpdateSurface",
            &[device, system, 0, target, 0],
        );
        let locked = f.lock(system, 0, 0);
        f.m.cpu.write_u32(locked.pBits, 0).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[system]);

        let read = |f: &mut super::super::stretch::tests::Fixture| {
            f.okay(
                "IDirect3DDevice9::GetRenderTargetData",
                &[device, target, system],
            );
            let locked = f.lock(system, 0, 0x10);
            let pixel = f.m.cpu.read_u32(locked.pBits).unwrap();
            f.okay("IDirect3DSurface9::UnlockRect", &[system]);
            pixel
        };
        assert_eq!(read(&mut f), expected);
        assert_eq!(f.m.ext.get::<State>().frames.readback_bytes, 0);
        f.okay(
            "IDirect3DDevice9::ColorFill",
            &[device, target, 0, 0xffabcdef],
        );
        assert_eq!(read(&mut f), 0xffabcdef);
    }
}

// spec: GFX-REC-10, GFX-REC-4
#[test]
fn readback_transfers_only_damaged_rows_and_columns() {
    let mut f = super::super::stretch::tests::Fixture::new();
    let (width, height) = (32, 24);
    let source = f.render_target(width, height, 21);
    let device = f.device;
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateOffscreenPlainSurface",
        &[device, width, height, 21, 2, output, 0],
    );
    let destination = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetRenderTarget", &[device, 0, source]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[device, 0, 0, 1, 0xff0000ff, 0, 0],
    );

    let readback = |f: &mut super::super::stretch::tests::Fixture| {
        f.okay(
            "IDirect3DDevice9::GetRenderTargetData",
            &[device, source, destination],
        );
        f.lock(destination, 0, 0x10)
    };
    let baseline = readback(&mut f);
    assert_eq!(baseline.Pitch, (width * 4) as i32);
    assert_eq!(f.m.cpu.read_u32(baseline.pBits).unwrap(), 0xff0000ff);
    assert_eq!(
        f.m.ext.get::<State>().frames.readback_bytes,
        u64::from(width * height * 4)
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);

    for rect in [[8i32, 0, 16, 8], [16, 16, 24, 24]] {
        let rectangle = f.packet(rect);
        f.okay(
            "IDirect3DDevice9::ColorFill",
            &[device, source, rectangle, 0xff00ff00],
        );
    }
    let bytes = f.m.ext.get::<State>().frames.readback_bytes;
    let locked = readback(&mut f);
    let transferred = f.m.ext.get::<State>().frames.readback_bytes - bytes;
    assert_eq!(transferred, 2 * 8 * 8 * 4);
    for y in 0..height {
        for x in 0..width {
            let changed = (8..16).contains(&x) && y < 8 || (16..24).contains(&x) && y >= 16;
            let pixel =
                f.m.cpu
                    .read_u32(locked.pBits + (y * width + x) * 4)
                    .unwrap();
            assert_eq!(
                pixel,
                if changed { 0xff00ff00 } else { 0xff0000ff },
                "({x}, {y})"
            );
        }
    }
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);
    readback(&mut f);
    assert_eq!(
        f.m.ext.get::<State>().frames.readback_bytes,
        bytes + transferred
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);

    // Rebuilding on the same background must erase the old footprint,
    // include the new one, and leave the gap out of the transfer.
    for (x, color, expected) in [
        (0, 0xff0000ff, width * height),
        (24, 0xff0000ff, 2 * 8 * 8),
        (24, 0xffff0000, width * height),
    ] {
        let before = f.m.ext.get::<State>().frames.readback_bytes;
        f.okay("IDirect3DDevice9::Clear", &[device, 0, 0, 1, color, 0, 0]);
        let rect = f.packet([x, 8, x + 8, 16]);
        f.okay(
            "IDirect3DDevice9::ColorFill",
            &[device, source, rect, 0xff00ff00],
        );
        let locked = readback(&mut f);
        let row = locked.pBits + 8 * width * 4;
        for col in 0..width {
            let pixel = if (x..x + 8).contains(&col) {
                0xff00ff00
            } else {
                color
            };
            assert_eq!(f.m.cpu.read_u32(row + col * 4).unwrap(), pixel);
        }
        assert_eq!(
            f.m.ext.get::<State>().frames.readback_bytes - before,
            u64::from(expected * 4)
        );
        f.okay("IDirect3DSurface9::UnlockRect", &[destination]);
    }
    let bytes = f.m.ext.get::<State>().frames.readback_bytes;
    // Exposing writable CPU pixels invalidates the destination baseline.
    let locked = f.lock(destination, 0, 0);
    f.m.cpu.write_u32(locked.pBits, 0xff0000ff).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);
    let locked = readback(&mut f);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xffff0000);
    assert_eq!(
        f.m.ext.get::<State>().frames.readback_bytes,
        bytes + u64::from(width * height * 4)
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);
}

// spec: GFX-COPY-1, GFX-COPY-2
#[test]
fn standalone_render_target_locks_read_gpu_pixels_and_upload_writes() {
    let mut f = super::super::stretch::tests::Fixture::new();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    for format in [21, 22] {
        let output = f.packet(0u32);
        f.okay(
            "IDirect3DDevice9::CreateRenderTarget",
            &[f.device, 4, 3, format, 0, 0, 1, output, 0],
        );
        let target = f.m.cpu.read_u32(output).unwrap();
        f.okay(
            "IDirect3DDevice9::CreateTexture",
            &[f.device, 4, 3, 1, 1, format, 0, output, 0],
        );
        let texture = f.m.cpu.read_u32(output).unwrap();
        f.okay("IDirect3DTexture9::GetSurfaceLevel", &[texture, 0, output]);
        let source = f.m.cpu.read_u32(output).unwrap();
        f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, source]);
        f.okay(
            "IDirect3DDevice9::Clear",
            &[f.device, 0, 0, 1, 0xff123456, 1f32.to_bits(), 0],
        );
        f.okay(
            "IDirect3DDevice9::StretchRect",
            &[f.device, source, 0, target, 0, 0],
        );
        f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, f.back]);
        for (api, pointer) in [
            ("IDirect3DSurface9::Release", source),
            ("IDirect3DTexture9::Release", texture),
        ] {
            let outcome = f.call(api, &[pointer]);
            f.finish(outcome);
        }
        let locked = f.lock(target, 0, 0x10);
        assert_eq!(locked.Pitch, 16);
        assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff123456);
        f.m.cpu.write_u32(locked.pBits, 0xffabcdef).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[target]);
        let locked = f.lock(target, 0, 0);
        assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff123456);
        f.m.cpu
            .write_u32(locked.pBits + 16 + 4, 0xffabcdef)
            .unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[target]);
        let locked = f.lock(target, 0, 0x10);
        assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff123456);
        assert_eq!(f.m.cpu.read_u32(locked.pBits + 16 + 4).unwrap(), 0xffabcdef);
        f.okay("IDirect3DSurface9::UnlockRect", &[target]);

        let target = f.render_target(4, 3, format);
        let output = f.packet(D3DLOCKED_RECT::default());
        let outcome = f.call("IDirect3DSurface9::LockRect", &[target, output, 0, 0x10]);
        assert_eq!(f.finish(outcome), INVALID);
    }
}

// spec: GFX-SWAP-1
#[test]
fn actual_windowed_lockable_parameters_preserve_flags_and_use_client_size() {
    let mut m = super::super::tests::machine();
    let mut env = env(&mut m);
    let parameters = D3DPRESENT_PARAMETERS {
        BackBufferFormat: 21,
        BackBufferCount: 1,
        SwapEffect: 1,
        hDeviceWindow: 0x10020,
        Windowed: 1,
        Flags: 1,
        ..D3DPRESENT_PARAMETERS::default()
    };
    for flags in [0, 1, 2, 3, 0x10, 0x11, 0x12, 0x13] {
        let normalized = env
            .with_service_env(|e| {
                normalize(
                    e,
                    D3DPRESENT_PARAMETERS {
                        Flags: flags,
                        ..parameters
                    },
                    0,
                    None,
                    false,
                )
            })
            .unwrap();
        assert_eq!(
            (normalized.BackBufferWidth, normalized.BackBufferHeight),
            (16, 12)
        );
        assert_eq!(normalized.Flags, flags);
        assert_eq!(normalized.BackBufferFormat, 21);
    }
    for bad in [
        D3DPRESENT_PARAMETERS {
            Flags: 4,
            ..parameters
        },
        D3DPRESENT_PARAMETERS {
            MultiSampleType: 2,
            ..parameters
        },
    ] {
        assert!(matches!(
            env.with_service_env(|e| normalize(e, bad, 0, None, false)),
            Err(UNAVAILABLE)
        ));
    }
}

#[test]
fn output_range_failure_does_not_lock_or_allocate_and_pending_lock_cannot_unlock() {
    let mut m = super::super::tests::machine();
    let mut env = env(&mut m);
    let (_, owner, pointer, id) = fixture(&mut env);
    let output_page = env.sys.vm.alloc(env.cpu, 8192, Prot::RW).unwrap();
    let output = GuestPtr::new(output_page + 4092);
    env.cpu.write_u32(output.addr(), 0xdeadbeef).unwrap();
    env.cpu
        .protect(output_page + 4096, 4096, Prot::READ)
        .unwrap();
    assert!(matches!(
        lock(
            &mut env,
            GuestPtr::new(pointer),
            output,
            GuestPtr::new(0),
            0
        ),
        Outcome::Return(INVALID)
    ));
    assert_eq!(env.cpu.read_u32(output.addr()).unwrap(), 0xdeadbeef);
    env.with_service_env(|e| {
        let r = resources::resource(e, pointer).unwrap();
        assert_eq!(r.storage, 0);
        assert!(r.lock.is_none());
        assert!(lockable_back_buffer(e, pointer, r));
    });
    if let Some(Payload::Device(d)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, owner)
    {
        d.chain.parameters.Flags = 0;
    }
    assert!(!env.with_service_env(|e| lockable_back_buffer(
        e,
        pointer,
        resources::resource(e, pointer).unwrap()
    )));
    env.with_service_env(|e| {
        set_lock(
            e,
            id,
            Some(pending(
                Rect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 6,
                },
                0x10,
            )),
        );
    });
    assert!(matches!(
        unlock(&mut env, GuestPtr::new(pointer)),
        Outcome::Return(INVALID)
    ));
    assert!(
        !env.with_service_env(|e| resources::resource(e, pointer).unwrap().lock.unwrap().ready)
    );
}

#[test]
fn readonly_rect_publication_uses_full_pitch_and_unlock_retains_one_staging_allocation() {
    let mut m = super::super::tests::machine();
    let mut env = env(&mut m);
    let (_, _, pointer, id) = fixture(&mut env);
    let storage = env.with_service_env(|e| alloc(e, 8 * 6 * 4)).unwrap();
    let output = GuestPtr::<D3DLOCKED_RECT>::new(env.with_service_env(|e| alloc(e, 8)).unwrap());
    if let Some(Payload::Resource(r)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        r.storage = u64::from(storage);
    }
    let rectangle = Rect {
        x: 2,
        y: 1,
        w: 3,
        h: 3,
    };
    for _ in 0..3 {
        env.with_service_env(|e| set_lock(e, id, Some(pending(rectangle, 0x10))));
        assert_eq!(
            env.with_service_env(|e| publish_lock(e, id, LockOutput::Win32(output), 0)),
            0
        );
        let value = output.read(env.cpu).unwrap();
        assert_eq!((value.Pitch, value.pBits), (32, storage + 40));
        assert!(
            env.with_service_env(|e| resources::resource(e, pointer).unwrap().lock.unwrap().ready)
        );
        assert!(matches!(
            unlock(&mut env, GuestPtr::new(pointer)),
            Outcome::Return(0)
        ));
        assert_eq!(
            env.with_service_env(|e| resources::resource(e, pointer).unwrap().storage),
            u64::from(storage)
        );
    }
    assert!(env.ext.get::<State>().pending.is_empty());
    assert!(env.ext.get::<State>().transfers.is_empty());
    assert!(matches!(
        unlock(&mut env, GuestPtr::new(pointer)),
        Outcome::Return(INVALID)
    ));
}

#[test]
fn delayed_output_protection_and_cancel_clear_lock_without_changing_public_counts() {
    let mut m = super::super::tests::machine();
    let mut env = env(&mut m);
    let (_, owner, pointer, id) = fixture(&mut env);
    let page = env.sys.vm.alloc(env.cpu, 8192, Prot::RW).unwrap();
    let output = GuestPtr::<D3DLOCKED_RECT>::new(page + 4092);
    output
        .write(
            env.cpu,
            D3DLOCKED_RECT {
                Pitch: 123,
                pBits: 456,
            },
        )
        .unwrap();
    let objects = env.sys.objects.object_count();
    let owner_refs = env.sys.objects.strong_count(owner).unwrap();
    let resource_refs = env.sys.objects.strong_count(id).unwrap();
    let event = env
        .with_service_env(|e| retain_transfer(e, owner, id))
        .unwrap();
    env.with_service_env(|e| {
        set_lock(
            e,
            id,
            Some(pending(
                Rect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 6,
                },
                0,
            )),
        );
    });
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(0)
    );
    env.cpu.protect(page + 4096, 4096, Prot::READ).unwrap();
    assert_eq!(
        env.with_service_env(|e| publish_lock(e, id, LockOutput::Win32(output), 0)),
        INVALID
    );
    assert_eq!(env.cpu.read_u32(output.addr()).unwrap(), 123);
    env.with_service_env(|e| release_transfer(e, event, id, owner, true));
    assert!(env.with_service_env(|e| resources::resource(e, pointer).unwrap().lock.is_none()));
    assert_eq!(env.sys.objects.object_count(), objects);
    assert_eq!(env.sys.objects.strong_count(owner), Some(owner_refs));
    assert_eq!(env.sys.objects.strong_count(id), Some(resource_refs));
    // The same cleanup is used when the owning context exits before map completion.
    let event = env
        .with_service_env(|e| retain_transfer(e, owner, id))
        .unwrap();
    env.with_service_env(|e| {
        set_lock(
            e,
            id,
            Some(pending(
                Rect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 6,
                },
                0,
            )),
        );
    });
    env.with_service_env(|e| release_transfer(e, event, id, owner, true));
    assert!(env.with_service_env(|e| resources::resource(e, pointer).unwrap().lock.is_none()));
    assert_eq!(env.sys.objects.object_count(), objects);
}

#[test]
fn failed_second_retain_and_event_exhaustion_roll_back_existing_com_owners() {
    let mut m = super::super::tests::machine();
    let mut env = env(&mut m);
    let (_, owner, _, id) = fixture(&mut env);
    assert!(
        env.ext
            .get::<State>()
            .com
            .retain_internal(&mut env.sys.objects, id)
    );
    let counts = (
        env.sys.objects.strong_count(owner),
        env.sys.objects.strong_count(id),
    );
    assert_eq!(
        env.with_service_env(|e| retain_transfer(e, owner, id)),
        Err(OUT_OF_MEMORY)
    );
    assert_eq!(
        (
            env.sys.objects.strong_count(owner),
            env.sys.objects.strong_count(id)
        ),
        counts
    );

    let mut m = super::super::tests::machine();
    m.sys.objects = Objects::with_limits(ObjectLimits {
        objects: 3,
        references: 8,
        ..ObjectLimits::default()
    });
    m.ext.get_mut::<State>().com = Com::new(&mut m.sys.objects).unwrap();
    let mut env = self::env(&mut m);
    let (_, owner, pointer, id) = fixture(&mut env);
    let counts = (
        env.sys.objects.strong_count(owner),
        env.sys.objects.strong_count(id),
    );
    assert_eq!(
        env.with_service_env(|e| retain_transfer(e, owner, id)),
        Err(OUT_OF_MEMORY)
    );
    assert_eq!(
        (
            env.sys.objects.strong_count(owner),
            env.sys.objects.strong_count(id)
        ),
        counts
    );
    assert_eq!(env.sys.objects.object_count(), 3);
    assert!(env.with_service_env(|e| resources::resource(e, pointer).unwrap().lock.is_none()));
}

// spec: GFX-COPY-2, GFX-REC-2
#[test]
fn cpu_surface_and_texture_level_locks_keep_pending_draws_recorded() {
    let mut f = super::super::stretch::tests::Fixture::new();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let surface = f.surface(4, 3, 21, 2);
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[f.device, 4, 3, 1, 0, 21, 1, output, 0],
    );
    let texture = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DTexture9::GetSurfaceLevel", &[texture, 0, output]);
    let level = f.m.cpu.read_u32(output).unwrap();
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0xff123456, 1f32.to_bits(), 0],
    );
    let before = f.m.ext.get::<State>().frames.flushes;
    for pointer in [surface, level] {
        let locked = f.lock(pointer, 0, 0x10);
        assert_ne!(locked.pBits, 0);
        f.okay("IDirect3DSurface9::UnlockRect", &[pointer]);
        assert_eq!(f.m.ext.get::<State>().frames.flushes, before);
    }
    let target = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, 4, 3, 21, 0, 0, 1, target, 0],
    );
    let target = f.m.cpu.read_u32(target).unwrap();
    f.lock(target, 0, 0x10);
    assert_eq!(f.m.ext.get::<State>().frames.flushes[2], before[2] + 1);
    f.okay("IDirect3DSurface9::UnlockRect", &[target]);
}

// spec: GFX-REC-1
#[test]
fn front_buffer_data_before_first_present_reads_initial_target_and_validates_inputs() {
    let mut f = super::super::stretch::tests::Fixture::new();
    let (width, height) = (16, 12);
    let destination = f.surface(width, height, 21, 2);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0xff224466, 1f32.to_bits(), 0],
    );
    let outcome = f.call(
        "IDirect3DDevice9::GetFrontBufferData",
        &[f.device, 0, destination],
    );
    assert_eq!(f.finish(outcome), 0);
    let locked = f.lock(destination, 0, 0x10);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff224466);
    f.okay("IDirect3DSurface9::UnlockRect", &[destination]);

    // Reject wrong swap-chain index, format, pool and size with D3DERR_INVALIDCALL.
    let bad_chain = f.call(
        "IDirect3DDevice9::GetFrontBufferData",
        &[f.device, 1, destination],
    );
    assert_eq!(f.finish(bad_chain), INVALID);
    let wrong_format = f.surface(width, height, 22, 2);
    let bad_format = f.call(
        "IDirect3DDevice9::GetFrontBufferData",
        &[f.device, 0, wrong_format],
    );
    assert_eq!(f.finish(bad_format), INVALID);
    let wrong_size = f.surface(8, 6, 21, 2);
    let bad_size = f.call(
        "IDirect3DDevice9::GetFrontBufferData",
        &[f.device, 0, wrong_size],
    );
    assert_eq!(f.finish(bad_size), INVALID);
    assert!(matches!(
        f.call("IDirect3DDevice9::GetNPatchMode", &[f.device]),
        Outcome::ReturnF32(v) if v == 0.0
    ));
}

// spec: GFX-CAP-1, GFX-COPY-1, GFX-COPY-2, GFX-COPY-4
#[test]
fn r5g6b5_render_targets_sample_opaque_and_read_back_packed() {
    let mut f = super::super::stretch::tests::Fixture::new();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let output = f.packet(0u32);
    let result = f.call(
        "IDirect3DDevice9::CreateTexture",
        &[f.device, 4, 3, 1, 1, 23, 0, output, 0],
    );
    let gpu = f.m.ext.get::<State>().gpu.as_ref().unwrap();
    if !gpu.supports_color_target(adv_device::gpu::TexelFormat::B5g6r5) {
        assert_eq!(f.finish(result), UNAVAILABLE);
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
        return;
    }
    assert_eq!(f.finish(result), 0);
    let texture = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DTexture9::GetSurfaceLevel", &[texture, 0, output]);
    let rt_surface = f.m.cpu.read_u32(output).unwrap();
    assert_eq!(
        f.image(rt_surface).alpha_mode(),
        adv_device::gpu::AlphaMode::Opaque
    );

    // Clear with zero alpha; sampling an R5G6B5 target must still produce alpha 1.0.
    f.okay(
        "IDirect3DDevice9::SetRenderTarget",
        &[f.device, 0, rt_surface],
    );
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0x00234567, 1f32.to_bits(), 0],
    );
    // Blue 0x67 distinguishes truncation from rounding to the nearest UNORM.
    let right = f.packet(RECT {
        left: 2,
        top: 0,
        right: 4,
        bottom: 3,
    });
    f.okay(
        "IDirect3DDevice9::ColorFill",
        &[f.device, rt_surface, right, 0x00234567],
    );

    let argb_target = f.render_target(4, 3, 21);
    f.okay(
        "IDirect3DDevice9::SetRenderTarget",
        &[f.device, 0, argb_target],
    );
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0x00000000, 1f32.to_bits(), 0],
    );
    f.okay("IDirect3DDevice9::SetTexture", &[f.device, 0, texture]);
    f.okay("IDirect3DDevice9::SetFVF", &[f.device, 0x144]);
    f.okay("IDirect3DDevice9::SetRenderState", &[f.device, 27, 0]);
    f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
    #[repr(C)]
    #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
    struct QuadVertex {
        x: f32,
        y: f32,
        z: f32,
        rhw: f32,
        color: u32,
        u: f32,
        v: f32,
    }
    let vertices = f.packet([
        QuadVertex {
            x: -0.5,
            y: -0.5,
            z: 0.0,
            rhw: 1.0,
            color: 0xffff_ffff,
            u: 0.0,
            v: 0.0,
        },
        QuadVertex {
            x: 3.5,
            y: -0.5,
            z: 0.0,
            rhw: 1.0,
            color: 0xffff_ffff,
            u: 1.0,
            v: 0.0,
        },
        QuadVertex {
            x: -0.5,
            y: 2.5,
            z: 0.0,
            rhw: 1.0,
            color: 0xffff_ffff,
            u: 0.0,
            v: 1.0,
        },
        QuadVertex {
            x: 3.5,
            y: 2.5,
            z: 0.0,
            rhw: 1.0,
            color: 0xffff_ffff,
            u: 1.0,
            v: 1.0,
        },
    ]);
    f.okay(
        "IDirect3DDevice9::DrawPrimitiveUP",
        &[f.device, 5, 2, vertices, 28],
    );
    f.okay("IDirect3DDevice9::EndScene", &[f.device]);
    f.okay("IDirect3DDevice9::SetTexture", &[f.device, 0, 0]);
    let sampled = f.image(argb_target);
    assert_eq!(f.pixels(&sampled), [0x63, 0x45, 0x21, 0xff].repeat(4 * 3));

    // Standalone lockable R5G6B5 render target + StretchRect + GetRenderTargetData.
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, 4, 3, 23, 0, 0, 1, output, 0],
    );
    let standalone = f.m.cpu.read_u32(output).unwrap();
    let copied = |s: &State| s.gpu.as_ref().unwrap().stats().image_copy_bytes;
    let before = copied(f.m.ext.get::<State>());
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, rt_surface, 0, standalone, 0, 0],
    );
    let sysmem = f.surface(4, 3, 23, 2);
    f.okay(
        "IDirect3DDevice9::GetRenderTargetData",
        &[f.device, standalone, sysmem],
    );
    assert_eq!(copied(f.m.ext.get::<State>()) - before, 4 * 3 * 2);
    let expected = u16::from_le_bytes(format::pack(23, 0x00234567).unwrap().try_into().unwrap());
    let locked = f.lock(sysmem, 0, 0x10);
    assert_eq!(locked.Pitch, 8);
    assert_eq!(f.m.cpu.read_u16(locked.pBits).unwrap(), expected);
    f.okay("IDirect3DSurface9::UnlockRect", &[sysmem]);

    let locked = f.lock(standalone, 0, 0);
    assert_eq!(locked.Pitch, 8);
    assert_eq!(f.m.cpu.read_u16(locked.pBits).unwrap(), expected);
    f.m.cpu
        .write(locked.pBits + 2, &0xf81fu16.to_le_bytes())
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[standalone]);

    let locked = f.lock(standalone, 0, 0x10);
    assert_eq!(f.m.cpu.read_u16(locked.pBits).unwrap(), expected);
    assert_eq!(f.m.cpu.read_u16(locked.pBits + 2).unwrap(), 0xf81f);
    f.okay("IDirect3DSurface9::UnlockRect", &[standalone]);
}

// spec: GFX-SWAP-1
#[test]
fn system_memory_offscreen_surface_ignores_discard_lock_flag() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let surface = f.surface(8, 8, 22, 2);
    // D3DLOCK_DISCARD (0x2000) is ignored on non-dynamic surfaces, matching Texture::LockRect.
    let locked = f.lock(surface, 0, 0x2000);
    assert_eq!(locked.Pitch, 32);
    f.m.cpu.write_u32(locked.pBits, 0xff112233).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    let locked = f.lock(surface, 0, 0x10);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff112233);
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
}

// spec: GFX-COPY-2
#[test]
fn standalone_lockable_render_target_accepts_nosyslock_and_no_dirty_update_flags() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, 4, 3, 21, 0, 0, 1, output, 0],
    );
    let target = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, target]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0xff224466, 1f32.to_bits(), 0],
    );
    f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, f.back]);

    // D3DLOCK_NOSYSLOCK (0x800) and D3DLOCK_NO_DIRTY_UPDATE (0x8000) are valid
    // on lockable render targets and still read back rendered GPU pixels.
    let locked = f.lock(target, 0, 0x800);
    assert_eq!(locked.Pitch, 16);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff224466);
    f.okay("IDirect3DSurface9::UnlockRect", &[target]);

    let locked = f.lock(target, 0, 0x10 | 0x800 | 0x8000);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff224466);
    f.okay("IDirect3DSurface9::UnlockRect", &[target]);

    // D3DLOCK_DONOTWAIT (0x4000) remains rejected.
    let bad_output = f.packet(D3DLOCKED_RECT::default());
    let outcome = f.call(
        "IDirect3DSurface9::LockRect",
        &[target, bad_output, 0, 0x4000],
    );
    assert_eq!(f.finish(outcome), INVALID);

    // Plain system-memory surfaces also accept D3DLOCK_NOSYSLOCK.
    let plain = f.surface(4, 3, 21, 2);
    let locked = f.lock(plain, 0, 0x800);
    assert_eq!(locked.Pitch, 16);
    f.okay("IDirect3DSurface9::UnlockRect", &[plain]);
}

#[test]
fn diff_dirty_rects_merges_sparse_tiles_and_coalesces_dense_changes() {
    let (w, h) = (256u32, 128u32);
    let bpp = 4usize;
    let pitch = w as usize * bpp;
    let full = Rect { x: 0, y: 0, w, h };
    let shadow = Shadow::from(vec![0u8; h as usize * pitch]);
    let mut current = shadow.bytes.clone();

    // Identical buffers produce no upload rectangles.
    assert!(diff_dirty_rects(&current, &shadow, pitch, bpp, full).is_empty());

    // Two disjoint local changes produce two tight tile rectangles.
    current[4 * pitch + 8 * bpp] = 0xff; // tile (0, 0) -> (0..64, 0..32)
    current[100 * pitch + 200 * bpp] = 0xaa; // tile (3, 3) -> (192..256, 96..128)
    let sparse = diff_dirty_rects(&current, &shadow, pitch, bpp, full);
    assert_eq!(
        sparse,
        vec![
            Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 32,
            },
            Rect {
                x: 192,
                y: 96,
                w: 64,
                h: 32,
            },
        ]
    );

    // Adjacent tiles horizontally and vertically merge into one rectangle.
    current[4 * pitch + 70 * bpp] = 0xff; // tile (1, 0)
    current[40 * pitch + 8 * bpp] = 0xff; // tile (0, 1)
    current[40 * pitch + 70 * bpp] = 0xff; // tile (1, 1)
    let merged = diff_dirty_rects(&current, &shadow, pitch, bpp, full);
    assert_eq!(
        merged,
        vec![
            Rect {
                x: 0,
                y: 0,
                w: 128,
                h: 64,
            },
            Rect {
                x: 192,
                y: 96,
                w: 64,
                h: 32,
            },
        ]
    );

    // Dense (>= 60%) changes coalesce into a single bounding rectangle.
    current.fill(0x55);
    assert_eq!(
        diff_dirty_rects(&current, &shadow, pitch, bpp, full),
        vec![full]
    );
}

// spec: GFX-REC-1
#[test]
fn fragmented_uploads_preserve_gaps_and_lock_edges_within_the_budget() {
    let pitch = 1024 * 4;
    let shadow = Shadow::from(vec![0u8; 512 * pitch]);
    let mut current = shadow.bytes.clone();
    let lock = Rect {
        x: 3,
        y: 5,
        w: 1018,
        h: 500,
    };
    let mut changes = Vec::new();
    for y in (5..505).step_by(64) {
        for x in [3, 132, 900] {
            current[y * pitch + x * 4] = 1;
            changes.push((x as u32, y as u32));
        }
    }
    current[0] = 7;
    let parts = diff_dirty_rects(&current, &shadow, pitch, 4, lock);
    assert!(parts.len() <= MAX_OFFSCREEN_UPLOAD_RECTS);
    assert!(parts.iter().all(|r| r.clipped(lock) == *r));
    assert!(parts.iter().map(|r| r.w * r.h).sum::<u32>() < lock.w * lock.h / 2);
    for (x, y) in changes {
        assert!(
            parts
                .iter()
                .any(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
        );
    }
    assert_eq!(shadow.bytes[0], 0);
}

// spec: GFX-COPY-4
#[test]
fn partial_readonly_unlock_releases_an_oversized_patch() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let surface = f.surface(256, 32, 21, 0);
    let pixels = vec![0xff12_3456u32; 256 * 32];
    let first = f.lock(surface, 0, 0);
    f.m.cpu
        .write(first.pBits, bytemuck::cast_slice(&pixels))
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    let rect = f.packet([64i32, 0, 256, 32]);
    let locked = f.lock(surface, rect, 0x10);
    f.m.cpu.write_u32(locked.pBits, 0).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    f.m.with_service_env(|e| {
        let shadow = resources::resource(e, surface)
            .unwrap()
            .offscreen_shadow
            .as_ref()
            .unwrap();
        assert!(shadow.tiles.iter().all(Option::is_none));
        assert_eq!(shadow.bytes, bytemuck::cast_slice::<_, u8>(&pixels));
    });
}

// spec: GFX-COPY-4, GFX-REC-1
#[test]
fn independent_tile_updates_bound_mappings_and_preserve_every_pixel() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let count = MAX_OFFSCREEN_UPLOAD_RECTS * 2;
    let width = count as u32 * OFFSCREEN_TILE_W;
    let surface = f.surface(width, OFFSCREEN_TILE_H, 21, 0);
    let mut pixels = vec![0u32; (width * OFFSCREEN_TILE_H) as usize];
    let first = f.lock(surface, 0, 0);
    f.m.cpu
        .write(first.pBits, bytemuck::cast_slice(&pixels))
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    for col in 0..count {
        let x = col as u32 * OFFSCREEN_TILE_W;
        let rect = f.packet([x, 0, x + OFFSCREEN_TILE_W, OFFSCREEN_TILE_H]);
        let part = f.lock(surface, rect, 0);
        pixels[x as usize] = 0xff000000 | x;
        f.m.cpu.write_u32(part.pBits, pixels[x as usize]).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    }
    f.m.with_service_env(|e| {
        let shadow = resources::resource(e, surface)
            .unwrap()
            .offscreen_shadow
            .as_ref()
            .unwrap();
        assert!(shadow.patches.len() <= MAX_OFFSCREEN_UPLOAD_RECTS);
    });
    let commands = f.m.ext.get::<State>().frames.recorded_commands;
    let full = f.lock(surface, 0, 0);
    f.m.cpu
        .write(full.pBits, bytemuck::cast_slice(&pixels))
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    assert_eq!(f.m.ext.get::<State>().frames.recorded_commands, commands);
    let image = f.image(surface);
    assert_eq!(f.pixels(&image), bytemuck::cast_slice::<_, u8>(&pixels));
}

// spec: GFX-COPY-4, GFX-REC-1
#[test]
fn shared_upload_tiles_survive_partial_locks_and_replacement() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let (w, h) = (193, 95);
    let surface = f.surface(w, h, 21, 0);
    let mut pixels = vec![0xff12_3456u32; (w * h) as usize];
    let first = f.lock(surface, 0, 0);
    f.m.cpu
        .write(first.pBits, bytemuck::cast_slice(&pixels))
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    f.m.with_service_env(|env| {
        let shadow = resources::resource(env, surface)
            .unwrap()
            .offscreen_shadow
            .as_ref()
            .unwrap();
        assert!(shadow.tiles.iter().all(Option::is_some) && !shadow.tiles.is_empty());
        assert_ne!(shadow.bytes, bytemuck::cast_slice::<_, u8>(&pixels));
    });

    // Replace most of the first allocation, including the short bottom band.
    let next = f.lock(surface, 0, 0);
    pixels[w as usize * 32..].fill(0xff99_9988);
    f.m.cpu
        .write(next.pBits, bytemuck::cast_slice(&pixels))
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);

    // The partial update straddles two row bands and the last column.
    let rect = f.packet([191i32, 63, 193, 65]);
    let part = f.lock(surface, rect, 0);
    pixels[(63 * w + 191) as usize] = 0xff01_2376;
    f.m.cpu.write_u32(part.pBits, 0xff01_2376).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    let readonly = f.lock(surface, 0, 0x10);
    f.m.cpu.write_u32(readonly.pBits, 0).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    let commands = f.m.ext.get::<State>().frames.recorded_commands;
    let last = f.lock(surface, 0, 0);
    assert_eq!(f.m.cpu.read_u32(last.pBits).unwrap(), pixels[0]);
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    assert_eq!(f.m.ext.get::<State>().frames.recorded_commands, commands);
    let image = f.image(surface);
    assert_eq!(f.pixels(&image), bytemuck::cast_slice::<_, u8>(&pixels));
}

#[test]
fn default_offscreen_skips_readback_and_diffs_tiles_until_gpu_write() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let (w, h) = (128u32, 64u32);
    let offscreen = f.surface(w, h, 21, 0);
    let sysmem = f.surface(w, h, 21, 2);
    let rt_out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, w, h, 21, 0, 0, 0, rt_out, 0],
    );
    let rt = f.m.cpu.read_u32(rt_out).unwrap();

    // Initial full lock populates the CPU shadow via one-time readback.
    let locked = f.lock(offscreen, 0, 0);
    assert_eq!(locked.Pitch, (w * 4) as i32);
    for y in 0..h {
        for x in 0..w {
            f.m.cpu
                .write_u32(locked.pBits + (y * w + x) * 4, 0xff102030)
                .unwrap();
        }
    }
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);
    let after_initial_readback = f.m.ext.get::<State>().frames.readback_bytes;
    assert_eq!(after_initial_readback, u64::from(w * h * 4));

    // Subsequent CPU locks must not trigger any GPU readback.
    let locked = f.lock(offscreen, 0, 0);
    assert_eq!(
        f.m.ext.get::<State>().frames.readback_bytes,
        after_initial_readback
    );
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff102030);
    // A nonzero source offset and full pitch must survive a partial upload.
    f.m.cpu
        .write_u32(locked.pBits + (45 * w + 103) * 4, 0xffaabbcc)
        .unwrap();
    let cmds_before_partial = f.m.ext.get::<State>().frames.recorded_commands;
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);
    assert_eq!(
        f.m.ext.get::<State>().frames.recorded_commands,
        cmds_before_partial + 1
    );
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, offscreen, 0, rt, 0, 0],
    );

    // Verify exact 1:1 rendered surface through GetRenderTargetData.
    f.okay(
        "IDirect3DDevice9::GetRenderTargetData",
        &[f.device, rt, sysmem],
    );
    let check = f.lock(sysmem, 0, 0x10);
    assert_eq!(
        f.m.cpu.read_u32(check.pBits + (45 * w + 103) * 4).unwrap(),
        0xffaabbcc
    );
    assert_eq!(
        f.m.cpu.read_u32(check.pBits + (5 * w + 7) * 4).unwrap(),
        0xff102030
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[sysmem]);

    // Unchanged LockRect+UnlockRect triggers neither readback nor any upload command.
    let rb_before_noop = f.m.ext.get::<State>().frames.readback_bytes;
    let cmds_before_noop = f.m.ext.get::<State>().frames.recorded_commands;
    let _ = f.lock(offscreen, 0, 0);
    assert_eq!(f.m.ext.get::<State>().frames.readback_bytes, rb_before_noop);
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);
    assert_eq!(
        f.m.ext.get::<State>().frames.recorded_commands,
        cmds_before_noop
    );

    // A GPU write (ColorFill) invalidates the shadow so the next lock reads back.
    f.okay(
        "IDirect3DDevice9::ColorFill",
        &[f.device, offscreen, 0, 0xff445566],
    );
    let rb_before_fill = f.m.ext.get::<State>().frames.readback_bytes;
    let locked = f.lock(offscreen, 0, 0);
    assert!(f.m.ext.get::<State>().frames.readback_bytes > rb_before_fill);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff445566);
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);
}

#[test]
fn default_offscreen_unlock_failure_does_not_commit_stale_shadow() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    let (w, h) = (128u32, 64u32);
    let offscreen = f.surface(w, h, 21, 0);
    let sysmem = f.surface(w, h, 21, 2);
    let rt_out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, w, h, 21, 0, 0, 0, rt_out, 0],
    );
    let rt = f.m.cpu.read_u32(rt_out).unwrap();

    // Populate initial shadow.
    let locked = f.lock(offscreen, 0, 0);
    for y in 0..h {
        for x in 0..w {
            f.m.cpu
                .write_u32(locked.pBits + (y * w + x) * 4, 0xff102030)
                .unwrap();
        }
    }
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);

    // Modify one pixel, then fail UnlockRect while the GPU is unavailable.
    let locked = f.lock(offscreen, 0, 0);
    f.m.cpu
        .write_u32(locked.pBits + (5 * w + 7) * 4, 0xffaabbcc)
        .unwrap();
    let gpu = f.m.ext.get_mut::<State>().gpu.take();
    assert!(matches!(
        f.call("IDirect3DSurface9::UnlockRect", &[offscreen]),
        Outcome::Return(UNAVAILABLE)
    ));
    f.m.ext.get_mut::<State>().gpu = gpu;
    f.m.with_service_env(|e| {
        let r = resources::resource(e, offscreen).unwrap();
        assert!(r.offscreen_shadow.is_none());
        assert!(r.lock.is_some_and(|l| l.ready));
    });

    // Retrying UnlockRect succeeds and uploads the modified pixel to the GPU.
    f.okay("IDirect3DSurface9::UnlockRect", &[offscreen]);
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, offscreen, 0, rt, 0, 0],
    );
    f.okay(
        "IDirect3DDevice9::GetRenderTargetData",
        &[f.device, rt, sysmem],
    );
    let check = f.lock(sysmem, 0, 0x10);
    assert_eq!(
        f.m.cpu.read_u32(check.pBits + (5 * w + 7) * 4).unwrap(),
        0xffaabbcc
    );
    assert_eq!(
        f.m.cpu.read_u32(check.pBits + (40 * w + 90) * 4).unwrap(),
        0xff102030
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[sysmem]);
}

#[test]
// spec: GFX-COPY-2
fn new_render_target_textures_and_surfaces_start_zeroed() {
    let mut f = crate::d3d9::stretch::tests::Fixture::new();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let output = f.packet(0u32);
    // Fresh A8R8G8B8 render-target texture must read back transparent black
    // rather than uninitialized GPU memory (e.g. Metal compressed #FF00FF).
    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[f.device, 8, 8, 1, 1, 21, 0, output, 0],
    );
    let rt_tex = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DTexture9::GetSurfaceLevel", &[rt_tex, 0, output]);
    let rt_level = f.m.cpu.read_u32(output).unwrap();
    let sysmem_argb = f.surface(8, 8, 21, 2);
    f.okay(
        "IDirect3DDevice9::GetRenderTargetData",
        &[f.device, rt_level, sysmem_argb],
    );
    let locked = f.lock(sysmem_argb, 0, 0x10);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0x00000000);
    f.okay("IDirect3DSurface9::UnlockRect", &[sysmem_argb]);

    // Fresh lockable X8R8G8B8 standalone render target starts opaque black.
    f.okay(
        "IDirect3DDevice9::CreateRenderTarget",
        &[f.device, 8, 8, 22, 0, 0, 1, output, 0],
    );
    let rt_xrgb = f.m.cpu.read_u32(output).unwrap();
    let locked = f.lock(rt_xrgb, 0, 0x10);
    assert_eq!(f.m.cpu.read_u32(locked.pBits).unwrap(), 0xff000000);
    f.okay("IDirect3DSurface9::UnlockRect", &[rt_xrgb]);
}
