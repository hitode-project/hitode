use super::super::stretch::tests::Fixture;
use super::*;
use adv_cpu::backend::Guest;
use adv_device::gpu::test_support::{self, Frame};
use adv_device::gpu::*;
use adv_device::surface::Rect;

fn env(f: &mut Fixture) -> Env<'_> {
    Env {
        context: f.m.sys.current,
        cpu: &mut f.m.cpu,
        sys: &mut f.m.sys,
        ext: &mut f.m.ext,
        thunk: 0,
    }
}
fn frame_of(f: &mut Fixture, owner: Id) -> &mut Recording {
    let com = f.m.ext.get::<State>().com;
    let Some(Payload::Device(d)) = com.get_identity_mut(&mut f.m.sys.objects, owner) else {
        panic!("missing test device")
    };
    &mut d.frame
}
fn device_of(f: &Fixture, pointer: u32) -> &Device {
    let com = f.m.ext.get::<State>().com;
    let Some(Payload::Device(d)) = com.get::<Payload>(&f.m.sys.objects, pointer.into()) else {
        panic!("missing test device")
    };
    d
}
fn device_of_mut(f: &mut Fixture, pointer: u32) -> &mut Device {
    let com = f.m.ext.get::<State>().com;
    let Some(Payload::Device(d)) = com.get_mut::<Payload>(&mut f.m.sys.objects, pointer.into())
    else {
        panic!("missing test device")
    };
    d
}
fn id(f: &mut Fixture) -> Id {
    let pointer = f.device;
    let e = env(f);
    e.ext
        .get::<State>()
        .com
        .identity::<Payload>(&e.sys.objects, pointer.into())
        .unwrap()
}
#[derive(Default)]
struct Presents {
    serial: u64,
    published: Vec<u64>,
    latest: Option<Frame>,
    fail: bool,
    detached: bool,
    damage: Vec<Option<adv_device::surface::Region>>,
}
fn fixture() -> Fixture {
    fixture_with_limits(adv_machine::ObjectLimits::default())
}
fn fixture_with_limits(limits: adv_machine::ObjectLimits) -> Fixture {
    let mut f = Fixture::with_limits(limits);
    f.m.ext.insert(Presents::default());
    let state = f.m.ext.get_mut::<State>();
    state.provider.present_copy = |env, _, surface, damage, gpu| {
        let ext = &mut *env.ext;
        if ext.get::<Presents>().fail {
            return Err(Error::Device("authored presentation failure".into()));
        }
        let image = (ext.get::<State>().provider.target)(ext, surface)
            .unwrap()
            .image;
        let serial = ext.get::<Presents>().serial + 1;
        let frame = test_support::present(gpu, &image, damage.clone(), serial)?;
        let p = ext.get_mut::<Presents>();
        p.damage.push(damage);
        p.serial = serial;
        if !p.detached {
            p.published.push(serial);
        }
        p.latest = Some(frame);
        Ok(serial)
    };
    state.provider.present = |env, hwnd, surface, damage, gpu| {
        let copy = env.ext.get::<State>().provider.present_copy;
        copy(env, hwnd, surface, damage, gpu)
    };
    state.provider.repeat = |ext, _| {
        let p = ext.get_mut::<Presents>();
        p.serial += 1;
        Ok(p.serial)
    };
    state.provider.presentation_serial = |ext, _, _| {
        let p = ext.get::<Presents>();
        (!p.detached).then_some(p.serial)
    };
    state.provider.completed = |env, serial| {
        env.services.frame = serial as u32;
        env.services.note_frame_completed();
        None
    };
    f
}
fn present(f: &mut Fixture) {
    f.okay("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0]);
}

#[test]
// spec: GFX-REC-9, GFX-REC-2, GFX-REC-3, GFX-REC-8
fn dead_pass_pixels_match_verification_and_near_misses_keep_observed_outputs() {
    for (read, partial) in [(false, false), (true, false), (false, true)] {
        let mut outputs = Vec::new();
        for verify in [false, true] {
            let mut f = fixture();
            f.m.ext.get_mut::<State>().verify_frames = verify;
            let d = f.device;
            let other = f.render_target(16, 12, 21);
            clear(&mut f, 0xff112233);
            let draw = draw(&mut f);
            record_draw(&mut f, draw);
            f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, other]);
            if read {
                let owner = id(&mut f);
                let source = Some(device_of(&f, d)).unwrap().chain.back_buffer.unwrap();
                let destination =
                    f.m.ext
                        .get::<State>()
                        .com
                        .identity::<Payload>(&f.m.sys.objects, other.into())
                        .unwrap();
                let target = f.target(other);
                let image = f.image(f.back);
                let rectangle = Rect {
                    x: 0,
                    y: 0,
                    w: 16,
                    h: 12,
                };
                let result = crate::run_service_with(&mut env(&mut f), |e| {
                    record(
                        e,
                        owner,
                        Operation::Copy {
                            source: image,
                            mapping: adv_device::gpu::BlitMapping::between(rectangle, rectangle),
                            destination: target,
                            region: rectangle,
                            filter: Filter::Nearest,
                            resources: [source, destination],
                            levels: [0; 2],
                        },
                    )
                });
                assert_eq!(f.finish(result), 0);
            } else {
                clear(&mut f, 0xff334455);
            }
            let back = f.back;
            f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, back]);
            if partial {
                let viewport = f.packet(adv_abi::types::D3DVIEWPORT9 {
                    X: 0,
                    Y: 0,
                    Width: 15,
                    Height: 12,
                    MinZ: 0.,
                    MaxZ: 1.,
                });
                f.okay("IDirect3DDevice9::SetViewport", &[d, viewport]);
            }
            clear(&mut f, 0xff667788);
            present(&mut f);
            if !verify && !read && !partial {
                assert_eq!(stats(&f).draws, 0);
            } else {
                assert!(stats(&f).draws > 0);
            }
            assert_eq!(f.m.ext.get::<State>().frames.verification_mismatches, 0);
            #[cfg(feature = "d3d9-counters")]
            assert_eq!(
                f.m.ext.get::<State>().frames.eliminated_passes,
                u64::from(!verify && !read && !partial)
            );
            let back = f.target(f.back).image;
            let other = f.target(other).image;
            outputs.push((f.pixels(&back), f.pixels(&other)));
        }
        assert_eq!(outputs[0], outputs[1], "read={read}, partial={partial}");
    }
}
fn clear(f: &mut Fixture, color: u32) {
    f.okay(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, color, 1f32.to_bits(), 0],
    );
}
fn flush(f: &mut Fixture, reason: Reason) -> Outcome {
    let owner = id(f);
    crate::run_service_with(&mut env(f), |e| {
        barrier(e, owner, reason, |_| ServiceOutcome::Return(0))
    })
}
fn draw(f: &mut Fixture) -> fixed::Draw {
    let target = f.target(f.back);
    fixed::Draw {
        target,
        image: None,
        vertices: vec![
            Vertex {
                position: [-1., -1., 0., 1.],
                color: [0.25; 4],
                uv: [0.; 2],
            },
            Vertex {
                position: [1., -1., 0., 1.],
                color: [0.25; 4],
                uv: [0.; 2],
            },
            Vertex {
                position: [-1., 1., 0., 1.],
                color: [0.25; 4],
                uv: [0.; 2],
            },
        ]
        .into(),
        texcoords: None,
        state: DrawState::new(16, 12),
        raster_key: None,
        programmable: None,
        recording_key: 0,
        program_key: 0,
        fixed_vertex: None,
    }
}
fn record_draw(f: &mut Fixture, d: fixed::Draw) {
    let owner = id(f);
    assert!(matches!(
        f.m.with_service_env(|e| record(e, owner, Operation::Draw(d))),
        ServiceOutcome::Return(0)
    ));
}

#[cfg(feature = "d3d9-counters")]
#[test]
// spec: GFX-REC-3, GFX-REC-8
fn authored_recording_work_counts() {
    let mut f = fixture();
    for _ in 0..3 {
        let d = draw(&mut f);
        record_draw(&mut f, d);
    }
    let count = f.m.ext.get::<State>().frames;
    assert_eq!(count.recorded_draws, 3);
    assert!(count.recorded_draw_bytes >= 3 * 3 * std::mem::size_of::<Vertex>() as u64);
    eprintln!("{}", count.work_report());
    let result = flush(&mut f, Reason::Readback);
    assert_eq!(f.finish(result), 0);
    let image = f.target(f.back).image;
    let pixels = f.pixels(&image);
    assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[0] != 0));
}
fn stats(f: &Fixture) -> Stats {
    f.m.ext.get::<State>().gpu.as_ref().unwrap().stats()
}

// spec: GFX-REC-1 GFX-REC-2
#[test]
fn equal_full_clear_frames_skip_gpu_and_publication_but_complete_each_guest_frame() {
    let mut f = fixture();
    let initial = stats(&f);
    clear(&mut f, 0xff123456);
    assert_eq!(stats(&f), initial);
    present(&mut f);
    let once = stats(&f);
    for _ in 0..3 {
        clear(&mut f, 0xff123456);
        present(&mut f);
    }
    assert_eq!(stats(&f), once);
    let p = f.m.ext.get::<Presents>();
    assert_eq!(p.published, [1]);
    assert_eq!(p.serial, 4);
    assert_eq!(f.m.sys.frame, 4);
    let counts = f.m.ext.get::<State>().frames;
    assert_eq!(counts.recorded_commands, 4);
    assert_eq!(counts.eliminated_frames, 3);
    assert_eq!(counts.flushes[Reason::Present as usize], 4);
    clear(&mut f, 0xffabcdef);
    present(&mut f);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 5]);
    // The first present has no previous presentation; the new full clear
    // changes the whole surface by analysis.
    assert_eq!(f.m.ext.get::<State>().frames.whole, [0, 1, 0, 1]);
    let back = f.image(f.back);
    assert_eq!(&f.pixels(&back)[..4], &[0xef, 0xcd, 0xab, 0xff]);
}

// spec: GFX-REC-1
#[test]
fn queued_offscreen_edits_stage_only_the_locked_pixels() {
    let mut f = fixture();
    let surface = f.surface(256, 128, 21, 0);
    let owner = id(&mut f);
    let full = f.lock(surface, 0, 0);
    f.m.cpu.write_u32(full.pBits, 1).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
    let rect = f.packet([100i32, 5, 101, 8]);
    for value in [2, 3] {
        let locked = f.lock(surface, rect, 0);
        f.m.cpu.write_u32(locked.pBits, value).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
        let Operation::Upload {
            pixels: Pixels::Staged(staged, _),
            ..
        } = frame_of(&mut f, owner).commands().last().unwrap()
        else {
            panic!("expected a staged upload");
        };
        assert_eq!((staged.pitch(), staged.len()), (4, 12));
    }
}

// spec: GFX-REC-5
#[test]
fn readback_prediction_requires_a_repeated_sequence() {
    let mut f = Recording::default();
    let a = Content((1, 0), 0, 0);
    let b = Content((2, 0), 0, 0);
    for (target, size, prediction) in [
        (a, 10, None),
        (b, 20, None),
        (a, 12, None),
        (b, 22, Some((a, 12))),
        (a, 14, Some((b, 22))),
    ] {
        f.first_readback = Some((target, size));
        f.predict_readback();
        assert_eq!(
            f.predicted_readback
                .as_ref()
                .map(|s| (s.target, s.expected)),
            prediction
        );
    }
    f.predict_readback();
    assert!(f.predicted_readback.is_none());
}

// spec: GFX-REC-1, GFX-REC-2, GFX-REC-5
#[test]
fn readback_uploads_do_not_repeatedly_drain_pending_draws() {
    for intervening in [false, true] {
        let mut f = fixture();
        let surface = f.surface(256, 64, 21, 0);
        let system = f.surface(16, 12, 22, 2);
        f.lock(surface, 0, 0);
        f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
        clear(&mut f, 0xff112233);
        f.okay(
            "IDirect3DDevice9::GetRenderTargetData",
            &[f.device, f.back, system],
        );
        f.lock(system, 0, 0);
        f.okay("IDirect3DSurface9::UnlockRect", &[system]);
        if intervening {
            let d = draw(&mut f);
            record_draw(&mut f, d);
        }
        let rect = f.packet([0i32, 0, 1, 1]);
        for n in 1..=8 {
            let part = f.lock(surface, rect, 0);
            f.m.cpu.write_u32(part.pBits, n).unwrap();
            f.okay("IDirect3DSurface9::UnlockRect", &[surface]);
        }
        assert_eq!(
            f.m.ext.get::<State>().frames.flushes[Reason::Handoff as usize],
            u64::from(!intervening)
        );
        let image = f.image(surface);
        assert_eq!(&f.pixels(&image)[..4], &8u32.to_le_bytes());
    }
}

// spec: GFX-REC-1, GFX-REC-2, GFX-REC-5
#[test]
fn readback_hands_off_the_changed_pass_and_keeps_the_next_target_queued() {
    for batches in [1, 2] {
        check_readback_tail(batches);
    }
}

fn check_readback_tail(batches: usize) {
    let mut f = fixture();
    let system = f.surface(16, 12, 22, 2);
    let other = f.render_target(16, 12, 21);
    let owner = id(&mut f);
    for (color, early) in [(0xff112233, false), (0xff445566, false), (0xff778899, true)] {
        if early {
            // An unrelated pass has already committed some of this frame.
            f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, other]);
            clear(&mut f, 0xff001122);
            assert!(matches!(flush(&mut f, Reason::Wait), Outcome::Return(0)));
            f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, f.back]);
        }
        clear(&mut f, color);
        let d = draw(&mut f);
        record_draw(&mut f, d);
        f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, other]);
        clear(&mut f, 0xff000000);
        let recording = frame_of(&mut f, owner);
        assert_eq!(recording.core.partial, early);
        assert_eq!(recording.core.commands.len(), if early { 1 } else { 3 });
        f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, f.back]);
        let batch = adv_device::gpu::Gpu::RECORDING_BATCH;
        for _ in 0..=batch * batches {
            let d = draw(&mut f);
            record_draw(&mut f, d);
        }
        // A second submission is useful only for a multi-batch tail. Both
        // paths leave the unrelated clear and the last draw for the barrier.
        if early {
            let recording = frame_of(&mut f, owner);
            assert_eq!(recording.core.commands.len(), 2);
            let prediction = recording.predicted_readback.as_ref().unwrap();
            assert_eq!(prediction.resubmitted, batches > 1);
        }
        f.okay(
            "IDirect3DDevice9::GetRenderTargetData",
            &[f.device, f.back, system],
        );
        let locked = f.lock(system, 0, 0);
        assert_eq!(
            f.m.cpu.read_u32(locked.pBits + (16 * 12 - 1) * 4).unwrap(),
            color
        );
        f.okay("IDirect3DSurface9::UnlockRect", &[system]);
        present(&mut f);
    }
}

// spec: GFX-REC-1, GFX-REC-2, GFX-REC-4, GFX-REC-5
#[test]
fn only_changed_readback_prefixes_submit_before_the_last_draw() {
    let mut f = fixture();
    let system = f.surface(16, 12, 22, 2);
    let flushes = |f: &Fixture| f.m.ext.get::<State>().frames.flushes[Reason::Readback as usize];
    for (color, early, total, handoffs) in [
        (0xff000000, 0, 1, 0),
        (0xff123456, 1, 2, 0),
        (0xffabcdef, 2, 3, 1),
        (0xffabcdef, 3, 3, 1),
    ] {
        clear(&mut f, color);
        for _ in 0..3 {
            let mut d = draw(&mut f);
            std::sync::Arc::make_mut(&mut d.vertices)[1].position[0] = -0.5;
            record_draw(&mut f, d);
        }
        let owner = id(&mut f);
        let bounds = frame_of(&mut f, owner).core.damage.write_bounds(3).unwrap();
        assert_eq!(bounds.w, if early == 2 { 16 } else { 5 });
        assert_eq!(flushes(&f), early);
        assert_eq!(
            f.m.ext.get::<State>().frames.flushes[Reason::Handoff as usize],
            handoffs
        );
        f.okay(
            "IDirect3DDevice9::GetRenderTargetData",
            &[f.device, f.back, system],
        );
        let locked = f.lock(system, 0, 0);
        let mut bytes = [0; 16 * 12 * 4];
        f.m.cpu.read(locked.pBits, &mut bytes).unwrap();
        assert!(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[..3] == color.to_le_bytes()[..3])
        );
        f.okay("IDirect3DSurface9::UnlockRect", &[system]);
        assert_eq!(flushes(&f), total);
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
}

// spec: GFX-REC-1
#[test]
fn render_target_readback_and_gpu_lock_flush_prior_draws() {
    let mut f = fixture();
    clear(&mut f, 0xff123456);
    let d = draw(&mut f);
    record_draw(&mut f, d);
    let system = f.surface(16, 12, 22, 2);
    f.okay(
        "IDirect3DDevice9::GetRenderTargetData",
        &[f.device, f.back, system],
    );
    let locked = f.lock(system, 0, 0);
    let mut bytes = vec![0; 16 * 12 * 4];
    f.m.cpu.read(locked.pBits, &mut bytes).unwrap();
    assert!(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|v| v[..3] == [64, 64, 64])
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[system]);
    let default = f.surface(16, 12, 21, 0);
    let target = f.target(default);
    let owner = id(&mut f);
    let resource = {
        let e = env(&mut f);
        e.ext
            .get::<State>()
            .com
            .identity::<Payload>(&e.sys.objects, default.into())
            .unwrap()
    };
    let op = Operation::Upload {
        resource,
        level: None,
        target,
        pixels: Pixels::Host(Arc::new(vec![7; 16 * 12 * 4]), UploadKey::Admission(1)),
        pitch: 64,
        rectangle: Rect {
            x: 0,
            y: 0,
            w: 16,
            h: 12,
        },
        guest: None,
    };
    assert!(matches!(
        f.m.with_service_env(|e| record(e, owner, op)),
        ServiceOutcome::Return(0)
    ));
    let locked = f.lock(default, 0, 0);
    let mut pixel = [0; 4];
    f.m.cpu.read(locked.pBits, &mut pixel).unwrap();
    assert_eq!(pixel, [7; 4]);
    assert!(f.m.ext.get::<State>().frames.flushes[Reason::Readback as usize] > 0);
    assert!(f.m.ext.get::<State>().frames.flushes[Reason::Lock as usize] > 0);
}

// spec: GFX-REC-1, GFX-REC-2, GFX-REC-7
#[test]
fn repeated_programmable_frame_keeps_captures_without_backend_packing() {
    let mut f = fixture();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let d = f.device;
    let shader = f.packet([0xffff0200u32, 0x02000001, 0x800f0800, 0xa0e40000, 0xffff]);
    let output = f.packet(0u32);
    f.okay("IDirect3DDevice9::CreatePixelShader", &[d, shader, output]);
    let shader = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetPixelShader", &[d, shader]);
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 22, 1]);
    let color = f.packet([0.25f32, 0.5, 0.75, 1.]);
    f.okay(
        "IDirect3DDevice9::SetPixelShaderConstantF",
        &[d, 0, color, 1],
    );
    for _repeated in [false, true] {
        let vertices = f.packet([
            [
                1f32.to_bits(),
                1f32.to_bits(),
                0,
                1f32.to_bits(),
                0xffffffff,
            ],
            [
                15f32.to_bits(),
                1f32.to_bits(),
                0,
                1f32.to_bits(),
                0xffffffff,
            ],
            [
                1f32.to_bits(),
                11f32.to_bits(),
                0,
                1f32.to_bits(),
                0xffffffff,
            ],
        ]);
        clear(&mut f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 4, 1, vertices, 20],
        );
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        let owner = id(&mut f);
        let (bytes, constants) = {
            let recording = frame_of(&mut f, owner);
            let Operation::Draw(draw) = recording.commands().last().unwrap() else {
                panic!()
            };
            let p = draw.programmable.as_ref().unwrap();
            (p.streams[0].bytes.clone(), p.pixel_constants.clone())
        };
        let retained = bytes.retained_bytes();
        assert_eq!(constants.retained_bytes(), 16);
        // Guest memory can change immediately after synchronous capture.
        f.m.cpu.write(vertices, &[0; 60]).unwrap();
        present(&mut f);
        assert_eq!(constants.retained_bytes(), 16);
        assert_eq!(bytes.retained_bytes(), retained);
    }
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
    assert_eq!(f.m.ext.get::<Presents>().published, [1]);
    let back = f.image(f.back);
    assert_ne!(&f.pixels(&back)[(2 * 16 + 2) * 4..][..3], &[0, 0, 0]);
}

// spec: GFX-REC-2
#[test]
fn accumulating_overlays_and_changed_uploads_are_not_eliminated() {
    let mut f = fixture();
    for _ in 0..2 {
        let mut d = draw(&mut f);
        d.state.blend = Some(Blend {
            source: Factor::One,
            destination: Factor::One,
            operation: BlendOp::Add,
        });
        record_draw(&mut f, d);
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 0);
    let source = f.surface(16, 12, 21, 0);
    for byte in [128, 128, 129] {
        let locked = f.lock(source, 0, 0);
        f.m.cpu
            .write(locked.pBits, &vec![byte; 16 * 12 * 4])
            .unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[source]);
        clear(&mut f, 0xff000000);
        f.okay(
            "IDirect3DDevice9::StretchRect",
            &[f.device, source, 0, f.back, 0, 0],
        );
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
    assert_eq!(f.m.ext.get::<Presents>().published.len(), 4);
    let frame = f.m.ext.get::<Presents>().latest.as_ref().unwrap().clone();
    let pixels = frame.pixels(f.m.ext.get_mut::<State>().gpu.as_mut().unwrap());
    assert_eq!(&pixels[..3], &[129; 3]);
}

// spec: GFX-REC-3
#[test]
fn verification_executes_repeats_async_and_counts_real_pixel_mismatches() {
    let mut f = fixture();
    f.m.ext.get_mut::<State>().verify_frames = true;
    for _ in 0..2 {
        clear(&mut f, 0xff123456);
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 2]);
    assert_eq!(stats(&f).readbacks, 2);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 0);
    assert_eq!(f.m.ext.get::<State>().frames.verification_mismatches, 0);
    // Corrupt the retained reference only: the diagnostic must detect it, rather
    // than merely asserting that two copies of its own hash agree.
    let owner = id(&mut f);
    let pointer = f.device;
    Some(device_of_mut(&mut f, pointer))
        .unwrap()
        .chain
        .verified
        .as_mut()
        .unwrap()
        .2[0] ^= 1;
    clear(&mut f, 0xff123456);
    present(&mut f);
    assert_eq!(f.m.ext.get::<State>().frames.verification_mismatches, 1);
    assert!(frame_of(&mut f, owner).readback.is_none());
    assert!(f.m.ext.get::<State>().pending.is_empty());
}

// spec: GFX-REC-1
#[test]
fn invalid_commands_return_synchronously_and_device_loss_is_sticky_until_reset() {
    let mut f = fixture();
    let pause = adv_device::gpu::test_support::pause_submissions(
        f.m.ext.get::<State>().gpu.as_ref().unwrap(),
    )
    .unwrap();
    let invalid = f.call(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0, f32::NAN.to_bits(), 0],
    );
    // Z is unused by color-only Clear, preserving the native return value.
    assert!(matches!(invalid, Outcome::Return(0)));
    let mut d = draw(&mut f);
    d.state.viewport.width = 32.;
    let owner = id(&mut f);
    assert!(matches!(
        f.m.with_service_env(|e| record(e, owner, Operation::Draw(d))),
        ServiceOutcome::Return(INVALID)
    ));
    drop(pause);
    f.m.ext.get_mut::<Presents>().fail = true;
    let outcome = f.call("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0]);
    assert_eq!(f.finish(outcome), DEVICE_LOST);
    let pointer = f.device;
    assert!(Some(device_of(&f, pointer)).unwrap().gpu_lost);
    let outcome = f.call("IDirect3DDevice9::TestCooperativeLevel", &[f.device]);
    assert_eq!(f.finish(outcome), DEVICE_LOST);
}

// spec: GFX-REC-1
#[test]
fn command_and_byte_limits_flush_complete_ordered_work_and_disable_partial_frame_elision() {
    let mut f = fixture();
    let pause = adv_device::gpu::test_support::pause_submissions(
        f.m.ext.get::<State>().gpu.as_ref().unwrap(),
    )
    .unwrap();
    for _ in 0..4095 {
        clear(&mut f, 0xff123456)
    }
    assert_eq!(stats(&f).submissions, 0);
    let outcome = f.call(
        "IDirect3DDevice9::Clear",
        &[f.device, 0, 0, 1, 0xff123456, 1f32.to_bits(), 0],
    );
    assert!(matches!(outcome, Outcome::Block { .. }));
    drop(pause);
    assert_eq!(f.finish(outcome), 0);
    assert_eq!(f.m.ext.get::<State>().frames.submissions, 4096);
    let owner = id(&mut f);
    assert!(frame_of(&mut f, owner).core.commands.is_empty());
    present(&mut f);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 0);
    // Seed the accumulated byte count near its bound without allocating a huge
    // fixture; the next real vertex payload must trigger exactly one flush.
    frame_of(&mut f, owner).core.set_bytes(64 * 1024 * 1024 - 1);
    let d = draw(&mut f);
    record_draw(&mut f, d);
    assert!(frame_of(&mut f, owner).core.commands.is_empty());
    assert_eq!(
        f.m.ext.get::<State>().frames.flushes[Reason::Limit as usize],
        2
    );
}

// spec: GFX-REC-1, GFX-REC-4, GFX-REC-5
#[test]
fn suspended_rectangle_clear_keeps_its_original_outputs() {
    let mut f = fixture();
    let d = f.device;
    let owner = id(&mut f);
    let other = f.render_target(16, 12, 21);
    let areas = f.packet([[0i32, 0, 8, 12], [8, 0, 16, 12]]);
    frame_of(&mut f, owner).force_limit();
    let pause =
        test_support::pause_submissions(f.m.ext.get::<State>().gpu.as_ref().unwrap()).unwrap();
    let result = f.call(
        "IDirect3DDevice9::Clear",
        &[d, 2, areas, 1, 0xffff0000, 0, 0],
    );
    assert!(matches!(result, Outcome::Block { .. }));
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, other]);
    drop(pause);
    assert_eq!(f.finish(result), 0);
    let other = f.m.with_service_env(|e| {
        let other = e
            .ext
            .get::<State>()
            .com
            .identity::<Payload>(&e.services.objects, other.into())
            .unwrap();
        key::content(e, other, None, 0)
    });
    assert!(frame_of(&mut f, owner).core.contents.get(&other).is_none());
    let image = f.image(f.back);
    assert_eq!(f.pixels(&image), [0, 0, 255, 255].repeat(16 * 12));
}

// spec: GFX-REC-4
#[test]
fn clear_rectangles_intersect_the_scissor_without_clearing_between_them() {
    let mut f = fixture();
    let d = f.device;
    clear(&mut f, 0xff000000);
    let bounds = f.packet([2i32, 1, 10, 6]);
    let areas = f.packet([[-1i32, 0, 4, 3], [8, 4, 12, 7], [0, 9, 10, 11]]);
    f.okay("IDirect3DDevice9::SetScissorRect", &[d, bounds]);
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 174, 1]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[d, 3, areas, 1, 0xffff0000, 0, 0],
    );
    let outside = f.packet([16i32, 0, 17, 1]);
    f.okay("IDirect3DDevice9::SetScissorRect", &[d, outside]);
    clear(&mut f, 0xff00ff00);
    let image = f.image(f.back);
    let pixels = f.pixels(&image);
    for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i % 16, i / 16);
        let red = (2..4).contains(&x) && (1..3).contains(&y)
            || (8..10).contains(&x) && (4..6).contains(&y);
        assert_eq!(*p, [0, 0, if red { 255 } else { 0 }, 255]);
    }
}

// spec: GFX-REC-2, GFX-SHADER-4
#[test]
fn fixed_key_cache_tracks_setters_stateblock_apply_and_reset_between_draws() {
    fn check(f: &mut Fixture) -> (u128, u128) {
        let pointer = f.device;
        let (fresh, expected) = {
            let d = device_of(f, pointer);
            let hot = d.hot.borrow();
            let fresh = hot.fixed.fingerprint();
            assert_eq!(hot.fixed.key(), fresh);
            let empty = xxhash_rust::xxh3::Xxh3::new().digest128();
            let mut uncached = hot.fixed.clone();
            uncached.invalidate_key();
            let bound = [hot.texture.is_some(), hot.shaders.textures[1].is_some()];
            let expected = hash((
                uncached.draw_key(Some(bound)),
                hot.shaders.vertex,
                hot.shaders.pixel,
                hot.buffers.declaration,
                empty,
                empty,
            ));
            (fresh, expected)
        };
        assert_eq!(draw_key(&mut env(f), pointer), expected);
        assert_eq!(draw_key(&mut env(f), pointer), expected);
        (fresh, expected)
    }
    fn changed(f: &mut Fixture, old: &mut (u128, u128)) {
        let new = check(f);
        assert_ne!(new.0, old.0);
        assert_ne!(new.1, old.1);
        *old = new;
    }
    let mut f = fixture();
    check(&mut f);
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    f.okay("IDirect3DDevice9::BeginScene", &[d]);
    let vertices = f.packet([
        [0f32.to_bits(), 0, 0, 1f32.to_bits(), 0xffffffff],
        [8f32.to_bits(), 0, 0, 1f32.to_bits(), 0xffffffff],
        [0, 8f32.to_bits(), 0, 1f32.to_bits(), 0xffffffff],
    ]);
    let draw = |f: &mut Fixture| {
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 4, 1, vertices, 20],
        );
    };
    draw(&mut f);
    let mut old = check(&mut f);
    let original = old;
    for args in [[d, 0, 1, 2], [d, 2, 2, 1]] {
        f.okay("IDirect3DDevice9::SetTextureStageState", &args);
        let new = check(&mut f);
        assert_ne!(new.0, old.0);
        assert_eq!(new.1, old.1);
        old = new;
    }
    f.okay("IDirect3DDevice9::SetTextureStageState", &[d, 0, 1, 4]);
    f.okay("IDirect3DDevice9::SetTextureStageState", &[d, 2, 2, 2]);
    assert_eq!(check(&mut f), original);
    old = original;
    let output = f.packet(0u32);
    f.okay("IDirect3DDevice9::CreateStateBlock", &[d, 1, output]);
    let block = f.m.cpu.read_u32(output).unwrap();
    let matrix = f.packet([
        1f32, 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0.25, 0., 0., 1.,
    ]);
    let viewport = f.packet(adv_abi::types::D3DVIEWPORT9 {
        Width: 15,
        Height: 12,
        MaxZ: 1.,
        ..adv_abi::types::D3DVIEWPORT9::default()
    });
    let scissor = f.packet(RECT {
        left: 1,
        top: 0,
        right: 15,
        bottom: 12,
    });
    let plane = f.packet([1f32, 0., 0., 0.]);
    for (method, args) in [
        ("SetRenderState", vec![d, 22, 1]),
        ("SetTextureStageState", vec![d, 0, 2, 0]),
        ("SetSamplerState", vec![d, 0, 1, 3]),
        ("SetSamplerState", vec![d, 1, 1, 3]),
        ("SetTransform", vec![d, 256, matrix]),
        ("SetViewport", vec![d, viewport]),
        ("SetScissorRect", vec![d, scissor]),
        ("SetClipPlane", vec![d, 0, plane]),
    ] {
        f.okay(&format!("IDirect3DDevice9::{method}"), &args);
        draw(&mut f);
        changed(&mut f, &mut old);
    }
    f.okay("IDirect3DStateBlock9::Apply", &[block]);
    draw(&mut f);
    changed(&mut f, &mut old);
    assert_eq!(old, original);
    f.okay("IDirect3DStateBlock9::Release", &[block]);
    f.okay("IDirect3DDevice9::EndScene", &[d]);
    let parameters = Some(device_of(&f, d)).unwrap().chain.parameters;
    let parameters = f.packet(parameters);
    f.okay("IDirect3DDevice9::Reset", &[d, parameters]);
    changed(&mut f, &mut old);
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    f.okay("IDirect3DDevice9::BeginScene", &[d]);
    draw(&mut f);
    assert_eq!(check(&mut f), original);
}

// spec: GFX-REC-2
#[test]
fn fingerprints_cover_every_fixed_and_raster_field_including_float_bits() {
    let fixed = fixed::state_map::defaults(Dialect::D3D9, 16, 12);
    let original = fixed.fingerprint();
    macro_rules! fixed_change {
        ($body:expr) => {{
            let mut changed = fixed.clone();
            ($body)(&mut changed);
            assert_ne!(changed.fingerprint(), original);
        }};
    }
    fixed_change!(|f: &mut fixed::Fixed| f.fvf ^= 1);
    for n in fixed.render.keys() {
        fixed_change!(|f: &mut fixed::Fixed| *f.render.get_mut(n).unwrap() ^= 1);
    }
    for n in fixed.stage.keys() {
        fixed_change!(|f: &mut fixed::Fixed| *f.stage.get_mut(n).unwrap() ^= 1);
    }
    for slot in 0..8 {
        for n in fixed.stage_slots[slot].keys() {
            fixed_change!(|f: &mut fixed::Fixed| *f.stage_slots[slot].get_mut(n).unwrap() ^= 1);
        }
    }
    for n in fixed.sampler.keys() {
        fixed_change!(|f: &mut fixed::Fixed| *f.sampler.get_mut(n).unwrap() ^= 1);
    }
    for slot in 0..20 {
        for n in fixed.sampler_slots[slot].keys() {
            fixed_change!(|f: &mut fixed::Fixed| *f.sampler_slots[slot].get_mut(n).unwrap() ^= 1);
        }
    }
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.rect.x += 1);
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.rect.y += 1);
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.rect.w += 1);
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.rect.h += 1);
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.min_depth = -0.0);
    fixed_change!(|f: &mut fixed::Fixed| f.viewport.max_depth = 0.5);
    fixed_change!(|f: &mut fixed::Fixed| {
        f.scissor.x += 1;
        f.scissor.w -= 1;
    });
    fixed_change!(|f: &mut fixed::Fixed| {
        f.scissor.y += 1;
        f.scissor.h -= 1;
    });
    fixed_change!(|f: &mut fixed::Fixed| f.scissor.w += 1);
    fixed_change!(|f: &mut fixed::Fixed| f.scissor.h += 1);
    for m in 0..3 {
        for n in 0..16 {
            fixed_change!(|f: &mut fixed::Fixed| f.transforms[m][n] =
                f32::from_bits(f.transforms[m][n].to_bits() ^ 1));
        }
    }
    for m in 0..6 {
        for n in 0..4 {
            fixed_change!(|f: &mut fixed::Fixed| f.clip_planes[m][n] =
                f32::from_bits(0x7fc00000 + n as u32 + 1));
        }
    }
    let state = DrawState::new(16, 12);
    let original = key::raster(state);
    macro_rules! raster_change {
        ($field:ident,$value:expr) => {{
            let mut changed = state;
            changed.$field = $value;
            assert_ne!(key::raster(changed), original, stringify!($field));
        }};
    }
    raster_change!(topology, Topology::Points);
    raster_change!(last_pixel, false);
    raster_change!(cull, Cull::Clockwise);
    let blend = Blend {
        source: Factor::One,
        destination: Factor::One,
        operation: BlendOp::Add,
    };
    raster_change!(blend, Some(blend));
    raster_change!(alpha_blend, Some(blend));
    raster_change!(depth, Some(Compare::Always));
    raster_change!(depth_write, true);
    raster_change!(stencil_reference, 1);
    let face = StencilFace {
        compare: Compare::Always,
        fail: StencilOp::Keep,
        depth_fail: StencilOp::Keep,
        pass: StencilOp::Keep,
    };
    raster_change!(
        stencil,
        Some(Stencil {
            front: face,
            back: face,
            read_mask: 255,
            write_mask: 255
        })
    );
    for n in 0..6 {
        let mut changed = state;
        let v = &mut changed.viewport;
        match n {
            0 => v.x = -0.0,
            1 => v.y = -0.0,
            2 => v.width = 15.,
            3 => v.height = 11.,
            4 => v.minimum_depth = -0.0,
            _ => v.maximum_depth = 0.5,
        };
        assert_ne!(key::raster(changed), original);
    }
    raster_change!(
        scissor,
        Some(Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1
        })
    );
    for n in 0..7 {
        let mut changed = state;
        let s = &mut changed.sampler;
        match n {
            0 => s.min = Filter::Linear,
            1 => s.mag = Filter::Linear,
            2 => s.mip = Some(Filter::Nearest),
            3 => s.first_level = 1,
            4 => s.u = Address::Repeat,
            5 => s.v = Address::Repeat,
            _ => s.border_color = 1,
        };
        assert_ne!(key::raster(changed), original);
    }
    raster_change!(texture_op, TextureOp::Multiply);
    raster_change!(alpha_texture_op, TextureOp::Multiply);
    raster_change!(color_write, 7);
    raster_change!(alpha_test, Compare::Less);
    raster_change!(alpha_reference, -0.0);
    // Nested Hash-derived blend/stencil fields also remain individually covered.
    let mut s = state;
    s.blend = Some(blend);
    s.alpha_blend = Some(blend);
    s.stencil = Some(Stencil {
        front: face,
        back: face,
        read_mask: 255,
        write_mask: 255,
    });
    let baseline = key::raster(s);
    for alpha in [false, true] {
        for n in 0..3 {
            let mut c = s;
            let b = if alpha {
                c.alpha_blend.as_mut().unwrap()
            } else {
                c.blend.as_mut().unwrap()
            };
            match n {
                0 => b.source = Factor::Zero,
                1 => b.destination = Factor::Zero,
                _ => b.operation = BlendOp::Subtract,
            };
            assert_ne!(key::raster(c), baseline);
        }
    }
    for n in 0..10 {
        let mut c = s;
        let t = c.stencil.as_mut().unwrap();
        match n {
            0 => t.read_mask = 127,
            1 => t.write_mask = 127,
            2 => t.front.compare = Compare::Never,
            3 => t.front.fail = StencilOp::Zero,
            4 => t.front.depth_fail = StencilOp::Zero,
            5 => t.front.pass = StencilOp::Zero,
            6 => t.back.compare = Compare::Never,
            7 => t.back.fail = StencilOp::Zero,
            8 => t.back.depth_fail = StencilOp::Zero,
            _ => t.back.pass = StencilOp::Zero,
        };
        assert_ne!(key::raster(c), baseline);
    }
}
fn fingerprint(f: &mut Fixture, d: fixed::Draw) -> u128 {
    let owner = id(f);
    let p =
        f.m.with_service_env(|e| key::prepare(e, owner, Operation::Draw(d)).unwrap());
    hash((p.key, p.reads, p.writes))
}

#[test]
// spec: GFX-REC-7
fn content_keys_keep_all_xxh3_bits_and_ignore_unused_constant_banks() {
    use std::hash::Hash;
    let input = b"recording content needs 128 bits";
    let mut expected = xxhash_rust::xxh3::Xxh3::new();
    input.hash(&mut expected);
    assert_eq!(hash(input), expected.digest128());
    assert_ne!(hash(input) >> 64, 0);
    let mut f = fixture();
    let make = |f: &mut Fixture| {
        let mut d = programmable_draw(f);
        let p = Arc::make_mut(d.programmable.as_mut().unwrap());
        p.program.constants = [adv_device::constants::ConstantUsage::default(); 2];
        for usage in &mut p.program.constants {
            for n in [3, 258, 277, 288, 296] {
                usage.set(n);
            }
        }
        d
    };
    let d = make(&mut f);
    let original = fingerprint(&mut f, d);
    for stage in 0..2 {
        for bank in 0..5 {
            for used in [false, true] {
                let mut d = make(&mut f);
                let p = Arc::make_mut(d.programmable.as_mut().unwrap());
                let c = if stage == 0 {
                    &mut p.vertex_constants
                } else {
                    &mut p.pixel_constants
                };
                match bank {
                    0 => c.floats[if used { 3 } else { 255 }][0] = -0.,
                    1 => c.integers[if used { 2 } else { 15 }][0] = 1,
                    2 => c.booleans[if used { 5 } else { 15 }][0] = 1,
                    3 => c.bump_matrix[if used { 0 } else { 7 }][0] = -0.,
                    _ => c.bump_luminance[if used { 0 } else { 7 }][0] = -0.,
                }
                assert_eq!(
                    fingerprint(&mut f, d) != original,
                    used,
                    "stage {stage}, bank {bank}"
                );
            }
        }
    }
}
fn programmable_draw(f: &mut Fixture) -> fixed::Draw {
    let mut d = draw(f);
    let mut state = d.state;
    state.texture_op = TextureOp::Texture;
    d.programmable = Some(Arc::new(ProgrammableDraw {
        instance_count: 1,
        program: Program::new(
            Arc::from("authored immutable program identity"),
            vec![false],
        ),
        streams: vec![VertexStream {
            instance: false,
            bytes: vec![0; 96].into(),
            stride: 16,
            attributes: vec![Attribute {
                location: 0,
                offset: 0,
                format: AttributeFormat::Float4,
            }],
        }],
        indices: Some(vec![0, 1, 2].into()),
        vertex_count: 6,
        vertex_constants: ConstantBlock::default().into(),
        pixel_constants: ConstantBlock::default().into(),
        textures: vec![ProgramTexture {
            image: None,
            sampler: state.sampler,
        }],
        parameters: [[0; 4]; 40],
    }));
    d.program_key = 1;
    d
}
// spec: GFX-REC-2
#[test]
fn fingerprints_cover_program_constants_streams_indices_bindings_and_raw_vertices() {
    let mut f = fixture();
    let d = programmable_draw(&mut f);
    let original = fingerprint(&mut f, d);
    macro_rules! changed {
        ($body:expr) => {{
            let mut d = programmable_draw(&mut f);
            ($body)(&mut d);
            assert_ne!(fingerprint(&mut f, d), original);
        }};
    }
    changed!(|d: &mut fixed::Draw| d.recording_key = 1);
    changed!(|d: &mut fixed::Draw| d.program_key = 2);
    let fixed = draw(&mut f);
    let fixed_key = fingerprint(&mut f, fixed);
    for n in 0..10 {
        let mut d = draw(&mut f);
        let v = &mut Arc::make_mut(&mut d.vertices)[0];
        if n < 4 {
            v.position[n] = f32::from_bits(v.position[n].to_bits() ^ 1);
        } else if n < 8 {
            v.color[n - 4] = -0.;
        } else {
            v.uv[n - 8] = -0.;
        }
        assert_ne!(fingerprint(&mut f, d), fixed_key);
    }
    let mut d = draw(&mut f);
    d.texcoords = Some((1, vec![[0.; 4]; 3].into()));
    assert_ne!(fingerprint(&mut f, d), fixed_key);
    let mut d = programmable_draw(&mut f);
    Arc::make_mut(&mut d.vertices)[0].color[0] = 0.75;
    assert_eq!(
        fingerprint(&mut f, d),
        original,
        "programmable execution reads its raw streams"
    );
    let extra = {
        let mut d = draw(&mut f);
        d.texcoords = Some((1, vec![[0.; 4]; 3].into()));
        fingerprint(&mut f, d)
    };
    for n in 0..4 {
        let mut d = draw(&mut f);
        let mut v = vec![[0.; 4]; 3];
        v[0][n] = -0.0;
        d.texcoords = Some((1, v.into()));
        assert_ne!(fingerprint(&mut f, d), extra);
    }
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap())
            .program
            .textures[0] = true
    );
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).vertex_count = 5
    );
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap())
            .indices
            .as_mut()
            .unwrap()[2] = 3
    );
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).streams[0].bytes[0] =
            1
    );
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).streams[0].stride = 0
    );
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).streams[0]
            .attributes[0]
            .location = 1
    );
    changed!(|d: &mut fixed::Draw| {
        let s = &mut Arc::make_mut(d.programmable.as_mut().unwrap()).streams[0];
        s.attributes[0].format = AttributeFormat::Float3;
        s.attributes[0].offset = 4;
    });
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).streams[0]
            .attributes[0]
            .format = AttributeFormat::Float3
    );
    for stage in 0..2 {
        for n in 0..256 * 4 {
            changed!(|d: &mut fixed::Draw| {
                let p = Arc::make_mut(d.programmable.as_mut().unwrap());
                let c = if stage == 0 {
                    &mut p.vertex_constants
                } else {
                    &mut p.pixel_constants
                };
                c.floats[n / 4][n % 4] = f32::from_bits(0x7fc00001);
            });
        }
        for n in 0..16 * 4 {
            for boolean in [false, true] {
                changed!(|d: &mut fixed::Draw| {
                    let p = Arc::make_mut(d.programmable.as_mut().unwrap());
                    let c = if stage == 0 {
                        &mut p.vertex_constants
                    } else {
                        &mut p.pixel_constants
                    };
                    if boolean {
                        c.booleans[n / 4][n % 4] = 2
                    } else {
                        c.integers[n / 4][n % 4] = 1
                    };
                });
            }
        }
        for n in 0..8 * 4 {
            for luminance in [false, true] {
                changed!(|d: &mut fixed::Draw| {
                    let p = Arc::make_mut(d.programmable.as_mut().unwrap());
                    let c = if stage == 0 {
                        &mut p.vertex_constants
                    } else {
                        &mut p.pixel_constants
                    };
                    if luminance {
                        c.bump_luminance[n / 4][n % 4] = -0.0
                    } else {
                        c.bump_matrix[n / 4][n % 4] = -0.0
                    };
                });
            }
        }
    }
    for n in 0..40 * 4 {
        changed!(
            |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).parameters
                [n / 4][n % 4] = 1
        );
    }
    let texture = f.surface(16, 12, 21, 0);
    let image = f.image(texture);
    changed!(
        |d: &mut fixed::Draw| Arc::make_mut(d.programmable.as_mut().unwrap()).textures[0].image =
            Some(image)
    );
    for n in 0..7 {
        changed!(|d: &mut fixed::Draw| {
            let s = &mut Arc::make_mut(d.programmable.as_mut().unwrap()).textures[0].sampler;
            match n {
                0 => s.min = Filter::Linear,
                1 => s.mag = Filter::Linear,
                2 => s.mip = Some(Filter::Nearest),
                3 => s.first_level = 1,
                4 => s.u = Address::Repeat,
                5 => s.v = Address::Repeat,
                _ => s.border_color = 1,
            };
        });
    }
}

// spec: GFX-REC-1 GFX-REC-2
#[test]
fn repeat_keeps_refresh_wait_and_reset_release_and_unsupported_capture_commit_commands() {
    let mut f = fixture();
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    for repeated in [false, true] {
        clear(&mut f, 0xff123456);
        let outcome = f.call("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0]);
        if !repeated {
            // Nothing holds a display slot before the first frame.
            assert!(matches!(outcome, Outcome::Return(0)));
            continue;
        }
        let Outcome::Block {
            wait: Wait::Until(at),
            then,
            ..
        } = outcome
        else {
            panic!("refresh wait required")
        };
        assert!(at > f.m.sys.clock.now_us());
        assert!(at <= f.m.sys.clock.now_us() + 16667);
        assert!(matches!(
            then(
                &mut env(&mut f),
                adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout)
            ),
            Outcome::Return(0)
        ));
    }
    assert_eq!(f.m.sys.frame, 2);
    assert_eq!(f.m.ext.get::<Presents>().published, [1]);
    clear(&mut f, 0xff112233);
    let outcome = f.call("IDirect3DDevice9::GetFrontBufferData", &[f.device, 0, 0]);
    assert!(matches!(outcome, Outcome::Return(INVALID)));
    let owner = id(&mut f);
    assert!(frame_of(&mut f, owner).core.commands.is_empty());
    assert_eq!(
        f.m.ext.get::<State>().frames.flushes[Reason::Readback as usize],
        1
    );
    let previous = f.image(f.back);
    clear(&mut f, 0xffabcdef);
    let parameters = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        BackBufferCount: 1,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        ..D3DPRESENT_PARAMETERS::default()
    });
    f.okay("IDirect3DDevice9::Reset", &[f.device, parameters]);
    let pointer = f.device;
    let back = device_of(&f, pointer).chain.back_buffer.unwrap();
    let Some(Payload::Resource(r)) =
        f.m.ext
            .get::<State>()
            .com
            .get_identity(&f.m.sys.objects, back)
    else {
        unreachable!()
    };
    f.back = r.pointer;
    assert_eq!(&f.pixels(&previous)[..4], &[0xef, 0xcd, 0xab, 0xff]);
    assert_eq!(
        f.m.ext.get::<State>().frames.flushes[Reason::Reset as usize],
        1
    );
    let final_image = f.image(f.back);
    clear(&mut f, 0xff445566);
    let outcome = f.call("IDirect3DDevice9::Release", &[f.device]);
    assert_eq!(f.finish(outcome), 0);
    assert_eq!(
        f.m.ext.get::<State>().frames.flushes[Reason::Release as usize],
        1
    );
    let mut ticket =
        f.m.ext
            .get_mut::<State>()
            .gpu
            .as_mut()
            .unwrap()
            .readback(&final_image, None)
            .unwrap();
    ticket.take_completion_job().unwrap()();
    assert_eq!(
        &ticket.poll().unwrap().unwrap()[..4],
        &[0x66, 0x55, 0x44, 0xff]
    );
}

// spec: GFX-REC-2
#[test]
fn logical_versions_include_sample_identity_and_contents_and_retire_with_resources() {
    let mut f = fixture();
    let source = f.surface(16, 12, 21, 0);
    let other = f.surface(16, 12, 21, 0);
    let owner = id(&mut f);
    let identity = |f: &mut Fixture, pointer| {
        let e = env(f);
        e.ext
            .get::<State>()
            .com
            .identity::<Payload>(&e.sys.objects, pointer)
            .unwrap()
    };
    let first = identity(&mut f, source.into());
    let second = identity(&mut f, other.into());
    let pointer = f.device;
    let baseline = draw_key(&mut env(&mut f), pointer);
    for n in 0..6 {
        let d = match f
            .m
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut f.m.sys.objects, owner)
        {
            Some(Payload::Device(d)) => d,
            _ => unreachable!(),
        };
        {
            let mut hot = d.hot.borrow_mut();
            match n {
                0 => hot.shaders.vertex = Some(first),
                1 => hot.shaders.pixel = Some(first),
                2 => hot.buffers.declaration = Some(first),
                3 => hot.shaders.vertex_constants.floats[0][0] = -0.0,
                4 => hot.shaders.pixel_constants.integers[0][0] = 1,
                _ => hot.shaders.pixel_constants.booleans[0] = 2,
            };
        }
        assert_eq!(
            draw_key(&mut env(&mut f), pointer) != baseline,
            n < 3,
            "unbound shaders cannot observe constant registers"
        );
        if let Some(Payload::Device(d)) =
            f.m.ext
                .get::<State>()
                .com
                .get_identity_mut(&mut f.m.sys.objects, owner)
        {
            let mut hot = d.hot.borrow_mut();
            hot.shaders = shaders::Bindings::default();
            hot.buffers = buffers::Bindings::default();
        }
    }
    let mut keys = Vec::new();
    for resource in [first, second] {
        if let Some(Payload::Device(d)) =
            f.m.ext
                .get::<State>()
                .com
                .get_identity_mut(&mut f.m.sys.objects, owner)
        {
            let mut hot = d.hot.borrow_mut();
            hot.texture = Some(resource);
            hot.versions[12] += 1;
        }
        clear(&mut f, 0xff000000);
        let mut d = draw(&mut f);
        d.image = Some(f.image(if resource == first { source } else { other }));
        record_draw(&mut f, d);
        keys.push(frame_of(&mut f, owner).core.command_identities.clone());
        present(&mut f);
    }
    assert_ne!(keys[0], keys[1]);
    if let Some(Payload::Device(d)) =
        f.m.ext
            .get::<State>()
            .com
            .get_identity_mut(&mut f.m.sys.objects, owner)
    {
        let mut hot = d.hot.borrow_mut();
        hot.texture = None;
        hot.versions[12] += 1;
    }
    let locked = f.lock(source, 0, 0);
    f.m.cpu.write(locked.pBits, &vec![64; 16 * 12 * 4]).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[source]);
    present(&mut f);
    assert!(
        frame_of(&mut f, owner)
            .core
            .contents
            .keys()
            .any(|k| k.0 == first.key())
    );
    let outcome = f.call("IDirect3DSurface9::Release", &[source]);
    assert_eq!(f.finish(outcome), 0);
    assert!(
        !frame_of(&mut f, owner)
            .core
            .contents
            .keys()
            .any(|k| k.0 == first.key())
    );
}

// spec: GFX-REC-2
#[test]
fn another_front_publication_prevents_eliding_an_unchanged_device_frame() {
    let mut f = fixture();
    clear(&mut f, 0xff123456);
    present(&mut f);
    let gpu = f.m.ext.get_mut::<State>().gpu.as_mut().unwrap();
    let other = gpu.target(16, 12, false).unwrap();
    gpu.clear(&other, Some([0., 0., 1., 1.]), None).unwrap();
    let snapshot = test_support::present(gpu, &other.image, None, 2).unwrap();
    let p = f.m.ext.get_mut::<Presents>();
    p.serial = 2;
    p.latest = Some(snapshot);
    p.published.push(2);
    clear(&mut f, 0xff123456);
    present(&mut f);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 2, 3]);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 0);
    let frame = f.m.ext.get::<Presents>().latest.as_ref().unwrap().clone();
    super::super::tests::flush_recordings(&mut env(&mut f));
    assert_eq!(
        &frame.pixels(f.m.ext.get_mut::<State>().gpu.as_mut().unwrap())[..4],
        &[0x56, 0x34, 0x12, 0xff]
    );
}

// spec: GFX-REC-1
#[test]
fn execution_time_device_failure_is_deferred_to_cooperative_level_and_present() {
    let mut f = fixture();
    clear(&mut f, 0xff123456);
    let gpu = f.m.ext.get_mut::<State>().gpu.as_mut().unwrap();
    test_support::destroy(gpu);
    let _ = gpu.poll();
    let outcome = flush(&mut f, Reason::Readback);
    assert_eq!(f.finish(outcome), 0, "flush defers device loss");
    let owner = id(&mut f);
    assert!(frame_of(&mut f, owner).core.commands.is_empty());
    let outcome = f.call("IDirect3DDevice9::TestCooperativeLevel", &[f.device]);
    assert_eq!(f.finish(outcome), DEVICE_LOST);
    let outcome = f.call("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0]);
    assert_eq!(f.finish(outcome), DEVICE_LOST);
    assert!(f.m.ext.get::<Presents>().published.is_empty());
}

// spec: GFX-REC-1 GFX-REC-3
#[test]
fn cancelling_verification_releases_the_map_and_never_republishes_its_completed_present() {
    use adv_sync::background::{Priority, Task};
    let mut f = fixture();
    f.m.ext.get_mut::<State>().verify_frames = true;
    // Stall the worker using a real queued task, so the diagnostic fence cannot
    // complete until after cancellation. GPU work stays on the normal backend.
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let (ready, started) = std::sync::mpsc::channel();
    let sender = f.m.ext.get::<State>().sender.clone().unwrap();
    sender
        .borrow_mut()
        .try_submit(
            Priority::Urgent,
            Task::new(move || {
                ready.send(()).unwrap();
                blocked.recv().unwrap();
            }),
        )
        .unwrap();
    started
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    clear(&mut f, 0xff123456);
    let outcome = f.call("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0]);
    assert!(matches!(outcome, Outcome::Block { .. }));
    assert_eq!(f.m.ext.get::<Presents>().published, [1]);
    let owner = id(&mut f);
    assert!(frame_of(&mut f, owner).readback.is_some());
    super::super::cancel_pending(&mut f.m);
    drop(outcome);
    release.send(()).unwrap();
    assert!(frame_of(&mut f, owner).readback.is_none());
    assert!(frame_of(&mut f, owner).presented.is_none());
    clear(&mut f, 0xff123456);
    present(&mut f);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 2]);
    assert_eq!(f.m.sys.frame, 2);
    assert!(f.m.ext.get::<State>().pending.is_empty());
    assert_eq!(f.m.ext.get::<State>().frames.verification_mismatches, 0);
}

// spec: GFX-REC-2
#[test]
fn private_background_presentations_do_not_seed_foreground_elision() {
    let mut f = fixture();
    clear(&mut f, 0xff123456);
    present(&mut f);
    f.m.ext.get_mut::<Presents>().detached = true;
    for _ in 0..2 {
        clear(&mut f, 0xff123456);
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<Presents>().published, [1]);
    let owner = id(&mut f);
    assert_eq!(frame_of(&mut f, owner).core.last_serial(), None);
    // Handoff can preserve the same maximum serial when the former foreground
    // advanced private frames; regaining the output must still publish once.
    f.m.ext.get_mut::<Presents>().detached = false;
    clear(&mut f, 0xff123456);
    present(&mut f);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 4]);
    clear(&mut f, 0xff123456);
    present(&mut f);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 4]);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
}

// spec: GFX-REC-1 GFX-REC-2
#[test]
fn transient_vertex_buffer_release_preserves_captured_vertices_and_frame_elision() {
    let mut f = fixture();
    f.okay("IDirect3DDevice9::SetFVF", &[f.device, 0x44]);
    f.okay("IDirect3DDevice9::SetRenderState", &[f.device, 22, 1]);
    for _ in 0..2 {
        let output = f.packet(0u32);
        f.okay(
            "IDirect3DDevice9::CreateVertexBuffer",
            &[f.device, 60, 0, 0x44, 2, output, 0],
        );
        let buffer = f.m.cpu.read_u32(output).unwrap();
        let mapped = f.packet(0u32);
        f.okay("IDirect3DVertexBuffer9::Lock", &[buffer, 0, 0, mapped, 0]);
        let address = f.m.cpu.read_u32(mapped).unwrap();
        let mut words = Vec::new();
        for (x, y) in [(1f32, 1f32), (15., 1.), (1., 11.)] {
            words.extend([
                x.to_bits(),
                y.to_bits(),
                0f32.to_bits(),
                1f32.to_bits(),
                0xff4080c0,
            ]);
        }
        f.m.cpu
            .write(address, bytemuck::cast_slice(&words))
            .unwrap();
        f.okay("IDirect3DVertexBuffer9::Unlock", &[buffer]);
        f.okay(
            "IDirect3DDevice9::SetStreamSource",
            &[f.device, 0, buffer, 0, 20],
        );
        clear(&mut f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
        f.okay("IDirect3DDevice9::DrawPrimitive", &[f.device, 4, 0, 1]);
        f.okay("IDirect3DDevice9::SetStreamSource", &[f.device, 0, 0, 0, 0]);
        let outcome = f.call("IDirect3DVertexBuffer9::Release", &[buffer]);
        assert_eq!(f.finish(outcome), 0);
        let owner = id(&mut f);
        assert_eq!(
            frame_of(&mut f, owner).core.commands.len(),
            2,
            "transient release must not execute the frame early"
        );
        f.okay("IDirect3DDevice9::EndScene", &[f.device]);
        present(&mut f);
    }
    assert_eq!(f.m.ext.get::<Presents>().published, [1]);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
    let back = f.image(f.back);
    let pixels = f.pixels(&back);
    assert_eq!(
        &pixels[(2 * 16 + 2) * 4..(2 * 16 + 2) * 4 + 4],
        &[192, 128, 64, 255]
    );
}

// spec: GFX-REC-1
#[test]
fn releasing_the_last_child_device_owner_flushes_before_indirect_device_teardown() {
    for block in [false, true] {
        let mut f = fixture();
        let output = f.packet(0u32);
        if block {
            f.okay("IDirect3DDevice9::CreateStateBlock", &[f.device, 1, output]);
        } else {
            f.okay(
                "IDirect3DDevice9::CreateVertexBuffer",
                &[f.device, 60, 0, 0, 2, output, 0],
            );
        }
        let child = f.m.cpu.read_u32(output).unwrap();
        let image = f.image(f.back);
        let outcome = f.call("IDirect3DDevice9::Release", &[f.device]);
        assert_eq!(f.finish(outcome), 1);
        clear(&mut f, 0xff123456);
        let outcome = f.call(
            if block {
                "IDirect3DStateBlock9::Release"
            } else {
                "IDirect3DVertexBuffer9::Release"
            },
            &[child],
        );
        assert_eq!(f.finish(outcome), 0);
        let pointer = f.device;
        assert!(f.m.with_service_env(|e| device(e, pointer).is_none()));
        let mut ticket =
            f.m.ext
                .get_mut::<State>()
                .gpu
                .as_mut()
                .unwrap()
                .readback(&image, None)
                .unwrap();
        ticket.take_completion_job().unwrap()();
        assert_eq!(
            &ticket.poll().unwrap().unwrap()[..4],
            &[0x56, 0x34, 0x12, 0xff]
        );
    }
}

#[path = "damage_tests.rs"]
mod damage_tests;

include!("reuse_tests.rs");

fn package_b_call(f: &mut Fixture, name: &str, args: &[u32]) -> u32 {
    match f.call(name, args) {
        Outcome::Return(code) => code,
        _ => panic!("{name} must return without blocking"),
    }
}
fn package_b_query(f: &mut Fixture, kind: u32) -> u32 {
    let output = f.packet(0u32);
    f.okay("IDirect3DDevice9::CreateQuery", &[f.device, kind, output]);
    f.m.cpu.read_u32(output).unwrap()
}
fn package_b_chain(f: &mut Fixture) -> u32 {
    let output = f.packet(0u32);
    f.okay("IDirect3DDevice9::GetSwapChain", &[f.device, 0, output]);
    f.m.cpu.read_u32(output).unwrap()
}

// spec: GFX-SWAP-1
#[test]
fn d3d9_package_b_swap_chain_identity_references_and_device_lifetime() {
    let mut f = fixture();
    let chain = package_b_chain(&mut f);
    let chain2 = package_b_chain(&mut f);
    assert_eq!(chain, chain2);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[chain]),
        1
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::AddRef", &[chain]),
        2
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[chain]),
        1
    );
    let output = f.packet(0u32);
    let iid = f.packet([
        0xf2u8, 0x50, 0x49, 0x79, 0xfc, 0xad, 0x8a, 0x45, 0x90, 0x5e, 0x10, 0xa1, 0x0b, 0x0b, 0x50,
        0x3b,
    ]);
    let unknown = f.packet(adv_abi::com::IUNKNOWN);
    for iid in [iid, unknown] {
        f.okay("IDirect3DSwapChain9::QueryInterface", &[chain, iid, output]);
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), chain);
        assert_eq!(
            package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[chain]),
            1
        );
    }
    let absent = f.packet([0x55u8; 16]);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DSwapChain9::QueryInterface",
            &[chain, absent, output]
        ),
        NO_INTERFACE
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[chain]),
        0
    );
    assert_eq!(package_b_chain(&mut f), chain);
    f.okay("IDirect3DSwapChain9::GetDevice", &[chain, output]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), f.device);
    let device = f.device;
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Release", &[device]),
        2
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Release", &[device]),
        1
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[chain]),
        0
    );
    let e = env(&mut f);
    assert!(
        e.ext
            .get::<State>()
            .com
            .get::<Payload>(&e.sys.objects, chain.into())
            .is_none()
    );
    assert!(
        e.ext
            .get::<State>()
            .com
            .get::<Payload>(&e.sys.objects, device.into())
            .is_none()
    );
}

// spec: GFX-SWAP-1
#[test]
fn d3d9_package_b_swap_chain_getters_reset_and_invalid_additional_chains() {
    use adv_abi::types::D3DDISPLAYMODE;
    let mut f = fixture();
    let device = f.device;
    let chain = package_b_chain(&mut f);
    let output = f.packet(0u32);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::GetSwapChain",
            &[device, 1, output]
        ),
        INVALID
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateAdditionalSwapChain",
            &[device, 0, output]
        ),
        INVALID
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[chain, 0, 0, output]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), f.back);
    let back = f.back;
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[back]),
        0
    );
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DSwapChain9::GetBackBuffer",
            &[chain, 1, 0, output]
        ),
        INVALID
    );
    let mode = f.packet(D3DDISPLAYMODE::default());
    f.okay("IDirect3DSwapChain9::GetDisplayMode", &[chain, mode]);
    let display = GuestPtr::<D3DDISPLAYMODE>::new(mode)
        .read(&f.m.cpu)
        .unwrap();
    assert_eq!(
        (display.Width, display.Height, display.RefreshRate),
        (16, 12, 60)
    );
    let parameters = f.packet(D3DPRESENT_PARAMETERS::default());
    f.okay(
        "IDirect3DSwapChain9::GetPresentParameters",
        &[chain, parameters],
    );
    let mut p = GuestPtr::<D3DPRESENT_PARAMETERS>::new(parameters)
        .read(&f.m.cpu)
        .unwrap();
    assert_eq!(
        (p.BackBufferWidth, p.BackBufferHeight, p.BackBufferCount),
        (16, 12, 1)
    );
    p.BackBufferWidth = 8;
    GuestPtr::new(parameters).write(&mut f.m.cpu, p).unwrap();
    f.okay("IDirect3DDevice9::Reset", &[f.device, parameters]);
    assert_eq!(package_b_chain(&mut f), chain);
    f.okay(
        "IDirect3DSwapChain9::GetPresentParameters",
        &[chain, parameters],
    );
    assert_eq!(f.m.cpu.read_u32(parameters).unwrap(), 8);
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[chain, 0, 0, output]);
    let new_back = f.m.cpu.read_u32(output).unwrap();
    assert_ne!(new_back, back);
    let desc = f.packet(adv_abi::types::D3DSURFACE_DESC::default());
    f.okay("IDirect3DSurface9::GetDesc", &[new_back, desc]);
    assert_eq!(
        GuestPtr::<adv_abi::types::D3DSURFACE_DESC>::new(desc)
            .read(&f.m.cpu)
            .unwrap()
            .Width,
        8
    );
}

// spec: GFX-SWAP-1
#[test]
fn d3d9_discard_multiple_back_buffers_expose_distinct_surfaces_and_reset() {
    let mut f = fixture();
    let device = f.device;
    let chain = package_b_chain(&mut f);
    let output = f.packet(0u32);
    let parameters = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        BackBufferCount: 2,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        Flags: 1,
        ..D3DPRESENT_PARAMETERS::default()
    });
    f.okay("IDirect3DDevice9::Reset", &[device, parameters]);
    let actual = GuestPtr::<D3DPRESENT_PARAMETERS>::new(parameters)
        .read(&f.m.cpu)
        .unwrap();
    assert_eq!(actual.BackBufferCount, 2);
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[chain, 0, 0, output]);
    let back0 = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[chain, 1, 0, output]);
    let back1 = f.m.cpu.read_u32(output).unwrap();
    assert_ne!(back0, back1);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DSwapChain9::GetBackBuffer",
            &[chain, 2, 0, output]
        ),
        INVALID
    );
    let locked = f.packet([0u32; 2]);
    f.okay("IDirect3DSurface9::LockRect", &[back1, locked, 0, 0]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Present", &[device, 0, 0, 0, 0]),
        INVALID
    );
    f.okay("IDirect3DSurface9::UnlockRect", &[back1]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[back0]),
        0
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[back1]),
        0
    );
    let mut p = actual;
    p.SwapEffect = 3;
    GuestPtr::new(parameters).write(&mut f.m.cpu, p).unwrap();
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Reset", &[device, parameters]),
        INVALID
    );
    p.SwapEffect = 1;
    p.BackBufferCount = 4;
    GuestPtr::new(parameters).write(&mut f.m.cpu, p).unwrap();
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Reset", &[device, parameters]),
        UNAVAILABLE
    );
    p.BackBufferCount = 1;
    GuestPtr::new(parameters).write(&mut f.m.cpu, p).unwrap();
    f.okay("IDirect3DDevice9::Reset", &[device, parameters]);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DSwapChain9::GetBackBuffer",
            &[chain, 1, 0, output]
        ),
        INVALID
    );
}

// spec: GFX-SWAP-1, GFX-PACE-1, GFX-REC-4
#[test]
fn d3d9_package_b_swap_chain_present_preserves_pacing_damage_and_capture_boundary() {
    let mut results = Vec::new();
    for swap in [false, true] {
        let mut f = fixture();
        let chain = package_b_chain(&mut f);
        f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
        for (n, color) in [0xff112233, 0xff445566, 0xff445566].into_iter().enumerate() {
            clear(&mut f, color);
            let outcome = if swap {
                f.call("IDirect3DSwapChain9::Present", &[chain, 0, 0, 0, 0, 0])
            } else {
                f.call("IDirect3DDevice9::Present", &[f.device, 0, 0, 0, 0])
            };
            if n == 0 {
                assert!(matches!(outcome, Outcome::Return(0)));
                continue;
            }
            let Outcome::Block {
                wait: Wait::Until(at),
                then,
                ..
            } = outcome
            else {
                panic!("refresh wait")
            };
            f.m.sys.clock.advance_to(at);
            assert!(matches!(
                then(
                    &mut env(&mut f),
                    adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout)
                ),
                Outcome::Return(0)
            ));
        }
        let p = f.m.ext.get::<Presents>();
        results.push((
            p.published.clone(),
            p.damage.clone(),
            f.m.sys.clock.now_us(),
            f.m.ext.get::<State>().frames.eliminated_frames,
        ));
        clear(&mut f, 0xff778899);
        let result = f.call("IDirect3DSwapChain9::GetFrontBufferData", &[chain, 0]);
        assert!(matches!(result, Outcome::Return(INVALID)));
        let owner = id(&mut f);
        assert!(frame_of(&mut f, owner).core.commands.is_empty());
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0].3, 1);
}

// spec: GFX-SWAP-1
#[test]
fn device_and_swap_chain_raster_status_use_display_phase() {
    let mut f = fixture();
    let device = f.device;
    let chain = package_b_chain(&mut f);
    let output = f.packet([0u32; 2]);
    let mut check = |vsync, expected| {
        f.m.ext.get_mut::<State>().provider.vsync = vsync;
        for (name, args) in [
            ("IDirect3DSwapChain9::GetRasterStatus", &[chain, output][..]),
            (
                "IDirect3DDevice9::GetRasterStatus",
                &[device, 0, output][..],
            ),
        ] {
            f.okay(name, args);
            assert_eq!(
                GuestPtr::<[u32; 2]>::new(output).read(&f.m.cpu).unwrap(),
                expected
            );
        }
    };
    check(
        |_| {
            Some((
                std::time::Duration::from_millis(5),
                std::time::Duration::from_millis(10),
            ))
        },
        [0, 6],
    );
    check(
        |_| {
            Some((
                std::time::Duration::from_micros(9900),
                std::time::Duration::from_millis(10),
            ))
        },
        [1, 0],
    );
}

// spec: GFX-QUERY-1
#[test]
fn d3d9_package_b_query_support_metadata_com_and_device_ownership() {
    let mut f = fixture();
    let device = f.device;
    let before = f.m.sys.objects.object_count();
    for kind in 0..=19 {
        assert_eq!(
            package_b_call(&mut f, "IDirect3DDevice9::CreateQuery", &[device, kind, 0]),
            if (8..=12).contains(&kind) {
                0
            } else {
                UNAVAILABLE
            }
        );
    }
    assert_eq!(f.m.sys.objects.object_count(), before);
    let output = f.packet(0u32);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateQuery",
            &[device, 4, output]
        ),
        UNAVAILABLE
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
    let unknown = f.packet(adv_abi::com::IUNKNOWN);
    let iid = f.packet([
        0x60u8, 0x14, 0x77, 0xd9, 0x95, 0xa6, 0x26, 0x4f, 0xbb, 0xd3, 0x27, 0xb8, 0x40, 0xb5, 0x41,
        0xcc,
    ]);
    for kind in 8..=12 {
        let q = package_b_query(&mut f, kind);
        assert_eq!(
            package_b_call(&mut f, "IDirect3DQuery9::GetType", &[q]),
            kind
        );
        assert_eq!(
            package_b_call(&mut f, "IDirect3DQuery9::GetDataSize", &[q]),
            if kind == 10 || kind == 12 { 8 } else { 4 }
        );
        assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::AddRef", &[q]), 2);
        assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::Release", &[q]), 1);
        for interface in [iid, unknown] {
            f.okay("IDirect3DQuery9::QueryInterface", &[q, interface, output]);
            assert_eq!(f.m.cpu.read_u32(output).unwrap(), q);
            assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::Release", &[q]), 1);
        }
        f.okay("IDirect3DQuery9::GetDevice", &[q, output]);
        assert_eq!(f.m.cpu.read_u32(output).unwrap(), f.device);
        let device = f.device;
        assert_eq!(
            package_b_call(&mut f, "IDirect3DDevice9::Release", &[device]),
            2
        );
        assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::Release", &[q]), 0);
    }
    let q = package_b_query(&mut f, 8);
    let device = f.device;
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Release", &[device]),
        1
    );
    f.okay("IDirect3DQuery9::Issue", &[q, 1]);
    assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::Release", &[q]), 0);
    let e = env(&mut f);
    assert!(
        e.ext
            .get::<State>()
            .com
            .get::<Payload>(&e.sys.objects, device.into())
            .is_none()
    );
}

// spec: GFX-QUERY-1, GFX-REC-1, GFX-REC-5
#[test]
fn event_tracks_its_prefix_across_selective_and_busy_handoffs() {
    let mut f = fixture();
    let owner = id(&mut f);
    let other = f.render_target(16, 12, 21);
    let first = package_b_query(&mut f, 8);
    let second = package_b_query(&mut f, 8);
    let poll = |f: &mut Fixture, q, flags| {
        package_b_call(f, "IDirect3DQuery9::GetData", &[q, 0, 0, flags])
    };
    let target = |f: &mut Fixture| {
        f.m.with_service_env(|e| {
            let Some(Payload::Device(d)) = e
                .ext
                .get::<State>()
                .com
                .get_identity(&e.services.objects, owner)
            else {
                unreachable!()
            };
            outputs(e, d)[0].unwrap()
        })
    };
    clear(&mut f, 0xff112233);
    let a = target(&mut f);
    f.okay("IDirect3DQuery9::Issue", &[first, 1]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, other]);
    clear(&mut f, 0xffabcdef);
    let b = target(&mut f);
    f.okay("IDirect3DQuery9::Issue", &[second, 1]);
    f.m.with_service_env(|e| submit_prefix(e, owner, (a, Handoff::Encode)));
    assert_eq!(poll(&mut f, first, 0), 0);
    assert_eq!(poll(&mut f, second, 0), 1);
    let pause =
        test_support::pause_submissions(f.m.ext.get::<State>().gpu.as_ref().unwrap()).unwrap();
    f.m.with_service_env(|e| submit_prefix(e, owner, (b, Handoff::Submit)));
    assert_eq!(poll(&mut f, second, 1), 1);
    drop(pause);
    assert_eq!(poll(&mut f, second, 0), 1);
    assert_eq!(poll(&mut f, second, 1), 0);
    assert_eq!(f.m.ext.get::<State>().frames.submissions, 2);
}

// spec: GFX-QUERY-1, GFX-REC-1
#[test]
fn d3d9_package_b_event_tracks_issue_boundary_and_flushes_without_guest_waits() {
    let mut f = fixture();
    let q = package_b_query(&mut f, 8);
    let output = f.packet(0xa5a5a5a5u32);
    clear(&mut f, 0xff112233);
    f.okay("IDirect3DQuery9::Issue", &[q, 1]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DQuery9::GetData", &[q, output, 4, 0]),
        1
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0xa5a5a5a5);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DQuery9::GetData", &[q, 0, 0, 1]),
        0
    );
    f.okay("IDirect3DQuery9::GetData", &[q, output, 4, 0]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 1);
    clear(&mut f, 0xff445566);
    f.okay("IDirect3DQuery9::Issue", &[q, 1]);
    let result = flush(&mut f, Reason::Readback);
    assert_eq!(f.finish(result), 0);
    clear(&mut f, 0xff778899);
    f.okay("IDirect3DQuery9::GetData", &[q, output, 4, 0]);
    let owner = id(&mut f);
    assert_eq!(
        frame_of(&mut f, owner).core.commands.len(),
        1,
        "later work remains recorded"
    );
}

// spec: GFX-QUERY-1
#[test]
fn d3d9_package_b_occlusion_sums_bracketed_target_areas_across_flushes() {
    let mut f = fixture();
    let q = package_b_query(&mut f, 9);
    let other = package_b_query(&mut f, 9);
    let output = f.packet(0u32);
    let d = draw(&mut f);
    record_draw(&mut f, d.clone());
    f.okay("IDirect3DQuery9::Issue", &[q, 2]);
    f.okay("IDirect3DQuery9::Issue", &[q, 2]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DQuery9::GetData", &[q, 0, 0, 1]),
        1
    );
    record_draw(&mut f, d.clone());
    f.okay("IDirect3DQuery9::Issue", &[other, 2]);
    clear(&mut f, 0xff112233);
    let result = flush(&mut f, Reason::Readback);
    assert_eq!(f.finish(result), 0);
    let rt = f.render_target(4, 3, 21);
    let mut small = d.clone();
    small.target = f.target(rt);
    small.state = DrawState::new(4, 3);
    record_draw(&mut f, small);
    f.okay("IDirect3DQuery9::Issue", &[q, 1]);
    f.okay("IDirect3DQuery9::GetData", &[q, output, 4, 1]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 16 * 12 + 4 * 3);
    record_draw(&mut f, d);
    f.okay("IDirect3DQuery9::Issue", &[other, 1]);
    f.okay("IDirect3DQuery9::GetData", &[other, output, 4, 1]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 4 * 3 + 16 * 12);
    f.okay("IDirect3DQuery9::Issue", &[q, 2]);
    assert_eq!(package_b_call(&mut f, "IDirect3DQuery9::Release", &[q]), 0);
    let owner = id(&mut f);
    let e = env(&mut f);
    let Some(Payload::Device(d)) = e.ext.get::<State>().com.get_identity(&e.sys.objects, owner)
    else {
        unreachable!()
    };
    assert_eq!(d.queries.active, 0);
}

// spec: GFX-QUERY-1, GFX-REC-2
#[test]
fn d3d9_package_b_occlusion_includes_draws_in_elided_frames() {
    let mut f = fixture();
    let q = package_b_query(&mut f, 9);
    let output = f.packet(0u32);
    f.okay("IDirect3DQuery9::Issue", &[q, 2]);
    for _ in 0..2 {
        clear(&mut f, 0xff112233);
        let d = draw(&mut f);
        record_draw(&mut f, d);
        present(&mut f);
    }
    f.okay("IDirect3DQuery9::Issue", &[q, 1]);
    f.okay("IDirect3DQuery9::GetData", &[q, output, 4, 0]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 2 * 16 * 12);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
}

// spec: GFX-QUERY-1
#[test]
fn d3d9_package_b_timestamps_use_host_monotonic_ticks_frequency_and_no_disjoint() {
    let mut f = fixture();
    let timestamp = package_b_query(&mut f, 10);
    let frequency = package_b_query(&mut f, 12);
    let disjoint = package_b_query(&mut f, 11);
    let output = f.packet(0u64);
    f.okay("IDirect3DQuery9::Issue", &[disjoint, 2]);
    f.okay("IDirect3DQuery9::Issue", &[timestamp, 1]);
    f.okay("IDirect3DQuery9::GetData", &[timestamp, output, 8, 0]);
    let first = GuestPtr::<u64>::new(output).read(&f.m.cpu).unwrap();
    let clock = f.m.sys.clock.now_us();
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_millis(1) {
        std::hint::spin_loop();
    }
    f.okay("IDirect3DQuery9::Issue", &[timestamp, 1]);
    f.okay("IDirect3DQuery9::GetData", &[timestamp, output, 8, 0]);
    let second = GuestPtr::<u64>::new(output).read(&f.m.cpu).unwrap();
    assert!(second - first >= 1_000_000);
    assert_eq!(f.m.sys.clock.now_us(), clock);
    f.okay("IDirect3DQuery9::Issue", &[frequency, 1]);
    f.okay("IDirect3DQuery9::GetData", &[frequency, output, 8, 0]);
    assert_eq!(
        GuestPtr::<u64>::new(output).read(&f.m.cpu).unwrap(),
        1_000_000_000
    );
    f.okay("IDirect3DQuery9::Issue", &[disjoint, 1]);
    f.okay("IDirect3DQuery9::GetData", &[disjoint, output, 4, 0]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);
}

// spec: GFX-QUERY-1
#[test]
fn d3d9_package_b_query_rejects_invalid_issue_and_data_arguments() {
    let mut f = fixture();
    let q = package_b_query(&mut f, 8);
    let output = f.packet(0xa5a5a5a5u32);
    for flags in [0, 2, 3, 4] {
        assert_eq!(
            package_b_call(&mut f, "IDirect3DQuery9::Issue", &[q, flags]),
            INVALID
        );
    }
    for (pointer, size, flags) in [
        (0, 4, 0),
        (output, 1, 0),
        (output, 8, 0),
        (output, 4, 2),
        (1, 4, 0),
    ] {
        assert_eq!(
            package_b_call(
                &mut f,
                "IDirect3DQuery9::GetData",
                &[q, pointer, size, flags]
            ),
            INVALID
        );
    }
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0xa5a5a5a5);
    f.okay("IDirect3DQuery9::GetData", &[q, 0, 0, 0]);
}

// spec: GFX-REC-7, GFX-REC-2
#[test]
fn large_texture_probe_gates_full_hashing_and_preserves_frame_elimination() {
    use adv_abi::types::D3DLOCKED_RECT;
    use adv_device::surface::Rect;

    let mut f = fixture();
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let d = f.device;
    let owner = id(&mut f);
    let out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[d, 4, 4, 1, 0, 21, 1, out, 0],
    );
    let small = f.m.cpu.read_u32(out).unwrap();
    let lock_out = f.packet(D3DLOCKED_RECT::default());
    f.okay("IDirect3DTexture9::LockRect", &[small, 0, lock_out, 0, 0]);
    let locked: D3DLOCKED_RECT = GuestPtr::new(lock_out).read(&f.m.cpu).unwrap();
    f.m.cpu.write(locked.pBits, &[0x55u8; 64]).unwrap();
    f.okay("IDirect3DTexture9::UnlockRect", &[small, 0]);
    assert!(matches!(
        f.m.with_service_env(|e| dirty::flush(e, small.into())),
        ServiceOutcome::Return(0)
    ));
    let small_key = frame_of(&mut f, owner)
        .commands()
        .find_map(|op| match op {
            Operation::Upload { pixels, .. } => Some(pixels.key()),
            _ => None,
        })
        .unwrap();
    assert!(matches!(small_key, UploadKey::Content(_)));

    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[d, 64, 64, 1, 0, 21, 1, out, 0],
    );
    let large = f.m.cpu.read_u32(out).unwrap();
    let mut vertices = [0u32; 28];
    for (index, (x, y, u, v)) in [
        (-0.5f32, -0.5f32, 0f32, 0f32),
        (15.5, -0.5, 1., 0.),
        (-0.5, 11.5, 0., 1.),
        (15.5, 11.5, 1., 1.),
    ]
    .into_iter()
    .enumerate()
    {
        vertices[index * 7..index * 7 + 7].copy_from_slice(&[
            x.to_bits(),
            y.to_bits(),
            0,
            1f32.to_bits(),
            u32::MAX,
            u.to_bits(),
            v.to_bits(),
        ]);
    }
    let vertices = f.packet(vertices);
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x144]);
    f.okay("IDirect3DDevice9::SetTexture", &[d, 0, large]);

    let upload_and_present = |f: &mut Fixture, bytes: &[u8]| -> Result<u128, u64> {
        f.okay("IDirect3DTexture9::LockRect", &[large, 0, lock_out, 0, 0]);
        let locked: D3DLOCKED_RECT = GuestPtr::new(lock_out).read(&f.m.cpu).unwrap();
        assert_eq!(locked.Pitch, 256);
        f.m.cpu.write(locked.pBits, bytes).unwrap();
        f.okay("IDirect3DTexture9::UnlockRect", &[large, 0]);
        clear(f, 0);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 5, 2, vertices, 28],
        );
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        let key = frame_of(f, owner)
            .commands()
            .rev()
            .find_map(|op| match op {
                Operation::Upload {
                    pixels, rectangle, ..
                } if *rectangle
                    == Rect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                    } =>
                {
                    Some(match pixels.key() {
                        UploadKey::Content(h) => Ok(h),
                        UploadKey::Admission(id) => Err(id),
                    })
                }
                _ => None,
            })
            .unwrap();
        present(f);
        key
    };

    let pat1 = vec![0x11u8; 64 * 64 * 4];
    let mut pat2 = vec![0x22u8; 64 * 64 * 4];
    let key1 = upload_and_present(&mut f, &pat1);
    assert!(key1.is_err());
    let key2 = upload_and_present(&mut f, &pat2);
    assert!(key2.is_err());
    let hash2 = upload_and_present(&mut f, &pat2).unwrap();
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 0);
    let hash3 = upload_and_present(&mut f, &pat2).unwrap();
    assert_eq!(hash3, hash2);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);

    // Modify bytes outside all 8 sampled probe windows while matching pat2's probe.
    pat2[48..52].copy_from_slice(&[0xff, 0x00, 0x80, 0xff]);
    let hash4 = upload_and_present(&mut f, &pat2).unwrap();
    assert_ne!(hash4, hash2);
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);
    assert_eq!(f.m.ext.get::<Presents>().published, [1, 2, 3, 5]);

    f.okay("IDirect3DDevice9::SetTexture", &[d, 0, 0]);
    assert_eq!(f.m.with_service_env(|e| release(e, small)), 0);
    assert_eq!(f.m.with_service_env(|e| release(e, large)), 0);
}

#[test]
fn offscreen_tile_diff_propagates_partial_damage_through_stretch_and_copy_present() {
    let mut f = fixture();
    // Resize window + backbuffer to 256x128 so 8x8 damage cells can distinguish partial vs whole.
    f.m.ext.get_mut::<State>().provider.window = |_, _, _, _| Some((256, 128));
    let params = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 256,
        BackBufferHeight: 128,
        BackBufferFormat: 21,
        BackBufferCount: 1,
        SwapEffect: 1,
        Windowed: 1,
        hDeviceWindow: 0x10020,
        ..Default::default()
    };
    let params_ptr = f.packet(params);
    f.okay("IDirect3DDevice9::Reset", &[f.device, params_ptr]);
    let back_out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::GetBackBuffer",
        &[f.device, 0, 0, 0, back_out],
    );
    let back = f.m.cpu.read_u32(back_out).unwrap();
    let src_rect = f.packet(RECT {
        left: 0,
        top: 0,
        right: 256,
        bottom: 128,
    });
    let dst_rect = f.packet(RECT {
        left: 0,
        top: 0,
        right: 256,
        bottom: 128,
    });
    let big = f.surface(256, 128, 21, 0);

    // Frame 1: fill offscreen, StretchRect(LINEAR) -> back, Present(src, dst)
    let locked = f.lock(big, 0, 0);
    let fill = [0x10u8, 0x20, 0x30, 0xff].repeat(256 * 128);
    f.m.cpu.write(locked.pBits, &fill).unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[big]);
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, big, 0, back, 0, 2],
    );
    f.okay(
        "IDirect3DDevice9::Present",
        &[f.device, src_rect, dst_rect, 0, 0],
    );

    // Frame 2: edit a single interior tile (tx=2, ty=2 -> x=128..192, y=64..96)
    let locked = f.lock(big, 0, 0);
    f.m.cpu
        .write(
            locked.pBits + 70 * 256 * 4 + 140 * 4,
            &[0xff, 0xff, 0xff, 0xff],
        )
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[big]);
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, big, 0, back, 0, 2],
    );
    f.okay(
        "IDirect3DDevice9::Present",
        &[f.device, src_rect, dst_rect, 0, 0],
    );
    let damage_b =
        f.m.ext
            .get::<Presents>()
            .damage
            .last()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
    assert!(!damage_b.is_whole());
    assert!(damage_b.area() < 256 * 128 / 4);

    // Frame 3: edit nothing -> eliminated without submitting GPU work or Present.
    let locked = f.lock(big, 0, 0);
    let _ = locked;
    f.okay("IDirect3DSurface9::UnlockRect", &[big]);
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, big, 0, back, 0, 2],
    );
    f.okay(
        "IDirect3DDevice9::Present",
        &[f.device, src_rect, dst_rect, 0, 0],
    );
    assert_eq!(f.m.ext.get::<State>().frames.eliminated_frames, 1);

    // Frame 4: edit another single interior tile (tx=1, ty=1 -> x=64..128, y=32..64)
    let locked = f.lock(big, 0, 0);
    f.m.cpu
        .write(
            locked.pBits + 40 * 256 * 4 + 72 * 4,
            &[0x00, 0xff, 0x00, 0xff],
        )
        .unwrap();
    f.okay("IDirect3DSurface9::UnlockRect", &[big]);
    f.okay(
        "IDirect3DDevice9::StretchRect",
        &[f.device, big, 0, back, 0, 2],
    );
    f.okay(
        "IDirect3DDevice9::Present",
        &[f.device, src_rect, dst_rect, 0, 0],
    );
    let damage_d =
        f.m.ext
            .get::<Presents>()
            .damage
            .last()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
    assert!(!damage_d.is_whole());
    assert!(damage_d.area() < 256 * 128 / 4);
}

#[test]
// spec: GFX-REC-9
fn mrt_clear_survives_primary_overwrite_and_preserves_order_across_secondary_readback() {
    let mut f = fixture();
    let Some(_) = f.m.ext.get::<State>().gpu.as_ref() else {
        return;
    };
    let dev = f.device;
    let (w, h) = (8u32, 8u32);
    let rt0 = f.render_target(w, h, 21);
    let rt1 = f.render_target(w, h, 21);
    let out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateOffscreenPlainSurface",
        &[dev, w, h, 21, 2, out, 0],
    );
    let sysmem = f.m.cpu.read_u32(out).unwrap();
    let locked = f.packet([0u32; 2]);
    let read_sysmem = |f: &mut Fixture, surf: u32| -> [u8; 4] {
        f.okay(
            "IDirect3DDevice9::GetRenderTargetData",
            &[dev, surf, sysmem],
        );
        f.okay("IDirect3DSurface9::LockRect", &[sysmem, locked, 0, 0]);
        let bits = f.m.cpu.read_u32(locked + 4).unwrap();
        let mut px = [0u8; 4];
        f.m.cpu.read(bits, &mut px).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[sysmem]);
        px
    };

    // Part 1: Overwriting RT0 in the same frame before Present must not strip the MRT clear of RT1.
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 0, rt0]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 1, rt1]);
    f.okay("IDirect3DDevice9::BeginScene", &[dev]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[dev, 0, 0, 1, 0xffff_0000, 1f32.to_bits(), 0],
    );
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 1, 0]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[dev, 0, 0, 1, 0xff00_00ff, 1f32.to_bits(), 0],
    );
    f.okay("IDirect3DDevice9::EndScene", &[dev]);
    f.okay("IDirect3DDevice9::Present", &[dev, 0, 0, 0, 0]);
    assert_eq!(
        read_sysmem(&mut f, rt0),
        [255, 0, 0, 255],
        "rt0 should reflect later blue clear"
    );
    assert_eq!(
        read_sysmem(&mut f, rt1),
        [0, 0, 255, 255],
        "rt1 must retain red from MRT clear even when rt0 was overwritten before Present"
    );

    // Part 2: Selective readback of RT1 after a partial MRT clear must execute earlier RT0 writes
    // before the MRT clear so RT0 is not overwritten out of order.
    let partial = f.packet([0i32, 0, 4, 4]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 0, rt0]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 1, 0]);
    f.okay("IDirect3DDevice9::BeginScene", &[dev]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[dev, 0, 0, 1, 0xff00_ff00, 1f32.to_bits(), 0],
    );
    f.okay("IDirect3DDevice9::SetRenderTarget", &[dev, 1, rt1]);
    f.okay(
        "IDirect3DDevice9::Clear",
        &[dev, 1, partial, 1, 0xffff_0000, 1f32.to_bits(), 0],
    );
    assert_eq!(read_sysmem(&mut f, rt1), [0, 0, 255, 255]);
    f.okay("IDirect3DDevice9::EndScene", &[dev]);
    f.okay("IDirect3DDevice9::Present", &[dev, 0, 0, 0, 0]);
    assert_eq!(
        read_sysmem(&mut f, rt0),
        [0, 0, 255, 255],
        "rt0 top-left must remain red from the partial MRT clear after selective rt1 readback"
    );
}

fn additional_params(hwnd: u32, effect: i32, count: u32, flags: u32) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferHeight: 0,
        BackBufferFormat: 0,
        BackBufferCount: count,
        SwapEffect: effect,
        hDeviceWindow: hwnd,
        Windowed: 1,
        Flags: flags,
        PresentationInterval: 0x8000_0000,
        ..D3DPRESENT_PARAMETERS::default()
    }
}

// spec: GFX-SWAP-1, GFX-D3D9-2
#[test]
fn additional_swap_chain_validates_normalizes_and_is_independent_of_implicit() {
    let mut f = fixture();
    f.m.ext.get_mut::<State>().provider.window = |_, _, hwnd, _| match hwnd {
        0x7788 => Some((16, 12)),
        0x8899 => Some((10, 6)),
        _ => None,
    };
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    f.m.ext.get_mut::<State>().provider.front_image = |ext, id| {
        (ext.get::<State>().provider.target)(ext, id)
            .map(|t| t.image)
            .ok_or_else(|| "missing front image".into())
    };
    let device = f.device;
    let implicit = package_b_chain(&mut f);
    let output = f.packet(0u32);

    // Reject fullscreen, unknown window, and unsupported parameters.
    let fullscreen = f.packet(D3DPRESENT_PARAMETERS {
        Windowed: 0,
        ..additional_params(0x8899, 1, 1, 0)
    });
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateAdditionalSwapChain",
            &[device, fullscreen, output]
        ),
        INVALID
    );
    let bad_window = f.packet(additional_params(0x9999, 1, 1, 0));
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateAdditionalSwapChain",
            &[device, bad_window, output]
        ),
        INVALID
    );
    let unsupported = f.packet(D3DPRESENT_PARAMETERS {
        MultiSampleType: 2,
        ..additional_params(0x8899, 1, 1, 0)
    });
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateAdditionalSwapChain",
            &[device, unsupported, output]
        ),
        UNAVAILABLE
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), 0);

    // Fallback to focus window when hDeviceWindow == 0, and write normalized parameters back.
    let fallback_params = f.packet(additional_params(0, 1, 0, D3DPRESENTFLAG_VIDEO));
    f.okay(
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        &[device, fallback_params, output],
    );
    let fallback_chain = f.m.cpu.read_u32(output).unwrap();
    let normalized_fallback = GuestPtr::<D3DPRESENT_PARAMETERS>::new(fallback_params)
        .read(&f.m.cpu)
        .unwrap();
    assert_eq!(
        (
            normalized_fallback.BackBufferWidth,
            normalized_fallback.BackBufferHeight,
            normalized_fallback.BackBufferFormat,
            normalized_fallback.BackBufferCount,
            normalized_fallback.hDeviceWindow,
            normalized_fallback.Flags,
        ),
        (16, 12, 22, 1, 0x7788, D3DPRESENTFLAG_VIDEO)
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[fallback_chain]),
        0
    );

    // Create an independent COPY chain on a second window with lockable back buffer.
    let params = f.packet(additional_params(0x8899, 3, 1, 1));
    f.okay(
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        &[device, params, output],
    );
    let extra = f.m.cpu.read_u32(output).unwrap();
    assert_ne!(extra, implicit);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::GetNumberOfSwapChains", &[device]),
        1
    );
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::GetSwapChain",
            &[device, 1, output]
        ),
        INVALID
    );

    // GetPresentParameters returns the chain's own normalized parameters.
    let read_params = f.packet(D3DPRESENT_PARAMETERS::default());
    f.okay(
        "IDirect3DSwapChain9::GetPresentParameters",
        &[extra, read_params],
    );
    let ep = GuestPtr::<D3DPRESENT_PARAMETERS>::new(read_params)
        .read(&f.m.cpu)
        .unwrap();
    assert_eq!(
        (
            ep.BackBufferWidth,
            ep.BackBufferHeight,
            ep.hDeviceWindow,
            ep.SwapEffect
        ),
        (10, 6, 0x8899, 3)
    );

    // GetBackBuffer and GetContainer round-trip the owning swap chain.
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[extra, 0, 0, output]);
    let extra_back = f.m.cpu.read_u32(output).unwrap();
    assert_ne!(extra_back, f.back);
    let chain_iid = f.packet(swapchain::IID_SWAP_CHAIN);
    f.okay(
        "IDirect3DSurface9::GetContainer",
        &[extra_back, chain_iid, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), extra);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[extra]),
        1
    );

    // Implicit back buffer GetContainer returns the implicit swap chain.
    f.okay(
        "IDirect3DSurface9::GetContainer",
        &[f.back, chain_iid, output],
    );
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), implicit);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[implicit]),
        1
    );

    // Non-Ex Reset fails while an additional swap chain is alive.
    let reset_params = f.packet(additional_params(0x7788, 1, 1, 1));
    assert_eq!(
        package_b_call(&mut f, "IDirect3DDevice9::Reset", &[device, reset_params]),
        INVALID
    );

    // Lock, clear, and present on the additional chain without affecting implicit front.
    let locked = f.packet([0u32; 2]);
    f.okay("IDirect3DSurface9::LockRect", &[extra_back, locked, 0, 0]);
    f.okay("IDirect3DSurface9::UnlockRect", &[extra_back]);
    clear(&mut f, 0xff112233);
    f.okay("IDirect3DDevice9::Present", &[device, 0, 0, 0, 0]);
    let implicit_front = Some(device_of_mut(&mut f, device)).unwrap().chain.submitted;

    f.okay(
        "IDirect3DDevice9::SetRenderTarget",
        &[device, 0, extra_back],
    );
    clear(&mut f, 0xff445566);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[device, 0, f.back]);
    let dest = f.packet([0i32, 0, 8, 4]);
    // Base IDirect3DSwapChain9::Present accepts DONOTWAIT (1) and LINEAR_CONTENT (2).
    f.okay(
        "IDirect3DSwapChain9::Present",
        &[extra, 0, dest, 0, 0, ex::DONOTWAIT | 2],
    );
    // Windows 11 also accepts VIDEO_RESTRICT_TO_MONITOR (0x10) and refuses the rest.
    f.okay(
        "IDirect3DSwapChain9::Present",
        &[extra, 0, dest, 0, 0, 0x10],
    );
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DSwapChain9::Present",
            &[extra, 0, 0, 0, 0, ex::DONOTFLIP]
        ),
        INVALID
    );
    assert_eq!(
        Some(device_of_mut(&mut f, device)).unwrap().chain.submitted,
        implicit_front
    );

    // GetFrontBufferData captures the additional chain's presented pixels.
    f.okay(
        "IDirect3DDevice9::CreateOffscreenPlainSurface",
        &[device, 10, 6, 21, 2, output, 0],
    );
    let readback = f.m.cpu.read_u32(output).unwrap();
    f.okay(
        "IDirect3DSwapChain9::GetFrontBufferData",
        &[extra, readback],
    );
    f.okay("IDirect3DSurface9::LockRect", &[readback, locked, 0, 0x10]);
    let ptr = f.m.cpu.read_u32(locked + 4).unwrap();
    let pixel = f.m.cpu.read_u32(ptr).unwrap();
    assert_eq!(pixel, 0xff445566);
    f.okay("IDirect3DSurface9::UnlockRect", &[readback]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[readback]),
        0
    );

    // Releasing the swap chain while holding its back buffer keeps the surface usable.
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[extra]),
        0
    );
    f.okay(
        "IDirect3DDevice9::SetRenderTarget",
        &[device, 0, extra_back],
    );
    clear(&mut f, 0xff778899);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[device, 0, f.back]);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[extra_back]),
        0
    );
    // Once released, the device forgets it and non-Ex Reset succeeds again.
    {
        let e = env(&mut f);
        let Some(Payload::Device(d)) = e
            .ext
            .get::<State>()
            .com
            .get::<Payload>(&e.sys.objects, device.into())
        else {
            panic!("the device is gone");
        };
        assert!(d.additional.is_empty());
    }
    f.okay("IDirect3DDevice9::Reset", &[device, reset_params]);
}

// spec: GFX-SWAP-1, GFX-D3D9-2
#[test]
fn additional_swap_chain_flip_rotates_buffers_preserving_identities() {
    let mut f = fixture();
    f.m.ext.get_mut::<State>().provider.window = |_, _, hwnd, _| match hwnd {
        0x7788 => Some((16, 12)),
        0x8899 => Some((8, 6)),
        _ => None,
    };
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    f.m.ext.get_mut::<State>().provider.front_image = |ext, id| {
        (ext.get::<State>().provider.target)(ext, id)
            .map(|t| t.image)
            .ok_or_else(|| "missing front image".into())
    };
    let device = f.device;
    let output = f.packet(0u32);
    let params = f.packet(additional_params(0x8899, 2, 2, 0));
    f.okay(
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        &[device, params, output],
    );
    let extra = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[extra, 0, 0, output]);
    let b0 = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[extra, 1, 0, output]);
    let b1 = f.m.cpu.read_u32(output).unwrap();
    assert_ne!(b0, b1);
    let before = f.m.with_service_env(|e| {
        (
            resources::resource(e, b0.into()).unwrap().surface.unwrap(),
            resources::resource(e, b1.into()).unwrap().surface.unwrap(),
        )
    });
    f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
    let after = f.m.with_service_env(|e| {
        (
            resources::resource(e, b0.into()).unwrap().surface.unwrap(),
            resources::resource(e, b1.into()).unwrap().surface.unwrap(),
        )
    });
    assert_ne!(before.0, after.0);
    assert_eq!(after.0, before.1);
    assert_ne!(after.1, before.0);
    assert_ne!(after.1, before.1);
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[extra, 0, 0, output]);
    assert_eq!(f.m.cpu.read_u32(output).unwrap(), b0);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[b0]),
        1
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[b0]),
        0
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSurface9::Release", &[b1]),
        0
    );
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[extra]),
        0
    );
}

// spec: GFX-SWAP-1, GFX-D3D9-3
#[test]
fn additional_swap_chain_ex_tracks_present_count_and_survives_reset_ex() {
    let mut f = fixture();
    let out = f.packet(0u32);
    f.okay("Direct3DCreate9Ex", &[32, out]);
    let factory = f.m.cpu.read_u32(out).unwrap();
    let input = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        ..Default::default()
    });
    f.okay(
        "IDirect3D9Ex::CreateDeviceEx",
        &[factory, 0, 1, 0x7788, 0x44, input, 0, out],
    );
    let dev = f.m.cpu.read_u32(out).unwrap();
    f.m.ext.get_mut::<State>().provider.window = |_, _, hwnd, _| match hwnd {
        0x7788 => Some((16, 12)),
        0x8899 => Some((8, 8)),
        _ => None,
    };
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    f.okay("IDirect3DDevice9::GetSwapChain", &[dev, 0, out]);
    let implicit = f.m.cpu.read_u32(out).unwrap();
    let params = f.packet(additional_params(0x8899, 1, 1, 0));
    f.okay(
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        &[dev, params, out],
    );
    let extra = f.m.cpu.read_u32(out).unwrap();
    let ex_iid = f.packet([0x91886cafu32, 0x4d2e1c3d, 0x4c3eaba0, 0x03338d7d]);
    f.okay("IDirect3DSwapChain9::QueryInterface", &[extra, ex_iid, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), extra);
    assert_eq!(
        package_b_call(&mut f, "IDirect3DSwapChain9::Release", &[extra]),
        1
    );
    f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
    f.okay("IDirect3DSwapChain9Ex::GetLastPresentCount", &[extra, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    f.okay(
        "IDirect3DSwapChain9Ex::GetLastPresentCount",
        &[implicit, out],
    );
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 0);
    // ResetEx succeeds while the additional swap chain is alive and preserves it.
    f.okay("IDirect3DDevice9Ex::ResetEx", &[dev, input, 0]);
    f.okay("IDirect3DSwapChain9Ex::GetLastPresentCount", &[extra, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    for ptr in [extra, implicit, dev, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}

/// An additional chain on its own window, and its back buffer.
fn second_chain(f: &mut Fixture, effect: i32) -> (u32, u32) {
    f.m.ext.get_mut::<State>().provider.window = |_, _, hwnd, _| match hwnd {
        0x7788 => Some((16, 12)),
        0x8899 => Some((8, 6)),
        0x99aa => Some((0, 0)),
        _ => None,
    };
    f.m.ext.get_mut::<State>().provider.front_image = |ext, id| {
        (ext.get::<State>().provider.target)(ext, id)
            .map(|t| t.image)
            .ok_or_else(|| "missing front image".into())
    };
    let output = f.packet(0u32);
    let params = f.packet(additional_params(0x8899, effect, 1, 0));
    f.okay(
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        &[f.device, params, output],
    );
    let extra = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DSwapChain9::GetBackBuffer", &[extra, 0, 0, output]);
    (extra, f.m.cpu.read_u32(output).unwrap())
}

/// The area the last Present published.
fn published(f: &Fixture, size: (u32, u32)) -> u64 {
    let last = f.m.ext.get::<Presents>().damage.last().unwrap();
    last.as_ref()
        .map_or(u64::from(size.0) * u64::from(size.1), |region| {
            region.area()
        })
}

fn target(f: &mut Fixture, surface: u32) {
    f.okay("IDirect3DDevice9::SetRenderTarget", &[f.device, 0, surface]);
}

// spec: GFX-SWAP-2
#[test]
fn a_present_publishes_what_changed_before_another_chain_presented() {
    for effect in [1, 3] {
        for partial in [false, true] {
            for barrier in [false, true] {
                let mut f = fixture();
                let (extra, extra_back) = second_chain(&mut f, effect);
                let back = f.back;
                for n in 0..4u32 {
                    let color = 0xff101010 + n * 0x00101010;
                    target(&mut f, back);
                    clear(&mut f, color);
                    target(&mut f, extra_back);
                    clear(&mut f, !color | 0xff000000);
                    if barrier {
                        assert!(matches!(flush(&mut f, Reason::Lock), Outcome::Return(0)));
                    }
                    f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
                    assert_eq!(published(&f, (8, 6)), 48, "{effect} {partial} {barrier}");
                    target(&mut f, back);
                    if partial {
                        let rect = f.packet([0i32, 0, 2, 2]);
                        f.okay(
                            "IDirect3DDevice9::Clear",
                            &[f.device, 1, rect, 1, 0xffabcdef, 1f32.to_bits(), 0],
                        );
                    }
                    present(&mut f);
                    assert_eq!(published(&f, (16, 12)), 192, "{effect} {partial} {barrier}");
                }
            }
        }
    }
}

// spec: GFX-SWAP-2
#[test]
fn an_unchanged_back_buffer_stays_undamaged_between_other_chains_presents() {
    let mut f = fixture();
    let (extra, extra_back) = second_chain(&mut f, 1);
    let back = f.back;
    clear(&mut f, 0xff123456);
    present(&mut f);
    for n in 0..3u32 {
        target(&mut f, extra_back);
        clear(&mut f, 0xff000000 + n);
        f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
    }
    target(&mut f, back);
    present(&mut f);
    assert_eq!(published(&f, (16, 12)), 0);
}

// spec: GFX-SWAP-2 GFX-REC-3
#[test]
fn verification_compares_each_chain_with_its_own_pixels() {
    let mut f = fixture();
    let (extra, extra_back) = second_chain(&mut f, 1);
    f.m.ext.get_mut::<State>().verify_frames = true;
    let back = f.back;
    for _ in 0..3 {
        target(&mut f, back);
        clear(&mut f, 0xff112233);
        present(&mut f);
        target(&mut f, extra_back);
        clear(&mut f, 0xff445566);
        f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
    }
    assert_eq!(f.m.ext.get::<State>().frames.verification_mismatches, 0);
}

// spec: GFX-SWAP-1
#[test]
fn additional_chains_present_inside_a_scene_and_need_a_client_area() {
    let mut f = fixture();
    let (extra, extra_back) = second_chain(&mut f, 1);
    let device = f.device;
    target(&mut f, extra_back);
    f.okay("IDirect3DDevice9::BeginScene", &[device]);
    clear(&mut f, 0xff445566);
    f.okay("IDirect3DSwapChain9::Present", &[extra, 0, 0, 0, 0, 0]);
    f.okay("IDirect3DDevice9::EndScene", &[device]);
    let output = f.packet(0u32);
    let mut params = additional_params(0x99aa, 1, 1, 0);
    params.BackBufferWidth = 0;
    params.BackBufferHeight = 0;
    let params = f.packet(params);
    assert_eq!(
        package_b_call(
            &mut f,
            "IDirect3DDevice9::CreateAdditionalSwapChain",
            &[device, params, output]
        ),
        0x8007_0057
    );
}
