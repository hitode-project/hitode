use super::*;
use adv_device::gpu::{DrawArguments, ImageRegion, ModernColor, ModernShader, StorageBinding};
use adv_gpu::{
    Extent, Format, Image,
    encode::{Load, Store},
    pipeline::{Cull, Primitive, Topology},
    resource::{BufferDesc, BufferUsage, Dimension, ImageDesc, Memory, Usage},
    shader::Stage,
};

fn image(gpu: &Gpu, usage: Usage) -> Image {
    square(gpu, usage, 2)
}

fn square(gpu: &Gpu, usage: Usage, side: u32) -> Image {
    gpu.device()
        .create_image(&ImageDesc {
            dimension: Dimension::D2,
            size: Extent {
                width: side,
                height: side,
                depth_or_layers: 1,
            },
            format: Format::R32Uint,
            mips: 1,
            samples: 1,
            usage,
            view_formats: &[],
            label: "recording fixture",
        })
        .unwrap()
}

fn shader(source: &str, stage: Stage, id: u64) -> Arc<ModernShader> {
    Arc::new(ModernShader::wgsl(id, source, "main", stage).unwrap())
}

// spec: GFX-REC-1 GFX-PASS-1
#[test]
fn recorded_dispatch_finishes_before_the_draw_reads_its_image() {
    let mut gpu = Gpu::request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
    let storage = image(&gpu, Usage::STORAGE | Usage::SAMPLED);
    let output = image(&gpu, Usage::COLOR | Usage::COPY_SRC);
    let extent = Rect {
        x: 0,
        y: 0,
        w: 2,
        h: 2,
    };
    let key = |image: &Image| ResourceKey((image.id(), 0), 0, 0);

    let compute = shader(
        "@group(3) @binding(0) var pixels: texture_storage_2d<r32uint, write>;
         @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3<u32>) {
             textureStore(pixels, vec2<i32>(id.xy), vec4<u32>(37u + id.x + 2u * id.y));
         }",
        Stage::Compute,
        1,
    );
    let dispatch = Command::Dispatch(Box::new(crate::d3d11::recording::Compute {
        pipeline: Arc::new(gpu.prepare_dispatch(compute).unwrap()),
        bindings: SlotBindings {
            storage: [StorageBinding::Image(storage.view().clone())].into(),
            ..Default::default()
        },
        arguments: DispatchArguments::Direct([2, 2, 1]),
    }));
    let vertex = shader(
        "@vertex fn main(@builtin(vertex_index) id: u32) -> @builtin(position) vec4<f32> {
             let p = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
             return vec4(p[id], 0.0, 1.0);
         }",
        Stage::Vertex,
        2,
    );
    let fragment = shader(
        "@group(1) @binding(0) var pixels: texture_2d<u32>;
         @fragment fn main(@builtin(position) position: vec4<f32>) -> @location(0) u32 {
             return textureLoad(pixels, vec2<i32>(position.xy), 0).x;
         }",
        Stage::Fragment,
        3,
    );
    let draw = Command::Draw(Box::new(crate::d3d11::recording::Draw {
        draw: ModernDraw {
            color_slots: None,
            state_ids: [0; 4],
            vertex,
            fragment: Some(fragment),
            colors: std::iter::once(ModernColor {
                view: output.view().clone(),
                blend: None,
                write_mask: 0xf,
                load: Load::DontCare,
                store: Store::Store,
            })
            .collect(),
            depth: None,
            samples: 1,
            sample_mask: u32::MAX,
            inexact_sample_mask: false,
            alpha_to_coverage: false,
            primitive: Primitive {
                topology: Topology::Triangles,
                cull: Cull::None,
                front_ccw: true,
                wireframe: false,
                unclipped_depth: false,
            },
            area: extent.into(),
            viewport: [0., 0., 2., 2., 0., 1.],
            scissor: extent.into(),
            stencil_reference: 0,
            blend_constant: [0.; 4],
            depth_bias: [0.; 3],
            arguments: DrawArguments::Direct {
                vertices: 0..3,
                instances: 0..1,
                base_vertex: 0,
            },
            index: None,
            occlusion: None,
            predicate: None,
        },
        statistics: None,
        placement: None,
        vertex: SlotBindings::default(),
        fragment: SlotBindings {
            images: [storage.view().clone()].into(),
            ..Default::default()
        },
    }));

    let mut recording = Recording::default();
    for (command, reads, writes) in [
        (dispatch, &[][..], &[(key(&storage), true)][..]),
        (draw, &[key(&storage)][..], &[(key(&output), true)][..]),
    ] {
        recording
            .append(
                &mut gpu,
                command,
                Effects {
                    bounds: extent,
                    reads,
                    writes,
                    retained_bytes: 0,
                },
            )
            .unwrap();
    }
    recording.flush(&mut gpu, Boundary::Flush).unwrap();

    let buffer = gpu
        .device()
        .create_buffer(&BufferDesc {
            size: 16,
            usage: BufferUsage::COPY_DST,
            memory: Memory::Readback,
            label: "recording fixture readback",
        })
        .unwrap();
    gpu.copy_image_to_buffer(&output, 0, 0, buffer.clone(), 8)
        .unwrap();
    let fence = gpu.target(1, 1, false).unwrap();
    let mut readback = gpu.readback(&fence.image, None).unwrap();
    readback.take_completion_job().unwrap()();
    readback.poll().unwrap().unwrap();
    gpu.check().unwrap();
    // SAFETY: the later readback completed on the same ordered queue.
    let bytes = unsafe { buffer.mapped().unwrap().as_ref() };
    assert_eq!(bytemuck::cast_slice::<_, u32>(bytes), &[37, 38, 39, 40]);
}

// spec: GFX-REC-3
#[test]
fn frame_verification_observes_pixels_outside_damage_after_present_returns() {
    let mut gpu = Gpu::request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
    let target = gpu.target(16, 16, false).unwrap().image;
    let mut recording = Recording::default();
    let mut damage = Region::empty((16, 16));
    damage.add(
        Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }
        .into(),
    );
    let all = Rect {
        x: 0,
        y: 0,
        w: 16,
        h: 16,
    };
    gpu.upload(&target, all, 64, &[0u8; 16 * 16 * 4]).unwrap();
    recording
        .verify(&mut gpu, &target, Region::whole((16, 16)), None)
        .unwrap();
    let changed = Rect {
        x: 15,
        y: 15,
        w: 1,
        h: 1,
    };
    gpu.upload(&target, changed, 4, &[255, 0, 0, 0]).unwrap();
    recording.verify(&mut gpu, &target, damage, None).unwrap();

    // Wait from the fixture after submitting both observations.
    gpu.completion().unwrap().recv().unwrap();
    let verification = recording.verification.as_ref().unwrap();
    let progress = verification.progress.lock().unwrap();
    assert_eq!(
        progress.previous.as_ref().unwrap().2[1020..1024],
        [255, 0, 0, 0]
    );
    #[cfg(feature = "d3d9-counters")]
    assert_eq!(
        verification
            .mismatches
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

const ALL: Rect = Rect {
    x: 0,
    y: 0,
    w: 2,
    h: 2,
};

/// Images that the recorded commands clear and copy.
struct Frames {
    gpu: Gpu,
    recording: Recording,
    images: Vec<Image>,
}

impl Frames {
    fn new(images: usize, verify: bool) -> Self {
        let gpu = Gpu::request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let usage = Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST;
        Self {
            images: (0..images).map(|_| image(&gpu, usage)).collect(),
            recording: Recording::new(verify),
            gpu,
        }
    }

    fn key(&self, image: usize) -> ResourceKey {
        ResourceKey((self.images[image].id(), 0), 0, 0)
    }

    fn append(&mut self, command: ModernTransfer, reads: &[usize], write: (usize, bool)) {
        let reads: Vec<_> = reads.iter().map(|&image| self.key(image)).collect();
        let writes = [(self.key(write.0), write.1)];
        self.recording
            .append(
                &mut self.gpu,
                Command::Transfer(command),
                Effects {
                    bounds: ALL,
                    reads: &reads,
                    writes: &writes,
                    retained_bytes: 0,
                },
            )
            .unwrap();
    }

    fn clear(&mut self, image: usize, value: u32) {
        let view = self.images[image].view().clone();
        let command = ModernTransfer::ClearColor {
            view,
            value: [f64::from(value), 0., 0., 0.],
            area: None,
        };
        self.append(command, &[], (image, true));
    }

    /// Copy one texel, which keeps the rest of the destination.
    fn copy(&mut self, from: usize, to: usize, x: u32) {
        let region = |image: usize| ImageRegion {
            image: self.images[image].clone(),
            mip: 0,
            layer: 0,
            origin: (x, 0, 0),
            extent: Extent {
                width: 1,
                height: 1,
                depth_or_layers: 1,
            },
        };
        let command = ModernTransfer::CopyImage {
            source: region(from),
            destination: region(to),
        };
        self.append(command, &[from], (to, false));
    }

    fn submit(&mut self) -> usize {
        let before = self.recording.executed;
        self.recording.submit(&mut self.gpu).unwrap();
        self.recording.executed - before
    }

    fn present(&mut self, image: usize) -> usize {
        let executed = self.submit();
        let key = self.key(image);
        self.recording.presented(key, (2, 2), 0, executed != 0);
        executed
    }

    fn texels(&mut self, image: usize) -> [u32; 4] {
        let buffer = self
            .gpu
            .device()
            .create_buffer(&BufferDesc {
                size: 16,
                usage: BufferUsage::COPY_DST,
                memory: Memory::Readback,
                label: "recording fixture readback",
            })
            .unwrap();
        self.gpu
            .copy_image_to_buffer(&self.images[image], 0, 0, buffer.clone(), 8)
            .unwrap();
        self.gpu.completion().unwrap().recv().unwrap();
        // SAFETY: the copy completed.
        let bytes = unsafe { buffer.mapped().unwrap().as_ref() };
        bytemuck::cast_slice::<_, u32>(bytes).try_into().unwrap()
    }
}

// spec: GFX-REC-14
#[test]
fn a_repeated_frame_executes_nothing_until_an_input_changes() {
    let mut frames = Frames::new(2, false);
    let mut frame = |value, x| {
        frames.clear(0, value);
        frames.clear(1, 1);
        frames.copy(0, 1, x);
        (frames.present(1), frames.texels(1))
    };
    assert_eq!(frame(7, 0), (3, [7, 1, 1, 1]));
    for _ in 0..3 {
        assert_eq!(frame(7, 0), (0, [7, 1, 1, 1]));
    }
    // Only the commands that lead to a changed image run.
    assert_eq!(frame(7, 1), (2, [1, 7, 1, 1]));
    assert_eq!(frame(7, 1), (0, [1, 7, 1, 1]));
    assert_eq!(frame(8, 1), (3, [1, 8, 1, 1]));
}

// spec: GFX-REC-14
#[test]
fn a_target_that_accumulates_repeated_commands_executes_them() {
    let mut frames = Frames::new(3, false);
    frames.clear(0, 1);
    frames.clear(1, 2);
    frames.clear(2, 0);
    frames.present(2);
    // The same copy gives another result each time its source moved on.
    for _ in 0..4 {
        frames.copy(0, 2, 0);
        frames.copy(2, 1, 0);
        assert_eq!(frames.present(2), 2);
    }
    assert_eq!(frames.texels(1), [1, 2, 2, 2]);
}

// spec: GFX-REC-14
#[test]
fn a_changed_command_gets_the_intermediate_contents_it_reads() {
    let mut frames = Frames::new(4, false);
    let mut frame = |changed: u32| {
        // Image 0 holds 5 between the clears, and always ends with 6.
        frames.clear(0, 5);
        frames.clear(1, 0);
        frames.copy(0, 1, changed);
        frames.clear(0, 6);
        for image in [2, 3] {
            frames.clear(image, 3);
        }
        (frames.present(1), frames.texels(0), frames.texels(1))
    };
    assert_eq!(frame(0), (6, [6; 4], [5, 0, 0, 0]));
    assert_eq!(frame(0), (0, [6; 4], [5, 0, 0, 0]));
    assert_eq!(frame(1), (4, [6; 4], [0, 5, 0, 0]));
}

// spec: GFX-REC-14
#[test]
fn split_submissions_find_repeated_work_in_each_part() {
    let mut frames = Frames::new(2, false);
    for expected in [[1, 2], [0, 0]] {
        frames.clear(0, 4);
        let first = frames.submit();
        frames.clear(1, 1);
        frames.copy(0, 1, 0);
        assert_eq!([first, frames.present(1)], expected);
    }
    let key = frames.key(0).0;
    let version = frames.recording.version(key);
    frames.clear(0, 4);
    assert_eq!(frames.recording.version(key), version);
    assert_eq!(frames.submit(), 0);
    // A write outside the recording gives its readers new work.
    frames.recording.replaced(key);
    assert_ne!(frames.recording.version(key), version);
    frames.clear(1, 1);
    frames.copy(0, 1, 0);
    assert_eq!(frames.present(1), 2);
}

// spec: GFX-REC-14
#[test]
fn frames_that_keep_changing_are_neither_compared_nor_retained() {
    let mut frames = Frames::new(1, false);
    let mut observed = 0;
    for value in 0..200 {
        frames.clear(0, value);
        let resting = frames.recording.observer.resting();
        assert_eq!(resting, frames.recording.tracked() == 0);
        observed += usize::from(!resting);
        assert_eq!(frames.present(0), 1);
    }
    // At the longest rest, 2 of 18 frames are observed.
    assert!(observed <= 30, "{observed} observed frames");
    // A scene that stops changing is found within one rest.
    let executed: usize = (0..40)
        .map(|_| {
            frames.clear(0, 9);
            frames.present(0)
        })
        .sum();
    assert!(executed <= 18, "{executed} executed frames");
    assert_eq!(frames.texels(0), [9; 4]);
    // One different frame does not end the search for repeated ones.
    for value in [1, 1, 2, 2, 3, 3] {
        frames.clear(0, value);
        frames.present(0);
        assert!(!frames.recording.observer.resting());
    }
}

// spec: GFX-REC-3 GFX-REC-14
#[test]
fn frame_verification_executes_repeated_commands() {
    let mut frames = Frames::new(1, true);
    for _ in 0..4 {
        frames.clear(0, 3);
        assert_eq!(frames.present(0), 1);
    }
}

// spec: GFX-REC-14
#[test]
fn a_destroyed_resource_ends_the_history_of_its_commands() {
    let mut frames = Frames::new(2, false);
    for executed in [2, 0] {
        frames.clear(0, 3);
        frames.clear(1, 3);
        assert_eq!(frames.present(1), executed);
    }
    let weak = frames.key(0).0;
    frames.recording.forget(weak);
    frames.recording.submit(&mut frames.gpu).unwrap();
    assert_eq!(frames.recording.tracked(), 1);
    let usage = Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST;
    frames.images[0] = image(&frames.gpu, usage);
    frames.clear(0, 3);
    frames.clear(1, 3);
    assert_eq!(frames.present(1), 1);
    assert_eq!(frames.texels(0), [3; 4]);
}

/// Two recordings of the same commands, one of which always runs them all.
struct Pair {
    gpu: Gpu,
    limited: Recording,
    full: Recording,
    images: [Vec<Image>; 2],
}

const SIDE: u32 = 64;

/// One recorded command: a fill, or a copy from another image.
#[derive(Clone, Copy, Debug)]
struct Step {
    from: Option<(usize, [u32; 2])>,
    to: usize,
    area: Rect,
    value: u32,
}

impl Pair {
    fn new(images: usize) -> Self {
        let gpu = Gpu::request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let usage = Usage::COLOR | Usage::COPY_SRC | Usage::COPY_DST;
        Self {
            images: [(); 2].map(|()| (0..images).map(|_| square(&gpu, usage, SIDE)).collect()),
            limited: Recording::new(false),
            full: Recording::new(true),
            gpu,
        }
    }

    fn command(images: &[Image], step: &Step) -> ModernTransfer {
        let region = |image: usize, [x, y]: [u32; 2]| ImageRegion {
            image: images[image].clone(),
            mip: 0,
            layer: 0,
            origin: (x, y, 0),
            extent: Extent {
                width: step.area.w,
                height: step.area.h,
                depth_or_layers: 1,
            },
        };
        match step.from {
            Some((from, at)) => ModernTransfer::CopyImage {
                source: region(from, at),
                destination: region(step.to, [step.area.x, step.area.y]),
            },
            None => ModernTransfer::ClearColor {
                view: images[step.to].view().clone(),
                value: [f64::from(step.value), 0., 0., 0.],
                area: Some(step.area.into()),
            },
        }
    }

    fn append(&mut self, step: &Step) {
        for (recording, images) in [&mut self.limited, &mut self.full]
            .into_iter()
            .zip(&self.images)
        {
            let key = |image: usize| ResourceKey((images[image].id(), 0), 0, 0);
            let whole = (step.area.w, step.area.h) == (SIDE, SIDE);
            recording
                .append(
                    &mut self.gpu,
                    Command::Transfer(Self::command(images, step)),
                    Effects {
                        bounds: step.area,
                        reads: step.from.map(|(from, _)| key(from)).as_slice(),
                        writes: &[(key(step.to), whole)],
                        retained_bytes: 0,
                    },
                )
                .unwrap();
        }
    }

    /// Change an image outside the recordings, and tell them if `known`.
    fn replace(&mut self, step: &Step, known: bool) {
        self.submit();
        for (recording, images) in [&mut self.limited, &mut self.full]
            .into_iter()
            .zip(&self.images)
        {
            let command = Self::command(images, step);
            self.gpu.transfer(command).unwrap();
            if known {
                recording.replaced((images[step.to].id(), 0));
            }
        }
    }

    fn submit(&mut self) {
        self.limited.submit(&mut self.gpu).unwrap();
        self.full.submit(&mut self.gpu).unwrap();
    }

    fn present(&mut self, image: usize) -> [Option<Region>; 2] {
        let size = (SIDE, SIDE);
        let keys = self
            .images
            .each_ref()
            .map(|images| ResourceKey((images[image].id(), 0), 0, 0));
        let damage = [
            self.limited.damage(&self.gpu, keys[0], size),
            self.full.damage(&self.gpu, keys[1], size),
        ];
        self.submit();
        self.limited.presented(keys[0], size, 0, true);
        self.full.presented(keys[1], size, 0, true);
        damage
    }

    fn texels(&mut self, set: usize, image: usize) -> Vec<u32> {
        let row = SIDE * 4;
        let buffer = self
            .gpu
            .device()
            .create_buffer(&BufferDesc {
                size: u64::from(row * SIDE),
                usage: BufferUsage::COPY_DST,
                memory: Memory::Readback,
                label: "recording fixture readback",
            })
            .unwrap();
        self.gpu
            .copy_image_to_buffer(&self.images[set][image], 0, 0, buffer.clone(), row)
            .unwrap();
        self.gpu.completion().unwrap().recv().unwrap();
        // SAFETY: the copy completed.
        let bytes = unsafe { buffer.mapped().unwrap().as_ref() };
        bytemuck::cast_slice(bytes).to_vec()
    }
}

fn fill(to: usize, [x, y, w, h]: [u32; 4], value: u32) -> Step {
    Step {
        from: None,
        to,
        area: Rect { x, y, w, h },
        value,
    }
}

const WHOLE: [u32; 4] = [0, 0, SIDE, SIDE];

// spec: GFX-REC-15
#[test]
fn a_changed_command_redraws_only_the_pixels_it_changes() {
    let mut pair = Pair::new(3);
    let frame = |pair: &mut Pair, x: u32, offset: u32| {
        // A source of copies, a target drawn in parts, and a copy of it.
        pair.append(&fill(0, WHOLE, 9));
        pair.append(&fill(1, WHOLE, 1));
        pair.append(&fill(1, [0, 0, 8, 8], 2));
        pair.append(&fill(1, [x, 16, 8, 8], 3));
        pair.append(&Step {
            from: Some((0, [0, 0])),
            ..fill(1, [0, 56, 8, 8], 0)
        });
        pair.append(&Step {
            from: Some((1, [0, 0])),
            ..fill(2, WHOLE, 0)
        });
        pair.append(&fill(2, [0, offset, 64, 8], 4));
        let before = pair.limited.executed;
        let [limited, full] = pair.present(2);
        assert_eq!(
            limited.as_ref().map(Region::rects),
            full.as_ref().map(Region::rects)
        );
        (pair.limited.executed - before, limited)
    };
    frame(&mut pair, 16, 40);
    assert_eq!(frame(&mut pair, 16, 40), (0, None));
    // Pixels outside the change stay as they are, even if they are wrong.
    for image in [1, 2] {
        pair.replace(&fill(image, [60, 60, 1, 1], 77), false);
    }
    let (executed, damage) = frame(&mut pair, 32, 40);
    let mut expected = Region::empty((SIDE, SIDE));
    for x in [16, 32] {
        expected.add(
            Rect {
                x,
                y: 16,
                w: 8,
                h: 8,
            }
            .into(),
        );
    }
    assert_eq!(damage.unwrap().rects(), expected.rects());
    // The clear and the fill run in both places, and the copy between images.
    assert_eq!(executed, 3);
    for image in [1, 2] {
        let texels = pair.texels(0, image);
        assert_eq!(texels[60 * 64 + 60], 77);
        assert_eq!([texels[16 * 64 + 16], texels[16 * 64 + 32]], [1, 3]);
    }
    // A moved command leaves two places to restore.
    let (_, damage) = frame(&mut pair, 32, 48);
    assert_eq!(damage.unwrap().area(), 2 * 64 * 8);
}

// spec: GFX-REC-14 GFX-REC-15
#[test]
fn limited_frames_hold_the_pixels_of_whole_frames() {
    let mut pair = Pair::new(4);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = |limit: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 32) % u64::from(limit)) as u32
    };
    let step = |random: &mut dyn FnMut(u32) -> u32| {
        let to = random(4) as usize;
        let (w, h) = (1 + random(12), 1 + random(12));
        let (x, y) = (random(SIDE - w), random(SIDE - h));
        let area = if random(16) == 0 { WHOLE } else { [x, y, w, h] };
        let from = (random(2) == 0).then(|| (to + 1 + random(3) as usize) % 4);
        Step {
            from: from.map(|from| {
                (
                    from,
                    [random(SIDE - area[2] + 1), random(SIDE - area[3] + 1)],
                )
            }),
            ..fill(to, area, random(200))
        }
    };
    let mut frame: Vec<Step> = (0..4).map(|image| fill(image, WHOLE, 0)).collect();
    frame.extend((0..8).map(|_| step(&mut random)));
    let mut limited = 0;
    for round in 0..400 {
        // Most frames repeat or change little. Every image starts cleared,
        // except in some frames.
        let fixed = if round % 100 < 75 { 4 } else { 0 };
        if round % 100 == 0 {
            frame.truncate(8);
            for (image, clear) in frame.iter_mut().take(4).enumerate() {
                *clear = fill(image, WHOLE, round);
            }
        }
        match random(8) {
            0 => {
                let n = fixed + random(frame.len() as u32 - fixed);
                frame.insert(n as usize, step(&mut random));
            }
            1 if frame.len() > 6 => {
                frame.remove((fixed + random(frame.len() as u32 - fixed)) as usize);
            }
            2 | 3 => {
                let n = fixed + random(frame.len() as u32 - fixed);
                frame[n as usize] = step(&mut random);
            }
            4 => {
                let mut at = || (fixed + random(frame.len() as u32 - fixed)) as usize;
                let (a, b) = (at(), at());
                frame.swap(a, b);
            }
            _ => (),
        }
        let split = (random(6) == 0).then(|| random(frame.len() as u32) as usize);
        for (n, command) in frame.iter().enumerate() {
            pair.append(command);
            if split == Some(n) {
                pair.submit();
            }
        }
        if random(12) == 0 {
            let outside = step(&mut random);
            pair.replace(&outside, true);
        }
        let before = [pair.limited.executed, pair.full.executed];
        let clips = pair.limited.clipped;
        pair.present(3);
        assert_eq!(pair.full.clipped, 0);
        if pair.limited.clipped != clips {
            assert!(pair.limited.executed - before[0] <= pair.full.executed - before[1]);
            limited += 1;
        }
        for image in 0..4 {
            assert!(
                pair.texels(0, image) == pair.texels(1, image),
                "image {image} of round {round}: {frame:?}"
            );
        }
    }
    assert!(limited > 20, "{limited} limited frames");
}

// spec: GFX-REC-15
#[test]
fn a_mirrored_offset_reads_back_from_the_edge_it_crosses() {
    let source = Rect {
        x: 0,
        y: 0,
        w: 64,
        h: 64,
    };
    let damage = |x, y| Rect { x, y, w: 8, h: 8 };
    let folded = |rect, offset| damage::folded(rect, source, offset, 2.);
    // A coordinate at 0 with an offset of -8 mirrors to the texel at 7.
    assert_eq!(
        folded(damage(7, 24), [-8, 0]),
        Rect {
            x: 0,
            w: 15,
            ..damage(7, 24)
        }
    );
    assert_eq!(
        folded(damage(24, 48), [0, 7]),
        Rect {
            h: 16,
            ..damage(24, 48)
        }
    );
    // The other edge, and texels beyond the offset, stay out.
    assert_eq!(folded(damage(7, 24), [8, 0]), damage(7, 24));
    assert_eq!(folded(damage(16, 24), [-8, 0]), damage(16, 24));
}
