//! Authored creation/presentation requests over the existing single GPU owner.
use super::*;
use adv_abi::ApiDiagnostics;
use adv_cpu::{JitCpu, backend::Guest};
use adv_device::gpu::{
    Image,
    test_support::{self, Frame},
};

// spec: GFX-REC-5, GFX-SWAP-1
#[test]
fn translated_parts_keep_offsets_at_clipped_tile_and_image_edges() {
    let rect = |x, y, w, h| Rect { x, y, w, h };
    let mut damage = Region::empty((133, 77));
    damage.add(rect(24, 8, 16, 1).into());
    damage.add(rect(128, 74, 1, 1).into());
    let logical = damage.clone();
    let source = rect(41, 31, 116, 68);
    let destination = rect(13, 7, 116, 68);
    let mut scratch = Vec::new();
    let parts = translated_parts(&damage, (32, 32), source, destination, &mut scratch);
    assert!(parts.eq([
        (rect(41, 31, 51, 25), rect(13, 7, 51, 25)),
        (rect(156, 88, 1, 11), rect(128, 64, 1, 11)),
    ]));
    assert_eq!(damage, logical);
    let native = translated_parts(&damage, (1, 1), source, destination, &mut scratch);
    assert!(native.eq([
        (rect(52, 32, 16, 8), rect(24, 8, 16, 8)),
        (rect(156, 96, 1, 3), rect(128, 72, 1, 3)),
    ]));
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
fn parameters() -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        BackBufferCount: 1,
        SwapEffect: 3,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        EnableAutoDepthStencil: 1,
        AutoDepthStencilFormat: 80,
        Flags: 1,
        ..D3DPRESENT_PARAMETERS::default()
    }
}
fn packet<T: bytemuck::Pod>(env: &mut Env<'_>, value: T) -> GuestPtr<T> {
    let pointer = GuestPtr::new(
        env.with_service_env(|e| alloc(e, std::mem::size_of::<T>() as u32))
            .unwrap(),
    );
    pointer.write(env.cpu, value).unwrap();
    pointer
}
fn validate(
    env: &mut Env<'_>,
    parameters: D3DPRESENT_PARAMETERS,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    window: u32,
    dirty: GuestPtr<()>,
) -> Result<(), u32> {
    env.with_service_env(|e| super::validate(e, parameters, source, destination, window, dirty))
        .map(|_| ())
}

#[test]
fn copy_parameters_preserve_effect_and_reject_multibuffer_or_multisample() {
    let mut machine = super::super::tests::machine();
    for windowed in [0, 1] {
        for count in [0, 1] {
            let input = D3DPRESENT_PARAMETERS {
                Windowed: windowed,
                BackBufferCount: count,
                ..parameters()
            };
            let output = machine
                .with_service_env(|e| normalize(e, input, 0, None, false))
                .unwrap();
            assert_eq!(output.SwapEffect, 3);
            assert_eq!(output.BackBufferCount, 1);
            assert_eq!(output.Flags, 1);
            assert_eq!(output.AutoDepthStencilFormat, 80);
        }
    }
    for input in [
        D3DPRESENT_PARAMETERS {
            BackBufferCount: 2,
            ..parameters()
        },
        D3DPRESENT_PARAMETERS {
            MultiSampleType: 2,
            ..parameters()
        },
    ] {
        assert_eq!(
            machine.with_service_env(|e| normalize(e, input, 0, None, false)),
            Err(INVALID)
        );
    }
    assert_eq!(
        machine.with_service_env(|e| normalize(
            e,
            D3DPRESENT_PARAMETERS {
                SwapEffect: 4,
                ..parameters()
            },
            0,
            None,
            false,
        )),
        Err(UNAVAILABLE)
    );
}

// spec: GFX-D3D9-2
#[test]
fn flip_and_discard_are_supported_without_copy_profile_but_copy_is_profile_gated() {
    let mut machine = super::super::tests::machine();
    let provider = machine.ext.get::<State>().provider;
    install(&mut machine, provider).unwrap();
    assert!(machine.ext.get::<State>().copy);
    machine.ext.get_mut::<State>().copy = false;
    assert_eq!(
        machine.with_service_env(|e| normalize(e, parameters(), 0, None, false)),
        Err(UNAVAILABLE)
    );
    for effect in [1, 2] {
        let supported = D3DPRESENT_PARAMETERS {
            SwapEffect: effect,
            ..parameters()
        };
        assert_eq!(
            machine
                .with_service_env(|e| normalize(e, supported, 0, None, false))
                .unwrap()
                .SwapEffect,
            effect
        );
    }
    let reason = presentation_unavailable(parameters(), false, false).unwrap();
    assert!(reason.contains("SwapEffect=0x3 (3)"), "{reason}");
}

#[test]
fn unavailable_creation_reports_requested_fields_and_absent_gpu_without_publication() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    let (factory, id) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let input = D3DPRESENT_PARAMETERS {
        SwapEffect: 4,
        BackBufferCount: 4,
        MultiSampleType: 2,
        MultiSampleQuality: 3,
        Flags: 4,
        PresentationInterval: 2,
        BackBufferFormat: 23,
        AutoDepthStencilFormat: 99,
        ..parameters()
    };
    let input_pointer = packet(&mut env, input);
    let output = packet(&mut env, 0xaabbccddu32);
    let aliases = env
        .sys
        .objects
        .alias_count(env.ext.get::<State>().com.namespace());
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input_pointer,
            output
        ),
        Outcome::Return(UNAVAILABLE)
    ));
    assert_eq!(input_pointer.read(env.cpu).unwrap(), input);
    assert_eq!(output.read(env.cpu).unwrap(), 0);
    let reason = env
        .ext
        .get::<ApiDiagnostics>()
        .warnings
        .keys()
        .next()
        .unwrap()
        .1
        .clone();
    for field in [
        "SwapEffect=0x4 (4)",
        "BackBufferCount=0x4 (4)",
        "MultiSampleType=0x2 (2)",
        "MultiSampleQuality=0x3 (3)",
        "Flags=0x4 (4)",
        "PresentationInterval=0x2 (2)",
        "BackBufferFormat=0x17 (23)",
        "AutoDepthStencilFormat=0x63 (99)",
        "behavior_flags=0x24",
        "requested BackBufferWidth=16",
        "hDeviceWindow=0x7788",
        "Windowed=1",
    ] {
        assert!(reason.contains(field), "{field}: {reason}");
    }
    input_pointer.write(env.cpu, parameters()).unwrap();
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input_pointer,
            output
        ),
        Outcome::Return(UNAVAILABLE)
    ));
    assert!(
        env.ext
            .get::<ApiDiagnostics>()
            .warnings
            .keys()
            .any(
                |(_, reason)| reason.starts_with("GPU backend is not installed")
                    && reason.contains("SwapEffect=3")
            )
    );
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(1)
    );
    assert_eq!(
        env.sys
            .objects
            .alias_count(env.ext.get::<State>().com.namespace()),
        aliases
    );
    assert_eq!(output.read(env.cpu).unwrap(), 0);
}

// spec: GFX-D3D9-2
#[test]
fn copy_rectangles_and_dirty_hints_validate_permissions_and_stretch_support() {
    let mut machine = super::super::tests::machine();
    machine.cpu.map(0x550000, 8192, Prot::RW).unwrap();
    machine.cpu.protect(0x551000, 4096, Prot::READ).unwrap();
    let mut env = env(&mut machine);
    let full = packet(
        &mut env,
        RECT {
            left: 0,
            top: 0,
            right: 16,
            bottom: 12,
        },
    );
    let partial = packet(
        &mut env,
        RECT {
            left: 2,
            top: 1,
            right: 5,
            bottom: 4,
        },
    );
    let region = packet(&mut env, [32u32, 1, 1, 16, 0, 0, 16, 12, 2, 1, 5, 4]);
    for (source, destination, window, dirty) in [
        (GuestPtr::new(0), GuestPtr::new(0), 0, GuestPtr::new(0)),
        (full, full, 0, GuestPtr::new(region.addr())),
        (full, full, 0x7788, GuestPtr::new(0)),
    ] {
        assert_eq!(
            validate(&mut env, parameters(), source, destination, window, dirty),
            Ok(())
        );
    }
    // A zero nRgnSize is allowed by RGNDATAHEADER; count still bounds the read.
    env.cpu.write_u32(region.addr() + 12, 0).unwrap();
    assert_eq!(
        validate(
            &mut env,
            parameters(),
            full,
            full,
            0,
            GuestPtr::new(region.addr())
        ),
        Ok(())
    );
    assert_eq!(
        validate(&mut env, parameters(), full, partial, 0, GuestPtr::new(0)),
        Ok(())
    );
    assert_eq!(
        validate(&mut env, parameters(), partial, full, 0, GuestPtr::new(0)),
        Ok(())
    );
    // Clipping retains the requested sampling ratio.
    let clipped_stretch = packet(
        &mut env,
        RECT {
            left: -1,
            top: 0,
            right: 16,
            bottom: 12,
        },
    );
    assert_eq!(
        validate(
            &mut env,
            parameters(),
            full,
            clipped_stretch,
            0,
            GuestPtr::new(0)
        ),
        Ok(())
    );
    // Extreme i32 stretched RECT spans must not overflow.
    let huge_src = packet(
        &mut env,
        RECT {
            left: i32::MIN,
            top: 0,
            right: i32::MAX - 1,
            bottom: 12,
        },
    );
    let huge_dst = packet(
        &mut env,
        RECT {
            left: i32::MIN,
            top: 0,
            right: i32::MAX,
            bottom: 12,
        },
    );
    assert_eq!(
        validate(
            &mut env,
            parameters(),
            huge_src,
            huge_dst,
            0,
            GuestPtr::new(0)
        ),
        Ok(())
    );
    // Completely off-screen stretched destination is a no-op rather than an error.
    let offscreen_stretch = packet(
        &mut env,
        RECT {
            left: 32,
            top: 0,
            right: 40,
            bottom: 6,
        },
    );
    assert_eq!(
        validate(
            &mut env,
            parameters(),
            full,
            offscreen_stretch,
            0,
            GuestPtr::new(0)
        ),
        Ok(())
    );
    assert_eq!(
        validate(&mut env, parameters(), full, full, 0x9999, GuestPtr::new(0)),
        Err(UNAVAILABLE)
    );
    for (source, destination, dirty) in [
        (GuestPtr::new(1), full, GuestPtr::new(0)),
        (full, GuestPtr::new(0x552000), GuestPtr::new(0)),
        (full, full, GuestPtr::new(0x550ff0)),
    ] {
        assert_eq!(
            validate(&mut env, parameters(), source, destination, 0, dirty),
            Err(INVALID)
        );
    }
    env.cpu.write_u32(region.addr() + 8, u32::MAX).unwrap();
    assert_eq!(
        validate(
            &mut env,
            parameters(),
            full,
            full,
            0,
            GuestPtr::new(region.addr())
        ),
        Err(INVALID)
    );
    for effect in [1, 2] {
        let flip = D3DPRESENT_PARAMETERS {
            SwapEffect: effect,
            ..parameters()
        };
        assert_eq!(
            validate(
                &mut env,
                flip,
                GuestPtr::new(0),
                GuestPtr::new(0),
                0x7788,
                GuestPtr::new(0)
            ),
            Ok(())
        );
        assert_eq!(
            validate(
                &mut env,
                flip,
                GuestPtr::new(0),
                GuestPtr::new(0),
                0x9999,
                GuestPtr::new(0)
            ),
            Err(UNAVAILABLE)
        );
        assert_eq!(
            validate(&mut env, flip, full, full, 0, GuestPtr::new(region.addr())),
            Err(INVALID)
        );
    }
    let discard = D3DPRESENT_PARAMETERS {
        SwapEffect: 1,
        ..parameters()
    };
    assert_eq!(
        validate(&mut env, discard, full, full, 0, GuestPtr::new(0)),
        Ok(())
    );
    assert_eq!(
        validate(
            &mut env,
            discard,
            full,
            full,
            0,
            GuestPtr::new(region.addr())
        ),
        Err(INVALID)
    );
    assert_eq!(
        validate(
            &mut env,
            discard,
            GuestPtr::new(0),
            GuestPtr::new(0),
            0,
            GuestPtr::new(0)
        ),
        Ok(())
    );
}

#[test]
fn clipping_preserves_pixel_correspondence_and_original_stretch_edges() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    for (source, destination, transfer) in [
        (
            RECT {
                left: -2,
                top: -1,
                right: 5,
                bottom: 4,
            },
            RECT {
                left: 11,
                top: 8,
                right: 18,
                bottom: 13,
            },
            Some(Transfer::Translate {
                source: Rect {
                    x: 0,
                    y: 0,
                    w: 3,
                    h: 3,
                },
                destination: Rect {
                    x: 13,
                    y: 9,
                    w: 3,
                    h: 3,
                },
            }),
        ),
        (
            RECT {
                left: 3,
                top: 2,
                right: 7,
                bottom: 6,
            },
            RECT {
                left: -1,
                top: -2,
                right: 3,
                bottom: 2,
            },
            Some(Transfer::Translate {
                source: Rect {
                    x: 4,
                    y: 4,
                    w: 3,
                    h: 2,
                },
                destination: Rect {
                    x: 0,
                    y: 0,
                    w: 3,
                    h: 2,
                },
            }),
        ),
        (
            RECT {
                left: 40,
                top: 40,
                right: 44,
                bottom: 44,
            },
            RECT {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            },
            None,
        ),
        (
            RECT {
                left: i32::MIN,
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
            },
            RECT {
                left: i32::MIN,
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
            },
            Some(Transfer::Translate {
                source: Rect {
                    x: 0,
                    y: 0,
                    w: 16,
                    h: 12,
                },
                destination: Rect {
                    x: 0,
                    y: 0,
                    w: 16,
                    h: 12,
                },
            }),
        ),
        (
            RECT {
                left: 0,
                top: 0,
                right: 16,
                bottom: 12,
            },
            RECT {
                left: 0,
                top: 0,
                right: 8,
                bottom: 6,
            },
            Some(Transfer::Stretch {
                mapping: BlitMapping {
                    source: [0, 0, 16, 12],
                    destination: [0, 0, 8, 6],
                },
                visible: Rect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 6,
                },
            }),
        ),
    ] {
        let source = packet(&mut env, source);
        let destination = packet(&mut env, destination);
        assert_eq!(
            env.with_service_env(|e| super::validate(
                e,
                parameters(),
                source,
                destination,
                0,
                GuestPtr::new(0)
            )),
            Ok(Some(Copy {
                width: 16,
                height: 12,
                transfer
            }))
        );
    }
    assert!(env.ext.try_get::<ApiDiagnostics>().is_none());
}

#[derive(Default)]
struct Surfaces {
    next: u32,
    serial: u64,
    targets: BTreeMap<u32, Target>,
    frames: Vec<Frame>,
}
fn pixels(env: &mut Env<'_>, image: &Image) -> Vec<u8> {
    super::super::tests::flush_recordings(env);
    let mut transfer = env
        .ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .readback(image, None)
        .unwrap();
    transfer.take_completion_job().unwrap()();
    transfer.poll().unwrap().unwrap()
}

fn frame_pixels(env: &mut Env<'_>, frame: &Frame) -> Vec<u8> {
    super::super::tests::flush_recordings(env);
    frame.pixels(env.ext.get_mut::<State>().gpu.as_mut().unwrap())
}

fn install_surfaces(env: &mut Env<'_>) {
    let gpu = adv_device::gpu::test_support::request(!cfg!(any(
        target_os = "macos",
        target_os = "android"
    )))
    .expect("software COPY GPU fixture");
    env.ext.insert(Surfaces::default());
    let state = env.ext.get_mut::<State>();
    state.gpu = Some(gpu);
    state.provider.insert = |ext, target| {
        let surfaces = ext.get_mut::<Surfaces>();
        surfaces.next += 1;
        surfaces.targets.insert(surfaces.next, target);
        Ok(surfaces.next)
    };
    state.provider.target = |ext, surface| ext.get::<Surfaces>().targets.get(&surface).cloned();
    state.provider.replace = |ext, surface, target| {
        *ext.get_mut::<Surfaces>().targets.get_mut(&surface).unwrap() = target;
        Ok(())
    };
    state.provider.remove = |ext, _, surface| {
        ext.get_mut::<Surfaces>().targets.remove(&surface).unwrap();
        Ok(())
    };
    state.provider.present_copy = |env, _, surface, damage, gpu| {
        let surfaces = env.ext.get_mut::<Surfaces>();
        let serial = surfaces.serial + 1;
        let frame = test_support::present(gpu, &surfaces.targets[&surface].image, damage, serial)?;
        surfaces.frames.push(frame);
        surfaces.serial = serial;
        Ok(serial)
    };
    state.provider.present = |env, hwnd, surface, _, gpu| {
        let copy = env.ext.get::<State>().provider.present_copy;
        copy(env, hwnd, surface, None, gpu)
    };
    state.provider.presentation_serial = |ext, _, _| Some(ext.get::<Surfaces>().serial);
    state.provider.repeat = |ext, _| {
        let s = ext.get_mut::<Surfaces>();
        s.serial += 1;
        Ok(s.serial)
    };
}

// spec: GFX-D3D9-2
#[test]
fn flip_rotates_pixels_through_each_back_buffer_and_the_front() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    install_surfaces(&mut env);
    let (factory, _) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let input = packet(
        &mut env,
        D3DPRESENT_PARAMETERS {
            SwapEffect: 2,
            BackBufferCount: 2,
            ..parameters()
        },
    );
    let output = packet(&mut env, 0u32);
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input,
            output,
        ),
        Outcome::Return(0)
    ));
    let pointer = output.read(env.cpu).unwrap();
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.parameters.SwapEffect),
        2
    );
    let back = |env: &mut Env<'_>, index| {
        let id = env.with_service_env(|e| {
            device(e, pointer)
                .unwrap()
                .chain
                .back_buffer_at(index)
                .unwrap()
        });
        let Some(Payload::Resource(r)) = env
            .ext
            .get::<State>()
            .com
            .get_identity(&env.sys.objects, id)
        else {
            unreachable!()
        };
        (
            id,
            env.ext.get::<Surfaces>().targets[&r.surface.unwrap()].clone(),
        )
    };
    let (first, a) = back(&mut env, 0);
    let (second, b) = back(&mut env, 1);
    let gpu = env.ext.get_mut::<State>().gpu.as_mut().unwrap();
    gpu.clear(&a, Some([1.0, 0.0, 0.0, 1.0]), None).unwrap();
    gpu.clear(&b, Some([0.0, 1.0, 0.0, 1.0]), None).unwrap();
    let red = pixels(&mut env, &a.image);
    let green = pixels(&mut env, &b.image);
    assert_ne!(red, green);
    let show = |env: &mut Env<'_>| {
        assert!(matches!(
            present(
                env,
                GuestPtr::new(pointer),
                GuestPtr::new(0),
                GuestPtr::new(0),
                Handle(0x7788),
                GuestPtr::new(0),
            ),
            Outcome::Return(0)
        ));
    };
    for (index, expected) in [&red, &green].into_iter().enumerate() {
        show(&mut env);
        let snapshot = env.ext.get::<Surfaces>().frames[index].clone();
        assert_eq!(&frame_pixels(&mut env, &snapshot), expected);
        assert_eq!(back(&mut env, 0).0, first);
        assert_eq!(back(&mut env, 1).0, second);
        if index == 0 {
            let next = back(&mut env, 0).1;
            assert_eq!(pixels(&mut env, &next.image), green);
        }
    }
    let recycled = back(&mut env, 1).1;
    assert_eq!(pixels(&mut env, &recycled.image), red);

    // With one back buffer, drawing the next frame must leave the front intact.
    input
        .write(
            env.cpu,
            D3DPRESENT_PARAMETERS {
                SwapEffect: 2,
                ..parameters()
            },
        )
        .unwrap();
    assert!(matches!(
        reset(&mut env, GuestPtr::new(pointer), input),
        Outcome::Return(0)
    ));
    assert_eq!(env.ext.get::<Surfaces>().targets.len(), 1);
    for color in [0xffff0000, 0xff00ff00] {
        assert!(matches!(
            super::super::clear(
                &mut env,
                GuestPtr::new(pointer),
                0,
                GuestPtr::new(0),
                1,
                color,
                1.0,
                0
            ),
            Outcome::Return(0)
        ));
        show(&mut env);
    }
    let recycled = back(&mut env, 0).1;
    assert_eq!(pixels(&mut env, &recycled.image), red);
    let front = env.with_service_env(|e| device(e, pointer).unwrap().chain.flip_front.unwrap());
    let image = env.ext.get::<Surfaces>().targets[&front].image.clone();
    assert_eq!(pixels(&mut env, &image), green);
}

#[test]
fn copy_create_present_retains_pixels_and_reset_retains_effect_using_one_gpu() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    install_surfaces(&mut env);
    let (factory, _) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let aliases = env
        .sys
        .objects
        .alias_count(env.ext.get::<State>().com.namespace());
    let input = packet(&mut env, parameters());
    let output = packet(&mut env, 0u32);
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input,
            output
        ),
        Outcome::Return(0)
    ));
    let pointer = output.read(env.cpu).unwrap();
    assert_ne!(pointer, 0);
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.parameters.SwapEffect),
        3
    );
    assert_eq!(input.read(env.cpu).unwrap().SwapEffect, 3);
    let surface = env.with_service_env(|e| device(e, pointer).unwrap().chain.surface);
    let target = env.ext.get::<Surfaces>().targets[&surface].clone();
    let expected = (0..16 * 12)
        .flat_map(|i| [i as u8, (i * 7) as u8, (i * 13) as u8, 255])
        .collect::<Vec<_>>();
    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .upload(
            &target.image,
            adv_device::surface::Rect {
                x: 0,
                y: 0,
                w: 16,
                h: 12,
            },
            64,
            &expected,
        )
        .unwrap();
    assert_eq!(pixels(&mut env, &target.image), expected);
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    assert_eq!(pixels(&mut env, &target.image), expected);
    let snapshot = env.ext.get::<Surfaces>().frames[0].clone();
    assert_eq!(frame_pixels(&mut env, &snapshot), expected);
    let front = env.with_service_env(|e| device(e, pointer).unwrap().chain.front.unwrap());
    assert_ne!(front, surface);
    assert_eq!(env.ext.get::<Surfaces>().targets.len(), 2);
    // Rendering after Present changes the original target but not its frame snapshot.
    assert!(matches!(
        super::super::clear(
            &mut env,
            GuestPtr::new(pointer),
            0,
            GuestPtr::new(0),
            1,
            0xff00ff00,
            1.0,
            0
        ),
        Outcome::Return(0)
    ));
    let green = [0u8, 255, 0, 255].repeat(16 * 12);
    assert_eq!(pixels(&mut env, &target.image), green);
    assert_eq!(frame_pixels(&mut env, &snapshot), expected);
    let full = packet(
        &mut env,
        RECT {
            left: 0,
            top: 0,
            right: 16,
            bottom: 12,
        },
    );
    let partial = packet(
        &mut env,
        RECT {
            left: 2,
            top: 1,
            right: 5,
            bottom: 4,
        },
    );
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            partial,
            full,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    assert_eq!(env.ext.get::<Surfaces>().frames.len(), 2);
    assert_eq!(pixels(&mut env, &target.image), green);
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            full,
            full,
            Handle(0x7788),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    assert_eq!(pixels(&mut env, &target.image), green);
    let replacement = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 8,
        BackBufferHeight: 6,
        ..parameters()
    };
    input
        .write(
            env.cpu,
            D3DPRESENT_PARAMETERS {
                BackBufferCount: 2,
                ..replacement
            },
        )
        .unwrap();
    assert!(matches!(
        reset(&mut env, GuestPtr::new(pointer), input),
        Outcome::Return(INVALID)
    ));
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.front),
        Some(front)
    );
    let front_target = env.ext.get::<Surfaces>().targets[&front].clone();
    assert_eq!(pixels(&mut env, &front_target.image), green);
    input.write(env.cpu, replacement).unwrap();
    assert!(matches!(
        reset(&mut env, GuestPtr::new(pointer), input),
        Outcome::Return(0)
    ));
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.parameters),
        replacement
    );
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.front),
        None
    );
    assert!(!env.ext.get::<Surfaces>().targets.contains_key(&front));
    assert_eq!(input.read(env.cpu).unwrap(), replacement);
    let replacement_target = env.ext.get::<Surfaces>().targets[&surface].clone();
    assert_eq!(
        (
            replacement_target.image.width(),
            replacement_target.image.height()
        ),
        (8, 6)
    );
    assert!(!target.image.shares_storage(&replacement_target.image));
    let bad = D3DPRESENT_PARAMETERS {
        BackBufferCount: 2,
        ..replacement
    };
    input.write(env.cpu, bad).unwrap();
    assert!(matches!(
        reset(&mut env, GuestPtr::new(pointer), input),
        Outcome::Return(INVALID)
    ));
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.parameters),
        replacement
    );
    assert_eq!(
        env.with_service_env(|e| super::super::release(e, pointer)),
        0
    );
    assert_eq!(
        env.sys
            .objects
            .alias_count(env.ext.get::<State>().com.namespace()),
        aliases
    );
    assert!(env.ext.get::<Surfaces>().targets.is_empty());

    assert!(env.ext.get::<State>().pending.is_empty());
    assert!(env.ext.get::<State>().transfers.is_empty());
}

// spec: GFX-SWAP-1
#[test]
fn partial_copy_preserves_front_pixels_back_buffer_and_prior_snapshots() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    install_surfaces(&mut env);
    let (factory, _) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let input = packet(&mut env, parameters());
    let output = packet(&mut env, 0u32);
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input,
            output
        ),
        Outcome::Return(0)
    ));
    let pointer = output.read(env.cpu).unwrap();
    let back = env.with_service_env(|e| device(e, pointer).unwrap().chain.surface);
    let target = env.ext.get::<Surfaces>().targets[&back].clone();
    let original = (0..16 * 12)
        .flat_map(|i| [i as u8, (i * 7) as u8, (i * 13) as u8, 255])
        .collect::<Vec<_>>();
    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .upload(
            &target.image,
            Rect {
                x: 0,
                y: 0,
                w: 16,
                h: 12,
            },
            64,
            &original,
        )
        .unwrap();
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let front = env.with_service_env(|e| device(e, pointer).unwrap().chain.front.unwrap());
    let front_target = env.ext.get::<Surfaces>().targets[&front].clone();
    let first_snapshot = env.ext.get::<Surfaces>().frames[0].clone();

    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .clear(&target, Some([0.0, 1.0, 0.0, 1.0]), None)
        .unwrap();
    let top = packet(
        &mut env,
        RECT {
            left: 0,
            top: 0,
            right: 16,
            bottom: 8,
        },
    );
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            top,
            top,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let mut expected = original.clone();
    expected[..16 * 8 * 4].copy_from_slice(&[0u8, 255, 0, 255].repeat(16 * 8));
    assert_eq!(pixels(&mut env, &front_target.image), expected);
    let second_snapshot = env.ext.get::<Surfaces>().frames[1].clone();
    assert_eq!(frame_pixels(&mut env, &second_snapshot), expected);
    assert_eq!(frame_pixels(&mut env, &first_snapshot), original);
    assert_eq!(
        pixels(&mut env, &target.image),
        [0u8, 255, 0, 255].repeat(16 * 12)
    );

    // A repeated partial COPY must retain the composed front, including
    // the pixels outside the requested rectangle.
    #[derive(Default)]
    struct Repeated(Option<u32>);
    env.ext.get_mut::<State>().provider.repeat = |ext, id| {
        ext.get_or_default::<Repeated>().0 = Some(id);
        let surfaces = ext.get_mut::<Surfaces>();
        surfaces.serial += 1;
        Ok(surfaces.serial)
    };
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            top,
            top,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    assert_eq!(env.ext.get::<Repeated>().0, Some(front));
    assert_eq!(pixels(&mut env, &front_target.image), expected);

    let changed = (0..16 * 12)
        .flat_map(|i| [(i * 11) as u8, 23, (255 - i) as u8, 255])
        .collect::<Vec<_>>();
    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .upload(
            &target.image,
            Rect {
                x: 0,
                y: 0,
                w: 16,
                h: 12,
            },
            64,
            &changed,
        )
        .unwrap();
    let source = packet(
        &mut env,
        RECT {
            left: -2,
            top: -1,
            right: 5,
            bottom: 4,
        },
    );
    let destination = packet(
        &mut env,
        RECT {
            left: 11,
            top: 8,
            right: 18,
            bottom: 13,
        },
    );
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            source,
            destination,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    for y in 0..3 {
        let src = y * 16 * 4;
        let dst = ((y + 9) * 16 + 13) * 4;
        expected[dst..dst + 3 * 4].copy_from_slice(&changed[src..src + 3 * 4]);
    }
    assert_eq!(pixels(&mut env, &front_target.image), expected);
    assert_eq!(pixels(&mut env, &target.image), changed);
    assert_eq!(frame_pixels(&mut env, &first_snapshot), original);
    assert_eq!(
        &frame_pixels(&mut env, &second_snapshot)[16 * 8 * 4..],
        &original[16 * 8 * 4..]
    );

    let outside = packet(
        &mut env,
        RECT {
            left: 40,
            top: 40,
            right: 44,
            bottom: 44,
        },
    );
    let small = packet(
        &mut env,
        RECT {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
    );
    // Writes queued by a failed Present must not leak into a later partial frame.
    struct Submitted(Image);
    let gpu = env.ext.get_mut::<State>().gpu.as_mut().unwrap();
    let frozen = gpu.target(16, 12, false).unwrap().image;
    gpu.point_copy(&front_target.image, &frozen).unwrap();
    env.ext.insert(Submitted(frozen));
    let provider = &mut env.ext.get_mut::<State>().provider;
    provider.front_image = |ext, _| Ok(ext.get::<Submitted>().0.clone());
    let publish = provider.present_copy;
    let fail: PresentFn = |_, _, _, _, _| Err(Error::Invalid("presentation failed".into()));
    provider.present_copy = fail;
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            small,
            small,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(INVALID)
    ));
    env.ext.get_mut::<State>().provider.present_copy = publish;
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            outside,
            small,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    assert_eq!(pixels(&mut env, &front_target.image), expected);
    assert_eq!(env.ext.get::<Surfaces>().frames.len(), 4);

    // A failed resize must leave the submitted image available to front readers.
    let provider = &mut env.ext.get_mut::<State>().provider;
    provider.window = |_, _, _, _| Some((8, 6));
    provider.present_copy = fail;
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(INVALID)
    ));
    let submitted = env.with_service_env(|e| device(e, pointer).unwrap().chain.submitted.unwrap());
    assert_eq!(
        env.ext.get::<Surfaces>().targets[&submitted].image.id(),
        front_target.image.id()
    );
    assert_eq!(
        env.with_service_env(|e| device(e, pointer).unwrap().chain.front),
        Some(front)
    );
    assert_eq!(env.ext.get::<Surfaces>().targets.len(), 2);

    env.ext.get_mut::<State>().provider.present_copy = publish;
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let resized = env.with_service_env(|e| device(e, pointer).unwrap().chain.submitted.unwrap());
    let targets = &env.ext.get::<Surfaces>().targets;
    assert_eq!(targets.len(), 2);
    assert_eq!(
        (
            targets[&resized].image.width(),
            targets[&resized].image.height()
        ),
        (8, 6)
    );
    assert!(env.ext.try_get::<ApiDiagnostics>().is_none());
    assert_eq!(
        env.with_service_env(|e| super::super::release(e, pointer)),
        0
    );
    assert!(env.ext.get::<Surfaces>().targets.is_empty());
    assert_eq!(frame_pixels(&mut env, &first_snapshot), original);
}

// spec: GFX-PACE-1
#[test]
fn copy_present_uses_published_front_surface_for_visible_pacing() {
    #[derive(Default)]
    struct BaseSource {
        id: Option<u32>,
    }

    let mut machine = super::super::tests::machine();
    machine
        .spawn("present", adv_machine::layout::PARK_ADDR, &[], 0x10000)
        .unwrap();
    let mut env = env(&mut machine);
    install_surfaces(&mut env);
    env.ext.insert(BaseSource::default());
    {
        let state = env.ext.get_mut::<State>();
        state.provider.present_copy = |env, _, surface, damage, gpu| {
            let surfaces = env.ext.get_mut::<Surfaces>();
            let serial = surfaces.serial + 1;
            let frame =
                test_support::present(gpu, &surfaces.targets[&surface].image, damage, serial)?;
            surfaces.frames.push(frame);
            surfaces.serial = serial;
            env.ext.get_mut::<BaseSource>().id = Some(surface);
            Ok(serial)
        };
        // Hidden device window whose published COPY front supplies the
        // compositor's base image still paces at the guest refresh rate.
        state.provider.visible = |ext, _, _, surface| {
            let base = ext.get::<BaseSource>().id;
            Some(surface.is_some() && base == surface)
        };
    }
    let (factory, _) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let mut p = parameters();
    p.PresentationInterval = 0;
    let input = packet(&mut env, p);
    let output = packet(&mut env, 0u32);
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input,
            output
        ),
        Outcome::Return(0)
    ));
    let pointer = output.read(env.cpu).unwrap();
    let back = env.with_service_env(|e| device(e, pointer).unwrap().chain.surface);
    // Present 1 creates and publishes the COPY front surface.
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let front = env.with_service_env(|e| device(e, pointer).unwrap().chain.front.unwrap());
    assert_ne!(front, back);
    assert_eq!(env.ext.get::<BaseSource>().id, Some(front));
    // Presents must check `front` (not `back`), seeing visible=true: the second
    // takes a display slot, and the third paces to its 60 Hz boundary.
    let mut again = || {
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            GuestPtr::new(0),
            Handle(0),
            GuestPtr::new(0),
        )
    };
    assert!(matches!(again(), Outcome::Return(0)));
    let outcome = again();
    assert!(
        matches!(outcome, Outcome::Block { wait: Wait::Until(at), .. } if at > env.sys.clock.now_us()),
        "COPY present with hidden HWND whose front is base_source must pace"
    );
}

// spec: GFX-D3D9-2, GFX-SWAP-1
#[test]
fn stretched_copy_retains_back_buffer_and_clips_without_rescaling() {
    let mut machine = super::super::tests::machine();
    let mut env = env(&mut machine);
    install_surfaces(&mut env);
    let (factory, _) = env
        .with_service_env(|e| {
            object(
                e,
                "IDirect3D9",
                IID_FACTORY,
                Payload::Factory(Dialect::D3D9),
            )
        })
        .unwrap();
    let input = packet(&mut env, parameters());
    let output = packet(&mut env, 0u32);
    assert!(matches!(
        create_device(
            &mut env,
            GuestPtr::new(factory),
            0,
            1,
            Handle(0x7788),
            0x24,
            input,
            output
        ),
        Outcome::Return(0)
    ));
    let pointer = output.read(env.cpu).unwrap();
    let back = env.with_service_env(|e| device(e, pointer).unwrap().chain.surface);
    let target = env.ext.get::<Surfaces>().targets[&back].clone();
    // Fill back buffer with solid blue (BGRA: 255, 0, 0, 255) and stretch it into the top-left 8x6 quadrant.
    let blue = [255u8, 0, 0, 255];
    let back_pixels = blue.repeat(16 * 12);
    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .upload(
            &target.image,
            Rect {
                x: 0,
                y: 0,
                w: 16,
                h: 12,
            },
            64,
            &back_pixels,
        )
        .unwrap();
    let dest = packet(
        &mut env,
        RECT {
            left: 0,
            top: 0,
            right: 8,
            bottom: 6,
        },
    );
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            GuestPtr::new(0),
            dest,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let front = env.with_service_env(|e| device(e, pointer).unwrap().chain.front.unwrap());
    let front_target = env.ext.get::<Surfaces>().targets[&front].clone();
    let front_pixels = pixels(&mut env, &front_target.image);
    for y in 0..12 {
        for x in 0..16 {
            let offset = (y * 16 + x) * 4;
            let expected = if x < 8 && y < 6 { blue } else { [0, 0, 0, 255] };
            assert_eq!(
                &front_pixels[offset..offset + 4],
                &expected,
                "mismatch at ({x}, {y})"
            );
        }
    }
    assert_eq!(pixels(&mut env, &target.image), back_pixels);

    // The visible half of the destination must sample only the green half of
    // the crop. Refitting the source after clipping would also copy blue.
    let green = [0, 255, 0, 255];
    env.ext
        .get_mut::<State>()
        .gpu
        .as_mut()
        .unwrap()
        .upload(
            &target.image,
            Rect {
                x: 8,
                y: 0,
                w: 8,
                h: 12,
            },
            32,
            &green.repeat(8 * 12),
        )
        .unwrap();
    let crop = packet(
        &mut env,
        RECT {
            left: 4,
            top: 0,
            right: 12,
            bottom: 12,
        },
    );
    let dest = packet(
        &mut env,
        RECT {
            left: -2,
            top: 0,
            right: 2,
            bottom: 12,
        },
    );
    assert!(matches!(
        present(
            &mut env,
            GuestPtr::new(pointer),
            crop,
            dest,
            Handle(0),
            GuestPtr::new(0)
        ),
        Outcome::Return(0)
    ));
    let clipped = pixels(&mut env, &front_target.image);
    for (after, before) in clipped
        .as_chunks::<64>()
        .0
        .iter()
        .zip(front_pixels.as_chunks::<64>().0)
    {
        assert_eq!(&after[..8], &green.repeat(2));
        assert_eq!(&after[8..], &before[8..]);
    }
    assert_eq!(
        env.with_service_env(|e| super::super::release(e, pointer)),
        0
    );
}
