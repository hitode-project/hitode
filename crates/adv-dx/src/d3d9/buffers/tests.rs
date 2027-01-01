use super::*;
use adv_cpu::backend::Guest;

#[path = "multi_stream_tests.rs"]
mod multi_stream_tests;

fn setup(env: &mut Env<'_>) -> (u32, Id) {
    let (device, id, _, resource) = super::super::tests::setup(env);
    let dead = env
        .ext
        .get::<State>()
        .com
        .release_internal(&mut env.sys.objects, resource)
        .unwrap()
        .unwrap();
    env.with_service_env(|e| super::super::destroy(e, dead));
    (device, id)
}

#[test]
fn hardware_mode_rejects_software_buffer_usage_before_publishing_or_retaining_parent() {
    let mut m = super::super::tests::machine();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let (device, id) = setup(&mut env);
    if let Some(Payload::Device(d)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        d.creation = super::super::creation::State::new(0, 1, 0, 0x42).unwrap();
    }
    let output = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    let count = env
        .sys
        .objects
        .alias_count(env.ext.get::<State>().com.namespace());
    assert_eq!(
        create_vertex(
            &mut env,
            GuestPtr::new(device),
            128,
            0x10,
            0x42,
            1,
            output,
            GuestPtr::new(0)
        ),
        INVALID
    );
    assert_eq!(
        create_index(
            &mut env,
            GuestPtr::new(device),
            12,
            0x10,
            101,
            1,
            output,
            GuestPtr::new(0)
        ),
        INVALID
    );
    assert_eq!(output.read(env.cpu).unwrap(), 0);
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(1)
    );
    assert_eq!(
        env.sys
            .objects
            .alias_count(env.ext.get::<State>().com.namespace()),
        count
    );
}

#[test]
fn zero_public_binding_resurrects_parent_once_and_unbinding_reclaims_storage() {
    let mut m = super::super::tests::machine();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let (device, device_id) = setup(&mut env);
    let out = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    assert_eq!(
        create_vertex(
            &mut env,
            GuestPtr::new(device),
            128,
            0,
            0,
            1,
            out,
            GuestPtr::new(0)
        ),
        0
    );
    let vb = out.read(env.cpu).unwrap();
    let storage = env.with_service_env(|e| buffer(e, vb).unwrap().storage) as u32;
    let id = env
        .ext
        .get::<State>()
        .com
        .identity::<Payload>(&env.sys.objects, vb.into())
        .unwrap();
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(2)
    );
    assert_eq!(
        set_stream(
            &mut env,
            GuestPtr::new(device),
            15,
            GuestPtr::new(vb),
            4,
            20
        ),
        0
    );
    assert_eq!(env.with_service_env(|e| release(e, vb)), 0);
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(1)
    );
    let offset = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    let stride = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    assert_eq!(
        get_stream(&mut env, GuestPtr::new(device), 15, out, offset, stride),
        0
    );
    assert_eq!(
        (
            out.read(env.cpu).unwrap(),
            offset.read(env.cpu).unwrap(),
            stride.read(env.cpu).unwrap()
        ),
        (vb, 4, 20)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(2)
    );
    assert_eq!(env.with_service_env(|e| release(e, vb)), 0);
    assert_eq!(
        set_stream(
            &mut env,
            GuestPtr::new(device),
            15,
            GuestPtr::new(0),
            123,
            456
        ),
        0
    );
    assert!(
        env.ext
            .get::<State>()
            .com
            .get_identity(&env.sys.objects, id)
            .is_none()
    );
    let heap = env.ext.get_mut::<Heaps>();
    let handle = heap.process_heap;
    assert_eq!(heap.size(env.cpu, handle, storage), None);
    assert_eq!(
        get_stream(&mut env, GuestPtr::new(device), 15, out, offset, stride),
        0
    );
    assert_eq!(
        (
            out.read(env.cpu).unwrap(),
            offset.read(env.cpu).unwrap(),
            stride.read(env.cpu).unwrap()
        ),
        (0, 4, 20)
    );
}

#[test]
fn invalid_lock_output_or_range_does_not_change_existing_locks_or_memory() {
    let mut m = super::super::tests::machine();
    m.cpu.map(0x550000, 4096, Prot::RW).unwrap();
    m.cpu.write_u32(0x550000, 0xaabbccdd).unwrap();
    m.cpu.protect(0x550000, 4096, Prot::READ).unwrap();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let (device, _) = setup(&mut env);
    let out = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    assert_eq!(
        create_vertex(
            &mut env,
            GuestPtr::new(device),
            32,
            0,
            0,
            1,
            out,
            GuestPtr::new(0)
        ),
        0
    );
    let vb = out.read(env.cpu).unwrap();
    assert_eq!(lock(&mut env, vb, Kind::Vertex, 4, 0, out, 0), 0);
    let address = out.read(env.cpu).unwrap();
    assert_eq!(
        lock(&mut env, vb, Kind::Vertex, 0, 4, GuestPtr::new(0x550000), 0),
        INVALID
    );
    for (offset, size, flags) in [
        (33, 0, 0),
        (28, 5, 0),
        (u32::MAX, 2, 0),
        (0, u32::MAX, 0),
        (0, 4, 0x80000000),
    ] {
        assert_eq!(
            lock(&mut env, vb, Kind::Vertex, offset, size, out, flags),
            INVALID
        );
        assert_eq!(out.read(env.cpu).unwrap(), address);
    }
    assert_eq!(env.cpu.read_u32(0x550000).unwrap(), 0xaabbccdd);
    assert_eq!(env.with_service_env(|e| buffer(e, vb).unwrap().locks), 1);
    assert_eq!(env.with_service_env(|e| unlock(e, vb, Kind::Vertex)), 0);
    assert_eq!(env.with_service_env(|e| unlock(e, vb, Kind::Vertex)), 0);
    assert_eq!(env.with_service_env(|e| buffer(e, vb).unwrap().locks), 0);
}

#[test]
fn getter_validates_every_output_before_retain_or_partial_publication() {
    let mut m = super::super::tests::machine();
    m.cpu.map(0x550000, 4096, Prot::RW).unwrap();
    m.cpu.write_u32(0x550000, 0xcccccccc).unwrap();
    m.cpu.protect(0x550000, 4096, Prot::READ).unwrap();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let (device, device_id) = setup(&mut env);
    let out = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    let offset = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    assert_eq!(
        create_vertex(
            &mut env,
            GuestPtr::new(device),
            64,
            0,
            0,
            1,
            out,
            GuestPtr::new(0)
        ),
        0
    );
    let vb = out.read(env.cpu).unwrap();
    assert_eq!(
        set_stream(&mut env, GuestPtr::new(device), 0, GuestPtr::new(vb), 4, 20),
        0
    );
    assert_eq!(env.with_service_env(|e| release(e, vb)), 0);
    out.write(env.cpu, 0xaaaaaaaa).unwrap();
    offset.write(env.cpu, 0xbbbbbbbb).unwrap();
    assert_eq!(
        get_stream(
            &mut env,
            GuestPtr::new(device),
            0,
            out,
            offset,
            GuestPtr::new(0x550000)
        ),
        INVALID
    );
    assert_eq!(
        (
            out.read(env.cpu).unwrap(),
            offset.read(env.cpu).unwrap(),
            env.cpu.read_u32(0x550000).unwrap()
        ),
        (0xaaaaaaaa, 0xbbbbbbbb, 0xcccccccc)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(1)
    );
}

#[test]
fn index_decode_preserves_signed_base_and_observes_guest_writes_on_cache_hits() {
    let mut m = super::super::tests::machine();
    m.cpu.map(0x550000, 4096, Prot::RW).unwrap();
    m.cpu.write(0x550000, &[1, 0, 2, 0, 3, 0]).unwrap();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let original = env
        .with_service_env(|e| decode_indices(e, 0x550000, 101, 3, 1, 3, -1))
        .unwrap();
    assert_eq!(
        (original.first, original.bytes.as_slice()),
        (0, &[0, 1, 2][..])
    );
    let shifted = env
        .with_service_env(|e| decode_indices(e, 0x550000, 101, 3, 1, 3, 7))
        .unwrap();
    assert_eq!(shifted.first, 8);
    assert_eq!(original.bytes.as_ptr(), shifted.bytes.as_ptr());
    env.cpu.write(0x550000, &[3, 0]).unwrap();
    let changed = env
        .with_service_env(|e| decode_indices(e, 0x550000, 101, 3, 1, 3, -1))
        .unwrap();
    assert_eq!(
        (changed.first, changed.bytes.as_slice()),
        (1, &[1, 0, 1][..])
    );
    assert_eq!(original.bytes.as_slice(), &[0, 1, 2]);
    assert!(
        env.with_service_env(|e| decode_indices(e, 0x550000, 101, 3, 1, 2, -1))
            .is_err()
    );
    assert!(
        env.with_service_env(|e| decode_indices(e, 0x550000, 101, 3, 1, 3, -4))
            .is_err()
    );
    assert!(
        env.with_service_env(|e| decode_indices(e, 0xffff_fffe, 102, 3, 0, 4, 0))
            .is_err()
    );
    let wide: Vec<u8> = [5u32, 0x10, 7]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect();
    env.cpu.write(0x550100, &wide).unwrap();
    let wide = env
        .with_service_env(|e| decode_indices(e, 0x550100, 102, 3, 5, 12, 2))
        .unwrap();
    assert_eq!((wide.first, wide.bytes.as_slice()), (7, &[0, 11, 2][..]));
}

#[test]
fn zero_indexed_up_frees_zero_public_bindings_and_clears_offset_stride_without_gpu_work() {
    let mut m = super::super::tests::machine();
    let mut env = Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    };
    let (device, id) = setup(&mut env);
    let output = GuestPtr::<u32>::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
    assert_eq!(
        create_vertex(
            &mut env,
            GuestPtr::new(device),
            64,
            0,
            0,
            1,
            output,
            GuestPtr::new(0)
        ),
        0
    );
    let vb = output.read(env.cpu).unwrap();
    let vb_id = env
        .ext
        .get::<State>()
        .com
        .identity::<Payload>(&env.sys.objects, vb.into())
        .unwrap();
    assert_eq!(
        set_stream(&mut env, GuestPtr::new(device), 0, GuestPtr::new(vb), 4, 20),
        0
    );
    assert_eq!(env.with_service_env(|e| release(e, vb)), 0);
    assert_eq!(
        create_index(
            &mut env,
            GuestPtr::new(device),
            8,
            0,
            101,
            1,
            output,
            GuestPtr::new(0)
        ),
        0
    );
    let ib = output.read(env.cpu).unwrap();
    let ib_id = env
        .ext
        .get::<State>()
        .com
        .identity::<Payload>(&env.sys.objects, ib.into())
        .unwrap();
    assert_eq!(
        set_indices(&mut env, GuestPtr::new(device), GuestPtr::new(ib)),
        0
    );
    assert_eq!(env.with_service_env(|e| release(e, ib)), 0);
    if let Some(Payload::Device(d)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        d.hot.borrow_mut().scene = true;
    }
    assert!(matches!(
        draw_indexed_up(
            &mut env,
            GuestPtr::new(device),
            4,
            0,
            0,
            0,
            GuestPtr::new(0),
            101,
            GuestPtr::new(0),
            20
        ),
        Outcome::Return(0)
    ));
    assert!(
        env.ext
            .get::<State>()
            .com
            .get_identity(&env.sys.objects, vb_id)
            .is_none()
    );
    assert!(
        env.ext
            .get::<State>()
            .com
            .get_identity(&env.sys.objects, ib_id)
            .is_none()
    );
    env.with_service_env(|e| {
        let d = super::super::device(e, device).unwrap();
        let hot = d.hot.borrow();
        assert_eq!(
            (
                hot.buffers.streams[0].buffer,
                hot.buffers.streams[0].offset,
                hot.buffers.streams[0].stride,
                hot.buffers.indices
            ),
            (None, 0, 0, None)
        );
    });
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(1)
    );
    assert!(env.ext.get::<State>().gpu.is_none());
}

// spec: GFX-INPUT-7
#[test]
fn d3d9_package_d_stream_frequencies_preserve_stateblocks_and_reset() {
    let mut f = super::super::stretch::tests::Fixture::new();
    let output = f.packet(0u32);
    for stream in [0, 1, 15] {
        f.okay(
            "IDirect3DDevice9::GetStreamSourceFreq",
            &[f.device, stream, output],
        );
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), 1);
    }
    for (stream, setting) in [(0, INDEXED_DATA | 2), (1, INSTANCE_DATA | 1)] {
        f.okay(
            "IDirect3DDevice9::SetStreamSourceFreq",
            &[f.device, stream, setting],
        );
        f.okay(
            "IDirect3DDevice9::GetStreamSourceFreq",
            &[f.device, stream, output],
        );
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), setting);
    }
    f.okay("IDirect3DDevice9::CreateStateBlock", &[f.device, 1, output]);
    let all = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::CreateStateBlock", &[f.device, 3, output]);
    let vertex = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::BeginStateBlock", &[f.device]);
    f.okay(
        "IDirect3DDevice9::SetStreamSourceFreq",
        &[f.device, 0, INDEXED_DATA | 3],
    );
    f.okay("IDirect3DDevice9::EndStateBlock", &[f.device, output]);
    let recorded = f.m.cpu.read_u32(output).unwrap();
    f.okay(
        "IDirect3DDevice9::GetStreamSourceFreq",
        &[f.device, 0, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), INDEXED_DATA | 2);
    f.okay("IDirect3DStateBlock9::Apply", &[recorded]);
    f.okay(
        "IDirect3DDevice9::GetStreamSourceFreq",
        &[f.device, 0, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), INDEXED_DATA | 3);
    f.okay("IDirect3DStateBlock9::Apply", &[all]);
    f.okay(
        "IDirect3DDevice9::GetStreamSourceFreq",
        &[f.device, 0, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), INDEXED_DATA | 2);
    for (stream, setting, expected) in [
        (16, 1, INVALID),
        (0, 0, INVALID),
        (0, INSTANCE_DATA | 1, INVALID),
        (1, INDEXED_DATA | 2, INVALID),
        (1, INSTANCE_DATA | 2, UNAVAILABLE),
        (1, 2, UNAVAILABLE),
        (0, INDEXED_DATA | INSTANCE_DATA | 1, INVALID),
    ] {
        let outcome = f.call(
            "IDirect3DDevice9::SetStreamSourceFreq",
            &[f.device, stream, setting],
        );
        assert_eq!(f.finish(outcome), expected);
    }
    f.okay(
        "IDirect3DDevice9::SetStreamSourceFreq",
        &[f.device, 0, INDEXED_DATA | 4],
    );
    f.okay("IDirect3DStateBlock9::Apply", &[vertex]);
    f.okay(
        "IDirect3DDevice9::GetStreamSourceFreq",
        &[f.device, 0, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), INDEXED_DATA | 2);
    for block in [all, vertex, recorded] {
        f.okay("IDirect3DStateBlock9::Release", &[block]);
    }
    let parameters =
        f.m.with_service_env(|e| device(e, f.device).unwrap().chain.parameters);
    let parameters = f.packet(parameters);
    f.okay("IDirect3DDevice9::Reset", &[f.device, parameters]);
    for stream in 0..16 {
        f.okay(
            "IDirect3DDevice9::GetStreamSourceFreq",
            &[f.device, stream, output],
        );
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), 1);
    }
}
