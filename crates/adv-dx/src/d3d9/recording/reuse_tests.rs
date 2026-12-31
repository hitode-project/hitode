fn reuse_fixture() -> (Fixture, u32) {
    let mut f = fixture();
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateVertexBuffer",
        &[f.device, 96, 0, 0x44, 2, output, 0],
    );
    let buffer = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DVertexBuffer9::Lock", &[buffer, 0, 0, output, 0]);
    let data = f.m.cpu.read_u32(output).unwrap();
    for (n, (x, y)) in [(1f32, 1f32), (15., 1.), (1., 11.)].into_iter().enumerate() {
        f.m.cpu
            .write(
                data + n as u32 * 32,
                bytemuck::cast_slice(&[
                    x.to_bits(),
                    y.to_bits(),
                    0f32.to_bits(),
                    1f32.to_bits(),
                    0xff4080c0u32,
                    0,
                    0,
                    0,
                ]),
            )
            .unwrap();
    }
    f.okay("IDirect3DVertexBuffer9::Unlock", &[buffer]);
    f.okay(
        "IDirect3DDevice9::SetStreamSource",
        &[f.device, 0, buffer, 0, 32],
    );
    f.okay("IDirect3DDevice9::SetFVF", &[f.device, 0x44]);
    let shader = f.packet([0xffff0200u32, 0x02000001, 0x800f0800, 0xa0e40000, 0xffff]);
    f.okay(
        "IDirect3DDevice9::CreatePixelShader",
        &[f.device, shader, output],
    );
    let pixel = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetPixelShader", &[f.device, pixel]);
    let constant = f.packet([0.25f32, 0.5, 0.75, 1.]);
    f.okay(
        "IDirect3DDevice9::SetPixelShaderConstantF",
        &[f.device, 0, constant, 1],
    );
    f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
    (f, data)
}
fn reuse_draw(f: &mut Fixture, indices: &[u32], builds: &std::cell::Cell<u32>) {
    let pointer = f.device;
    assert!(matches!(
        f.m.with_service_env(|e| dirty::flush_bound(e, pointer.into(), |_| {
            ServiceOutcome::Return(0)
        })),
        ServiceOutcome::Return(0)
    ));
    let indices = &buffers::Indices::new(indices.iter().copied());
    let outcome = f.m.with_service_env(|e| {
        indexed(e, pointer.into(), (4, 1, indices), |env| {
            builds.set(builds.get() + 1);
            programmable::prepare(env, pointer.into(), 4, 1, None, Some(indices), 0)
        })
    });
    assert!(matches!(outcome, ServiceOutcome::Return(0)));
    let owner = id(f);
    let cached = frame_of(f, owner).commands().last().unwrap().clone();
    let reference =
        f.m.with_service_env(|e| {
            programmable::prepare(e, pointer.into(), 4, 1, None, Some(indices), 0)
        })
        .unwrap();
    let a =
        f.m.with_service_env(|e| key::prepare(e, owner, cached))
            .unwrap();
    let b =
        f.m.with_service_env(|e| key::prepare(e, owner, Operation::Draw(reference)))
            .unwrap();
    assert_eq!(a.key, b.key);
    assert_eq!(a.bytes, b.bytes);
    assert!(a.reads == b.reads && a.writes == b.writes && a.samples == b.samples);
    assert_eq!(a.bounds, b.bounds);
}

// spec: GFX-REC-4, GFX-REC-11
#[test]
fn missed_readback_prediction_does_not_replay_whole_bounds() {
    let (mut f, data) = reuse_fixture();
    f.m.cpu.write_u32(data + 32, 7f32.to_bits()).unwrap();
    let owner = id(&mut f);
    let builds = std::cell::Cell::new(0);
    let back = f.back;
    let image =
        f.m.ext
            .get::<State>()
            .com
            .identity::<Payload>(&f.m.sys.objects, back.into())
            .unwrap();
    let target = f.m.with_service_env(|e| key::content(e, image, None, 0));
    for n in 0..3 {
        clear(&mut f, if n == 0 { 0xff112233 } else { 0xff445566 });
        if n == 1 {
            frame_of(&mut f, owner).predicted_readback = Some(ReadbackStream {
                target,
                expected: 10,
                queued: 0,
                submitted_at: None,
                resubmitted: false,
            });
        }
        if n > 0 {
            reuse_draw(&mut f, &[0, 1, 2], &builds);
            let recording = frame_of(&mut f, owner);
            assert!(!recording.core.partial);
            assert_eq!(
                recording.core.damage.write_bounds(1).unwrap().w == 16,
                n == 1
            );
        }
        f.okay("IDirect3DDevice9::EndScene", &[f.device]);
        present(&mut f);
        f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
    }
    assert_eq!(builds.get(), 2);
}

#[test]
// spec: GFX-REC-11
fn d3d9_reuse_sequence_matches_uncached_commands_keys_and_pixels() {
    let (mut f, _) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    let mut keys = Vec::new();
    let mut pixels = Vec::new();
    for uncached in [false, false, true] {
        clear(&mut f, 0xff000000);
        let owner = id(&mut f);
        for cull in [1, 2, 1] {
            f.okay("IDirect3DDevice9::SetRenderState", &[f.device, 22, cull]);
            if uncached {
                frame_of(&mut f, owner).reuse = Default::default();
            }
            reuse_draw(&mut f, &[0, 1, 2], &builds);
        }
        keys.push(frame_of(&mut f, owner).core.command_identities.clone());
        assert_eq!(frame_of(&mut f, owner).core.commands.len(), 4);
        assert!(
            frame_of(&mut f, owner).core.commands[1..]
                .iter()
                .flatten()
                .all(|cmd| matches!(cmd.operation, PayloadOp::Shared(_)))
        );
        f.okay("IDirect3DDevice9::EndScene", &[f.device]);
        present(&mut f);
        f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
        let image = f.image(f.back);
        pixels.push(f.pixels(&image));
    }
    assert_eq!(builds.get(), 5, "two cold states, then three forced misses");
    assert!(keys.windows(2).all(|w| w[0] == w[1]));
    assert!(pixels.windows(2).all(|w| w[0] == w[1]));
    for cached in [false, true] {
        clear(&mut f, 0xff000000);
        reuse_draw(&mut f, &[0, 1, 2], &builds);
        let pointer = f.device;
        let owner = id(&mut f);
        let start = std::time::Instant::now();
        let indices = &buffers::Indices::new([0, 1, 2].into_iter());
        for _ in 0..220 {
            let build = |env: &mut ServiceEnv<'_>| {
                programmable::prepare(env, pointer.into(), 4, 1, None, Some(indices), 0)
            };
            let outcome = f.m.with_service_env(|e| {
                if cached {
                    indexed(e, pointer.into(), (4, 1, indices), build)
                } else {
                    let draw = build(e).unwrap();
                    record(e, owner, Operation::Draw(draw))
                }
            });
            assert!(matches!(outcome, ServiceOutcome::Return(0)));
        }
        eprintln!(
            "D3D9 authored 220-draw host batch: cached={cached}, elapsed={:?}",
            start.elapsed()
        );
        f.okay("IDirect3DDevice9::EndScene", &[pointer]);
        present(&mut f);
        f.okay("IDirect3DDevice9::BeginScene", &[pointer]);
    }
}

#[test]
// spec: GFX-REC-11, GFX-FIXED-2
fn disabled_cascade_reuses_draws_until_a_state_block_restores_sampling() {
    let (mut f, _) = reuse_fixture();
    let d = f.device;
    let builds = std::cell::Cell::new(0);
    f.okay("IDirect3DDevice9::SetPixelShader", &[d, 0]);
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x144]);
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[d, 2, 2, 1, 0, 21, 1, output, 0],
    );
    let texture = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetTexture", &[d, 0, texture]);
    f.okay("IDirect3DDevice9::CreateStateBlock", &[d, 1, output]);
    let block = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetTextureStageState", &[d, 0, 1, 1]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    f.okay("IDirect3DDevice9::SetTextureStageState", &[d, 0, 3, 3]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1);
    let owner = id(&mut f);
    assert!(
        frame_of(&mut f, owner)
            .binding_cache
            .as_ref()
            .unwrap()
            .samples
            .is_empty()
    );
    f.okay("IDirect3DStateBlock9::Apply", &[block]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 2);
    assert_eq!(
        frame_of(&mut f, owner)
            .binding_cache
            .as_ref()
            .unwrap()
            .samples
            .len(),
        1
    );
}

#[test]
// spec: GFX-REC-7, GFX-REC-11, GFX-FIXED-2
fn pixel_shader_reuse_tracks_only_read_stage_registers() {
    let (mut f, _) = reuse_fixture();
    let d = f.device;
    let builds = std::cell::Cell::new(0);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    f.okay("IDirect3DDevice9::SetTextureStageState", &[d, 1, 3, 3]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1, "fixed combiner is bypassed");

    // ps_1_1 texbem t1, t0 reads the matrix for stage 1, but not luminance.
    let out = f.packet(0u32);
    let shader = f.packet([0xffff0101u32, 67, 0xb00f0001, 0xb0e40000, 0xffff]);
    f.okay("IDirect3DDevice9::CreatePixelShader", &[d, shader, out]);
    f.okay(
        "IDirect3DDevice9::SetPixelShader",
        &[d, f.m.cpu.read_u32(out).unwrap()],
    );
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    for (slot, kind, expected) in [(0, 7, 2), (1, 22, 2), (1, 7, 3)] {
        f.okay(
            "IDirect3DDevice9::SetTextureStageState",
            &[d, slot, kind, 1f32.to_bits()],
        );
        reuse_draw(&mut f, &[0, 1, 2], &builds);
        assert_eq!(builds.get(), expected);
    }
}

#[test]
// spec: GFX-REC-11
fn d3d9_reuse_invalidates_all_draw_inputs() {
    let (mut f, data) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1);
    let d = f.device;
    let constant = f.packet([0.25f32; 4]);
    let viewport = f.packet(adv_abi::types::D3DVIEWPORT9 {
        X: 0,
        Y: 0,
        Width: 15,
        Height: 12,
        MinZ: 0.,
        MaxZ: 1.,
    });
    let output = f.packet([0u32; 2]);
    f.m.ext
        .get_mut::<State>()
        .tables
        .insert("IDirect3DTexture9", 0);
    f.okay(
        "IDirect3DDevice9::CreateTexture",
        &[d, 2, 2, 1, 0, 21, 1, output, 0],
    );
    let texture = f.m.cpu.read_u32(output).unwrap();

    // The initial shader only reads c0. A binding change cannot affect it.
    f.okay("IDirect3DDevice9::SetTexture", &[d, 0, texture]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1, "unused sampler");
    // Now sample s1 and multiply by c0. Binding s0 still has no effect.
    let sampling = f.packet([
        0xffff0200u32,
        0x0200001f,
        0x90000000,
        0xa00f0801,
        0x03000042,
        0x800f0000,
        0xb0e40000,
        0xa0e40801,
        0x03000005,
        0x800f0800,
        0x80e40000,
        0xa0e40000,
        0xffff,
    ]);
    f.okay(
        "IDirect3DDevice9::CreatePixelShader",
        &[d, sampling, output],
    );
    let sampling = f.m.cpu.read_u32(output).unwrap();
    f.okay("IDirect3DDevice9::SetPixelShader", &[d, sampling]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    f.okay("IDirect3DDevice9::SetTexture", &[d, 0, 0]);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 2, "s0 is not sampled");
    let declaration = f.packet([
        [0u8, 0, 0, 0, 3, 0, 9, 0],
        [0, 0, 16, 0, 4, 0, 10, 0],
        [255, 0, 0, 0, 17, 0, 0, 0],
    ]);
    f.okay(
        "IDirect3DDevice9::CreateVertexDeclaration",
        &[d, declaration, output],
    );
    let declaration = f.m.cpu.read_u32(output).unwrap();
    f.okay(
        "IDirect3DDevice9::CreateIndexBuffer",
        &[d, 6, 0, 101, 2, output, 0],
    );
    let index_buffer = f.m.cpu.read_u32(output).unwrap();
    let shader = f.packet([
        0xfffe0200u32,
        0x0200001f,
        0x80000000,
        0x900f0000,
        0x02000001,
        0xc00f0000,
        0x90e40000,
        0xffff,
    ]);
    f.okay("IDirect3DDevice9::CreateVertexShader", &[d, shader, output]);
    let vertex = f.m.cpu.read_u32(output).unwrap();
    for (name, args) in [
        ("SetRenderState", vec![d, 22, 1]),
        ("SetSamplerState", vec![d, 1, 5, 2]),
        ("SetTexture", vec![d, 1, texture]),
        ("SetPixelShaderConstantF", vec![d, 0, constant, 1]),
        ("SetViewport", vec![d, viewport]),
        ("SetVertexShader", vec![d, vertex]),
        ("SetIndices", vec![d, index_buffer]),
        ("SetFVF", vec![d, 0x144]),
        ("SetVertexDeclaration", vec![d, declaration]),
        ("SetStreamSource", vec![d, 0, 0, 0, 0]),
    ] {
        let before = builds.get();
        if name == "SetStreamSource" {
            // Keep a valid stream while changing its stride and captured span.
            let buffer = Some(device_of(&f, d)).unwrap().hot.borrow().buffers.streams[0]
                .buffer
                .unwrap();
            let Some(Payload::Buffer(buffer)) =
                f.m.ext
                    .get::<State>()
                    .com
                    .get_identity(&f.m.sys.objects, buffer)
            else {
                panic!()
            };
            let pointer = buffer.pointer;
            f.okay("IDirect3DDevice9::SetStreamSource", &[d, 0, pointer, 0, 0]);
        } else {
            f.okay(&format!("IDirect3DDevice9::{name}"), &args);
        }
        reuse_draw(&mut f, &[0, 1, 2], &builds);
        assert_eq!(builds.get(), before + 1, "{name}");
    }
    let before = builds.get();
    f.m.cpu.write_u32(data + 16, 0xff123456).unwrap();
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), before + 1, "buffer contents");
    f.m.cpu.write_u32(data + 16, 0xff4080c0).unwrap();
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    f.m.cpu.write_u32(data + 16, 0xff123456).unwrap();
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(
        builds.get(),
        before + 1,
        "returning buffer contents reuse both variants"
    );
    reuse_draw(&mut f, &[1, 0, 2], &builds);
    assert_eq!(builds.get(), before + 2, "index order");
    f.okay("IDirect3DTexture9::LockRect", &[texture, 0, output, 0, 0]);
    let lock = GuestPtr::<adv_abi::types::D3DLOCKED_RECT>::new(output)
        .read(&f.m.cpu)
        .unwrap();
    f.m.cpu.write_u32(lock.pBits, 0xffabcdef).unwrap();
    f.okay("IDirect3DTexture9::UnlockRect", &[texture, 0]);
    reuse_draw(&mut f, &[1, 0, 2], &builds);
    assert_eq!(builds.get(), before + 3, "texture contents");
    f.okay(
        "IDirect3DIndexBuffer9::Lock",
        &[index_buffer, 0, 0, output, 0],
    );
    let indices = f.m.cpu.read_u32(output).unwrap();
    f.m.cpu
        .write(indices, bytemuck::cast_slice(&[2u16, 1, 0]))
        .unwrap();
    f.okay("IDirect3DIndexBuffer9::Unlock", &[index_buffer]);
    f.okay(
        "IDirect3DDevice9::DrawIndexedPrimitive",
        &[d, 4, 0, 0, 3, 0, 1],
    );
    let owner = id(&mut f);
    let Operation::Draw(draw) = frame_of(&mut f, owner).commands().last().unwrap().clone() else {
        panic!()
    };
    assert_eq!(
        draw.programmable
            .as_ref()
            .unwrap()
            .indices
            .as_ref()
            .unwrap()
            .as_slice(),
        &[2, 1, 0]
    );
    f.okay("IDirect3DDevice9::SetPixelShader", &[d, 0]);
    reuse_draw(&mut f, &[1, 0, 2], &builds);
    assert_eq!(builds.get(), before + 4, "shader");
}

#[test]
// spec: GFX-REC-11
fn d3d9_reuse_rebases_onto_a_rotated_back_buffer_image() {
    let (mut f, _) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    clear(&mut f, 0xff000000);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    f.okay("IDirect3DDevice9::EndScene", &[f.device]);
    present(&mut f);
    let old = f.image(f.back);
    let expected = f.pixels(&old);
    // Presentation hands the same back buffer another image of its shape.
    let spare = f.render_target(old.width(), old.height(), 22);
    let target = f.target(spare);
    assert_eq!(
        hash(key::target_key(&target)),
        hash(key::target_key(&f.target(f.back)))
    );
    let back = f.back;
    let surface = f.m.with_service_env(|e| {
        resources::resource(e, back.into())
            .unwrap()
            .surface
            .unwrap()
    });
    let replace = f.m.ext.get::<State>().provider.replace;
    replace(&mut f.m.ext, surface, target).unwrap();
    f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
    clear(&mut f, 0xff000000);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(
        builds.get(),
        1,
        "the rotated image reuses the prepared draw"
    );
    f.okay("IDirect3DDevice9::EndScene", &[f.device]);
    present(&mut f);
    let new = f.image(f.back);
    assert_ne!(new.id(), old.id());
    assert_eq!(f.pixels(&new), expected);
    // Retained entries must not pin the rotated-out image, or presentation
    // can never reuse it.
    let device_pointer = f.device;
    let d = device_of(&f, device_pointer);
    let retains = |image| d.frame.reuse.any_entry(|e| e.draws_into(image));
    assert!(!retains(&old));
    assert!(retains(&new));
}

#[test]
// spec: GFX-REC-1, GFX-REC-2, GFX-REC-4, GFX-REC-11, GFX-SHADER-4
fn d3d9_differential_frames_match_full_commands_damage_and_pixels_with_stateblocks() {
    let mut results = Vec::new();
    let (mut f, _) = reuse_fixture();
    let d = f.device;
    let output = f.packet(0u32);
    f.okay("IDirect3DDevice9::BeginStateBlock", &[d]);
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 22, 3]);
    f.okay("IDirect3DDevice9::SetSamplerState", &[d, 0, 5, 1]);
    f.okay("IDirect3DDevice9::EndStateBlock", &[d, output]);
    let block = f.m.cpu.read_u32(output).unwrap();
    let mut templates = Vec::new();
    for n in 0..4 {
        let mut template = draw(&mut f);
        let x = -0.9 + n as f32 * 0.45;
        template.vertices = Arc::new(vec![
            Vertex {
                position: [x, -0.7, 0., 1.],
                color: [1., 0., 0., 1.],
                uv: [0.; 2],
            },
            Vertex {
                position: [x + 0.15, -0.7, 0., 1.],
                color: [1., 0., 0., 1.],
                uv: [0.; 2],
            },
            Vertex {
                position: [x, -0.3, 0., 1.],
                color: [1., 0., 0., 1.],
                uv: [0.; 2],
            },
        ]);
        templates.push(template);
    }
    for full in [false, true] {
        let owner = id(&mut f);
        *frame_of(&mut f, owner) = Recording::default();
        let builds = std::cell::Cell::new(0);
        let mut frames = Vec::new();
        for sequence in [&[0, 1, 2][..], &[0, 3, 1, 2], &[0, 1, 2], &[0, 1, 2]] {
            clear(&mut f, 0xff000000);
            for &n in sequence {
                f.okay("IDirect3DStateBlock9::Capture", &[block]);
                let fingerprints = Some(device_of(&f, d)).unwrap().hot.borrow().fingerprints();
                f.okay("IDirect3DDevice9::SetRenderState", &[d, 22, 1]);
                f.okay("IDirect3DDevice9::SetSamplerState", &[d, 0, 5, 2]);
                f.okay("IDirect3DStateBlock9::Apply", &[block]);
                assert_eq!(
                    Some(device_of(&f, d)).unwrap().hot.borrow().fingerprints(),
                    fingerprints
                );
                f.okay("IDirect3DDevice9::SetSamplerState", &[d, 0, 5, 1]);
                let owner = id(&mut f);
                let outcome = crate::run_service_with(&mut env(&mut f), |e| {
                    if full {
                        record(e, owner, Operation::Draw(templates[n as usize].clone()))
                    } else {
                        indexed(
                            e,
                            d.into(),
                            (4, 1, &buffers::Indices::new(std::iter::once(n))),
                            |_| {
                                builds.set(builds.get() + 1);
                                Ok(templates[n as usize].clone())
                            },
                        )
                    }
                });
                assert_eq!(f.finish(outcome), 0);
            }
            let owner = id(&mut f);
            let key = frame_of(&mut f, owner).core.command_identities.clone();
            let published = f.m.ext.get::<Presents>().damage.len();
            f.okay("IDirect3DDevice9::EndScene", &[d]);
            present(&mut f);
            let damage = f.m.ext.get::<Presents>().damage.get(published).cloned();
            let image = f.image(f.back);
            frames.push((key, damage, f.pixels(&image)));
            f.okay("IDirect3DDevice9::BeginScene", &[d]);
        }
        if !full {
            assert_eq!(builds.get(), 4, "three initial entries and one insertion");
        }
        results.push(frames);
    }
    for (n, (cached, full)) in results[0].iter().zip(&results[1]).enumerate() {
        assert_eq!(cached.0, full.0, "frame {n} commands");
        assert_eq!(cached.1, full.1, "frame {n} damage");
        assert_eq!(cached.2, full.2, "frame {n} pixels");
    }
}

#[test]
// spec: GFX-REC-1, GFX-REC-11
fn d3d9_differential_early_readback_keeps_the_remaining_frame_on_the_full_path() {
    let (mut f, _) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    clear(&mut f, 0xff000000);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    let outcome = flush(&mut f, Reason::Readback);
    assert_eq!(f.finish(outcome), 0);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 3);
    f.okay("IDirect3DDevice9::EndScene", &[f.device]);
    present(&mut f);
    f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
    clear(&mut f, 0xff000000);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 4, "the next frame can share entries again");
}

#[test]
// spec: GFX-REC-11
fn d3d9_reuse_signature_prefix_rechecks_locked_streams() {
    let (mut f, _) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1);
    let d = f.device;
    let buffer = device_of(&f, d).hot.borrow().buffers.streams[0]
        .buffer
        .unwrap();
    let Some(Payload::Buffer(buffer)) =
        f.m.ext
            .get::<State>()
            .com
            .get_identity(&f.m.sys.objects, buffer)
    else {
        panic!()
    };
    let buffer = buffer.pointer;
    let output = f.packet(0u32);
    for _ in 0..2 {
        f.okay("IDirect3DVertexBuffer9::Lock", &[buffer, 0, 0, output, 0]);
    }
    for _ in 0..2 {
        let indices = &buffers::Indices::new([0, 1, 2].into_iter());
        let outcome = f.m.with_service_env(|e| {
            indexed(e, d.into(), (4, 1, indices), |env| {
                builds.set(builds.get() + 1);
                programmable::prepare(env, d.into(), 4, 1, None, Some(indices), 0)
            })
        });
        assert!(matches!(outcome, ServiceOutcome::Return(INVALID)));
        f.okay("IDirect3DVertexBuffer9::Unlock", &[buffer]);
    }
    assert_eq!(builds.get(), 3);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 3, "unlocked streams can reuse retained draws");
}

#[test]
// spec: GFX-REC-11
fn d3d9_reuse_signature_prefix_rechecks_target_shape() {
    let (mut f, _) = reuse_fixture();
    let builds = std::cell::Cell::new(0);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 1);
    let spare = f.render_target(32, 24, 22);
    let target = f.target(spare);
    let back = f.back;
    let surface = f.m.with_service_env(|e| {
        resources::resource(e, back.into())
            .unwrap()
            .surface
            .unwrap()
    });
    let replace = f.m.ext.get::<State>().provider.replace;
    replace(&mut f.m.ext, surface, target).unwrap();
    reuse_draw(&mut f, &[0, 1, 2], &builds);
    assert_eq!(builds.get(), 2);
}

// spec: GFX-REC-2, GFX-REC-4, GFX-REC-5, GFX-REC-11
#[test]
fn steady_fixed_up_frame_reuses_keys_with_repeated_state_changes() {
    let mut f = fixture();
    let device = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[device, 0x44]);
    let vertices = [
        [
            1f32.to_bits(),
            1f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
        [
            13f32.to_bits(),
            1f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
        [
            1f32.to_bits(),
            9f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
    ];
    let addresses = [f.packet(vertices), f.packet(vertices)];
    let frame = |f: &mut Fixture, address| {
        clear(f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[device]);
        for cull in [1, 2, 1] {
            f.okay("IDirect3DDevice9::SetRenderState", &[device, 22, cull]);
            f.okay(
                "IDirect3DDevice9::DrawPrimitiveUP",
                &[device, 4, 1, address, 20],
            );
        }
        f.okay("IDirect3DDevice9::EndScene", &[device]);
        present(f);
    };
    frame(&mut f, addresses[0]);
    let counts = f.m.ext.get::<State>().frames;
    assert!(counts.draw_key_hashes > 0);
    frame(&mut f, addresses[1]);
    let repeated = f.m.ext.get::<State>().frames;
    assert_eq!(repeated.fixed_draws - counts.fixed_draws, 3);
    assert_eq!(repeated.draw_key_hashes, counts.draw_key_hashes);
    assert_eq!(repeated.eliminated_frames - counts.eliminated_frames, 1);

    f.m.cpu.write_u32(addresses[1] + 16, 0xffff0000).unwrap();
    frame(&mut f, addresses[1]);
    let changed = f.m.ext.get::<State>().frames;
    assert!(changed.draw_key_hashes > repeated.draw_key_hashes);
    assert_eq!(changed.eliminated_frames, repeated.eliminated_frames);
}

/// Draws two distinct UP triangles whose first color is `color`, flushing for
/// a readback before presenting when `readback` is set; returns the rested
/// and reused draw counts so far.
fn up_frame(f: &mut Fixture, address: u32, color: u32, readback: bool) -> (u64, u64) {
    let device = f.device;
    f.m.cpu.write_u32(address + 16, color).unwrap();
    clear(f, 0xff000000);
    f.okay("IDirect3DDevice9::BeginScene", &[device]);
    for cull in [1, 2] {
        f.okay("IDirect3DDevice9::SetRenderState", &[device, 22, cull]);
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[device, 4, 1, address, 20],
        );
    }
    if readback {
        let outcome = flush(f, Reason::Readback);
        assert_eq!(f.finish(outcome), 0);
    }
    f.okay("IDirect3DDevice9::EndScene", &[device]);
    present(f);
    let counts = f.m.ext.get::<State>().frames;
    (counts.rested_draws, counts.reused_draws)
}

fn up_frames(colors: impl Iterator<Item = u32>, readback: bool) -> Vec<(u64, u64)> {
    let mut f = fixture();
    f.okay("IDirect3DDevice9::SetFVF", &[f.device, 0x44]);
    let vertex = |x: f32, y: f32| [x.to_bits(), y.to_bits(), 0, 1f32.to_bits(), 0xff00ff00];
    let address = f.packet([vertex(1., 1.), vertex(13., 1.), vertex(1., 9.)]);
    let mut last = (0, 0);
    colors
        .map(|color| {
            let counts = up_frame(&mut f, address, color, readback);
            let delta = (counts.0 - last.0, counts.1 - last.1);
            last = counts;
            delta
        })
        .collect()
}

#[test]
// spec: GFX-REC-11
fn up_targets_without_reuse_rest_with_doubling_spans() {
    // Changing bytes: record, miss twice, rest 1, record, miss, rest 2;
    // then steady bytes: record, reuse, reuse.
    let colors = (0..11u32).map(|n| if n < 7 { 0xff000000 | n } else { 0xff00ff00 });
    assert_eq!(
        up_frames(colors, false),
        [
            (0, 0),
            (0, 0),
            (0, 0),
            (2, 0),
            (0, 0),
            (0, 0),
            (2, 0),
            (2, 0),
            (0, 0),
            (0, 2),
            (0, 2)
        ]
    );
}

#[test]
// spec: GFX-REC-11
fn targets_whose_entries_every_readback_drops_rest() {
    // Each frame's entries are dropped by its readback flush: the first
    // waste keeps reuse, later ones rest 1, then 2 frames.
    assert_eq!(
        up_frames(std::iter::repeat_n(0xff00ff00, 7), true)
            .iter()
            .map(|d| d.0)
            .collect::<Vec<_>>(),
        [0, 0, 2, 0, 2, 2, 0]
    );
}

#[test]
// spec: GFX-REC-11
fn a_changed_destination_keeps_the_preparation_of_later_draws() {
    let builds = std::cell::Cell::new(0);
    let mut runs = Vec::new();
    for uncached in [false, true] {
        let (mut f, _) = reuse_fixture();
        let owner = id(&mut f);
        let corner = f.packet([12u32, 8, 4, 4, 0, 1f32.to_bits()]);
        let whole = f.packet([0u32, 0, 16, 12, 0, 1f32.to_bits()]);
        let mut frames = Vec::new();
        let mut steady = Vec::new();
        for n in 0..6 {
            let start = f.m.ext.get::<State>().frames;
            clear(&mut f, 0xff000000);
            // A changing fill first gives every later draw another destination version.
            let color = [0xff00ff00u32, 0xff0000ff][n % 2];
            f.okay("IDirect3DDevice9::SetViewport", &[f.device, corner]);
            clear(&mut f, color);
            f.okay("IDirect3DDevice9::SetViewport", &[f.device, whole]);
            for cull in [1, 2, 1] {
                f.okay("IDirect3DDevice9::SetRenderState", &[f.device, 22, cull]);
                if uncached {
                    frame_of(&mut f, owner).reuse = Default::default();
                }
                reuse_draw(&mut f, &[0, 1, 2], &builds);
            }
            f.okay("IDirect3DDevice9::EndScene", &[f.device]);
            present(&mut f);
            f.okay("IDirect3DDevice9::BeginScene", &[f.device]);
            let image = f.image(f.back);
            frames.push(f.pixels(&image));
            let end = f.m.ext.get::<State>().frames;
            steady.push((
                end.reused_draws - start.reused_draws,
                end.recorded_draws - start.recorded_draws,
                end.draw_key_hashes - start.draw_key_hashes,
            ));
        }
        assert_ne!(frames[0], frames[1]);
        runs.push((frames, steady));
    }
    assert_eq!(runs[0].0, runs[1].0, "reuse changed the pixels");
    if cfg!(feature = "d3d9-counters") {
        // Each draw keeps its preparation although its destination changed:
        // it records nothing and hashes no command. Recording them again
        // would count (3, 3, 14).
        for &counts in &runs[0].1[1..] {
            assert_eq!(counts, (3, 0, 11), "{:?}", runs[0].1);
        }
    }
}

#[test]
// spec: GFX-REC-11
fn mixed_target_rests_churning_up_bucket_while_steady_draws_keep_reusing() {
    let mut f = fixture();
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    let vertex = |x: f32, y: f32, color: u32| [x.to_bits(), y.to_bits(), 0, 1f32.to_bits(), color];
    let static_addr = f.packet([
        vertex(1., 1., 0xff00ff00),
        vertex(5., 1., 0xff00ff00),
        vertex(1., 5., 0xff00ff00),
    ]);
    let particle_count = 16usize;
    let particle_addr = f.packet([[0u32; 5]; 3 * 16]);
    let mut rested_per_frame = Vec::new();
    let mut reused_per_frame = Vec::new();
    let mut fast_per_frame = Vec::new();
    for frame_idx in 0..10u32 {
        let before = f.m.ext.get::<State>().frames;
        let moving = frame_idx < 6;
        for i in 0..particle_count {
            let phase = if moving { frame_idx } else { 99 };
            let x = 2. + ((i as u32 + phase) % 10) as f32;
            let y = 2. + ((i as u32 * 3 + phase) % 7) as f32;
            let color = 0xff000000 | ((phase + 1) << 16) | (i as u32);
            let tri = [
                vertex(x, y, color),
                vertex(x + 2., y, color),
                vertex(x, y + 2., color),
            ];
            f.m.cpu
                .write(particle_addr + (i * 60) as u32, bytemuck::cast_slice(&tri))
                .unwrap();
        }
        clear(&mut f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
        // 1 steady draw (cull = 1) keeps the target itself out of whole-target rest.
        f.okay("IDirect3DDevice9::SetRenderState", &[d, 22, 1]);
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 4, 1, static_addr, 20],
        );
        // 16 churning particle draws share a separate fixed-function bucket (cull = 2).
        f.okay("IDirect3DDevice9::SetRenderState", &[d, 22, 2]);
        for i in 0..particle_count {
            f.okay(
                "IDirect3DDevice9::DrawPrimitiveUP",
                &[d, 4, 1, particle_addr + (i * 60) as u32, 20],
            );
        }
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        present(&mut f);
        let after = f.m.ext.get::<State>().frames;
        rested_per_frame.push(after.rested_draws - before.rested_draws);
        reused_per_frame.push(after.reused_draws - before.reused_draws);
        fast_per_frame.push(after.fast_path_draws - before.fast_path_draws);
    }
    // Frame 1+: the steady draw always reuses while the churning bucket rests.
    assert!(
        reused_per_frame[1..].iter().all(|&r| r >= 1),
        "steady draw should keep reusing: {reused_per_frame:?}"
    );
    // Frame 3 rests the 16-draw particle bucket and routes it through fast capture.
    assert_eq!(
        rested_per_frame[3], particle_count as u64,
        "{rested_per_frame:?}"
    );
    assert!(
        fast_per_frame[3] >= particle_count as u64 - 1,
        "rested particle bucket should hit fast path: {fast_per_frame:?}"
    );
    // Once particles become steady (frame 6+), bucket rest ends and all 17 draws reuse.
    assert_eq!(
        *reused_per_frame.last().unwrap(),
        (particle_count + 1) as u64,
        "steady particles should resume full reuse: {reused_per_frame:?}"
    );
    assert_eq!(*rested_per_frame.last().unwrap(), 0);
}

// spec: GFX-REC-11
#[test]
fn fast_path_retains_more_than_256_distinct_states_without_thrashing() {
    let mut f = fixture();
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    let count = 300u32;
    let vertex =
        |x: f32, y: f32, color: u32| [x.to_bits(), y.to_bits(), 0u32, 1f32.to_bits(), color];
    let addr = f.packet([[0u32; 5]; 3]);
    let mut fast_per_frame = Vec::new();
    // Frames 0..2 trigger whole-target rest; frame 3 warms the fast cache with
    // 300 states; frames 4..5 re-probe reuse and rest again on frame 6.
    for frame_idx in 0..7u32 {
        if frame_idx == 6 {
            // Binding a texture on the disabled second stage must not evict
            // or bypass the entries warmed on frame 3.
            f.m.ext
                .get_mut::<State>()
                .tables
                .insert("IDirect3DTexture9", 0);
            let out = f.packet(0u32);
            f.okay(
                "IDirect3DDevice9::CreateTexture",
                &[d, 2, 2, 1, 0, 21, 1, out, 0],
            );
            let texture = f.m.cpu.read_u32(out).unwrap();
            f.okay("IDirect3DDevice9::SetTexture", &[d, 1, texture]);
        }
        let before = f.m.ext.get::<State>().frames;
        let offset = (frame_idx % 7) as f32;
        let tri = [
            vertex(1. + offset, 1., 0xff000000 | (frame_idx + 1)),
            vertex(4. + offset, 1., 0xff000000 | (frame_idx + 1)),
            vertex(1. + offset, 4., 0xff000000 | (frame_idx + 1)),
        ];
        f.m.cpu.write(addr, bytemuck::cast_slice(&tri)).unwrap();
        clear(&mut f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
        for i in 0..count {
            // Distinct TEXTUREFACTOR values give 300 unique fast-path state keys per frame.
            f.okay(
                "IDirect3DDevice9::SetRenderState",
                &[d, 60, 0xff00_0000 | i],
            );
            f.okay("IDirect3DDevice9::DrawPrimitiveUP", &[d, 4, 1, addr, 20]);
        }
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        present(&mut f);
        let after = f.m.ext.get::<State>().frames;
        fast_per_frame.push(after.fast_path_draws - before.fast_path_draws);
    }
    assert_eq!(
        *fast_per_frame.last().unwrap(),
        u64::from(count),
        "rested target with 300 distinct states should hit fast path without thrashing: {fast_per_frame:?}"
    );
}

// spec: GFX-REC-2, GFX-REC-11
#[test]
fn unlit_draws_ignore_material_and_light_changes_for_draw_keys_and_reuse() {
    let mut f = fixture();
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 137, 0]); // D3DRS_LIGHTING = FALSE
    let vertex =
        |x: f32, y: f32, color: u32| [x.to_bits(), y.to_bits(), 0u32, 1f32.to_bits(), color];
    let addr = f.packet([
        vertex(1., 1., 0xff00ff00),
        vertex(5., 1., 0xff00ff00),
        vertex(1., 5., 0xff00ff00),
    ]);
    let mat_a = f.packet([
        1f32, 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 4.,
    ]);
    let mat_b = f.packet([
        0f32, 1., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 8.,
    ]);
    let block_out = f.packet(0u32);
    f.okay("IDirect3DDevice9::SetMaterial", &[d, mat_a]);
    f.okay("IDirect3DDevice9::CreateStateBlock", &[d, 1, block_out]);
    let block = f.m.cpu.read_u32(block_out).unwrap();
    let unlit_key_a = draw_key(&mut env(&mut f), d);
    let fp_a = Some(device_of(&f, d)).unwrap().hot.borrow().fingerprints();

    clear(&mut f, 0xff000000);
    f.okay("IDirect3DDevice9::BeginScene", &[d]);
    f.okay("IDirect3DDevice9::DrawPrimitiveUP", &[d, 4, 1, addr, 20]);
    f.okay("IDirect3DDevice9::EndScene", &[d]);
    present(&mut f);

    // Changing Material while lighting is disabled must preserve draw_key and reuse
    // while still changing StateBlock fingerprints so Apply restores Material.
    f.okay("IDirect3DDevice9::SetMaterial", &[d, mat_b]);
    assert_eq!(draw_key(&mut env(&mut f), d), unlit_key_a);
    assert_ne!(
        Some(device_of(&f, d)).unwrap().hot.borrow().fingerprints()[0],
        fp_a[0]
    );
    let before = f.m.ext.get::<State>().frames;
    clear(&mut f, 0xff000000);
    f.okay("IDirect3DDevice9::BeginScene", &[d]);
    f.okay("IDirect3DDevice9::DrawPrimitiveUP", &[d, 4, 1, addr, 20]);
    f.okay("IDirect3DDevice9::EndScene", &[d]);
    present(&mut f);
    let after = f.m.ext.get::<State>().frames;
    assert_eq!(after.reused_draws - before.reused_draws, 1);

    // StateBlock::Apply must still detect the material change and restore mat_a.
    f.okay("IDirect3DStateBlock9::Apply", &[block]);
    assert_eq!(
        Some(device_of(&f, d)).unwrap().hot.borrow().fingerprints()[0],
        fp_a[0]
    );
    f.okay("IDirect3DStateBlock9::Release", &[block]);

    // When lighting is enabled, Material changes MUST change draw_key.
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 137, 1]);
    let lit_key_a = draw_key(&mut env(&mut f), d);
    f.okay("IDirect3DDevice9::SetMaterial", &[d, mat_b]);
    assert_ne!(draw_key(&mut env(&mut f), d), lit_key_a);
}

// spec: GFX-REC-11
#[test]
fn fast_path_skips_oversized_triangle_fan_while_caching_small_fans() {
    let mut f = fixture();
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    let vertex =
        |x: f32, y: f32, color: u32| [x.to_bits(), y.to_bits(), 0u32, 1f32.to_bits(), color];
    // 3000-triangle fan expands to 9000 u32 indices (~36 KiB) plus serialized suffix (~36 KiB),
    // exceeding MAX_ENTRY_BYTES (64 KiB). A 2-triangle fan stays well under budget.
    let big_primitives = 3000u32;
    let big_vertices: Vec<[u32; 5]> = (0..big_primitives + 2)
        .map(|i| vertex(1. + (i % 8) as f32, 1. + ((i / 8) % 8) as f32, 0xff204060))
        .collect();
    let big_addr =
        f.m.with_service_env(|e| alloc(e, (big_vertices.len() * 20) as u32))
            .unwrap();
    f.m.cpu
        .write(big_addr, bytemuck::cast_slice(&big_vertices))
        .unwrap();
    let small_addr = f.packet([[0u32; 5]; 4]);
    let mut fast_per_frame = Vec::new();
    for frame_idx in 0..7u32 {
        let before = f.m.ext.get::<State>().frames;
        let color = 0xff00_0000 | (frame_idx + 1);
        let small = [
            vertex(1., 1., color),
            vertex(5., 1., color),
            vertex(5., 5., color),
            vertex(1., 5., color),
        ];
        f.m.cpu
            .write(small_addr, bytemuck::cast_slice(&small))
            .unwrap();
        f.m.cpu
            .write(big_addr, bytemuck::cast_slice(&[vertex(1., 1., color)]))
            .unwrap();
        clear(&mut f, 0xff000000);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
        // D3DPT_TRIANGLEFAN = 6
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 6, big_primitives, big_addr, 20],
        );
        f.okay(
            "IDirect3DDevice9::DrawPrimitiveUP",
            &[d, 6, 2, small_addr, 20],
        );
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        present(&mut f);
        let after = f.m.ext.get::<State>().frames;
        fast_per_frame.push(after.fast_path_draws - before.fast_path_draws);
    }
    // Only the small fan enters and hits the fast cache; the oversized fan stays out of it.
    assert_eq!(
        *fast_per_frame.last().unwrap(),
        1,
        "only the small triangle fan should hit fast cache: {fast_per_frame:?}"
    );
}

// spec: GFX-REC-11
#[test]
fn draw_indexed_primitive_up_reuses_unchanged_draws_and_clears_bindings() {
    let (mut f, _) = reuse_fixture();
    let d = f.device;
    f.okay("IDirect3DDevice9::SetFVF", &[d, 0x44]);
    let vertices = [
        [0u32, 0, 0, 1f32.to_bits(), 0xff102030],
        [
            1f32.to_bits(),
            1f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
        [
            13f32.to_bits(),
            1f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
        [
            1f32.to_bits(),
            9f32.to_bits(),
            0,
            1f32.to_bits(),
            0xff00ff00,
        ],
    ];
    let v_addrs = [f.packet(vertices), f.packet(vertices)];
    let idx_addr = f.packet([1u16, 2u16, 3u16, 0u16]);
    let vb_out = f.packet(0u32);
    let ib_out = f.packet(0u32);
    f.okay(
        "IDirect3DDevice9::CreateVertexBuffer",
        &[d, 80, 0, 0x44, 1, vb_out, 0],
    );
    f.okay(
        "IDirect3DDevice9::CreateIndexBuffer",
        &[d, 16, 0, 101, 1, ib_out, 0],
    );
    let vb = f.m.cpu.read_u32(vb_out).unwrap();
    let ib = f.m.cpu.read_u32(ib_out).unwrap();

    let run_frame = |f: &mut Fixture, v_addr: u32| {
        clear(f, 0xff000000);
        f.okay("IDirect3DDevice9::SetStreamSource", &[d, 0, vb, 0, 20]);
        f.okay("IDirect3DDevice9::SetIndices", &[d, ib]);
        f.okay(
            "IDirect3DDevice9::DrawIndexedPrimitiveUP",
            &[d, 4, 1, 3, 1, idx_addr, 101, v_addr, 20],
        );
        {
            let hot = device_of(f, d).hot.borrow();
            assert!(hot.buffers.streams[0].buffer.is_none());
            assert!(hot.buffers.indices.is_none());
        }
        f.okay("IDirect3DDevice9::EndScene", &[d]);
        present(f);
        f.okay("IDirect3DDevice9::BeginScene", &[d]);
    };

    run_frame(&mut f, v_addrs[0]);
    let first = f.m.ext.get::<State>().frames;
    assert!(first.draw_key_hashes > 0);

    run_frame(&mut f, v_addrs[1]);
    let second = f.m.ext.get::<State>().frames;
    assert_eq!(second.fixed_draws - first.fixed_draws, 1);
    assert_eq!(second.draw_key_hashes, first.draw_key_hashes);
    assert_eq!(second.eliminated_frames - first.eliminated_frames, 1);

    // Mutating vertex 1 (inside minimum..minimum+vertices) invalidates the capture.
    f.m.cpu.write_u32(v_addrs[1] + 20 + 16, 0xffff0000).unwrap();
    run_frame(&mut f, v_addrs[1]);
    let third = f.m.ext.get::<State>().frames;
    assert!(third.draw_key_hashes > second.draw_key_hashes);
}

// spec: GFX-REC-1, GFX-REC-11
#[test]
fn indexed_up_reuse_validates_the_base_before_adding_the_first_index() {
    let (mut f, _) = reuse_fixture();
    let d = f.device;
    // Both offsets land in the fixture's zero-filled code page. A byte
    // comparison alone cannot distinguish the invalid base on the second draw.
    let first = 0x0040_0000u32 / 32;
    let indices = f.packet([first, first + 1, first + 2]);
    let draw = |base| [d, 4, first, 3, 1, indices, 102, base, 32];
    clear(&mut f, 0xff000000);
    f.okay("IDirect3DDevice9::DrawIndexedPrimitiveUP", &draw(32));
    f.okay("IDirect3DDevice9::EndScene", &[d]);
    present(&mut f);
    f.okay("IDirect3DDevice9::BeginScene", &[d]);
    clear(&mut f, 0xff000000);
    let result = f.call("IDirect3DDevice9::DrawIndexedPrimitiveUP", &draw(0));
    assert_eq!(f.finish(result), INVALID);
}
