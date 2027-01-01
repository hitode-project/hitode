//! Frames that repeat or change in part, drawn through the guest's vtables.
use super::*;
use adv_device::frame::test_support::CapturedFrame;
use adv_gpu::{Rect, Region};
use std::{sync::mpsc::Receiver, time::Duration};

const SIZE: [u32; 2] = [32, 24];
const QUADS: usize = 4;

/// Quads over a clear color, drawn front to back against a depth buffer, with
/// a copy the guest reads before it presents.
struct Scene {
    machine: Machine<JitCpu>,
    device: u32,
    chain: u32,
    context: u32,
    frames: Receiver<CapturedFrame>,
    target: u32,
    depth: u32,
    back: u32,
    staging: u32,
    vertices: u32,
    constants: u32,
    textures: [u32; QUADS],
    views: [u32; QUADS],
    clear: [f32; 4],
    /// The left, top, right, and bottom edge.
    quads: [[u32; 4]; QUADS],
    colors: [[u8; 4]; QUADS],
    pixel: u32,
    composed: Option<Composed>,
}

/// Draw the quads into another target, and sample that onto the back buffer.
struct Composed {
    target: u32,
    view: u32,
    pixel: u32,
}

impl Scene {
    fn new() -> Self {
        let mut machine = machine();
        let (chain, device, context, frames) = presented_device(&mut machine);
        machine.cpu.map(CODE_BYTES, 4096, Prot::RW).unwrap();
        machine.cpu.write(ARRAY, b"POSITION\0TEXCOORD\0").unwrap();
        let elements =
            [(0, 2, 0), (9, 16, 16)].map(|(name, format, offset)| D3D11_INPUT_ELEMENT_DESC {
                SemanticName: ARRAY + name,
                Format: format,
                AlignedByteOffset: offset,
                ..Default::default()
            });
        machine
            .cpu
            .write(DESCRIPTOR, bytemuck::cast_slice(&elements))
            .unwrap();
        let vs = include_bytes!("../../../../../tests/fixtures/shader-core/vs_5_0.dxbc");
        let ps = include_bytes!("../../../../../tests/fixtures/d3d11/guest_texel_load.dxbc");
        machine.cpu.write(CODE_BYTES, vs).unwrap();
        let code = [CODE_BYTES, vs.len() as u32];
        let layout = create_object(&mut machine, device, 11, &[DESCRIPTOR, 2, code[0], code[1]]);
        let vertex = create_object(&mut machine, device, 12, &[code[0], code[1], 0]);
        machine.cpu.write(CODE_BYTES, ps).unwrap();
        let pixel = create_object(&mut machine, device, 15, &[CODE_BYTES, ps.len() as u32, 0]);
        let vertices = buffer(
            &mut machine,
            device,
            Bind::VERTEX,
            24 * 6 * (QUADS as u32 + 1),
        );
        let constants = buffer(&mut machine, device, Bind::CONSTANT, 32);
        let texel = buffer(&mut machine, device, Bind::CONSTANT, 16);
        update_dynamic(&mut machine, context, texel, &[0.0f32; 4]);
        let textures =
            [(); QUADS].map(|()| texture(&mut machine, device, 0, Bind::SHADER, 0, 0, 1));
        let views = textures.map(|texture| create_object(&mut machine, device, 7, &[texture, 0]));
        machine.cpu.write(IID, &IID_ID3D11TEXTURE2D).unwrap();
        assert_eq!(method(&mut machine, chain, 9, &[0, IID, OUT]), 0);
        let back = machine.cpu.read_u32(OUT).unwrap();
        let target = create_object(&mut machine, device, 9, &[back, 0]);
        let mut image = |format, usage, bind, cpu| {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: SIZE[0],
                Height: SIZE[1],
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                ..Default::default()
            };
            write_value(&mut machine, DESCRIPTOR, desc);
            create_object(&mut machine, device, 5, &[DESCRIPTOR, 0])
        };
        let staging = image(28, 3, 0, 0x20000);
        let depth = image(45, 0, 0x40, 0);
        let depth = create_object(&mut machine, device, 10, &[depth, 0]);
        let raster = D3D11_RASTERIZER_DESC {
            FillMode: 3,
            CullMode: 1,
            DepthClipEnable: 1,
            ..Default::default()
        };
        write_value(&mut machine, DESCRIPTOR, raster);
        let raster = create_object(&mut machine, device, 22, &[DESCRIPTOR]);
        let viewport = D3D11_VIEWPORT {
            Width: SIZE[0] as f32,
            Height: SIZE[1] as f32,
            MaxDepth: 1.,
            ..Default::default()
        };
        write_value(&mut machine, DESCRIPTOR, viewport);
        write_value(
            &mut machine,
            ARRAY,
            [vertices, 24, 0, constants, texel, target],
        );
        for (slot, arguments) in [
            (7, &[0, 1, ARRAY + 12][..]),
            (9, &[pixel, 0, 0]),
            (11, &[vertex, 0, 0]),
            (16, &[0, 1, ARRAY + 16]),
            (17, &[layout]),
            (18, &[0, 1, ARRAY, ARRAY + 4, ARRAY + 8]),
            (24, &[4]),
            (33, &[1, ARRAY + 20, depth]),
            (43, &[raster]),
            (44, &[1, DESCRIPTOR]),
        ] {
            assert_eq!(method(&mut machine, context, slot, arguments), 0);
        }
        let mut scene = Self {
            machine,
            device,
            chain,
            context,
            frames,
            pixel,
            composed: None,
            target,
            depth,
            back,
            staging,
            vertices,
            constants,
            textures,
            views,
            clear: [0., 0., 0., 1.],
            quads: [[2, 2, 8, 8], [6, 4, 12, 20], [20, 2, 28, 6], [0, 0, 32, 24]],
            colors: [
                [10, 20, 30, 255],
                [40, 50, 60, 255],
                [70, 80, 90, 255],
                [5; 4],
            ],
        };
        scene.place([0., 0.]);
        for quad in 0..QUADS {
            scene.paint(quad, scene.colors[quad]);
        }
        scene
    }

    /// As `new`, with the other target in between. `verify` runs every command.
    fn composed(verify: bool) -> Self {
        let mut scene = Self::new();
        let Self {
            machine, device, ..
        } = &mut scene;
        let device = *device;
        let state = machine.ext.get_mut::<State>();
        state.execution.as_mut().unwrap().recording =
            crate::d3d11::recording::Recording::new(verify);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE[0],
            Height: SIZE[1],
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: Bind::SHADER | Bind::RENDER_TARGET,
            ..Default::default()
        };
        write_value(machine, DESCRIPTOR, desc);
        let image = create_object(machine, device, 5, &[DESCRIPTOR, 0]);
        // It samples the texture at the coordinate the vertices hold.
        let code = include_bytes!("../../../../../tests/fixtures/shader-core/ps_5_0.dxbc");
        machine.cpu.write(CODE_BYTES, code).unwrap();
        scene.composed = Some(Composed {
            target: create_object(machine, device, 9, &[image, 0]),
            view: create_object(machine, device, 7, &[image, 0]),
            pixel: create_object(machine, device, 15, &[CODE_BYTES, code.len() as u32, 0]),
        });
        scene
    }

    fn bind(&mut self, target: u32, depth: u32, pixel: u32, view: u32) {
        write_value(&mut self.machine, ARRAY, [target, view]);
        self.call(33, &[1, ARRAY, depth]);
        self.call(8, &[0, 1, ARRAY + 4]);
        self.call(9, &[pixel, 0, 0]);
    }

    /// Move every quad by `offset` pixels.
    fn place(&mut self, [x, y]: [f32; 2]) {
        let [width, height] = SIZE.map(|v| v as f32);
        let values = [
            2. / width,
            -2. / height,
            1.,
            1.,
            2. * x / width - 1.,
            1. - 2. * y / height,
            0.,
            0.,
        ];
        update_dynamic(&mut self.machine, self.context, self.constants, &values);
    }

    fn call(&mut self, slot: u32, arguments: &[u32]) {
        assert_eq!(
            method(&mut self.machine, self.context, slot, arguments),
            0,
            "context slot {slot}"
        );
    }

    fn paint(&mut self, quad: usize, color: [u8; 4]) {
        self.colors[quad] = color;
        write_value(&mut self.machine, ARRAY, color);
        self.call(48, &[self.textures[quad], 0, 0, ARRAY, 4, 4]);
    }

    /// Draw and present a frame, and check every pixel the guest reads back
    /// and every pixel the presenter holds. Returns the executed commands,
    /// the commands that ran for a part, and what the presenter was given.
    fn frame(&mut self) -> (usize, usize, Option<Region>) {
        let (read, shown, [executed, clipped]) = self.render();
        let pixels = self.pixels();
        assert!(read == pixels, "the guest read other pixels");
        (executed, clipped, shown.map(|frame| frame.damage))
    }

    fn render(&mut self) -> (Vec<u8>, Option<CapturedFrame>, [usize; 2]) {
        let counts = |scene: &Self| {
            let state = scene.machine.ext.get::<State>();
            let recording = &state.execution.as_ref().unwrap().recording;
            [recording.executed, recording.clipped, recording.presented]
        };
        let before = counts(self);
        let target = match &self.composed {
            Some(Composed { target, .. }) => {
                let target = *target;
                self.bind(target, self.depth, self.pixel, 0);
                target
            }
            None => self.target,
        };
        write_value(&mut self.machine, ARRAY, self.clear);
        self.call(50, &[target, ARRAY]);
        self.call(53, &[self.depth, 1, 1f32.to_bits(), 0]);
        let mapped = map(&mut self.machine, self.context, self.vertices, 4);
        for (n, quad) in self.quads.iter().enumerate() {
            let [left, top, right, bottom] = quad.map(|v| v as f32);
            let z = 0.1 + 0.2 * n as f32;
            let vertex = |x: f32, y: f32| [x, y, z, 1., 0., 0.];
            let (a, b) = (vertex(left, top), vertex(right, top));
            let (c, d) = (vertex(left, bottom), vertex(right, bottom));
            let at = mapped.pData + n as u32 * 24 * 6;
            write_value(&mut self.machine, at, [a, b, c, c, b, d]);
        }
        let corner = |u: f32, v: f32| [u * SIZE[0] as f32, v * SIZE[1] as f32, 0.5, 1., u, v];
        let (a, b) = (corner(0., 0.), corner(1., 0.));
        let (c, d) = (corner(0., 1.), corner(1., 1.));
        let at = mapped.pData + QUADS as u32 * 24 * 6;
        write_value(&mut self.machine, at, [a, b, c, c, b, d]);
        self.call(15, &[self.vertices, 0]);
        for n in 0..QUADS {
            write_value(&mut self.machine, ARRAY, self.views[n]);
            self.call(8, &[0, 1, ARRAY]);
            self.call(13, &[6, 6 * n as u32]);
        }
        if let Some(Composed { view, pixel, .. }) = &self.composed {
            let (view, pixel) = (*view, *pixel);
            write_value(&mut self.machine, ARRAY, [0.25f32; 4]);
            self.call(50, &[self.target, ARRAY]);
            self.bind(self.target, 0, pixel, view);
            self.call(13, &[6, 6 * QUADS as u32]);
        }
        self.call(47, &[self.staging, self.back]);
        let mapped = map(&mut self.machine, self.context, self.staging, 1);
        let mut read = Vec::new();
        for y in 0..SIZE[1] {
            let mut row = [0; 4 * SIZE[0] as usize];
            let at = mapped.pData + y * mapped.RowPitch;
            self.machine.cpu.read(at, &mut row).unwrap();
            read.extend_from_slice(&row);
        }
        self.call(15, &[self.staging, 0]);
        assert_eq!(method(&mut self.machine, self.chain, 8, &[0, 0]), 0);
        let after = counts(self);
        let shown = self.frames.recv_timeout(match after[2] - before[2] {
            0 => Duration::ZERO,
            _ => Duration::from_secs(20),
        });
        if let Ok(shown) = &shown {
            let bgra = read
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0], p[3]]);
            assert!(
                shown.pixels.bgra.iter().copied().eq(bgra),
                "other pixels were shown"
            );
        }
        let counts = [after[0] - before[0], after[1] - before[1]];
        (read, shown.ok(), counts)
    }

    fn pixels(&self) -> Vec<u8> {
        let clear = self.clear.map(|v| (v * 255.) as u8);
        (0..SIZE[1])
            .flat_map(|y| (0..SIZE[0]).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let covers = |&[l, t, r, b]: &[u32; 4]| (l..r).contains(&x) && (t..b).contains(&y);
                (self.quads.iter().position(covers)).map_or(clear, |n| self.colors[n])
            })
            .collect()
    }
}

fn touched(rects: &[[u32; 4]]) -> Region {
    let mut region = Region::empty((SIZE[0], SIZE[1]));
    for &[left, top, right, bottom] in rects {
        // A draw reaches one pixel past its vertices.
        let (x, y) = (left.saturating_sub(1), top.saturating_sub(1));
        region.add(Rect {
            x,
            y,
            w: (right + 1).min(SIZE[0]) - x,
            h: (bottom + 1).min(SIZE[1]) - y,
        });
    }
    region
}

// spec: GFX-REC-14 GFX-REC-15
#[test]
fn a_guest_frame_draws_only_what_changed_and_reads_it_back() {
    let mut scene = Scene::new();
    scene.quads[3] = [0, 16, 32, 24];
    scene.frame();
    for _ in 0..3 {
        assert_eq!(scene.frame(), (0, 0, None));
    }

    // A quad that moved changes the pixels it left and the ones it covers.
    let old = scene.quads[2];
    scene.quads[2] = [22, 2, 30, 6];
    let (executed, clipped, damage) = scene.frame();
    assert_eq!(
        damage.unwrap().rects(),
        touched(&[old, scene.quads[2]]).rects()
    );
    // Both clears and that quad, and nothing of the others.
    assert_eq!((executed, clipped), (3, 3));
    assert_eq!(scene.frame(), (0, 0, None));

    // A texture that changed changes the draw that samples it.
    scene.paint(0, [200, 100, 50, 255]);
    let (_, clipped, damage) = scene.frame();
    assert_eq!(damage.unwrap().rects(), touched(&[scene.quads[0]]).rects());
    assert_ne!(clipped, 0);
    assert_eq!(scene.frame(), (0, 0, None));

    // Constants move every quad, and a new clear color reaches every pixel.
    scene.place([0., 0.]);
    assert_eq!(scene.frame(), (0, 0, None));
    scene.clear = [1., 0., 0., 1.];
    let (_, _, damage) = scene.frame();
    assert!(damage.unwrap().is_whole());
    assert_eq!(scene.frame(), (0, 0, None));
}

// spec: GFX-REC-14 GFX-REC-15
#[test]
fn guest_frames_keep_their_pixels_through_any_sequence_of_changes() {
    let mut scene = Scene::new();
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut random = |limit: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 32) % u64::from(limit)) as u32
    };
    let mut clipped = 0;
    for _ in 0..200 {
        let quad = random(QUADS as u32) as usize;
        match random(8) {
            0..3 => {
                let (w, h) = (1 + random(9), 1 + random(9));
                let (x, y) = (random(SIZE[0] - w), random(SIZE[1] - h));
                scene.quads[quad] = [x, y, x + w, y + h];
            }
            3 => scene.paint(quad, [random(256) as u8, random(256) as u8, 7, 255]),
            4 => scene.clear = [random(2) as f32, random(2) as f32, 0., 1.],
            _ => (),
        }
        clipped += usize::from(scene.frame().1 != 0);
    }
    assert!(clipped > 20, "{clipped} limited frames");
}

// spec: GFX-REC-15
#[test]
fn a_change_in_a_sampled_target_changes_only_where_it_is_shown() {
    let run = |verify| {
        let mut scene = Scene::composed(verify);
        scene.quads = [[1, 1, 4, 4], [9, 9, 13, 14], [20, 2, 24, 6], [0, 0, 32, 24]];
        let mut frames = vec![scene.render(), scene.render()];
        scene.paint(2, [255; 4]);
        frames.extend([scene.render(), scene.render()]);
        let mut state = 0x6a09_e667_f3bc_c909u64;
        for _ in 0..150 {
            state = state
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            let part = |at: u32, limit: u32| ((state >> (at + 20)) as u32 & 255) % limit;
            let quad = part(0, QUADS as u32) as usize;
            let (w, h) = (1 + part(8, 8), 1 + part(12, 8));
            let (x, y) = (part(16, SIZE[0] - w), part(24, SIZE[1] - h));
            match part(32, 4) {
                0 => scene.quads[quad] = [x, y, x + w, y + h],
                1 => scene.paint(quad, [x as u8 * 8, y as u8 * 8, 9, 255]),
                _ => (),
            }
            frames.push(scene.render());
        }
        frames
    };
    let frames = run(false);
    for (n, (limited, full)) in frames.iter().zip(run(true)).enumerate() {
        assert!(limited.0 == full.0, "frame {n} has other pixels");
    }
    assert!(frames.iter().any(|frame| frame.0 != frames[0].0));
    for repeated in [1, 3] {
        assert!(frames[repeated].1.is_none() && frames[repeated].2 == [0, 0]);
    }
    // The shader samples one texel to the right and two up.
    let damage = &frames[2].1.as_ref().unwrap().damage;
    assert!(damage.covers_rect(Rect {
        x: 19,
        y: 4,
        w: 4,
        h: 4
    }));
    // A filter at the right edge can read the left one, and a region has cells
    // of 8 pixels.
    assert!(damage.area() <= 32 * 16, "{:?}", damage.rects());
    let limited = frames.iter().filter(|(_, shown, [_, clipped])| {
        *clipped != 0 && shown.as_ref().is_some_and(|frame| !frame.damage.is_whole())
    });
    assert!(limited.count() > 20);
}
