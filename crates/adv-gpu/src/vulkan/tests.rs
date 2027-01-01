use super::*;
use std::time::Duration;

macro_rules! gpu {
    ($disable:expr) => {
        test_device!(DeviceOptions {
            software: !cfg!(target_os = "android"),
            // Shell processes on user builds cannot load layers.
            validation: !cfg!(target_os = "android"),
            disable: $disable,
            ..DeviceOptions::default()
        })
    };
}
fn pass<'a>(
    view: &'a crate::ImageView,
    area: Rect,
    load: Load<[f64; 4]>,
    store: Store,
    resolve: Option<&'a crate::ImageView>,
) -> RenderPassDesc<'a> {
    RenderPassDesc {
        colors: [ColorAttachment {
            view,
            load,
            store,
            resolve,
        }]
        .into_iter()
        .collect(),
        depth_stencil: None,
        area,
        timestamps: None,
        label: "internal pass",
    }
}
fn finish(queue: &mut crate::Queue, encoder: crate::Encoder) {
    let token = queue.submit(encoder).unwrap();
    assert!(queue.wait(token, Duration::from_secs(20)).unwrap());
}
fn create_image(
    device: &crate::Device,
    format: Format,
    size: Extent,
    mips: u32,
    samples: u32,
) -> crate::Image {
    device
        .create_image(&ImageDesc {
            dimension: Dimension::D2,
            size,
            format,
            mips,
            samples,
            usage: Usage::COLOR
                | Usage::SAMPLED
                | if samples == 1 {
                    Usage::COPY_SRC | Usage::COPY_DST
                } else {
                    Usage::empty()
                },
            // Exercises the mutable image with a format list.
            view_formats: if format == Format::Rgba8Unorm {
                &[Format::Rgba8Srgb]
            } else {
                &[]
            },
            label: "internal image",
        })
        .unwrap()
}
fn readback(device: &crate::Device, size: u64) -> crate::Buffer {
    device
        .create_buffer(&BufferDesc {
            size,
            usage: BufferUsage::COPY_DST,
            memory: Memory::Readback,
            label: "internal results",
        })
        .unwrap()
}
fn read_image(
    encoder: &mut crate::Encoder,
    image: &crate::Image,
    mip: u32,
    layer: u32,
    size: Extent,
    dst: &crate::Buffer,
) {
    encoder.copy_image_to_buffer(
        ImageCopy {
            image,
            mip,
            layer,
            origin: (0, 0, 0),
        },
        BufferCopy {
            buffer: dst,
            offset: 0,
            row_pitch: 0,
            rows: 0,
        },
        size,
    );
}
fn bytes(buffer: &crate::Buffer) -> &[u8] {
    // SAFETY: Every caller waits for the writing submission before reading.
    unsafe { &*buffer.mapped().unwrap().as_ptr() }
}

#[cfg(target_os = "android")]
#[test]
fn present_batches_reuse_fences_and_preserve_content() {
    for disable in [Modern::empty(), Modern::all()] {
        let (device, mut queue) = gpu!(disable);
        if !device
            .caps()
            .features
            .contains(Features::PRESENTABLE_BUFFERS)
        {
            continue;
        }
        let mut pool = device
            .create_present_pool(&PoolDesc {
                color: None,
                width: 8,
                height: 8,
                format: present::FORMAT,
                count: 2,
                storage: false,
                label: "present batch",
            })
            .unwrap();
        let size = Extent {
            width: 8,
            height: 8,
            depth_or_layers: 1,
        };
        let outputs = [readback(&device, 8 * 8 * 4), readback(&device, 8 * 8 * 4)];
        for frame in 0..4 {
            let mut images: Vec<_> = (0..2)
                .map(|_| pool.acquire(&mut queue).unwrap().unwrap())
                .collect();
            if frame != 0 {
                assert!(images.iter().all(|i| i.age().is_some()));
                // An abandoned recording must leave the foreign state intact.
                let mut abandoned = queue.encoder("abandoned acquire");
                read_image(&mut abandoned, images[0].image(), 0, 0, size, &outputs[0]);
                drop(abandoned);
                assert_eq!(
                    images[0].image().inner.core.states.lock().unwrap()[0].family,
                    vk::QUEUE_FAMILY_FOREIGN_EXT
                );
            }
            let mut encoder = queue.encoder("present batch");
            for (image, output) in images.iter().zip(&outputs) {
                let (area, color) = if frame == 0 {
                    (
                        Rect {
                            x: 0,
                            y: 0,
                            w: 8,
                            h: 8,
                        },
                        [1.0, 0.0, 0.0, 1.0],
                    )
                } else {
                    (
                        Rect {
                            x: 0,
                            y: 0,
                            w: 1,
                            h: 1,
                        },
                        [0.0, 1.0, 0.0, 1.0],
                    )
                };
                drop(encoder.render_pass(&pass(
                    image.image().view(),
                    area,
                    Load::Clear(color),
                    Store::Store,
                    None,
                )));
                read_image(&mut encoder, image.image(), 0, 0, size, output);
            }
            let token = queue
                .submit_present(encoder, &mut images.iter_mut().collect::<Vec<_>>())
                .unwrap();
            for mut image in images {
                let fence = image.acquire_fence();
                // Loop the GPU's sync fd back as the compositor release. The
                // next batch must import it, even before this token completes.
                image.released(fence);
            }
            if frame != 3 {
                continue;
            }
            assert!(queue.wait(token, Duration::from_secs(20)).unwrap());
            for output in &outputs {
                for (i, pixel) in bytes(output).as_chunks::<4>().0.iter().enumerate() {
                    assert_eq!(
                        pixel,
                        if i == 0 {
                            &[0, 255, 0, 255]
                        } else {
                            &[255, 0, 0, 255]
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn views_partial_clears_query_resets_and_resolves() {
    for disable in [Modern::empty(), Modern::all()] {
        let (device, mut queue) = gpu!(disable);
        let extent = Extent {
            width: 8,
            height: 8,
            depth_or_layers: 2,
        };
        let image = create_image(&device, Format::Rgba8Unorm, extent, 2, 1);
        let view = image
            .create_view(&ViewDesc {
                format: Some(Format::Rgba8Srgb),
                dimension: Some(Dimension::D2),
                mips: 1..2,
                layers: 1..2,
                plane: 0,
            })
            .unwrap();
        assert_eq!(
            view.size(),
            Extent {
                width: 4,
                height: 4,
                depth_or_layers: 1
            }
        );
        assert_eq!(view.image().id(), image.id());
        assert_eq!(
            image.clone().view().inner.0.handle,
            image.view().inner.0.handle
        );
        let area = Rect {
            x: 0,
            y: 0,
            w: 4,
            h: 4,
        };
        let results = readback(&device, 64);
        let queries = device.create_query_set(QueryKind::Occlusion, 1).unwrap();
        let counts = readback(&device, 16);
        // An abandoned encoder must not publish its image layouts.
        let mut abandoned = queue.encoder("abandon");
        drop(abandoned.render_pass(&pass(
            &view,
            area,
            Load::Clear([1.0, 1.0, 1.0, 1.0]),
            Store::Store,
            None,
        )));
        drop(abandoned);
        let mut encoder = queue.encoder("subresources");
        for (i, load) in [
            Load::Clear([0.0, 0.0, 1.0, 1.0]),
            Load::Clear([1.0, 0.0, 0.0, 1.0]),
        ]
        .into_iter()
        .enumerate()
        {
            let area = if i == 0 {
                area
            } else {
                Rect {
                    x: 1,
                    y: 1,
                    w: 2,
                    h: 2,
                }
            };
            {
                let mut render = encoder.render_pass(&pass(&view, area, load, Store::Store, None));
                render.begin_occlusion(&queries, 0);
                render.end_occlusion();
            }
            encoder.resolve_queries(&queries, 0..1, &counts, i as u64 * 8);
        }
        drop(encoder.render_pass(&pass(&view, area, Load::None, Store::None, None)));
        read_image(&mut encoder, &image, 1, 1, view.size(), &results);
        finish(&mut queue, encoder);
        assert_eq!(bytes(&counts), [0; 16]);
        for y in 0..4 {
            for x in 0..4 {
                let expected = if (1..3).contains(&x) && (1..3).contains(&y) {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                assert_eq!(
                    bytes(&results)[((y * 4 + x) * 4)..((y * 4 + x) * 4 + 4)],
                    expected
                );
            }
        }
        if device.caps().limits.sample_counts & 4 != 0 {
            let size = Extent {
                width: 4,
                height: 4,
                depth_or_layers: 1,
            };
            let msaa = create_image(&device, Format::Rgba8Unorm, size, 1, 4);
            let resolved = create_image(&device, Format::Rgba8Unorm, size, 1, 1);
            let mut encoder = queue.encoder("resolve clear");
            drop(encoder.render_pass(&pass(
                msaa.view(),
                area,
                Load::Clear([0.0, 1.0, 0.0, 1.0]),
                Store::DontCare,
                Some(resolved.view()),
            )));
            read_image(&mut encoder, &resolved, 0, 0, size, &results);
            finish(&mut queue, encoder);
            for pixel in bytes(&results).as_chunks::<4>().0 {
                assert_eq!(*pixel, [0, 255, 0, 255]);
            }
        }
        let integer = create_image(
            &device,
            Format::R32Uint,
            Extent {
                width: 4,
                height: 4,
                depth_or_layers: 1,
            },
            1,
            1,
        );
        let mut encoder = queue.encoder("integer clear");
        drop(encoder.render_pass(&pass(
            integer.view(),
            area,
            Load::Clear([7.0, 0.0, 0.0, 0.0]),
            Store::Store,
            None,
        )));
        read_image(&mut encoder, &integer, 0, 0, integer.desc().size, &results);
        finish(&mut queue, encoder);
        for word in bytes(&results).as_chunks::<4>().0 {
            assert_eq!(u32::from_le_bytes(*word), 7);
        }
        let copy_only = device
            .create_image(&ImageDesc {
                usage: Usage::COPY_SRC | Usage::COPY_DST,
                ..*integer.desc()
            })
            .unwrap();
        let upload = device
            .create_buffer(&BufferDesc {
                size: 64,
                usage: BufferUsage::COPY_SRC,
                memory: Memory::Upload,
                label: "internal upload",
            })
            .unwrap();
        let pattern: Vec<u8> = (0..64).collect();
        // SAFETY: The upload has not been submitted, so the CPU owns its mapping.
        unsafe {
            (&mut *upload.mapped().unwrap().as_ptr()).copy_from_slice(&pattern);
        }
        let mut encoder = queue.encoder("image copy");
        encoder.copy_buffer_to_image(
            BufferCopy {
                buffer: &upload,
                offset: 0,
                row_pitch: 0,
                rows: 0,
            },
            ImageCopy {
                image: &copy_only,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            },
            copy_only.desc().size,
        );
        encoder.copy_image(
            ImageCopy {
                image: &copy_only,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            },
            ImageCopy {
                image: &integer,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            },
            integer.desc().size,
        );
        read_image(&mut encoder, &integer, 0, 0, integer.desc().size, &results);
        drop(upload);
        drop(copy_only);
        finish(&mut queue, encoder);
        assert_eq!(bytes(&results), pattern);
        let storage = device
            .create_image(&ImageDesc {
                format: Format::Rgba8Unorm,
                usage: Usage::SAMPLED | Usage::STORAGE,
                view_formats: &[Format::Rgba8Srgb],
                ..*integer.desc()
            })
            .unwrap();
        storage
            .create_view(&ViewDesc {
                format: Some(Format::Rgba8Srgb),
                dimension: None,
                mips: 0..1,
                layers: 0..1,
                plane: 0,
            })
            .unwrap();
        let desc = SamplerDesc {
            min: Filter::Nearest,
            mag: Filter::Linear,
            mip: Filter::Nearest,
            address: [Address::Clamp; 3],
            border: BorderColor::TransparentBlack,
            lod_bias: 0,
            lod_min: 0,
            lod_max: 256,
            anisotropy: 1,
            compare: None,
        };
        let first = device.sampler(&desc).unwrap();
        let second = device.sampler(&desc).unwrap();
        assert!(Arc::ptr_eq(&first.inner.0, &second.inner.0));
        for format in [Format::Nv12, Format::P010] {
            if !device.caps().format(format).contains(FormatCaps::SAMPLED) {
                continue;
            }
            let desc = ImageDesc {
                format,
                usage: Usage::SAMPLED | Usage::COPY_SRC | Usage::COPY_DST,
                ..*integer.desc()
            };
            let source = device.create_image(&desc).unwrap();
            let destination = device.create_image(&desc).unwrap();
            let size = if format == Format::Nv12 { 24 } else { 48 };
            let upload = device
                .create_buffer(&BufferDesc {
                    size,
                    usage: BufferUsage::COPY_SRC,
                    memory: Memory::Upload,
                    label: "planar upload",
                })
                .unwrap();
            let pattern: Vec<u8> = if format == Format::Nv12 {
                (0..size as u8).collect()
            } else {
                (0..size as u16 / 2)
                    .flat_map(|v| ((v * 7) << 6).to_le_bytes())
                    .collect()
            };
            // SAFETY: This mapping has no GPU users until the submission below.
            unsafe {
                (&mut *upload.mapped().unwrap().as_ptr()).copy_from_slice(&pattern);
            }
            let uploaded = readback(&device, size);
            let results = readback(&device, size);
            let copy = |image| ImageCopy {
                image,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            };
            let mut encoder = queue.encoder("planar copy");
            encoder.copy_buffer_to_image(
                BufferCopy {
                    buffer: &upload,
                    offset: 0,
                    row_pitch: 0,
                    rows: 0,
                },
                copy(&source),
                desc.size,
            );
            read_image(&mut encoder, &source, 0, 0, desc.size, &uploaded);
            encoder.copy_image(copy(&source), copy(&destination), desc.size);
            read_image(&mut encoder, &destination, 0, 0, desc.size, &results);
            finish(&mut queue, encoder);
            // A Mali-G52 driver (r34) reads back zero chroma here although the
            // format reports transfers; barriers use COLOR, as non-disjoint
            // planar images require. Players never copy planar images on the
            // GPU; decoders write them on the CPU.
            assert_eq!(bytes(&uploaded), pattern, "{format:?} upload");
            assert_eq!(bytes(&results), pattern, "{format:?} image copy");
        }
    }
}

// spec: REPORT-FAIL-1 REPORT-FAIL-3
#[test]
fn allocation_failures_keep_the_vulkan_call_and_result_without_labels() {
    for result in [
        vk::Result::ERROR_OUT_OF_HOST_MEMORY,
        vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
    ] {
        let error = vk_error_at(result, "graphics pipeline: label");
        assert!(matches!(error, Error::OutOfMemory(_)));
        assert_eq!(
            error.to_string(),
            format!("GPU out of memory: Vulkan (graphics pipeline): {result:?}")
        );
    }
    let host = gpu_allocator::AllocationError::Internal(
        "Unexpected error in vkAllocateMemory: ERROR_OUT_OF_HOST_MEMORY".into(),
    );
    assert_eq!(
        allocation_error(host, true, 64),
        vk_error_at(vk::Result::ERROR_OUT_OF_HOST_MEMORY, "allocate memory")
    );
    assert_eq!(
        allocation_error(gpu_allocator::AllocationError::OutOfMemory, false, 4194304).to_string(),
        "GPU out of memory: image allocation: 4194304"
    );
}

#[test]
fn ring_reservations_retire_in_order_and_loss_is_sticky() {
    let (device, mut queue) = gpu!(Modern::empty());
    let mut ring = device.ring(1024).unwrap();
    let first = ring.reserve(512, 16).unwrap();
    let second = ring.reserve(512, 16).unwrap();
    drop(second);
    let encoder = queue.encoder("unused later span");
    finish(&mut queue, encoder);
    assert_eq!(ring.reserve(1, 1).err(), Some(Error::Busy));
    let mut encoder = queue.encoder("first span");
    encoder.retain(first);
    finish(&mut queue, encoder);
    let span = ring.reserve(1024, 16).unwrap();
    assert_eq!(span.offset(), 0);
    // Reserve self-retires completed GPU spans without requiring an explicit poll.
    let mut encoder = queue.encoder("self-retire span");
    encoder.retain(span);
    let _token = queue.submit(encoder).unwrap();
    let _ = unsafe { device.inner.0.device.device_wait_idle() };
    let reused = ring.reserve(1024, 16).unwrap();
    assert_eq!(reused.offset(), 0);
    drop(reused);
    let error = device
        .inner
        .0
        .result::<()>("queue submit", Err(vk::Result::ERROR_DEVICE_LOST))
        .unwrap_err();
    assert!(matches!(error, Error::DeviceLost(_)));
    assert!(device.lost().is_some());
    assert!(matches!(queue.poll(), Err(Error::DeviceLost(_))));
    assert!(matches!(
        queue.wait(Token(0), Duration::ZERO),
        Err(Error::DeviceLost(_))
    ));
}

// spec: GFX-CAP-4
#[test]
fn binding_tiers_render_identical_pixels() {
    let mut results = Vec::new();
    for (disable, tier, source_kind) in [
        (Modern::empty(), Modern::BINDLESS),
        (Modern::BINDLESS, Modern::PUSH_DESCRIPTORS),
        (Modern::BINDLESS | Modern::PUSH_DESCRIPTORS, Modern::empty()),
    ]
    .into_iter()
    .flat_map(|(disable, tier)| (0..4).map(move |source_kind| (disable, tier, source_kind)))
    {
        let (device, mut queue) = gpu!(disable);
        // Devices without a tier compare the tiers they have.
        if !device.caps().modern.contains(tier) {
            continue;
        }
        assert_eq!(device.inner.0.heap.is_some(), tier == Modern::BINDLESS);
        let wgsl = "
            struct Block { color: vec4<f32> }
            @group(0) @binding(0) var<uniform> block: Block;
            @group(0) @binding(1) var<uniform> second: Block;
            @group(1) @binding(0) var image: texture_2d<f32>;
            @group(1) @binding(1) var other: texture_2d<f32>;
            @group(2) @binding(0) var nearest: sampler;
            @group(2) @binding(1) var other_sampler: sampler;
            @group(3) @binding(0) var<storage,read> positions: array<vec2<f32>>;
            struct Positions {data:array<vec2<f32>>}
            @group(3) @binding(1) var<storage,read> other_positions:Positions;
            fn position(i:u32) -> vec2<f32> {return (positions[i]+other_positions.data[i])*0.5;}
            @vertex fn vs(@builtin(vertex_index) i:u32) -> @builtin(position) vec4<f32> {
                return vec4<f32>(position(i), 0.5, 1.0);
            }
            @fragment fn fs() -> @location(0) vec4<f32> {
                return (textureSample(image, nearest, vec2<f32>(0.5))+textureSample(other,other_sampler,vec2<f32>(0.5)))*0.5 * block.color * second.color;
            }
        ";
        let module = naga::front::wgsl::parse_str(wgsl).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
        let spirv = naga::back::spv::write_vec(&module, &info, &Default::default(), None).unwrap();
        let compact = source_kind == 3;
        let vertex_base = if compact { VERTEX_BINDING_BASES[3] } else { 0 };
        let source = if compact {
            let mut module = module;
            for (_, global) in module.global_variables.iter_mut() {
                if let Some(binding) = &mut global.binding
                    && binding.group == 3
                {
                    binding.binding += vertex_base;
                }
            }
            Source::CompactIr(Box::new(module))
        } else if source_kind == 0 {
            Source::Wgsl(wgsl)
        } else if source_kind == 1 {
            Source::Ir(Box::new(module))
        } else {
            Source::Precompiled {
                spirv: &spirv,
                metal: b"unused",
                entries: &[],
            }
        };
        let shader = device
            .create_shader(ShaderDesc {
                source,
                identity: 101 + source_kind,
                label: "binding tiers",
            })
            .unwrap();
        assert!(shader.entry("vs", Stage::Fragment).is_err());
        assert!(shader.entry("missing", Stage::Vertex).is_err());
        let mut desc = RenderPipelineDesc {
            vertex: shader.entry("vs", Stage::Vertex).unwrap(),
            fragment: Some(shader.entry("fs", Stage::Fragment).unwrap()),
            bindings: vec![
                Binding {
                    slot: 0,
                    kind: BindingKind::UniformBuffer,
                    stages: Stages::FRAGMENT,
                },
                Binding {
                    slot: 0,
                    kind: BindingKind::SampledImage {
                        dimension: Dimension::D2,
                        depth: false,
                        multisampled: false,
                    },
                    stages: Stages::FRAGMENT,
                },
                Binding {
                    slot: 0,
                    kind: BindingKind::Sampler { comparison: false },
                    stages: Stages::FRAGMENT,
                },
                Binding {
                    slot: vertex_base,
                    kind: BindingKind::StorageBuffer { writable: false },
                    stages: Stages::VERTEX,
                },
            ],
            primitive: Primitive {
                topology: Topology::Triangles,
                cull: Cull::None,
                front_ccw: false,
                wireframe: false,
                unclipped_depth: false,
            },
            colors: [ColorTarget {
                format: Format::Rgba8Unorm,
                blend: None,
                write_mask: 15,
            }]
            .into_iter()
            .collect(),
            depth_stencil: None,
            samples: 1,
            sample_mask: u32::MAX,
            alpha_to_coverage: false,
            label: "binding tiers",
        };
        let extra: Vec<_> = desc
            .bindings
            .iter()
            .map(|b| Binding {
                slot: b.slot + 1,
                ..*b
            })
            .collect();
        desc.bindings.extend(extra);
        if tier == Modern::PUSH_DESCRIPTORS && source_kind == 0 {
            // A regular layout with sixteen texture/sampler pairs and four buffers.
            let mut wide = desc.clone();
            for slot in 2..16 {
                wide.bindings
                    .extend(desc.bindings[1..=2].iter().map(|b| Binding { slot, ..*b }));
            }
            let compiled = device.create_render_pipeline(&wide, None).unwrap();
            assert_eq!(
                compiled.inner.compiled.classic,
                wide.bindings.len() as u32 > device.inner.0.max_push_descriptors
            );
        }
        if compact && tier != Modern::BINDLESS {
            // Warm the same shader entries with a different descriptor order.
            let mut wider = desc.clone();
            wider.bindings.push(Binding {
                slot: 2,
                ..desc.bindings[0]
            });
            device.create_render_pipeline(&wider, None).unwrap();
        }
        let pipeline = device.create_render_pipeline(&desc, None).unwrap();
        if compact && tier != Modern::BINDLESS {
            let descriptors = &pipeline.inner.compiled.descriptors;
            assert!(
                descriptors
                    .iter()
                    .enumerate()
                    .all(|(i, &(number, _))| number == i as u32)
            );
        }
        let duplicate = device.create_render_pipeline(&desc, None).unwrap();
        let mut disabled = desc.clone();
        disabled.colors[0].write_mask = 0;
        let disabled = device.create_render_pipeline(&disabled, None).unwrap();
        assert_ne!(
            pipeline.inner.compiled.handle,
            disabled.inner.compiled.handle
        );
        assert_eq!(
            pipeline.inner.compiled.handle,
            duplicate.inner.compiled.handle
        );
        let sampler = device
            .sampler(&SamplerDesc {
                min: Filter::Nearest,
                mag: Filter::Nearest,
                mip: Filter::Nearest,
                address: [Address::Clamp; 3],
                border: BorderColor::TransparentBlack,
                lod_bias: 0,
                lod_min: 0,
                lod_max: 0,
                anisotropy: 1,
                compare: None,
            })
            .unwrap();
        let upload = |data: &[u8], usage| {
            let buffer = device
                .create_buffer(&BufferDesc {
                    size: data.len() as u64,
                    usage,
                    memory: Memory::Upload,
                    label: "tier data",
                })
                .unwrap();
            // SAFETY: New buffers have no GPU users.
            unsafe {
                (&mut *buffer.mapped().unwrap().as_ptr()).copy_from_slice(data);
            }
            buffer
        };
        let floats = |data: &[f32]| {
            data.iter()
                .flat_map(|f| f.to_ne_bytes())
                .collect::<Vec<_>>()
        };
        let storage_stride = device.caps().limits.storage_offset_alignment.max(8) as usize;
        let mut vertices = vec![0; storage_stride + 24];
        vertices[storage_stride..].copy_from_slice(&floats(&[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]));
        let positions = upload(&vertices, BufferUsage::STORAGE);
        let stride = device.caps().limits.uniform_offset_alignment.max(16) as usize;
        let mut blocks = vec![0; stride + 16];
        blocks[..16].copy_from_slice(&floats(&[1.0, 0.0, 0.0, 1.0]));
        blocks[stride..].copy_from_slice(&floats(&[0.0, 1.0, 0.0, 1.0]));
        let uniforms = upload(&blocks, BufferUsage::UNIFORM);
        let indices = upload(&[0, 0, 1, 0, 2, 0], BufferUsage::INDEX);
        let indirect = upload(
            &[3u32, 1, 0, 0]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect::<Vec<_>>(),
            BufferUsage::INDIRECT,
        );
        let indexed_args = upload(
            &[3u32, 1, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect::<Vec<_>>(),
            BufferUsage::INDIRECT,
        );
        let size = Extent {
            width: 8,
            height: 8,
            depth_or_layers: 1,
        };
        let image = create_image(&device, Format::Rgba8Unorm, size, 1, 1);
        let texture = create_image(
            &device,
            Format::Rgba8Unorm,
            Extent {
                width: 1,
                height: 1,
                depth_or_layers: 1,
            },
            1,
            1,
        );
        let output = readback(&device, 256);
        let mut encoder = queue.encoder("tier comparison");
        drop(encoder.render_pass(&pass(
            texture.view(),
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            Load::Clear([1.0; 4]),
            Store::Store,
            None,
        )));
        {
            let mut render = encoder.render_pass(&pass(
                image.view(),
                Rect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                },
                Load::Clear([0.0; 4]),
                Store::Store,
                None,
            ));
            render.set_pipeline(&pipeline);
            render.set_pipeline(&duplicate);
            render.bind(0, Bind::Sampled(texture.view()));
            render.bind(1, Bind::Sampled(texture.view()));
            render.bind(0, Bind::Sampler(&sampler));
            render.bind(1, Bind::Sampler(&sampler));
            render.bind(
                vertex_base,
                Bind::StorageBuffer(
                    positions.slice(storage_stride as u64..storage_stride as u64 + 24),
                ),
            );
            render.bind(
                vertex_base + 1,
                Bind::StorageBuffer(
                    positions.slice(storage_stride as u64..storage_stride as u64 + 24),
                ),
            );
            render.set_index_buffer(indices.slice(0..6), IndexFormat::U16);
            for (i, x) in [0, 4].into_iter().enumerate() {
                render.bind(
                    0,
                    Bind::Uniform(uniforms.slice((i * stride) as u64..(i * stride + 16) as u64)),
                );
                render.bind(
                    1,
                    Bind::Uniform(uniforms.slice((i * stride) as u64..(i * stride + 16) as u64)),
                );
                render.set_scissor(Rect {
                    x,
                    y: 0,
                    w: 4,
                    h: 8,
                });
                render.draw(0..3, 0..1);
                render.draw_indexed(0..3, 0, 0..1);
                render.draw_indirect(indirect.slice(0..16), false);
                render.draw_indirect(indexed_args.slice(0..20), true);
                if i == 0 {
                    render.set_pipeline(&disabled);
                    render.bind(
                        0,
                        Bind::Uniform(uniforms.slice(stride as u64..stride as u64 + 16)),
                    );
                    render.bind(
                        1,
                        Bind::Uniform(uniforms.slice(stride as u64..stride as u64 + 16)),
                    );
                    render.draw(0..3, 0..1);
                    render.set_pipeline(&pipeline);
                }
            }
        }
        read_image(&mut encoder, &image, 0, 0, size, &output);
        drop((
            uniforms,
            positions,
            sampler,
            indices,
            indirect,
            indexed_args,
            pipeline,
            duplicate,
            disabled,
            shader,
            texture,
            image,
        ));
        finish(&mut queue, encoder);
        let pixels = bytes(&output).to_vec();
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    &pixels[(y * 8 + x) * 4..(y * 8 + x + 1) * 4],
                    if x < 4 {
                        &[255, 0, 0, 255]
                    } else {
                        &[0, 255, 0, 255]
                    }
                );
            }
        }
        results.push(pixels);
    }
    for pixels in &results[1..] {
        assert_eq!(&results[0], pixels);
    }
}

#[test]
fn binding_tiers_dispatch_storage_images_and_indirect_work() {
    for disable in [
        Modern::empty(),
        Modern::BINDLESS,
        Modern::BINDLESS | Modern::PUSH_DESCRIPTORS,
    ] {
        let (device, mut queue) = gpu!(disable);
        let shader = device
            .create_shader(ShaderDesc {
                source: Source::Wgsl(
                    "
            @group(3) @binding(0) var output_image:texture_storage_2d<rgba8unorm,write>;
            @group(3) @binding(1) var<storage,read_write> values:array<u32>;
            @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id:vec3<u32>) {
                values[id.x]=id.x+17u;
                textureStore(output_image,vec2<i32>(id.xy),vec4<f32>(1.0,0.0,0.0,1.0));
            }
        ",
                ),
                identity: 102,
                label: "storage dispatch",
            })
            .unwrap();
        let desc = ComputePipelineDesc {
            entry: shader.entry("main", Stage::Compute).unwrap(),
            bindings: vec![
                Binding {
                    slot: 0,
                    kind: BindingKind::StorageImage {
                        format: Format::Rgba8Unorm,
                        writable: true,
                    },
                    stages: Stages::COMPUTE,
                },
                Binding {
                    slot: 1,
                    kind: BindingKind::StorageBuffer { writable: true },
                    stages: Stages::COMPUTE,
                },
            ],
            label: "storage dispatch",
        };
        let pipeline = device.create_compute_pipeline(&desc, None).unwrap();
        let duplicate = device.create_compute_pipeline(&desc, None).unwrap();
        assert_eq!(
            pipeline.inner.compiled.handle,
            duplicate.inner.compiled.handle
        );
        let target = device
            .create_image(&ImageDesc {
                dimension: Dimension::D2,
                size: Extent {
                    width: 2,
                    height: 1,
                    depth_or_layers: 1,
                },
                format: Format::Rgba8Unorm,
                mips: 1,
                samples: 1,
                usage: Usage::STORAGE | Usage::COPY_SRC,
                view_formats: &[],
                label: "storage output",
            })
            .unwrap();
        let buffer = device
            .create_buffer(&BufferDesc {
                size: 8,
                usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
                memory: Memory::Device,
                label: "storage values",
            })
            .unwrap();
        let args = device
            .create_buffer(&BufferDesc {
                size: 12,
                usage: BufferUsage::INDIRECT,
                memory: Memory::Upload,
                label: "dispatch args",
            })
            .unwrap();
        // SAFETY: The new indirect buffer has no GPU users.
        unsafe {
            (&mut *args.mapped().unwrap().as_ptr()).copy_from_slice(
                &[2u32, 1, 1]
                    .into_iter()
                    .flat_map(u32::to_ne_bytes)
                    .collect::<Vec<_>>(),
            );
        }
        let output = readback(&device, 16);
        let mut encoder = queue.encoder("storage dispatch");
        {
            let mut pass = encoder.compute_pass(&ComputePassDesc {
                timestamps: None,
                label: "dispatch",
            });
            pass.set_pipeline(&pipeline);
            pass.bind(0, Bind::StorageImage(target.view()));
            pass.bind(1, Bind::StorageBuffer(buffer.slice(0..8)));
            pass.dispatch(2, 1, 1);
            pass.set_pipeline(&duplicate);
            pass.dispatch_indirect(args.slice(0..12));
        }
        encoder.copy_image_to_buffer(
            ImageCopy {
                image: &target,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            },
            BufferCopy {
                buffer: &output,
                offset: 0,
                row_pitch: 0,
                rows: 0,
            },
            target.desc().size,
        );
        encoder.copy_buffer(buffer.slice(0..8), &output, 8);
        drop((pipeline, duplicate, target, buffer, args, shader));
        finish(&mut queue, encoder);
        assert_eq!(&bytes(&output)[..8], &[255, 0, 0, 255, 255, 0, 0, 255]);
        assert_eq!(
            u32::from_ne_bytes(bytes(&output)[8..12].try_into().unwrap()),
            17
        );
        assert_eq!(
            u32::from_ne_bytes(bytes(&output)[12..16].try_into().unwrap()),
            18
        );
    }
}

fn storage_pipeline(device: &crate::Device, source: &str) -> crate::RenderPipeline {
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(source),
            identity: 110,
            label: "storage addressing",
        })
        .unwrap();
    device
        .create_render_pipeline(
            &RenderPipelineDesc {
                vertex: shader.entry("vs", Stage::Vertex).unwrap(),
                fragment: Some(shader.entry("fs", Stage::Fragment).unwrap()),
                bindings: vec![Binding {
                    slot: 0,
                    kind: BindingKind::StorageBuffer { writable: false },
                    stages: Stages::VERTEX,
                }],
                primitive: Primitive {
                    topology: Topology::Triangles,
                    cull: Cull::None,
                    front_ccw: false,
                    wireframe: false,
                    unclipped_depth: false,
                },
                colors: [ColorTarget {
                    format: Format::Rgba8Unorm,
                    blend: None,
                    write_mask: 15,
                }]
                .into_iter()
                .collect(),
                depth_stencil: None,
                samples: 1,
                sample_mask: u32::MAX,
                alpha_to_coverage: false,
                label: "storage addressing",
            },
            None,
        )
        .unwrap()
}

#[test]
fn bindless_ring_offsets_keep_one_descriptor_for_ten_thousand_draws() {
    let (device, mut queue) = gpu!(Modern::empty());
    if !device.caps().modern.contains(Modern::BINDLESS) {
        return;
    }
    let heap = device.inner.0.heap.as_ref().unwrap();
    let before = heap.used(3);
    let alignment = u64::from(device.caps().limits.storage_offset_alignment).max(16);
    let stride = 48u64.next_multiple_of(alignment);
    let mut ring = device.ring(9999 * stride + 48).unwrap();
    assert_eq!(heap.used(3), before + 1);
    let pipeline = storage_pipeline(
        &device,
        "
        @group(3) @binding(0) var<storage,read> positions:array<vec4<f32>>;
        @vertex fn vs(@builtin(vertex_index) i:u32) -> @builtin(position) vec4<f32> {
            if arrayLength(&positions)!=3u {return vec4<f32>(2.0,2.0,0.0,1.0);}
            return positions[i];
        }
        @fragment fn fs() -> @location(0) vec4<f32> {return vec4<f32>(0.0,1.0,0.0,1.0);}
    ",
    );
    let size = Extent {
        width: 4,
        height: 4,
        depth_or_layers: 1,
    };
    let image = create_image(&device, Format::Rgba8Unorm, size, 1, 1);
    let results = readback(&device, 64);
    let mut encoder = queue.encoder("ring offsets");
    let mut spans = Vec::new();
    {
        let mut render = encoder.render_pass(&pass(
            image.view(),
            Rect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
            },
            Load::Clear([0.0; 4]),
            Store::Store,
            None,
        ));
        render.set_pipeline(&pipeline);
        for i in 0..10000 {
            let mut span = ring.reserve(48, alignment).unwrap();
            let positions = if i == 9999 {
                [
                    -1.0f32, -1.0, 0.0, 1.0, 3.0, -1.0, 0.0, 1.0, -1.0, 3.0, 0.0, 1.0,
                ]
            } else {
                [0.0; 12]
            };
            for (dst, value) in span
                .bytes()
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(positions)
            {
                dst.copy_from_slice(&value.to_ne_bytes());
            }
            // The descriptor covers the buffer, so a short bound size does not
            // replace the shader's own runtime-array bounds.
            render.bind(
                0,
                Bind::StorageBuffer(span.buffer().slice(span.offset()..span.offset() + 16)),
            );
            render.draw(0..3, 0..1);
            assert_eq!(heap.used(3), before + 1);
            spans.push(span);
        }
    }
    for span in spans {
        encoder.retain(span);
    }
    read_image(&mut encoder, &image, 0, 0, size, &results);
    finish(&mut queue, encoder);
    assert_eq!(heap.used(3), before + 1);
    for pixel in bytes(&results).as_chunks::<4>().0 {
        assert_eq!(*pixel, [0, 255, 0, 255]);
    }
    // Destruction waits for the submissions that may use the ring.
    drop(ring);
    queue.poll().unwrap();
    assert_eq!(heap.used(3), before);
}

#[test]
fn bindless_sixteen_images_and_samplers_fit_128_push_constant_bytes() {
    let (device, mut queue) = Device::open_with_binding_limits(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            // Shell processes on user builds cannot load layers.
            validation: !cfg!(target_os = "android"),
            ..Default::default()
        },
        Some(128),
        None,
    )
    .unwrap();
    if !device.caps().modern.contains(Modern::BINDLESS) {
        return;
    }
    assert_eq!(device.caps().limits.push_constant_bytes, 128);
    assert!(device.caps().limits.max_sampled_images >= 16);
    assert!(device.caps().limits.max_samplers >= 16);
    let mut source = String::from(
        "@vertex fn vs(@builtin(vertex_index) i:u32) -> @builtin(position) vec4<f32> {let p=vec2<f32>(f32((i<<1u)&2u),f32(i&2u));return vec4<f32>(p*2.0-1.0,0.5,1.0);}\n",
    );
    let mut bindings = Vec::new();
    for slot in 0..16 {
        source.push_str(&format!("@group(1) @binding({slot}) var image{slot}:texture_2d<f32>;\n@group(2) @binding({slot}) var sampler{slot}:sampler;\n"));
        bindings.push(Binding {
            slot,
            kind: BindingKind::SampledImage {
                dimension: Dimension::D2,
                depth: false,
                multisampled: false,
            },
            stages: Stages::FRAGMENT,
        });
        bindings.push(Binding {
            slot,
            kind: BindingKind::Sampler { comparison: false },
            stages: Stages::FRAGMENT,
        });
    }
    source.push_str("@fragment fn fs() -> @location(0) vec4<f32> {var color=vec4<f32>(0.0);\n");
    for slot in 0..16 {
        source.push_str(&format!("color += (textureSample(image{slot},sampler{slot},vec2<f32>(0.5))+textureSample(image{slot},sampler{slot},vec2<f32>(2.0)))*{weight}.0;\n",weight=slot+1));
    }
    source.push_str("return color/272.0;}");
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(&source),
            identity: 111,
            label: "sixteen textures",
        })
        .unwrap();
    let desc = RenderPipelineDesc {
        vertex: shader.entry("vs", Stage::Vertex).unwrap(),
        fragment: Some(shader.entry("fs", Stage::Fragment).unwrap()),
        bindings,
        primitive: Primitive {
            topology: Topology::Triangles,
            cull: Cull::None,
            front_ccw: false,
            wireframe: false,
            unclipped_depth: false,
        },
        colors: [ColorTarget {
            format: Format::Rgba8Unorm,
            blend: None,
            write_mask: 15,
        }]
        .into_iter()
        .collect(),
        depth_stencil: None,
        samples: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        label: "sixteen textures",
    };
    let pipeline = device.create_render_pipeline(&desc, None).unwrap();
    assert!(!pipeline.inner.compiled.classic);
    assert_eq!(pipeline.inner.compiled.push.words, 16);
    // Sparse register numbers use the same dense budget as contiguous slots.
    let mut sparse = desc.bindings.clone();
    for binding in &mut sparse {
        binding.slot += 100;
    }
    assert_eq!(
        binding::PushLayout::new(
            &sparse,
            device.inner.0.heap.as_ref().unwrap(),
            128,
            &HashMap::new()
        )
        .unwrap()
        .words,
        16
    );
    let size = Extent {
        width: 4,
        height: 4,
        depth_or_layers: 1,
    };
    let image = create_image(&device, Format::Rgba8Unorm, size, 1, 1);
    let mut textures = Vec::new();
    let mut samplers = Vec::new();
    let mut expected = [0.0; 4];
    let mut encoder = queue.encoder("sixteen textures");
    for slot in 0..16 {
        let texture = create_image(
            &device,
            Format::Rgba8Unorm,
            Extent {
                width: 1,
                height: 1,
                depth_or_layers: 1,
            },
            1,
            1,
        );
        let texel = [slot * 10, 255 - slot * 10, slot * 5, 255];
        let border = match slot % 3 {
            0 => BorderColor::TransparentBlack,
            1 => BorderColor::OpaqueBlack,
            _ => BorderColor::OpaqueWhite,
        };
        let clamp = slot % 2 != 0;
        let sampler = device
            .sampler(&SamplerDesc {
                min: Filter::Nearest,
                mag: Filter::Nearest,
                mip: Filter::Nearest,
                address: [if clamp {
                    Address::Clamp
                } else {
                    Address::Border
                }; 3],
                border,
                lod_bias: slot as i16,
                lod_min: 0,
                lod_max: 0,
                anisotropy: 1,
                compare: None,
            })
            .unwrap();
        drop(encoder.render_pass(&pass(
            texture.view(),
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            Load::Clear(texel.map(|v| f64::from(v) / 255.0)),
            Store::Store,
            None,
        )));
        let outside = if clamp {
            texel
        } else {
            match border {
                BorderColor::TransparentBlack => [0; 4],
                BorderColor::OpaqueBlack => [0, 0, 0, 255],
                BorderColor::OpaqueWhite => [255; 4],
            }
        };
        for channel in 0..4 {
            expected[channel] += (f64::from(texel[channel]) + f64::from(outside[channel]))
                * f64::from(slot + 1)
                / 272.0;
        }
        textures.push(texture);
        samplers.push(sampler);
    }
    {
        let mut render = encoder.render_pass(&pass(
            image.view(),
            Rect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
            },
            Load::DontCare,
            Store::Store,
            None,
        ));
        render.set_pipeline(&pipeline);
        for slot in 0..16 {
            render.bind(slot as u32, Bind::Sampled(textures[slot].view()));
            render.bind(slot as u32, Bind::Sampler(&samplers[slot]));
        }
        render.draw(0..3, 0..1);
        // Unchanged bindings do not require another push-constant command.
        render.draw(0..3, 0..1);
    }
    let results = readback(&device, 64);
    read_image(&mut encoder, &image, 0, 0, size, &results);
    finish(&mut queue, encoder);
    for pixel in bytes(&results).as_chunks::<4>().0 {
        for channel in 0..4 {
            assert!(
                pixel[channel].abs_diff(expected[channel].round() as u8) <= 1,
                "{pixel:?} != {expected:?}"
            );
        }
    }
}

#[test]
fn bindless_128_sampled_images_use_cached_sets_with_128_push_constant_bytes() {
    let (device, mut queue) = Device::open_with_binding_limits(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            ..Default::default()
        },
        Some(128),
        None,
    )
    .unwrap();
    let context = &device.inner.0;
    let Some(heap) = &context.heap else {
        return;
    };
    let limits = unsafe {
        context
            .instance
            .get_physical_device_properties(context.physical)
            .limits
    };
    if limits
        .max_per_stage_descriptor_sampled_images
        .min(heap.counts[0])
        < 128
    {
        return;
    }
    assert_eq!(device.caps().limits.push_constant_bytes, 128);
    assert!(device.caps().limits.max_sampled_images >= 128);

    let mut source =
        String::from("@group(3) @binding(0) var<storage, read_write> out: array<u32, 128>;\n");
    let mut bindings = vec![Binding {
        slot: 0,
        kind: BindingKind::StorageBuffer { writable: true },
        stages: Stages::COMPUTE,
    }];
    for slot in 0..128 {
        source.push_str(&format!(
            "@group(1) @binding({slot}) var image{slot}: texture_2d<f32>;\n"
        ));
        bindings.push(Binding {
            slot,
            kind: BindingKind::SampledImage {
                dimension: Dimension::D2,
                depth: false,
                multisampled: false,
            },
            stages: Stages::COMPUTE,
        });
    }
    source.push_str("@compute @workgroup_size(1) fn main() {\n");
    for slot in 0..128 {
        source.push_str(&format!(
            "out[{slot}] = u32(round(textureLoad(image{slot}, vec2<i32>(0), 0).r * 255.0));\n"
        ));
    }
    source.push('}');
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(&source),
            identity: 112,
            label: "128 sampled images",
        })
        .unwrap();
    let pipeline = device
        .create_compute_pipeline(
            &ComputePipelineDesc {
                entry: shader.entry("main", Stage::Compute).unwrap(),
                bindings,
                label: "128 sampled images",
            },
            None,
        )
        .unwrap();
    assert!(pipeline.inner.compiled.classic);

    let size = Extent {
        width: 1,
        height: 1,
        depth_or_layers: 1,
    };
    let textures: Vec<_> = (0..128)
        .map(|_| create_image(&device, Format::Rgba8Unorm, size, 1, 1))
        .collect();
    let output = device
        .create_buffer(&BufferDesc {
            size: 128 * 4,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
            memory: Memory::Device,
            label: "texture load results",
        })
        .unwrap();
    let result = readback(&device, 128 * 4);
    let mut encoder = queue.encoder("128 sampled images");
    for (i, texture) in textures.iter().enumerate() {
        drop(encoder.render_pass(&pass(
            texture.view(),
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            Load::Clear([i as f64 / 255.0, 0.0, 0.0, 1.0]),
            Store::Store,
            None,
        )));
    }
    {
        let mut compute = encoder.compute_pass(&ComputePassDesc {
            timestamps: None,
            label: "128 sampled images",
        });
        compute.set_pipeline(&pipeline);
        for (slot, texture) in textures.iter().enumerate() {
            compute.bind(slot as u32, Bind::Sampled(texture.view()));
        }
        compute.bind(0, Bind::StorageBuffer(output.slice(0..128 * 4)));
        compute.dispatch(1, 1, 1);
    }
    encoder.copy_buffer(output.slice(0..128 * 4), &result, 0);
    finish(&mut queue, encoder);
    for (i, word) in bytes(&result).as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(u32::from_le_bytes(*word), i as u32, "texture slot {i}");
    }
}

// spec: GFX-CAP-4
#[test]
fn storage_aggregates_and_lanes_load_through_the_heap() {
    let (device, mut queue) = gpu!(Modern::empty());
    let source = "
        struct Item { a: vec4<u32>, b: vec2<u32>, c: u32, d: array<u32, 5> }
        @group(3) @binding(0) var<storage, read> items: array<Item>;
        @group(3) @binding(1) var<storage, read_write> results: array<u32>;
        fn whole(item: Item) -> u32 {
            var sum = item.a.w + item.b.y + item.c;
            for (var i = 0u; i < 5u; i++) { sum += item.d[i]; }
            return sum;
        }
        @compute @workgroup_size(2) fn main(@builtin(local_invocation_id) id: vec3<u32>) {
            let i = id.x;
            results[i * 4u] = whole(items[i]);
            results[i * 4u + 1u] = items[i].a.z;
            results[i * 4u + 2u] = items[i].b[i];
            let item = items[i];
            results[i * 4u + 3u] = item.c;
        }";
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::CompactIr(Box::new(naga::front::wgsl::parse_str(source).unwrap())),
            identity: 117,
            label: "storage loads",
        })
        .unwrap();
    let pipeline = device
        .create_compute_pipeline(
            &ComputePipelineDesc {
                entry: shader.entry("main", Stage::Compute).unwrap(),
                bindings: [false, true]
                    .into_iter()
                    .zip(0..)
                    .map(|(writable, slot)| Binding {
                        slot,
                        kind: BindingKind::StorageBuffer { writable },
                        stages: Stages::COMPUTE,
                    })
                    .collect(),
                label: "storage loads",
            },
            None,
        )
        .unwrap();
    assert!(!device.caps().modern.contains(Modern::BINDLESS) || !pipeline.inner.compiled.classic);
    let buffer = |usage, memory| {
        device
            .create_buffer(&BufferDesc {
                size: 96,
                usage,
                memory,
                label: "storage loads",
            })
            .unwrap()
    };
    // Each item spans twelve words, numbered in order.
    let items = buffer(BufferUsage::STORAGE, Memory::Upload);
    let words: Vec<u8> = (0..24u32).flat_map(u32::to_ne_bytes).collect();
    // No submission reads the buffer yet.
    let mapped = unsafe { &mut *items.mapped().unwrap().as_ptr() };
    mapped[..96].copy_from_slice(&words);
    let results = buffer(BufferUsage::STORAGE | BufferUsage::COPY_SRC, Memory::Device);
    let output = readback(&device, 32);
    let mut encoder = queue.encoder("storage loads");
    let mut pass = encoder.compute_pass(&ComputePassDesc {
        timestamps: None,
        label: "storage loads",
    });
    pass.set_pipeline(&pipeline);
    pass.bind(0, Bind::StorageBuffer(items.slice(0..96)));
    pass.bind(1, Bind::StorageBuffer(results.slice(0..32)));
    pass.dispatch(1, 1, 1);
    drop(pass);
    encoder.copy_buffer(results.slice(0..32), &output, 0);
    finish(&mut queue, encoder);
    let expected = [59u32, 2, 4, 6, 155, 14, 17, 18];
    assert_eq!(bytes(&output), expected.map(u32::to_ne_bytes).concat());
}

// spec: GFX-CAP-4
#[test]
fn compact_storage_length_tracks_the_bound_slice() {
    for (disable, component) in [
        (Modern::empty(), false),
        (Modern::empty(), true),
        (Modern::BINDLESS, false),
    ] {
        let (device, mut queue) = gpu!(disable);
        let store = if component {
            "data[0].x = arrayLength(&data);"
        } else {
            "data[0] = vec2<u32>(arrayLength(&data), 0u);"
        };
        let module = naga::front::wgsl::parse_str(&format!(
            "
            @group(3) @binding(0) var<storage,read_write> data:array<vec2<u32>>;
            @compute @workgroup_size(1) fn main() {{ {store} }}
        "
        ))
        .unwrap();
        let shader = device
            .create_shader(ShaderDesc {
                source: Source::CompactIr(Box::new(module)),
                identity: 114,
                label: "slice length",
            })
            .unwrap();
        let pipeline = device
            .create_compute_pipeline(
                &ComputePipelineDesc {
                    entry: shader.entry("main", Stage::Compute).unwrap(),
                    bindings: vec![Binding {
                        slot: 0,
                        kind: BindingKind::StorageBuffer { writable: true },
                        stages: Stages::COMPUTE,
                    }],
                    label: "slice length",
                },
                None,
            )
            .unwrap();
        if device.caps().modern.contains(Modern::BINDLESS) {
            assert_eq!(pipeline.inner.compiled.classic, component);
        }
        let offset = u64::from(device.caps().limits.storage_offset_alignment).max(8);
        let buffer = device
            .create_buffer(&BufferDesc {
                size: offset + 64,
                usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
                memory: Memory::Device,
                label: "storage slices",
            })
            .unwrap();
        let output = readback(&device, 8);
        let mut encoder = queue.encoder("slice lengths");
        for (i, size) in [8, 24].into_iter().enumerate() {
            let mut pass = encoder.compute_pass(&ComputePassDesc {
                timestamps: None,
                label: "slice length",
            });
            pass.set_pipeline(&pipeline);
            pass.bind(0, Bind::StorageBuffer(buffer.slice(offset..offset + size)));
            pass.dispatch(1, 1, 1);
            drop(pass);
            encoder.copy_buffer(buffer.slice(offset..offset + 4), &output, 4 * i as u64);
        }
        finish(&mut queue, encoder);
        assert_eq!(
            bytes(&output),
            [1u32.to_ne_bytes(), 3u32.to_ne_bytes()].concat()
        );
    }
}

// spec: GFX-CAP-4
#[test]
fn bindless_storage_offsets_index_by_array_stride() {
    let (device, mut queue) = gpu!(Modern::empty());
    if !device.caps().modern.contains(Modern::BINDLESS) {
        return;
    }
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(
                "
        @group(3) @binding(0) var<storage,read_write> values:array<array<u32,3>>;
        @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
            values[i32(id.x)][0] = 7u;
        }
    ",
            ),
            identity: 113,
            label: "storage alignment",
        })
        .unwrap();
    let pipeline = device
        .create_compute_pipeline(
            &ComputePipelineDesc {
                entry: shader.entry("main", Stage::Compute).unwrap(),
                bindings: vec![Binding {
                    slot: 0,
                    kind: BindingKind::StorageBuffer { writable: true },
                    stages: Stages::COMPUTE,
                }],
                label: "storage alignment",
            },
            None,
        )
        .unwrap();
    let alignment = u64::from(device.caps().limits.storage_offset_alignment);
    let offset = alignment * 3;
    let buffer = device
        .create_buffer(&BufferDesc {
            size: offset + 12,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
            memory: Memory::Upload,
            label: "aligned storage",
        })
        .unwrap();
    // SAFETY: The new buffer has no GPU users.
    unsafe {
        (&mut *buffer.mapped().unwrap().as_ptr()).fill(0);
    }
    let mut encoder = queue.encoder("aligned storage offset");
    {
        let mut pass = encoder.compute_pass(&ComputePassDesc {
            timestamps: None,
            label: "alignment",
        });
        pass.set_pipeline(&pipeline);
        pass.bind(0, Bind::StorageBuffer(buffer.slice(offset..offset + 1)));
        pass.dispatch(1, 1, 1);
    }
    let output = readback(&device, offset + 12);
    encoder.copy_buffer(buffer.slice(0..offset + 12), &output, 0);
    finish(&mut queue, encoder);
    for (i, word) in bytes(&output).as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(
            u32::from_ne_bytes(*word),
            if i as u64 * 4 == offset { 7 } else { 0 }
        );
    }
}

#[test]
fn storage_slice_struct_atomics_keep_dispatch_offsets() {
    for disable in [
        Modern::empty(),
        Modern::PUSH_DESCRIPTORS,
        Modern::BINDLESS,
        Modern::BINDLESS | Modern::PUSH_DESCRIPTORS,
    ] {
        let (device, mut queue) = gpu!(disable);
        let stride = u64::from(device.caps().limits.storage_offset_alignment).max(16);
        let buffer = |size, label| {
            device
                .create_buffer(&BufferDesc {
                    size,
                    usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC | BufferUsage::COPY_DST,
                    memory: Memory::Device,
                    label,
                })
                .unwrap()
        };
        // Keep descriptor zero occupied: heap atomics must address the bound buffer.
        let zero = buffer(stride * 5, "descriptor zero");
        let records = buffer(stride * 5, "atomic records");
        let output = buffer(64 * 4, "atomic returns");
        if device.caps().modern.contains(Modern::BINDLESS) {
            assert_eq!(zero.inner.0.storage.get().copied(), Some(0));
            assert!(*records.inner.0.storage.get().unwrap() >= 1);
        }
        let bindings: Vec<_> = (0..2)
            .map(|slot| Binding {
                slot,
                kind: BindingKind::StorageBuffer { writable: true },
                stages: Stages::COMPUTE,
            })
            .collect();
        let pipeline = |source| {
            let compiled = crate::shader::precompile(source, &bindings).unwrap();
            let shader = device
                .create_shader(ShaderDesc {
                    source: Source::Precompiled {
                        spirv: &compiled.spirv,
                        metal: &[],
                        entries: &[],
                    },
                    identity: compiled.identity,
                    label: "sliced storage",
                })
                .unwrap();
            device
                .create_compute_pipeline(
                    &ComputePipelineDesc {
                        entry: shader.entry("main", Stage::Compute).unwrap(),
                        bindings: bindings.clone(),
                        label: "sliced storage",
                    },
                    None,
                )
                .unwrap()
        };
        let atomic = pipeline(
            "struct Record { x: atomic<u32>, y: u32, z: u32, count: u32 }
             @group(3) @binding(0) var<storage, read_write> output: array<u32>;
             @group(3) @binding(1) var<storage, read_write> record: Record;
             @compute @workgroup_size(64)
             fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                 output[id.x] = atomicAdd(&record.x, 1u);
             }",
        );
        let plain = pipeline(
            "struct Record { x: u32, y: u32, z: u32, count: u32 }
             @group(3) @binding(1) var<storage, read_write> record: Record;
             @compute @workgroup_size(1) fn main() { record.y = 7u; }",
        );
        let result = readback(&device, stride * 10 + 64 * 4);
        let mut encoder = queue.encoder("sliced storage atomics");
        encoder.fill_buffer(zero.slice(0..stride * 5), 0);
        encoder.fill_buffer(records.slice(0..stride * 5), 0);
        {
            let mut pass = encoder.compute_pass(&ComputePassDesc {
                timestamps: None,
                label: "sliced storage atomics",
            });
            pass.bind(0, Bind::StorageBuffer(output.slice(0..64 * 4)));
            for record in [1, 2, 3, 4, 1] {
                let offset = stride * record;
                pass.set_pipeline(&plain);
                pass.bind(1, Bind::StorageBuffer(records.slice(offset..offset + 16)));
                pass.dispatch(1, 1, 1);
                // Slots persist when switching between heap and ordinary layouts.
                pass.set_pipeline(&atomic);
                pass.dispatch(1, 1, 1);
            }
        }
        encoder.copy_buffer(records.slice(0..stride * 5), &result, 0);
        encoder.copy_buffer(zero.slice(0..stride * 5), &result, stride * 5);
        encoder.copy_buffer(output.slice(0..64 * 4), &result, stride * 10);
        finish(&mut queue, encoder);
        let words: Vec<_> = bytes(&result)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect();
        for (i, &value) in words[..(stride * 10 / 4) as usize].iter().enumerate() {
            let offset = i as u64 * 4;
            let record = offset / stride;
            let expected = match (record, offset % stride) {
                (1, 0) => 128,
                (2..=4, 0) => 64,
                (1..=4, 4) => 7,
                _ => 0,
            };
            assert_eq!(value, expected, "{disable:?}, byte {offset}");
        }
        let mut returns = words[(stride * 10 / 4) as usize..].to_vec();
        returns.sort_unstable();
        assert_eq!(returns, (64..128).collect::<Vec<_>>());
    }
}

#[test]
fn sampled_heap_entries_are_taken_on_first_sample() {
    let (device, mut queue) = gpu!(Modern::empty());
    if !device.caps().modern.contains(Modern::BINDLESS) {
        return;
    }
    let heap = device.inner.0.heap.as_ref().unwrap();
    let before = heap.used(0);
    let size = Extent {
        width: 8,
        height: 8,
        depth_or_layers: 1,
    };
    let image = create_image(&device, Format::Bgra8Unorm, size, 4, 1);
    let levels: Vec<_> = (0..4)
        .map(|mip| {
            image
                .create_view(&ViewDesc {
                    format: None,
                    dimension: None,
                    mips: mip..mip + 1,
                    layers: 0..1,
                    plane: 0,
                })
                .unwrap()
        })
        .collect();
    // Copy and render views never reach a shader's heap index.
    assert_eq!(heap.used(0), before);
    let index = levels[0].inner.0.sampled_index().unwrap();
    assert_eq!(levels[0].inner.0.sampled_index().unwrap(), index);
    assert_eq!(heap.used(0), before + 1);
    drop(levels);
    drop(image);
    queue.poll().unwrap();
    assert_eq!(heap.used(0), before);
}

#[test]
fn retired_submissions_reuse_one_command_pool_and_its_buffers() {
    let (device, mut queue) = gpu!(Modern::empty());
    let size = Extent {
        width: 4,
        height: 4,
        depth_or_layers: 1,
    };
    let image = create_image(&device, Format::Bgra8Unorm, size, 1, 1);
    let area = Rect {
        x: 0,
        y: 0,
        w: 4,
        h: 4,
    };
    for _ in 0..32 {
        let mut encoder = queue.encoder("passes");
        for _ in 0..3 {
            drop(encoder.render_pass(&pass(
                image.view(),
                area,
                Load::Clear([0.0; 4]),
                Store::Store,
                None,
            )));
        }
        finish(&mut queue, encoder);
        queue.poll().unwrap();
    }
    // An abandoned encoder returns its pool unsubmitted.
    drop(queue.encoder("abandoned"));
    let state = queue.inner.shared.state.lock().unwrap();
    assert_eq!(state.pools.len(), 1);
    assert!(state.pools[0].buffers.len() <= 4);
}

// spec: HOST-VIEW-10
#[test]
fn precompiled_workgroup_atomic_arrays_start_zero_after_round_trip() {
    let (device, mut queue) = gpu!(Modern::empty());
    let bindings = vec![Binding {
        slot: 0,
        kind: BindingKind::StorageBuffer { writable: true },
        stages: Stages::COMPUTE,
    }];
    let compiled = crate::shader::precompile(
        "var<workgroup> values: array<atomic<u32>, 4>;
         @group(3) @binding(0) var<storage, read_write> output: array<u32>;
         @compute @workgroup_size(4)
         fn main(@builtin(local_invocation_index) lane: u32, @builtin(workgroup_id) group: vec3<u32>) {
             output[group.x * 4u + lane] = atomicLoad(&values[lane]);
             workgroupBarrier();
             atomicStore(&values[lane], 0xffffffffu);
         }",
        &bindings,
    ).unwrap();
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::Precompiled {
                spirv: &compiled.spirv,
                metal: &[],
                entries: &[],
            },
            identity: compiled.identity,
            label: "workgroup initialization",
        })
        .unwrap();
    let pipeline = device
        .create_compute_pipeline(
            &ComputePipelineDesc {
                entry: shader.entry("main", Stage::Compute).unwrap(),
                bindings,
                label: "workgroup initialization",
            },
            None,
        )
        .unwrap();
    let output = device
        .create_buffer(&BufferDesc {
            size: 256,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
            memory: Memory::Device,
            label: "workgroup initialization output",
        })
        .unwrap();
    let result = readback(&device, 256);
    for _ in 0..2 {
        let mut encoder = queue.encoder("workgroup initialization");
        {
            let mut pass = encoder.compute_pass(&ComputePassDesc {
                timestamps: None,
                label: "workgroup initialization",
            });
            pass.set_pipeline(&pipeline);
            pass.bind(0, Bind::StorageBuffer(output.slice(0..256)));
            pass.dispatch(16, 1, 1);
        }
        encoder.copy_buffer(output.slice(0..256), &result, 0);
        finish(&mut queue, encoder);
        assert!(bytes(&result).iter().all(|&byte| byte == 0));
    }
}

// spec: GFX-CACHE-4
#[test]
fn startup_canaries_and_health_cache_round_trip() {
    let dir = std::env::temp_dir().join(format!("adv-vk-health-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for disable in [Modern::empty(), Modern::all()] {
        let (device, mut queue) = test_device!(DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            disable,
            cache_dir: Some(dir.clone()),
            ..DeviceOptions::default()
        });
        assert!(device.inner.0.retired.lock().unwrap().is_empty());
        if let Some(heap) = &device.inner.0.heap {
            for kind in 0..4 {
                assert_eq!(heap.used(kind), 0);
            }
            let first = device
                .create_buffer(&BufferDesc {
                    size: 16,
                    usage: BufferUsage::STORAGE,
                    memory: Memory::Device,
                    label: "first storage slot",
                })
                .unwrap();
            assert_eq!(first.inner.0.storage.get().copied(), Some(0));
            drop(first);
            queue.poll().unwrap();
        }
        assert!(open::canary_render(&device, &mut queue).unwrap());
        assert!(open::canary_compute(&device, &mut queue).unwrap());
        assert_eq!(device.guard_compile("canary:test", || Ok(7)).unwrap(), 7);
    }
    assert!(dir.join("vulkan-health.bin").exists());
    assert!(!dir.join("vulkan-probe.bin").exists());
    // Warm reopen reuses the verified profile without leaving a probe sentinel.
    let (_warm_device, _warm_queue) = test_device!(DeviceOptions {
        software: !cfg!(target_os = "android"),
        validation: !cfg!(target_os = "android"),
        cache_dir: Some(dir.clone()),
        ..DeviceOptions::default()
    });
    assert!(!dir.join("vulkan-probe.bin").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

// spec: GFX-CACHE-4
#[test]
fn open_with_post_open_failure_steps_down_and_persists_health() {
    let dir = std::env::temp_dir().join(format!("adv-vk-post-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let probe = crate::Device::open(&DeviceOptions {
        software: !cfg!(target_os = "android"),
        validation: !cfg!(target_os = "android"),
        ..DeviceOptions::default()
    });
    let Ok((probe_dev, _)) = probe else {
        return;
    };
    let had_bindless = probe_dev.caps().modern.contains(Modern::BINDLESS);
    drop(probe_dev);
    if !had_bindless {
        return;
    }

    let mut seen = Vec::new();
    let recovered = crate::Device::open_with(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            cache_dir: Some(dir.clone()),
            ..DeviceOptions::default()
        },
        |device, _queue| {
            let bindless = device.caps().modern.contains(Modern::BINDLESS);
            seen.push(bindless);
            if bindless {
                return Err(Error::Unavailable(
                    "Vulkan (graphics pipeline: synthetic): ERROR_UNKNOWN".into(),
                ));
            }
            Ok(device)
        },
    )
    .unwrap();
    assert_eq!(seen, vec![true, false]);
    assert!(!recovered.caps().modern.contains(Modern::BINDLESS));
    assert!(
        recovered
            .adapter_identity()
            .tier
            .contains("masked: bindless")
    );
    drop(recovered);

    // Warm reopen directly starts without bindless on the persisted profile.
    let mut warm_seen = Vec::new();
    let warm = crate::Device::open_with(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            cache_dir: Some(dir.clone()),
            ..DeviceOptions::default()
        },
        |device, _queue| {
            warm_seen.push(device.caps().modern.contains(Modern::BINDLESS));
            Ok(device)
        },
    )
    .unwrap();
    assert_eq!(warm_seen, vec![false]);
    assert!(!warm.caps().modern.contains(Modern::BINDLESS));
    let _ = std::fs::remove_dir_all(&dir);
}

// spec: GFX-CACHE-4
#[test]
fn guest_pipeline_failure_demotes_tier_for_next_open() {
    let dir = std::env::temp_dir().join(format!("adv-vk-guest-demote-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let initial = crate::Device::open_with(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            cache_dir: Some(dir.clone()),
            ..DeviceOptions::default()
        },
        |device, _queue| Ok(device),
    );
    let Ok(device) = initial else {
        return;
    };
    if !device.caps().modern.contains(Modern::BINDLESS) {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let failed: Result<()> = device.guard_guest_pipeline(|| {
        Err(Error::Unavailable(
            "Vulkan (graphics pipeline: native executor): ERROR_UNKNOWN".into(),
        ))
    });
    assert!(matches!(failed, Err(Error::Unavailable(_))));
    assert!(!dir.join("vulkan-guest-probe.bin").exists());
    drop(device);

    let reopened = crate::Device::open_with(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            cache_dir: Some(dir.clone()),
            ..DeviceOptions::default()
        },
        |device, _queue| Ok(device),
    )
    .unwrap();
    assert!(!reopened.caps().modern.contains(Modern::BINDLESS));
    assert!(
        reopened
            .adapter_identity()
            .tier
            .contains("masked: bindless")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// spec: GFX-CAP-4
#[test]
fn packed_storage_window_preserves_128_srv_ranges_and_eight_uavs() {
    storage_binding_limits(false);
}

// spec: GFX-CAP-4
#[test]
fn indexed_sets_preserve_128_srv_ranges_and_eight_uavs() {
    storage_binding_limits(true);
}

fn storage_binding_limits(indexed: bool) {
    use std::fmt::Write;

    let (device, mut queue) = Device::open_with_binding_limits(
        &DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            disable: if indexed {
                Modern::empty()
            } else {
                Modern::from_test_env() | Modern::BINDLESS
            },
            ..Default::default()
        },
        None,
        Some(16),
    )
    .unwrap();
    if indexed && !device.caps().modern.contains(Modern::BINDLESS) {
        return;
    }
    let stride = u64::from(device.caps().limits.storage_offset_alignment).max(16);
    let input = device
        .create_buffer(&BufferDesc {
            size: stride * 128,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC | BufferUsage::COPY_DST,
            memory: Memory::Upload,
            label: "storage SRVs",
        })
        .unwrap();
    let output = device
        .create_buffer(&BufferDesc {
            size: stride * 8,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
            memory: Memory::Device,
            label: "buffer UAVs",
        })
        .unwrap();
    let mut source = String::new();
    let mut body = String::from("var value = 0u;\n");
    let mut bindings = Vec::new();
    let mut expected = 0;
    for slot in 0..128u32 {
        let len = slot % 4 + 1;
        let start = (u64::from(slot) * stride) as usize;
        // SAFETY: the input buffer has no GPU users yet.
        unsafe {
            input.mapped().unwrap().as_mut()[start..start + 4]
                .copy_from_slice(&(slot + 1).to_ne_bytes());
        }
        expected += slot + 1 + len;
        writeln!(
            source,
            "@group(3) @binding({slot}) var<storage, read> s{slot}: array<u32>;"
        )
        .unwrap();
        writeln!(body, "value += s{slot}[id.x] + arrayLength(&s{slot});").unwrap();
        bindings.push(Binding {
            slot,
            kind: BindingKind::StorageBuffer { writable: false },
            stages: Stages::COMPUTE,
        });
    }
    input.flush(std::iter::once(0..stride * 128));
    for i in 0..8 {
        let slot = 128 + i;
        writeln!(
            source,
            "@group(3) @binding({slot}) var<storage, read_write> u{i}: array<u32>;"
        )
        .unwrap();
        writeln!(body, "u{i}[0] = value + {i}u;").unwrap();
        bindings.push(Binding {
            slot,
            kind: BindingKind::StorageBuffer { writable: true },
            stages: Stages::COMPUTE,
        });
    }
    writeln!(source, "@compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3<u32>) {{ {body} }}").unwrap();
    let module = naga::front::wgsl::parse_str(&source).unwrap();
    let shader = device
        .create_shader(ShaderDesc {
            source: Source::CompactIr(Box::new(module)),
            identity: 113,
            label: "storage window",
        })
        .unwrap();
    let pipeline = device
        .create_compute_pipeline(
            &ComputePipelineDesc {
                entry: shader.entry("main", Stage::Compute).unwrap(),
                bindings,
                label: "storage window",
            },
            None,
        )
        .unwrap();
    assert_eq!(pipeline.inner.compiled.indexed_set, indexed);
    assert_eq!(
        pipeline.inner.compiled.storage_window.len(),
        if indexed { 0 } else { 128 }
    );

    let result = readback(&device, stride * 16);
    #[cfg(feature = "counters")]
    let before = device.resource_creations().buffers;
    let mut encoder = queue.encoder("packed storage window");
    let last = 127 * stride;
    let dispatch = |encoder: &mut crate::Encoder| {
        let mut pass = encoder.compute_pass(&ComputePassDesc {
            timestamps: None,
            label: "storage window",
        });
        pass.set_pipeline(&pipeline);
        for slot in 0..128 {
            let offset = u64::from(slot) * stride;
            let size = u64::from(slot % 4 + 1) * 4;
            pass.bind(
                slot,
                Bind::StorageBuffer(input.slice(offset..offset + size)),
            );
        }
        for i in 0..8 {
            let offset = u64::from(i) * stride;
            pass.bind(
                128 + i,
                Bind::StorageBuffer(output.slice(offset..offset + 4)),
            );
        }
        pass.dispatch(1, 1, 1);
    };
    dispatch(&mut encoder);
    encoder.copy_buffer(output.slice(0..stride * 8), &result, 0);
    encoder.fill_buffer(input.slice(last..last + 4), 200);
    dispatch(&mut encoder);
    encoder.copy_buffer(output.slice(0..stride * 8), &result, stride * 8);
    finish(&mut queue, encoder);
    #[cfg(feature = "counters")]
    assert_eq!(
        device.resource_creations().buffers - before,
        u64::from(!indexed)
    );
    let actual = bytes(&result);
    for (frame, expected) in [expected, expected + 200 - 128].into_iter().enumerate() {
        for i in 0..8 {
            let offset = (frame * 8 + i) * stride as usize;
            assert_eq!(
                &actual[offset..offset + 4],
                &(expected + i as u32).to_ne_bytes()
            );
        }
    }
}

#[test]
fn dropped_pipelines_evict_from_cache_and_retire_after_gpu_completion() {
    let (device, mut queue) = gpu!(Modern::empty());
    let draw_wgsl = "
        @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
            let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
            return vec4<f32>(p * 2.0 - 1.0, 0.5, 1.0);
        }
        @fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(0.0, 1.0, 0.0, 1.0); }
    ";
    let draw_shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(draw_wgsl),
            identity: 190,
            label: "evict draw",
        })
        .unwrap();
    let render_desc = RenderPipelineDesc {
        vertex: draw_shader.entry("vs", Stage::Vertex).unwrap(),
        fragment: Some(draw_shader.entry("fs", Stage::Fragment).unwrap()),
        bindings: vec![],
        primitive: Primitive {
            topology: Topology::Triangles,
            cull: Cull::None,
            front_ccw: false,
            wireframe: false,
            unclipped_depth: false,
        },
        colors: [ColorTarget {
            format: Format::Rgba8Unorm,
            blend: None,
            write_mask: 15,
        }]
        .into_iter()
        .collect(),
        depth_stencil: None,
        samples: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        label: "evict draw",
    };
    let compute_shader = device
        .create_shader(ShaderDesc {
            source: Source::Wgsl(
                "@group(3) @binding(0) var<storage, read_write> out: array<u32>;
                 @compute @workgroup_size(1) fn main() { out[0] = 42u; }",
            ),
            identity: 191,
            label: "evict compute",
        })
        .unwrap();
    let compute_desc = ComputePipelineDesc {
        entry: compute_shader.entry("main", Stage::Compute).unwrap(),
        bindings: vec![Binding {
            slot: 0,
            kind: BindingKind::StorageBuffer { writable: true },
            stages: Stages::COMPUTE,
        }],
        label: "evict compute",
    };
    let render = device.create_render_pipeline(&render_desc, None).unwrap();
    let render_dup = device.create_render_pipeline(&render_desc, None).unwrap();
    assert!(Arc::ptr_eq(
        &render.inner.compiled,
        &render_dup.inner.compiled
    ));
    drop(render_dup);
    let compute = device.create_compute_pipeline(&compute_desc, None).unwrap();
    {
        let pipelines = device.inner.0.pipelines.lock().unwrap();
        assert_eq!(pipelines.render.len(), 1);
        assert_eq!(pipelines.compute.len(), 1);
    }

    let size = Extent {
        width: 4,
        height: 4,
        depth_or_layers: 1,
    };
    let target = create_image(&device, Format::Rgba8Unorm, size, 1, 1);
    let pixels = readback(&device, 64);
    let values = device
        .create_buffer(&BufferDesc {
            size: 16,
            usage: BufferUsage::STORAGE | BufferUsage::COPY_SRC,
            memory: Memory::Readback,
            label: "evict values",
        })
        .unwrap();

    let mut encoder = queue.encoder("drop pipelines before submit");
    {
        let mut rpass = encoder.render_pass(&pass(
            target.view(),
            Rect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
            },
            Load::Clear([0.0; 4]),
            Store::Store,
            None,
        ));
        rpass.set_pipeline(&render);
        rpass.draw(0..3, 0..1);
    }
    read_image(&mut encoder, &target, 0, 0, size, &pixels);
    {
        let mut cpass = encoder.compute_pass(&ComputePassDesc {
            timestamps: None,
            label: "evict compute",
        });
        cpass.set_pipeline(&compute);
        cpass.bind(0, Bind::StorageBuffer(values.slice(0..16)));
        cpass.dispatch(1, 1, 1);
    }

    // Dropping the last handles removes weak cache entries immediately and queues
    // Vulkan destruction behind the open encoder's completion token.
    drop(render);
    drop(compute);
    {
        let pipelines = device.inner.0.pipelines.lock().unwrap();
        assert!(pipelines.render.is_empty());
        assert!(pipelines.compute.is_empty());
    }
    assert!(device.inner.0.retired.lock().unwrap().len() >= 2);

    finish(&mut queue, encoder);
    assert!(device.inner.0.retired.lock().unwrap().is_empty());
    for pixel in bytes(&pixels).as_chunks::<4>().0 {
        assert_eq!(*pixel, [0, 255, 0, 255]);
    }
    assert_eq!(
        u32::from_le_bytes(bytes(&values)[..4].try_into().unwrap()),
        42
    );
}

#[test]
fn budgeted_reap_caps_per_poll_and_drains_all_on_wait_idle_and_trim() {
    let (device, mut queue) = test_device!(DeviceOptions {
        software: !cfg!(target_os = "android"),
        validation: !cfg!(target_os = "android"),
        ..DeviceOptions::default()
    });
    let total = super::REAP_BUDGET_PER_POLL * 2 + 5;
    let buffers: Vec<_> = (0..total)
        .map(|_| {
            device
                .create_buffer(&BufferDesc {
                    size: 64,
                    usage: BufferUsage::COPY_DST,
                    memory: Memory::Device,
                    label: "reap budget test",
                })
                .unwrap()
        })
        .collect();
    // Drop with no open encoder so every item's retire token is already <= completed.
    drop(buffers);
    assert_eq!(device.inner.0.retired.lock().unwrap().len(), total);

    // One non-blocking poll reaps at most REAP_BUDGET_PER_POLL items.
    queue.poll().unwrap();
    let after_one = device.inner.0.retired.lock().unwrap().len();
    assert_eq!(after_one, total - super::REAP_BUDGET_PER_POLL);

    // Second poll reaps another REAP_BUDGET_PER_POLL items.
    queue.poll().unwrap();
    let after_two = device.inner.0.retired.lock().unwrap().len();
    assert_eq!(after_two, total - super::REAP_BUDGET_PER_POLL * 2);

    // `wait_idle()` drains 100% unconditionally.
    queue.wait_idle().unwrap();
    assert!(device.inner.0.retired.lock().unwrap().is_empty());

    // `trim()` also drains 100% of completed items in one call.
    let more: Vec<_> = (0..total)
        .map(|_| {
            device
                .create_buffer(&BufferDesc {
                    size: 64,
                    usage: BufferUsage::COPY_DST,
                    memory: Memory::Device,
                    label: "trim test",
                })
                .unwrap()
        })
        .collect();
    drop(more);
    assert_eq!(device.inner.0.retired.lock().unwrap().len(), total);
    queue.trim().unwrap();
    assert!(device.inner.0.retired.lock().unwrap().is_empty());
}

#[test]
fn oom_reaps_completed_work_ahead_of_the_waiter() {
    for disable in [Modern::empty(), Modern::TIMELINE_SEMAPHORES] {
        let (device, mut queue) = gpu!(disable | Modern::BINDLESS);
        let context = &device.inner.0;
        // Hold the background waiter in the first callback so only the
        // allocation path can observe completion of the second submission.
        let (started, ready) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel::<()>();
        queue.on_complete(
            Token(context.next.load(Ordering::Acquire)),
            Box::new(move || {
                started.send(()).unwrap();
                let _ = paused.recv();
            }),
        );
        let encoder = queue.encoder("pause waiter");
        queue.submit(encoder).unwrap();
        ready.recv_timeout(Duration::from_secs(20)).unwrap();
        let encoder = queue.encoder("pending retirement");
        drop(device.ring(1024).unwrap());
        let token = queue.submit(encoder).unwrap();
        unsafe { context.device.device_wait_idle().unwrap() };
        assert!(context.completed.load(Ordering::Acquire) < token.0);
        assert!(!context.retired.lock().unwrap().is_empty());

        // gpu-allocator rejects requests larger than the heap before vkAllocateMemory.
        let heaps = context.memory.memory_heaps_as_slice();
        let size = heaps.iter().map(|h| h.size).max().unwrap() + 1;
        let requirements = vk::MemoryRequirements::default()
            .size(size)
            .alignment(1)
            .memory_type_bits(u32::MAX);
        let result = context.allocate(requirements, Memory::Device, true, false, "over heap");
        let detail = format!("buffer allocation: {size}");
        assert_eq!(result.err(), Some(Error::OutOfMemory(Some(detail))));
        assert_eq!(context.completed.load(Ordering::Acquire), token.0);
        assert!(context.retired.lock().unwrap().is_empty());
        drop(resume);
    }
}

// spec: GFX-SAMPLER-4 GFX-REC-10
#[test]
fn optional_copy_descriptors_leave_room_for_required_storage() {
    let (device, mut queue) = gpu!(Modern::empty());
    let Some(heap) = &device.inner.0.heap else {
        return;
    };
    let _first = device.ring(65536).unwrap();
    let before = heap.used(3);
    let extra = heap.counts[3].saturating_sub(1024) as usize;
    let mut held = Vec::new();
    for _ in 0..=extra {
        let buffer = device
            .create_buffer(&BufferDesc {
                size: 8192,
                usage: BufferUsage::COPY_SRC,
                memory: Memory::Shared,
                label: "optional upload",
            })
            .unwrap();
        if !buffer.desc().usage.contains(BufferUsage::STORAGE)
            || buffer.inner.0.try_storage_index(true).is_none()
        {
            break;
        }
        held.push(buffer);
    }
    assert_eq!(held.len(), extra);
    assert_eq!(heap.used(3), before + extra);
    let _ring = device.ring(65536).unwrap();
    assert_eq!(heap.used(3), before + extra + 1);
    drop(held);
    queue.trim().unwrap();
    assert_eq!(heap.used(3), before + 1);
    let result = readback(&device, 8192);
    assert_eq!(result.mapped_prefix(64).unwrap().len(), 64);
    if extra > 0 {
        assert!(result.inner.0.try_storage_index(true).is_some());
    }
}

// spec: GFX-SAMPLER-4 GFX-REC-10
#[test]
fn shader_copies_move_the_same_bytes_as_native_ones() {
    for disable in [Modern::empty(), Modern::all()] {
        let (device, mut queue) = gpu!(disable);
        let size = Extent {
            width: 61,
            height: 47,
            depth_or_layers: 2,
        };
        let image = |view_formats| {
            device
                .create_image(&ImageDesc {
                    dimension: Dimension::D2,
                    size,
                    format: Format::Bgra8Unorm,
                    mips: 2,
                    samples: 1,
                    usage: Usage::COLOR | Usage::SAMPLED | Usage::COPY_SRC | Usage::COPY_DST,
                    view_formats,
                    label: "copied image",
                })
                .unwrap()
        };
        // Declared view formats keep the reference on native commands.
        let (shaded, native) = (image(&[]), image(&[Format::Bgra8Srgb]));
        let buffer = |memory| {
            device
                .create_buffer(&BufferDesc {
                    size: 1 << 15,
                    usage: BufferUsage::COPY_SRC | BufferUsage::COPY_DST | BufferUsage::STORAGE,
                    memory,
                    label: "copied bytes",
                })
                .unwrap()
        };
        let source = buffer(Memory::Upload);
        // SAFETY: No submission uses the buffer yet.
        for (i, byte) in unsafe { &mut *source.mapped().unwrap().as_ptr() }
            .iter_mut()
            .enumerate()
        {
            *byte = (i * 7 + (i >> 8) * 13) as u8;
        }
        let results: Vec<_> = (0..3).map(|_| buffer(Memory::Readback)).collect();
        // SAFETY: As above.
        for result in &results {
            unsafe { &mut *result.mapped().unwrap().as_ptr() }.fill(0xa5);
        }
        for (mip, whole) in [(0, (61, 47)), (1, (30, 23))] {
            let at = |image, origin| ImageCopy {
                image,
                mip,
                layer: 1,
                origin,
            };
            let bytes_at = |buffer, offset, row_pitch| BufferCopy {
                buffer,
                offset,
                row_pitch,
                rows: 0,
            };
            let extent = |(width, height)| Extent {
                width,
                height,
                depth_or_layers: 1,
            };
            let part = extent((17, 9));
            let mut encoder = queue.encoder("shader copies");
            for image in [&shaded, &native] {
                for (from, to, size) in [
                    (bytes_at(&source, 0, 0), (0, 0, 0), extent(whole)),
                    (bytes_at(&source, 1028, 100), (5, 3, 0), part),
                ] {
                    if std::ptr::eq(image, &shaded) {
                        assert!(encoder.inner.draw_texels(from, at(image, to), size));
                    } else {
                        encoder.copy_buffer_to_image(from, at(image, to), size);
                    }
                }
            }
            for (offset, pitch, origin, size) in [
                (0, 0, (0, 0, 0), extent(whole)),
                (16388, 100, (7, 2, 0), part),
            ] {
                let to = |result| bytes_at(result, offset, pitch);
                assert!(
                    encoder
                        .inner
                        .dispatch_texels(at(&shaded, origin), to(&results[0]), size)
                );
                encoder.copy_image_to_buffer(at(&native, origin), to(&results[1]), size);
            }
            // The native image receives what the pass drew.
            encoder.copy_image(
                at(&shaded, (0, 0, 0)),
                at(&native, (0, 0, 0)),
                extent(whole),
            );
            encoder.copy_image_to_buffer(
                at(&native, (0, 0, 0)),
                bytes_at(&results[2], 0, 0),
                extent(whole),
            );
            finish(&mut queue, encoder);
            assert!(bytes(&results[0]) == bytes(&results[1]), "mip {mip}");
            let len = (whole.0 * whole.1 * 4) as usize;
            assert!(
                bytes(&results[2])[..len] == bytes(&results[0])[..len],
                "mip {mip} image"
            );
            assert_ne!(bytes(&results[0])[..64], [0xa5; 64]);
        }
    }
}

#[test]
fn mali_granularity_covers_the_largest_tile_of_its_architecture() {
    let reported = |side| open::TileGranularity {
        tile: (side, side),
        render_area: (side, side),
    };
    // Device IDs from user reports.
    for (name, device, side) in [
        ("Mali-G72", 0x6221_0030, 16),
        ("Mali-G57", 0x9093_0010, 16),
        ("Mali-G610", 0xa867_0000, 32),
        ("Mali-G720", 0xc870_0000, 64),
        ("Mali-G925", 0xd830_0010, 64),
    ] {
        for driver in [1, 16, side] {
            assert_eq!(
                reported(driver).cover_mali_tile(ARM, device),
                reported(side),
                "{name} reporting {driver}"
            );
        }
    }
    assert_eq!(
        reported(1).cover_mali_tile(QUALCOMM, 0xa867_0000),
        reported(1)
    );
}
