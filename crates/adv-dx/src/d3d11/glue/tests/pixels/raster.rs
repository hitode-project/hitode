use super::*;

mod sampling;

const FIXTURE: &str = include_str!("../pixels.tsv");
const CONVERSION: [f32; 10] = [
    0.5,
    0.49999,
    127.5 / 255.,
    127.49 / 255.,
    127.51 / 255.,
    0.5 / 255.,
    -0.25,
    2.,
    f32::NAN,
    1e-9,
];

// Concurrent raster tests on separate Android Vulkan devices in this
// process interfere with the hardware clipping counter. Only the test
// comparing counts across draws needs the device to itself.
static RASTER_PROBES: std::sync::RwLock<()> = std::sync::RwLock::new(());

struct Raster {
    machine: Machine<JitCpu>,
    device: u32,
    context: u32,
    constants: u32,
    _shared: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

impl Raster {
    fn new() -> Self {
        Self::open(cfg!(target_os = "android").then(|| {
            RASTER_PROBES
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }))
    }

    fn open(shared: Option<std::sync::RwLockReadGuard<'static, ()>>) -> Self {
        let mut machine = machine();
        let gpu = Gpu::request(SOFTWARE_ADAPTER).unwrap();
        let level = FeatureLevel::L11_0;
        machine.ext.get_mut::<State>().devices.reports[level.column()] =
            Some(Arc::new(crate::d3d11::caps::tests::fixture_report(level)));
        machine.ext.get_mut::<State>().execution = Some(gpu::Execution::new(gpu));
        machine.cpu.map(CODE_BYTES, 4096, Prot::RW).unwrap();
        let (device, context) = create(&mut machine, 1, 0, &[0xb000]);
        let constants = buffer(&mut machine, device, Bind::CONSTANT, 16);
        let mut raster = Self {
            machine,
            device,
            context,
            constants,
            _shared: shared,
        };
        raster.shader(
            12,
            11,
            include_bytes!("../../../../../tests/fixtures/d3d11/guest_fullscreen.dxbc"),
        );
        let state = raster.object(
            22,
            D3D11_RASTERIZER_DESC {
                FillMode: 3,
                CullMode: 1,
                DepthClipEnable: 1,
                ScissorEnable: 1,
                ..Default::default()
            },
        );
        write_value(&mut raster.machine, ARRAY, constants);
        raster.call(16, &[0, 1, ARRAY]);
        raster.call(24, &[4]);
        raster.call(43, &[state]);
        raster
    }

    fn call(&mut self, slot: u32, args: &[u32]) {
        assert_eq!(
            method(&mut self.machine, self.context, slot, args),
            0,
            "context slot {slot}"
        );
    }

    fn object<T: Pod>(&mut self, slot: u32, desc: T) -> u32 {
        write_value(&mut self.machine, DESCRIPTOR, desc);
        create_object(&mut self.machine, self.device, slot, &[DESCRIPTOR])
    }

    fn shader(&mut self, create: u32, bind: u32, bytes: &[u8]) {
        self.machine.cpu.write(CODE_BYTES, bytes).unwrap();
        let shader = create_object(
            &mut self.machine,
            self.device,
            create,
            &[CODE_BYTES, bytes.len() as u32, 0],
        );
        self.call(bind, &[shader, 0, 0]);
        method(&mut self.machine, shader, 2, &[]);
    }

    fn texture(&mut self, width: u32, height: u32, format: i32, bind: u32, initial: u32) -> u32 {
        self.image(
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: if bind == 0 { 3 } else { 0 },
                BindFlags: bind,
                CPUAccessFlags: if bind == 0 { 0x20000 } else { 0 },
                ..Default::default()
            },
            initial,
        )
    }

    fn image(&mut self, desc: D3D11_TEXTURE2D_DESC, initial: u32) -> u32 {
        write_value(&mut self.machine, DESCRIPTOR, desc);
        create_object(&mut self.machine, self.device, 5, &[DESCRIPTOR, initial])
    }

    fn target(&mut self, width: u32, format: i32) -> (u32, u32, u32) {
        let target = self.texture(width, 1, format, Bind::RENDER_TARGET, 0);
        let view = create_object(&mut self.machine, self.device, 9, &[target, 0]);
        let staging = self.texture(width, 1, format, 0, 0);
        self.targets(width, &[view]);
        (target, view, staging)
    }

    fn targets(&mut self, width: u32, views: &[u32]) {
        self.machine
            .cpu
            .write(ARRAY, bytemuck::cast_slice(views))
            .unwrap();
        self.call(33, &[views.len() as u32, ARRAY, 0]);
        write_value(
            &mut self.machine,
            DESCRIPTOR,
            D3D11_VIEWPORT {
                Width: width as f32,
                Height: 1.,
                MaxDepth: 1.,
                ..Default::default()
            },
        );
        self.call(44, &[1, DESCRIPTOR]);
    }

    fn query(&mut self, kind: i32, predicate: bool) -> u32 {
        self.object(
            if predicate { 25 } else { 24 },
            adv_abi::types::D3D11_QUERY_DESC {
                Query: kind,
                MiscFlags: 0,
            },
        )
    }

    fn query_data<T: Pod>(&mut self, query: u32) -> T {
        self.call(111, &[]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let status = method(
                &mut self.machine,
                self.context,
                29,
                &[query, DESCRIPTOR, size_of::<T>() as u32, 0],
            );
            if status == 0 {
                return GuestPtr::new(DESCRIPTOR).read(&self.machine.cpu).unwrap();
            }
            assert_eq!(status, 1);
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    fn clear(&mut self, view: u32, color: [f32; 4]) {
        write_value(&mut self.machine, DESCRIPTOR, color);
        self.call(50, &[view, DESCRIPTOR]);
    }

    fn draw(&mut self, pixels: std::ops::Range<i32>, color: [f32; 4]) {
        update_dynamic(&mut self.machine, self.context, self.constants, &color);
        write_value(
            &mut self.machine,
            DESCRIPTOR,
            [pixels.start, 0, pixels.end, 1],
        );
        self.call(45, &[1, DESCRIPTOR]);
        self.call(13, &[3, 0]);
    }

    fn read(&mut self, resource: u32, staging: u32, count: usize, unit: usize) -> Vec<u32> {
        self.call(47, &[staging, resource]);
        let mapped = map(&mut self.machine, self.context, staging, 1);
        let mut bytes = vec![0; count * unit];
        self.machine.cpu.read(mapped.pData, &mut bytes).unwrap();
        self.call(15, &[staging, 0]);
        bytes
            .chunks_exact(unit)
            .map(|texel| {
                let mut word = [0; 4];
                word[..unit].copy_from_slice(texel);
                u32::from_le_bytes(word)
            })
            .collect()
    }
}

fn row(driver: &str, name: &str, format: i32) -> Vec<u32> {
    let label = format!("{driver}:{name}");
    let line = FIXTURE
        .lines()
        .find_map(|line| {
            let (key, data) = line.split_once('\t')?;
            (key == label).then_some(data)
        })
        .unwrap();
    line.split('\t')
        .skip(1)
        .map(|field| {
            let raw = u32::from_str_radix(field, 16).unwrap();
            if matches!(format, 28 | 29) {
                raw.swap_bytes()
            } else {
                raw
            }
        })
        .collect()
}

fn match_row(name: &str, format: i32, actual: &[u32]) {
    let hw = row("hw", name, format);
    let warp = row("warp", name, format);
    assert_eq!(actual.len(), hw.len(), "{name}");
    for (index, (&actual, (&hw, &warp))) in actual.iter().zip(hw.iter().zip(&warp)).enumerate() {
        let good = if name.starts_with("filter") {
            actual
                .to_le_bytes()
                .into_iter()
                .zip(warp.to_le_bytes())
                .all(|(a, b)| a.abs_diff(b) <= 1)
        } else if name.starts_with("blend") && format == 85 && index < 5 {
            [(0, 31), (5, 63), (11, 31)]
                .into_iter()
                .all(|(shift, mask)| {
                    ((actual >> shift) & mask).abs_diff((warp >> shift) & mask) <= 1
                })
        } else if name.starts_with("convert") && index == 8 {
            match format {
                26 => {
                    [0x7c0, 0x7c0 << 11, 0x3e0 << 22]
                        .into_iter()
                        .all(|exponent| actual & exponent == exponent)
                        && [0x3f, 0x3f << 11, 0x1f << 22]
                            .into_iter()
                            .all(|mantissa| actual & mantissa != 0)
                }
                54 => (actual & 0x7c00) == 0x7c00 && (actual & 0x3ff) != 0,
                _ => actual == hw,
            }
        } else if (name.starts_with("convert") || name.starts_with("clear"))
            && matches!(format, 24 | 28 | 29 | 56 | 63 | 85)
        {
            let value = if name.starts_with("clear") {
                CONVERSION[2]
            } else {
                CONVERSION[index]
            };
            normalized_conversion(format, value, actual)
        } else if matches!(format, 28 | 29) {
            actual
                .to_le_bytes()
                .into_iter()
                .zip(hw.to_le_bytes().into_iter().zip(warp.to_le_bytes()))
                .all(|(a, (h, w))| a == h || a == w)
        } else {
            actual == hw || actual == warp
        };
        assert!(
            good,
            "{name}[{index}] = {actual:08x}, hardware {hw:08x}, WARP {warp:08x}"
        );
    }
}

fn normalized_conversion(format: i32, value: f32, mut actual: u32) -> bool {
    let widths: &[u32] = match format {
        24 => &[10, 10, 10, 2],
        28 | 29 => &[8; 4],
        56 => &[16],
        63 => &[8],
        85 => &[5, 6, 5],
        _ => unreachable!(),
    };
    widths.iter().enumerate().all(|(channel, &width)| {
        let mask = (1u32 << width) - 1;
        let code = actual & mask;
        actual >>= width;
        let signed = format == 63;
        let value = f64::from(value).clamp(if signed { -1. } else { 0. }, 1.);
        let value = if format == 29 && channel < 3 {
            if value <= 0.0031308 {
                12.92 * value
            } else {
                1.055 * value.powf(1. / 2.4) - 0.055
            }
        } else {
            value
        };
        let (actual, maximum) = if signed {
            (f64::from(code as i8), f64::from(mask >> 1))
        } else {
            (f64::from(code), f64::from(mask))
        };
        (actual - maximum * value).abs() <= 0.6
    })
}

#[test]
fn filter_ramp_and_format_conversions_use_guest_draw_and_clear() {
    let mut r = Raster::new();
    let (target, _, staging) = r.target(64, 28);
    write_value(&mut r.machine, ARRAY, [0xff000000u32, u32::MAX]);
    write_value(
        &mut r.machine,
        INIT,
        D3D11_SUBRESOURCE_DATA {
            pSysMem: ARRAY,
            SysMemPitch: 8,
            SysMemSlicePitch: 8,
        },
    );
    let texture = r.texture(2, 1, 28, Bind::SHADER, INIT);
    let srv = create_object(&mut r.machine, r.device, 7, &[texture, 0]);
    let sampler = r.object(
        23,
        D3D11_SAMPLER_DESC {
            Filter: 0x15,
            AddressU: 3,
            AddressV: 3,
            AddressW: 3,
            ComparisonFunc: 1,
            MaxLOD: f32::MAX,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY, [srv, sampler]);
    r.call(8, &[0, 1, ARRAY]);
    r.call(10, &[0, 1, ARRAY + 4]);
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_ramp.dxbc"),
    );
    r.draw(0..64, [0.; 4]);
    match_row("filter-ramp-64-steps", 28, &r.read(target, staging, 64, 4));

    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    for (name, format, unit) in [
        ("rgba8", 28, 4),
        ("rgba8-srgb", 29, 4),
        ("r16unorm", 56, 2),
        ("r8snorm", 63, 1),
        ("b5g6r5", 85, 2),
        ("rgb10a2", 24, 4),
        ("r11g11b10f", 26, 4),
        ("r16f", 54, 2),
    ] {
        if !gpu::caps(&r.machine.ext)
            .unwrap()
            .format(crate::d3d11::resource::native_format(format as u32).unwrap())
            .contains(adv_gpu::FormatCaps::COLOR)
        {
            continue;
        }
        let (target, view, staging) = r.target(10, format);
        r.clear(view, [0.; 4]);
        for (pixel, value) in CONVERSION.into_iter().enumerate() {
            let pixel = pixel as i32;
            r.draw(pixel..pixel + 1, [value; 4]);
        }
        match_row(
            &format!("convert-{name}"),
            format,
            &r.read(target, staging, 10, unit),
        );
        r.clear(view, [127.5 / 255.; 4]);
        match_row(
            &format!("clear-127.5-{name}"),
            format,
            &r.read(target, staging, 1, unit),
        );
    }
}

#[test]
fn sparse_render_targets_keep_guest_slots() {
    let mut r = Raster::new();
    let (first, first_view, first_staging) = r.target(1, 28);
    let (third, third_view, third_staging) = r.target(1, 28);
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_sparse.dxbc"),
    );
    r.targets(1, &[first_view, 0, third_view]);
    r.draw(0..1, [0.; 4]);
    assert_eq!(r.read(first, first_staging, 1, 4), [0xff0000ff]);
    assert_eq!(r.read(third, third_staging, 1, 4), [0xff00ff00]);
}

#[test]
fn windows_alpha_and_destination_blending_use_guest_state() {
    let mut r = Raster::new();
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let mut blend = D3D11_BLEND_DESC::default();
    blend.RenderTarget[0] = adv_abi::types::D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: 1,
        SrcBlend: 5,
        DestBlend: 6,
        BlendOp: 1,
        SrcBlendAlpha: 2,
        DestBlendAlpha: 1,
        BlendOpAlpha: 1,
        RenderTargetWriteMask: 15,
        ..Default::default()
    };
    let over = r.object(20, blend);
    blend.RenderTarget[0].SrcBlend = 9;
    blend.RenderTarget[0].DestBlend = 1;
    let multiply = r.object(20, blend);
    for (name, format, unit) in [("rgba8", 28, 4), ("rgba8-srgb", 29, 4), ("b5g6r5", 85, 2)] {
        let caps = gpu::caps(&r.machine.ext).unwrap();
        if !caps
            .format(crate::d3d11::resource::native_format(format as u32).unwrap())
            .contains(adv_gpu::FormatCaps::BLEND)
        {
            continue;
        }
        let (target, view, staging) = r.target(6, format);
        r.clear(view, [64. / 255., 64. / 255., 64. / 255., 1.]);
        r.call(35, &[over, 0, u32::MAX]);
        for (i, alpha) in [128. / 255., 127. / 255., 1. / 255., 0.5]
            .into_iter()
            .enumerate()
        {
            let i = i as i32;
            r.draw(i..i + 1, [1., 1., 1., alpha]);
        }
        r.call(35, &[multiply, 0, u32::MAX]);
        r.draw(4..5, [128. / 255., 128. / 255., 128. / 255., 1.]);
        match_row(
            &format!("blend-{name}-a128-a127-a1-a0.5-over-64-then-destcolor-128"),
            format,
            &r.read(target, staging, 6, unit),
        );
    }
}

// spec: GFX-STAGE-6
#[test]
fn om_sample_mask_controls_guest_color_and_coverage() {
    const COLOR: &[u8] = include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc");
    const READ: &[u8] = include_bytes!("../../../../../tests/fixtures/d3d11/guest_read_mask.dxbc");
    const WRITE: &[u8] =
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_write_mask.dxbc");
    const READ_WRITE: &[u8] =
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_read_write_mask.dxbc");

    let mut r = Raster::new();
    let mut blend = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: 1,
        ..Default::default()
    };
    blend.RenderTarget[0].RenderTargetWriteMask = 15;
    let alpha_to_coverage = r.object(20, blend);
    let resolved = r.texture(1, 1, 28, Bind::RENDER_TARGET, 0);
    let staging = r.texture(1, 1, 28, 0, 0);
    for samples in [1, 4] {
        let all = (1u32 << samples) - 1;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: samples,
                Quality: 0,
            },
            BindFlags: Bind::RENDER_TARGET,
            ..Default::default()
        };
        let image = r.image(desc, 0);
        let view = create_object(&mut r.machine, r.device, 9, &[image, 0]);
        r.targets(1, &[view]);
        let read = |r: &mut Raster| {
            let resource = if samples > 1 {
                r.call(57, &[resolved, 0, image, 0, 28]);
                resolved
            } else {
                image
            };
            r.read(resource, staging, 1, 4)[0].to_le_bytes()
        };
        let check =
            |r: &mut Raster, state, mask, color, expected_red: u8, alternate_red, written: u32| {
                r.call(35, &[state, 0, mask]);
                r.clear(view, [0.; 4]);
                r.draw(0..1, color);
                let [red, green, _, _] = read(r);
                assert!(
                    red == expected_red || Some(red) == alternate_red,
                    "{samples}x mask {mask:#x}: coverage value {red}, expected {expected_red}"
                );
                let expected_green = (255 * written.count_ones() + samples / 2) / samples;
                assert!(
                    u32::from(green).abs_diff(expected_green) <= 1,
                    "{samples}x mask {mask:#x}: green {green}, expected {expected_green}"
                );
            };
        r.shader(15, 9, COLOR);
        for mask in [u32::MAX, all, 0, 1, 2, 4, 8] {
            check(&mut r, 0, mask, [0., 1., 0., 1.], 0, None, all & mask);
        }
        let stats = |r: &Raster| {
            r.machine
                .ext
                .get::<State>()
                .execution
                .as_ref()
                .unwrap()
                .gpu_stats()
        };
        let pipeline_hits = stats(&r).pipeline_cache_hits;
        check(&mut r, 0, all, [0., 1., 0., 1.], 0, None, all);
        check(&mut r, 0, u32::MAX, [0., 1., 0., 1.], 0, None, all);
        assert_eq!(stats(&r).pipeline_cache_hits - pipeline_hits, 2);
        for (mask, alpha) in [(0, 1.), (1, 0.), (1, 1.), (2, 1.)] {
            check(
                &mut r,
                alpha_to_coverage,
                mask,
                [0., 1., 0., alpha],
                0,
                None,
                if alpha == 0. { 0 } else { all & mask },
            );
        }
        r.shader(15, 9, WRITE);
        for (mask, output) in [(u32::MAX, 1u32), (1, 0), (1, 1), (2, 1), (3, 2)] {
            // Guest coverage disables alpha-to-coverage, even at alpha zero.
            check(
                &mut r,
                alpha_to_coverage,
                mask,
                [0., 1., f32::from_bits(output), 0.],
                0,
                None,
                all & mask & output,
            );
        }
        r.shader(15, 9, READ);
        for mask in [u32::MAX, 0, 1, 2, 4, 5] {
            let covered = all & mask;
            let red = covered * 4 * covered.count_ones() / samples;
            // A clipped primitive can rasterize whole or in groups 0x3 and 0xc.
            let alternate = match (samples, mask) {
                (4, u32::MAX) => Some(30),
                (4, 5) => Some(5),
                _ => None,
            };
            check(
                &mut r,
                0,
                mask,
                [0., 0., 0., 1.],
                red as u8,
                alternate,
                covered,
            );
        }
        if samples == 4 {
            // Metal partitions the input into masks 0x5 and 0xa when the PS
            // writes sample_mask. With OM mask 3 the surviving samples see 1 and 2.
            let metal = cfg!(target_vendor = "apple");
            let inexact = stats(&r).inexact_sample_mask_pipelines;
            check(&mut r, 0, 3, [0., 0., 0., 1.], 6, Some(3), 3);
            check(&mut r, 0, 3, [0., 0., 0., 1.], 6, Some(3), 3);
            assert_eq!(
                stats(&r).inexact_sample_mask_pipelines - inexact,
                u64::from(metal)
            );
            r.shader(15, 9, READ_WRITE);
            check(&mut r, 0, 3, [0., 0., f32::from_bits(1), 1.], 3, Some(1), 1);
        }

        let depth = r.image(
            D3D11_TEXTURE2D_DESC {
                Format: 40,
                BindFlags: Bind::DEPTH_STENCIL,
                ..desc
            },
            0,
        );
        let depth_view = create_object(&mut r.machine, r.device, 10, &[depth, 0]);
        write_value(&mut r.machine, ARRAY, view);
        r.call(33, &[1, ARRAY, depth_view]);
        for early in [false, true] {
            for mask in [0, 1, 2, u32::MAX] {
                r.call(53, &[depth_view, 1, 1f32.to_bits(), 0]);
                r.call(35, &[0, 0, mask]);
                if early {
                    r.shader(
                        15,
                        9,
                        include_bytes!(
                            "../../../../../tests/fixtures/d3d11/guest_early_color.dxbc"
                        ),
                    );
                } else {
                    r.call(9, &[0, 0, 0]);
                }
                r.draw(0..1, [0.; 4]);
                r.clear(view, [0.; 4]);
                r.call(35, &[0, 0, u32::MAX]);
                r.shader(15, 9, COLOR);
                r.draw(0..1, [0., 1., 0., 1.]);
                let [_, green, _, _] = read(&mut r);
                let surviving = (all & !mask).count_ones();
                let expected = (255 * surviving + samples / 2) / samples;
                assert!(
                    u32::from(green).abs_diff(expected) <= 1,
                    "{samples}x depth mask {mask:#x}, early {early}: green {green}, expected {expected}"
                );
            }
        }
    }
}

#[test]
fn windows_multisample_coverage_uses_guest_resolve() {
    let mut r = Raster::new();
    let vs = include_bytes!("../../../../../tests/fixtures/shader-core/vs_5_0.dxbc");
    r.shader(12, 11, vs);
    r.machine.cpu.write(ARRAY, b"POSITION\0TEXCOORD\0").unwrap();
    let elements = [
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY,
            Format: 2,
            ..Default::default()
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY + 9,
            Format: 16,
            AlignedByteOffset: 16,
            ..Default::default()
        },
    ];
    r.machine
        .cpu
        .write(DESCRIPTOR, bytemuck::cast_slice(&elements))
        .unwrap();
    let layout = create_object(
        &mut r.machine,
        r.device,
        11,
        &[DESCRIPTOR, 2, CODE_BYTES, vs.len() as u32],
    );
    r.call(17, &[layout]);
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let vb = buffer(&mut r.machine, r.device, Bind::VERTEX, 34 * 6 * 24);
    let vs_constants = buffer(&mut r.machine, r.device, Bind::CONSTANT, 32);
    let mut vertices = Vec::new();
    for k in 0..17 {
        let k = k as f32;
        for [l, t, right, b] in [
            [k + k / 16., 0., k + 1., 1.],
            [0., 2. + k + k / 16., 1., 3. + k],
        ] {
            let p = |x, y| [x, y, 0.5, 1., 0., 0.];
            vertices.extend([
                p(l, t),
                p(right, t),
                p(l, b),
                p(l, b),
                p(right, t),
                p(right, b),
            ]);
        }
    }
    update_dynamic(&mut r.machine, r.context, vb, &vertices);
    update_dynamic(
        &mut r.machine,
        r.context,
        vs_constants,
        &[2.0f32 / 17., -2.0 / 19., 1., 1., -1., 1., 0., 0.],
    );
    update_dynamic(&mut r.machine, r.context, r.constants, &[1.0f32; 4]);
    write_value(&mut r.machine, ARRAY + 16, [vb, 24, 0, vs_constants]);
    r.call(18, &[0, 1, ARRAY + 16, ARRAY + 20, ARRAY + 24]);
    r.call(7, &[0, 1, ARRAY + 28]);
    let resolved = r.texture(17, 19, 28, Bind::RENDER_TARGET, 0);
    let staging = r.texture(17, 19, 28, 0, 0);
    for samples in [4, 8] {
        let caps = gpu::caps(&r.machine.ext).unwrap();
        if caps.format_sample_counts(adv_gpu::Format::Rgba8Unorm) & samples == 0
            || samples == 8
                && !caps
                    .features
                    .contains(adv_gpu::Features::STANDARD_SAMPLE_LOCATIONS)
        {
            continue;
        }
        let image = r.image(
            D3D11_TEXTURE2D_DESC {
                Width: 17,
                Height: 19,
                MipLevels: 1,
                ArraySize: 1,
                Format: 28,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: samples,
                    Quality: 0,
                },
                BindFlags: Bind::RENDER_TARGET,
                ..Default::default()
            },
            0,
        );
        let view = create_object(&mut r.machine, r.device, 9, &[image, 0]);
        r.targets(17, &[view]);
        write_value(
            &mut r.machine,
            DESCRIPTOR,
            D3D11_VIEWPORT {
                Width: 17.,
                Height: 19.,
                MaxDepth: 1.,
                ..Default::default()
            },
        );
        r.call(44, &[1, DESCRIPTOR]);
        write_value(&mut r.machine, DESCRIPTOR, [0i32, 0, 17, 19]);
        r.call(45, &[1, DESCRIPTOR]);
        r.clear(view, [0.; 4]);
        r.call(13, &[vertices.len() as u32, 0]);
        r.call(57, &[resolved, 0, image, 0, 28]);
        r.call(47, &[staging, resolved]);
        let map = map(&mut r.machine, r.context, staging, 1);
        let mut x = Vec::new();
        let mut y = Vec::new();
        for k in 0..17 {
            x.push(r.machine.cpu.read_u32(map.pData + k * 4).unwrap());
            y.push(u32::from(
                r.machine
                    .cpu
                    .read_u8(map.pData + (k + 2) * map.RowPitch)
                    .unwrap(),
            ));
        }
        r.call(15, &[staging, 0]);
        match_row(&format!("msaa{samples}-xsweep-row0"), 28, &x);
        match_row(&format!("msaa{samples}-ysweep-col0"), 0, &y);
    }
}

// spec: GFX-STAGE-4 GFX-SHADER-7
#[test]
fn multisample_pixel_uav_invocations_and_pipeline_count() {
    use crate::shader::dxbc::{
        fields::{
            D3D10_SB_INTERPOLATION_LINEAR, D3D10_SB_INTERPOLATION_LINEAR_CENTROID,
            D3D10_SB_INTERPOLATION_LINEAR_SAMPLE,
        },
        pixel_atomic_fixture,
    };

    const COLOR: &[u8] = include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc");

    let _exclusive = cfg!(target_os = "android").then(|| RASTER_PROBES.write());
    let mut r = Raster::open(None);
    let vs = include_bytes!("../../../../../tests/fixtures/shader-core/vs_5_0.dxbc");
    r.shader(12, 11, vs);
    r.machine.cpu.write(ARRAY, b"POSITION\0TEXCOORD\0").unwrap();
    let elements = [
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY,
            Format: 2,
            ..Default::default()
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY + 9,
            Format: 16,
            AlignedByteOffset: 16,
            ..Default::default()
        },
    ];
    write_value(&mut r.machine, DESCRIPTOR, elements);
    let layout = create_object(
        &mut r.machine,
        r.device,
        11,
        &[DESCRIPTOR, 2, CODE_BYTES, vs.len() as u32],
    );
    r.call(17, &[layout]);
    let vb = buffer(&mut r.machine, r.device, Bind::VERTEX, 3 * 24);
    let vs_constants = buffer(&mut r.machine, r.device, Bind::CONSTANT, 32);
    write_value(&mut r.machine, ARRAY + 16, [vb, 24, 0, vs_constants]);
    r.call(18, &[0, 1, ARRAY + 16, ARRAY + 20, ARRAY + 24]);
    r.call(7, &[0, 1, ARRAY + 28]);

    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 4,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let resolved = r.texture(1, 1, 28, Bind::RENDER_TARGET, 0);
    let colors = r.texture(1, 1, 28, 0, 0);
    let stats = |r: &Raster| {
        r.machine
            .ext
            .get::<State>()
            .execution
            .as_ref()
            .unwrap()
            .gpu_stats()
    };
    write_value(&mut r.machine, ARRAY + 64, 0u32);
    write_value(
        &mut r.machine,
        ARRAY + 80,
        adv_abi::types::D3D11_SUBRESOURCE_DATA {
            pSysMem: ARRAY + 64,
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        },
    );
    let query = r.query(4, false);
    let metal = cfg!(target_vendor = "apple");
    for samples in [1, 4] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: samples,
                Quality: 0,
            },
            BindFlags: Bind::RENDER_TARGET,
            ..Default::default()
        };
        let image = r.image(desc, 0);
        let view = create_object(&mut r.machine, r.device, 9, &[image, 0]);
        let depth = r.image(
            D3D11_TEXTURE2D_DESC {
                Format: 40,
                BindFlags: Bind::DEPTH_STENCIL,
                ..desc
            },
            0,
        );
        let dsv = create_object(&mut r.machine, r.device, 10, &[depth, 0]);
        let read_color = |r: &mut Raster| {
            let resource = if samples > 1 {
                r.call(57, &[resolved, 0, image, 0, 28]);
                resolved
            } else {
                image
            };
            r.read(resource, colors, 1, 4)[0].to_le_bytes()
        };
        for (viewport, left) in [(4.0f32, 0.0f32), (1., 0.), (4., 0.5)] {
            if samples == 1 && left != 0. {
                continue;
            }
            // The 1x1 viewport clips the triangle into two pieces. Moving
            // the left edge to the pixel center covers only two samples.
            let clipped = viewport == 1.;
            let partial = left != 0.;
            let pieces = if samples > 1 && clipped { 2 } else { 1 };
            let covered = if partial { 2 } else { samples };
            let scale = 2. / viewport;
            update_dynamic(
                &mut r.machine,
                r.context,
                vb,
                &[
                    [left, 0., 0.5, 1., left, 0.],
                    [left + 2., 0., 0.5, 1., left + 2., 0.],
                    [left, 2., 0.5, 1., left, 2.],
                ],
            );
            update_dynamic(
                &mut r.machine,
                r.context,
                vs_constants,
                &[scale, -scale, 1., 1., -1., 1., 0., 0.],
            );
            r.targets(1, &[view]);
            write_value(
                &mut r.machine,
                DESCRIPTOR,
                D3D11_VIEWPORT {
                    Width: viewport,
                    Height: viewport,
                    MaxDepth: 1.,
                    ..Default::default()
                },
            );
            r.call(44, &[1, DESCRIPTOR]);
            let before = stats(&r).per_sample_uav_pipelines;
            r.shader(15, 9, COLOR);
            r.clear(view, [0.; 4]);
            r.call(27, &[query]);
            r.draw(0..1, [1.; 4]);
            r.call(28, &[query]);
            let color_only: [u64; 11] = r.query_data(query);
            if metal {
                assert_eq!(color_only, [3, 1, 3, 0, 0, 1, 1, pieces.into(), 0, 0, 0]);
            }
            assert_eq!(read_color(&mut r), [if partial { 128 } else { 255 }; 4]);
            assert_eq!(stats(&r).per_sample_uav_pipelines, before);
            let mixed_depth = metal && samples == 4 && !clipped && !partial;
            let seed_depth = |r: &mut Raster| {
                r.call(53, &[dsv, 1, 1.0f32.to_bits(), 0]);
                r.call(9, &[0, 0, 0]);
                r.call(35, &[0, 0, 1]);
                r.draw(0..1, [0.; 4]);
                r.call(35, &[0, 0, u32::MAX]);
                r.clear(view, [0.; 4]);
            };
            if mixed_depth {
                write_value(&mut r.machine, ARRAY, view);
                r.call(33, &[1, ARRAY, dsv]);
                seed_depth(&mut r);
                r.shader(15, 9, COLOR);
                r.call(27, &[query]);
                r.draw(0..1, [1.; 4]);
                r.call(28, &[query]);
                assert_eq!(r.query_data::<[u64; 11]>(query), color_only);
                assert_eq!(read_color(&mut r), [191; 4]);
            }
            for (interpolation, dependent, early) in [
                (None, true, false),
                (None, false, false),
                (Some(D3D10_SB_INTERPOLATION_LINEAR), false, false),
                (Some(D3D10_SB_INTERPOLATION_LINEAR_CENTROID), false, false),
                (Some(D3D10_SB_INTERPOLATION_LINEAR_SAMPLE), false, false),
                (None, false, true),
            ] {
                let sample_frequency = interpolation == Some(D3D10_SB_INTERPOLATION_LINEAR_SAMPLE);
                let shader = pixel_atomic_fixture(interpolation, dependent, early);
                for depth in [0, dsv] {
                    if early && (!mixed_depth || depth == 0) {
                        continue;
                    }
                    write_value(
                        &mut r.machine,
                        DESCRIPTOR,
                        D3D11_BUFFER_DESC {
                            ByteWidth: 4,
                            BindFlags: Bind::UNORDERED,
                            MiscFlags: Misc::STRUCTURED,
                            StructureByteStride: 4,
                            ..Default::default()
                        },
                    );
                    let counter =
                        create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, ARRAY + 80]);
                    let uav = create_object(&mut r.machine, r.device, 8, &[counter, 0]);
                    write_value(&mut r.machine, ARRAY, [view, uav]);
                    let bind = [1, ARRAY, depth, 1, 1, ARRAY + 4, 0];
                    let unbind = [0, 0, 0, 1, 1, ARRAY + 64, 0];
                    r.call(34, &bind);
                    r.clear(view, [0.; 4]);
                    if early {
                        seed_depth(&mut r);
                    } else if depth != 0 {
                        r.call(53, &[depth, 1, 1.0f32.to_bits(), 0]);
                    }
                    r.shader(15, 9, &shader);
                    let before = stats(&r).per_sample_uav_pipelines;
                    r.call(27, &[query]);
                    r.draw(0..1, [0.; 4]);
                    r.call(28, &[query]);
                    r.call(34, &unbind);
                    let query_stats: [u64; 11] = r.query_data(query);
                    let count = r.read(counter, staging, 1, 4)[0];
                    let color = read_color(&mut r);
                    let row = format!(
                        "{samples}x clipped={clipped} partial={partial} {interpolation:?} dependent={dependent} early={early} depth={}",
                        depth != 0
                    );
                    // Guest-forced early depth can kill the elected sample alone.
                    let expected = if early {
                        0
                    } else if sample_frequency || metal && dependent {
                        covered
                    } else {
                        pieces
                    };
                    // A driver that reports a full helper quad for this single
                    // pixel can rasterize clipped pieces in one invocation.
                    let whole = !metal && pieces > 1 && color_only[7] == 4;
                    assert!(
                        count == expected || whole && !sample_frequency && !early && count == 1,
                        "{row}: {count}, expected {expected}"
                    );
                    let mut expected_stats = color_only;
                    if early {
                        expected_stats[7] = 0;
                    } else if sample_frequency {
                        expected_stats[7] = covered.into();
                    }
                    if !metal && color_only[7] == 4 {
                        // Vulkan can count clipped pieces in sample groups.
                        // Sample shading can run a helper quad per covered sample.
                        assert_eq!(&query_stats[..6], &expected_stats[..6], "{row}");
                        assert_eq!(&query_stats[8..], &expected_stats[8..], "{row}");
                        let clip_counts = color_only[6]..=color_only[6] * u64::from(samples);
                        assert!(
                            clip_counts.contains(&query_stats[6]),
                            "{row}: {query_stats:?} vs {expected_stats:?}"
                        );
                        assert!(
                            query_stats[7] == expected_stats[7]
                                || sample_frequency && query_stats[7] == 4 * expected_stats[7],
                            "{row}: {query_stats:?} vs {expected_stats:?}"
                        );
                    } else {
                        assert_eq!(query_stats, expected_stats, "{row}");
                    }

                    let centroid = interpolation == Some(D3D10_SB_INTERPOLATION_LINEAR_CENTROID);
                    let expected_color = if early {
                        [96, 96, 0, 191]
                    } else if partial {
                        let (red, green) = if dependent {
                            (if metal { 48 } else { 32 }, 64)
                        } else if centroid {
                            (112, 48)
                        } else if sample_frequency {
                            (96, 80)
                        } else {
                            (64, 64)
                        };
                        [red, green, 0, 128]
                    } else if dependent {
                        let red = match count {
                            4 => 160,
                            2 => 96,
                            _ => 64,
                        };
                        [red, 128, 0, 255]
                    } else if centroid && samples == 4 && clipped && count != 1 {
                        if metal {
                            [160, 64, 0, 255]
                        } else {
                            [64, 96, 0, 255]
                        }
                    } else {
                        [128, 128, 0, 255]
                    };
                    assert_eq!(color, expected_color, "{row}");

                    let new_pipeline = metal && samples > 1 && dependent && !clipped && !partial;
                    let pipelines = before + u64::from(new_pipeline);
                    assert_eq!(stats(&r).per_sample_uav_pipelines, pipelines, "{row}");
                    if interpolation.is_none() && depth == 0 && !clipped && !partial {
                        // Reuse the counting pipeline, then exercise the same guest PS
                        // without a statistics query.
                        r.call(34, &bind);
                        r.call(27, &[query]);
                        r.draw(0..1, [0.; 4]);
                        r.call(28, &[query]);
                        r.query_data::<[u64; 11]>(query);
                        assert_eq!(stats(&r).per_sample_uav_pipelines, pipelines);
                        r.draw(0..1, [0.; 4]);
                        r.call(34, &unbind);
                        assert_eq!(r.read(counter, staging, 1, 4)[0], count * 3);
                        assert_eq!(
                            stats(&r).per_sample_uav_pipelines,
                            pipelines + u64::from(new_pipeline)
                        );
                    }
                }
            }
        }
    }
    assert_eq!(stats(&r).inexact_sample_mask_pipelines, 0);
}

#[test]
fn typed_uav_clear_preserves_subword_buffer_edges_and_image_bits() {
    let mut r = Raster::new();
    let data = [0x88776655u32, 0x44332211];
    write_value(&mut r.machine, ARRAY, data);
    write_value(
        &mut r.machine,
        INIT,
        D3D11_SUBRESOURCE_DATA {
            pSysMem: ARRAY,
            ..Default::default()
        },
    );
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 8,
            BindFlags: Bind::UNORDERED,
            ..Default::default()
        },
    );
    let buffer = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, INIT]);
    let desc = adv_abi::types::D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: 50,
        ViewDimension: 1,
        Anonymous: bytemuck::cast([1u32, 2, 0]),
    };
    write_value(&mut r.machine, DESCRIPTOR, desc);
    let view = create_object(&mut r.machine, r.device, 8, &[buffer, DESCRIPTOR]);
    write_value(&mut r.machine, DESCRIPTOR, [0x12au32, 0x134, 0, 0]);
    r.call(51, &[view, DESCRIPTOR]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 8,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    assert_eq!(r.read(buffer, staging, 2, 4), [0x342a6655, 0x4433342a]);

    let image = r.texture(3, 1, 41, Bind::UNORDERED, 0);
    let view = create_object(&mut r.machine, r.device, 8, &[image, 0]);
    let staging = r.texture(3, 1, 41, 0, 0);
    for (slot, value) in [(51, 0x7fc01234), (52, 0.375f32.to_bits())] {
        write_value(&mut r.machine, DESCRIPTOR, [value, 0, 0, 0]);
        r.call(slot, &[view, DESCRIPTOR]);
        assert_eq!(r.read(image, staging, 3, 4), [value; 3]);
    }
}

/// Submit the recorded commands and end the frame they belong to.
fn end_frame(r: &mut Raster) {
    r.call(111, &[]);
    let state = r.machine.ext.get_mut::<State>();
    let recording = &mut state.execution.as_mut().unwrap().recording;
    let none = crate::d3d11::recording::ResourceKey((0, 0), 0, 0);
    recording.presented(none, (1, 1), 0, true);
}

// spec: GFX-REC-14
#[test]
fn a_repeated_structure_count_copy_reads_the_counter_shaders_moved() {
    let mut r = Raster::new();
    let counters = include_bytes!("../../../../../tests/fixtures/shader-core/counters.dxbc");
    r.shader(18, 69, counters);
    let mut buffer = |usage, bind, cpu, misc| {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: misc,
            StructureByteStride: if misc == 0 { 0 } else { 4 },
        };
        write_value(&mut r.machine, DESCRIPTOR, desc);
        create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0])
    };
    let values = [(); 3].map(|()| buffer(0, Bind::UNORDERED, 0, Misc::STRUCTURED));
    let count = buffer(0, Bind::VERTEX, 0, 0);
    let staging = buffer(3, 0, 0x20000, 0);
    let views = [(0, 2), (1, 2), (2, 4)].map(|(n, flags)| {
        // An append, a consume, and a counter view of 16 elements.
        write_value(&mut r.machine, DESCRIPTOR, [0u32, 1, 0, 16, flags]);
        create_object(&mut r.machine, r.device, 8, &[values[n], DESCRIPTOR])
    });
    write_value(&mut r.machine, ARRAY, views);
    write_value(&mut r.machine, ARRAY + 16, [0u32, 16, 0]);
    r.call(68, &[1, 3, ARRAY, ARRAY + 16]);
    for frame in 1..9 {
        r.call(41, &[1, 1, 1]);
        // The same bytes come before the count in every frame.
        write_value(&mut r.machine, DESCRIPTOR, [7u32; 16]);
        r.call(48, &[count, 0, 0, DESCRIPTOR, 0, 0]);
        r.call(49, &[count, 0, views[0]]);
        assert_eq!(r.read(count, staging, 1, 4), [frame]);
        end_frame(&mut r);
    }
}

// spec: GFX-REC-14
#[test]
fn a_repeated_readback_replaces_what_the_guest_wrote_over_it() {
    let mut r = Raster::new();
    let (target, view, _) = r.target(1, 28);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: 28,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: 3,
        CPUAccessFlags: 0x30000,
        ..Default::default()
    };
    let staging = r.image(desc, 0);
    let copy = r.texture(1, 1, 28, Bind::SHADER, 0);
    let other = r.texture(1, 1, 28, 0, 0);
    for red in [1., 1., 0., 0., 1.] {
        r.clear(view, [red, 0., 0., 1.]);
        let expected = u32::from_le_bytes([red as u8 * 255, 0, 0, 255]);
        for _ in 0..3 {
            assert_eq!(r.read(target, staging, 1, 4), [expected]);
            // The guest's texel reaches the GPU, and not the next readback.
            let mapped = map(&mut r.machine, r.context, staging, 3);
            write_value(&mut r.machine, mapped.pData, 0x1234_5678u32);
            r.call(15, &[staging, 0]);
            r.call(47, &[copy, staging]);
            assert_eq!(r.read(copy, other, 1, 4), [0x1234_5678]);
        }
        end_frame(&mut r);
    }
}

// spec: GFX-REC-14
#[test]
fn a_depth_clear_keeps_the_stencil_a_changed_copy_brought() {
    let mut r = Raster::new();
    let [source, target] = [(); 2].map(|()| r.texture(1, 1, 45, 0x40, 0));
    let staging = r.texture(1, 1, 45, 0, 0);
    let views =
        [source, target].map(|texture| create_object(&mut r.machine, r.device, 10, &[texture, 0]));
    for stencil in [1, 1, 1, 2, 2, 3] {
        r.call(53, &[views[0], 3, 0.5f32.to_bits(), stencil]);
        r.call(47, &[target, source]);
        // Nothing is cleared without a flag.
        r.call(53, &[views[1], 0, 0f32.to_bits(), 9]);
        r.call(53, &[views[1], 1, 1f32.to_bits(), 9]);
        assert_eq!(r.read(target, staging, 1, 4), [stencil << 24 | 0xff_ffff]);
        end_frame(&mut r);
    }
}

// spec: GFX-REC-7
#[test]
fn structure_count_copy_refreshes_a_dynamic_constant_shadow() {
    let mut r = Raster::new();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            BindFlags: Bind::UNORDERED,
            MiscFlags: Misc::STRUCTURED,
            StructureByteStride: 4,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        adv_abi::types::D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: 0,
            ViewDimension: 1,
            Anonymous: bytemuck::cast([0u32, 4, 4]),
        },
    );
    let view = create_object(&mut r.machine, r.device, 8, &[output, DESCRIPTOR]);
    write_value(&mut r.machine, ARRAY, [view, 7]);
    r.call(68, &[0, 1, ARRAY, ARRAY + 4]);
    let constant = r.constants;
    update_dynamic(&mut r.machine, r.context, constant, &[1u32, 2, 3, 4]);
    r.call(49, &[constant, 4, view]);
    let mapped = map(&mut r.machine, r.context, constant, 5);
    assert_eq!(
        GuestPtr::<[u32; 4]>::new(mapped.pData)
            .read(&r.machine.cpu)
            .unwrap(),
        [1, 7, 3, 4]
    );
    r.call(15, &[constant, 0]);
}

// spec: GFX-REC-7
#[test]
fn dynamic_buffer_srv_windows_preserve_ranges_and_dispatch_order() {
    let mut r = Raster::new();
    r.shader(
        18,
        69,
        include_bytes!("../../../../../tests/fixtures/shader-core/packed_buffer.dxbc"),
    );
    let input = buffer(&mut r.machine, r.device, Bind::SHADER, 16);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        adv_abi::types::D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: 42,
            ViewDimension: 1,
            Anonymous: bytemuck::cast([1u32, 2, 0, 0]),
        },
    );
    let srv = create_object(&mut r.machine, r.device, 7, &[input, DESCRIPTOR]);
    write_value(&mut r.machine, ARRAY, srv);
    r.call(67, &[0, 1, ARRAY]);
    let mut outputs = Vec::new();
    for words in [[11u32, 22], [33, 44]] {
        update_dynamic(
            &mut r.machine,
            r.context,
            input,
            &[99, words[0], words[1], 88],
        );
        write_value(
            &mut r.machine,
            DESCRIPTOR,
            D3D11_BUFFER_DESC {
                ByteWidth: 8,
                BindFlags: Bind::UNORDERED,
                ..Default::default()
            },
        );
        let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
        write_value(
            &mut r.machine,
            DESCRIPTOR,
            adv_abi::types::D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: 42,
                ViewDimension: 1,
                Anonymous: bytemuck::cast([0u32, 2, 0]),
            },
        );
        let uav = create_object(&mut r.machine, r.device, 8, &[output, DESCRIPTOR]);
        write_value(&mut r.machine, ARRAY, uav);
        r.call(68, &[0, 1, ARRAY, 0]);
        #[cfg(feature = "d3d9-counters")]
        let before = gpu::capture_counters(&r.machine.ext).unwrap();
        r.call(41, &[1, 1, 1]);
        r.call(41, &[1, 1, 1]);
        #[cfg(feature = "d3d9-counters")]
        {
            let after = gpu::capture_counters(&r.machine.ext).unwrap();
            assert_eq!(after.ring_bytes - before.ring_bytes, 8);
            assert_eq!(after.captures_reused - before.captures_reused, 1);
        }
        outputs.push((output, words));
    }
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 8,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    for (output, words) in outputs {
        assert_eq!(r.read(output, staging, 2, 4), words);
    }
    // Reading the native buffer after the SRV still sees the last map.
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let full = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    assert_eq!(r.read(input, full, 4, 4), [99, 33, 44, 88]);
}

// spec: GFX-INTEROP-2
#[test]
fn legacy_shared_handle_keeps_cross_device_aliases_live() {
    let mut r = Raster::new();
    let (other, other_context) = create(&mut r.machine, 1, 0, &[0xb000]);
    let private = r.texture(2, 1, 28, Bind::RENDER_TARGET, 0);
    r.machine.cpu.write(IID, &IID_IDXGIRESOURCE1).unwrap();
    assert_eq!(method(&mut r.machine, private, 0, &[IID, OUT]), 0);
    let resource = r.machine.cpu.read_u32(OUT).unwrap();
    r.machine.cpu.write_u32(OUT, 0x1234).unwrap();
    assert_eq!(method(&mut r.machine, resource, 8, &[OUT]), 0);
    assert_eq!(r.machine.cpu.read_u32(OUT).unwrap(), 0);
    assert_eq!(
        method(&mut r.machine, resource, 13, &[0, 0x80000000, 0, OUT]),
        0x80070057
    );

    r.machine.cpu.write(IID, &IID_IDXGIDEVICE).unwrap();
    assert_eq!(method(&mut r.machine, r.device, 0, &[IID, OUT]), 0);
    let dxgi_device = r.machine.cpu.read_u32(OUT).unwrap();
    assert_eq!(method(&mut r.machine, dxgi_device, 7, &[OUT]), 0);
    let adapter = r.machine.cpu.read_u32(OUT).unwrap();
    r.machine.cpu.write(IID, &IID_IDXGIFACTORY2).unwrap();
    assert_eq!(method(&mut r.machine, adapter, 6, &[IID, OUT]), 0);
    let factory = r.machine.cpu.read_u32(OUT).unwrap();
    for (handle, status) in [(0, 0x887a0001), (0x1234, 0x88760873)] {
        let sentinel = [0x1234u32, 0x5678];
        write_value(&mut r.machine, OUT, sentinel);
        assert_eq!(method(&mut r.machine, factory, 17, &[handle, OUT]), status);
        assert_eq!(
            GuestPtr::<[u32; 2]>::new(OUT).read(&r.machine.cpu).unwrap(),
            sentinel
        );
    }
    let texture = r.image(
        D3D11_TEXTURE2D_DESC {
            Width: 2,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: Bind::RENDER_TARGET,
            MiscFlags: Misc::SHARED,
            ..Default::default()
        },
        0,
    );
    let view = create_object(&mut r.machine, r.device, 9, &[texture, 0]);
    r.clear(view, [1., 0., 0., 1.]);
    r.machine.cpu.write(IID, &IID_IDXGIRESOURCE).unwrap();
    assert_eq!(method(&mut r.machine, texture, 0, &[IID, OUT]), 0);
    let dxgi = r.machine.cpu.read_u32(OUT).unwrap();
    assert_eq!(method(&mut r.machine, dxgi, 8, &[OUT]), 0);
    let handle = r.machine.cpu.read_u32(OUT).unwrap();
    assert_ne!(handle, 0);
    r.machine.cpu.write(IID, &IID_ID3D11TEXTURE2D).unwrap();
    assert_eq!(method(&mut r.machine, other, 28, &[handle, IID, OUT]), 0);
    let alias = r.machine.cpu.read_u32(OUT).unwrap();
    assert_ne!(alias, texture);
    for object in [view, dxgi, texture] {
        method(&mut r.machine, object, 2, &[]);
    }
    r.call(110, &[]);
    r.call(111, &[]);
    r.device = other;
    r.context = other_context;
    let staging = r.texture(2, 1, 28, 0, 0);
    assert_eq!(r.read(alias, staging, 2, 4), [0xff0000ff; 2]);
    assert_eq!(method(&mut r.machine, alias, 2, &[]), 0);
    r.call(110, &[]);
    r.call(111, &[]);
    assert_eq!(
        method(&mut r.machine, other, 28, &[handle, IID, OUT]),
        0x80070057
    );
    assert_eq!(r.machine.cpu.read_u32(OUT).unwrap(), 0);
}

// spec: GFX-STAGE-1
#[test]
fn geometry_stream_output_appends_and_drives_draw_auto_through_guest_vtables() {
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let mut r = Raster::new();
    let gs = include_bytes!("../../../../../tests/fixtures/shader-core/gs_5_0.dxbc");
    r.machine.cpu.write(CODE_BYTES, gs).unwrap();
    r.machine.cpu.write(ARRAY, b"SV_Position\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_SO_DECLARATION_ENTRY {
            SemanticName: ARRAY,
            ComponentCount: 4,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY + 16, 16u32);
    let linkage = create_object(&mut r.machine, r.device, 19, &[]);
    let shader = create_object(
        &mut r.machine,
        r.device,
        14,
        &[
            CODE_BYTES,
            gs.len() as u32,
            DESCRIPTOR,
            1,
            ARRAY + 16,
            1,
            u32::MAX,
            linkage,
        ],
    );
    r.call(23, &[shader, 0, 0]);
    let query = r.object(
        24,
        adv_abi::types::D3D11_QUERY_DESC {
            Query: 6,
            MiscFlags: 0,
        },
    );
    r.call(27, &[query]);
    r.call(13, &[3, 0]);
    r.call(28, &[query]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 112,
            BindFlags: Bind::STREAM_OUTPUT | Bind::VERTEX,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY, [output, 16]);
    r.call(37, &[1, ARRAY, ARRAY + 4]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            MiscFlags: Misc::INDIRECT,
            ..Default::default()
        },
    );
    let arguments = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY + 32, [3u32, 1, 0, 0]);
    r.call(48, &[arguments, 0, 0, ARRAY + 32, 0, 0]);
    r.call(40, &[arguments, 0]);
    write_value(&mut r.machine, ARRAY + 4, u32::MAX);
    r.call(37, &[1, ARRAY, ARRAY + 4]);
    let indices = buffer(&mut r.machine, r.device, Bind::INDEX, 8);
    update_dynamic(&mut r.machine, r.context, indices, &[u16::MAX, 0, 1, 2]);
    r.call(19, &[indices, 57, 0]);
    r.call(24, &[5]);
    r.call(12, &[4, 0, 0]);
    r.call(24, &[4]);
    r.call(37, &[0, 0, 0]);
    r.call(23, &[0, 0, 0]);

    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 112,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let actual = r.read(output, staging, 28, 4);
    r.call(29, &[query, DESCRIPTOR, 16, 0]);
    let statistics: [u64; 2] = GuestPtr::new(DESCRIPTOR).read(&r.machine.cpu).unwrap();
    assert_eq!(statistics, [0, 1]);
    let expected = [-1.0f32, 1., 0.5, 1., 3., 1., 0.5, 1., -1., -3., 0.5, 1.].map(f32::to_bits);
    assert_eq!(&actual[4..16], &expected);
    assert_eq!(&actual[16..], &expected);

    let vs = include_bytes!("../../../../../tests/fixtures/shader-core/vs_5_0.dxbc");
    r.shader(12, 11, vs);
    r.machine.cpu.write(ARRAY, b"POSITION\0TEXCOORD\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: ARRAY,
                Format: 2,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: ARRAY + 9,
                Format: 16,
                ..Default::default()
            },
        ],
    );
    let layout = create_object(
        &mut r.machine,
        r.device,
        11,
        &[DESCRIPTOR, 2, CODE_BYTES, vs.len() as u32],
    );
    r.call(17, &[layout]);
    write_value(&mut r.machine, ARRAY, [output, 16, 16]);
    r.call(18, &[0, 1, ARRAY, ARRAY + 4, ARRAY + 8]);
    let transform = buffer(&mut r.machine, r.device, Bind::CONSTANT, 32);
    update_dynamic(
        &mut r.machine,
        r.context,
        transform,
        &[1.0f32, 1., 1., 1., 0., 0., 0., 0.],
    );
    write_value(&mut r.machine, ARRAY, transform);
    r.call(7, &[0, 1, ARRAY]);
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let (target, view, staging) = r.target(4, 28);
    r.clear(view, [0., 0., 0., 1.]);
    update_dynamic(
        &mut r.machine,
        r.context,
        r.constants,
        &[1.0f32, 0., 0., 1.],
    );
    write_value(&mut r.machine, DESCRIPTOR, [0i32, 0, 4, 1]);
    r.call(45, &[1, DESCRIPTOR]);
    r.call(38, &[]);
    assert_eq!(r.read(target, staging, 4, 4), [0xff0000ff; 4]);
    for shader in [
        gs.as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/gs_4_0.dxbc").as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/gs_4_1.dxbc").as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/encoded_emit_cut.dxbc")
            .as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/encoded_emit_cut_stream.dxbc")
            .as_slice(),
    ] {
        r.shader(13, 23, shader);
        r.clear(view, [0., 0., 0., 1.]);
        write_value(&mut r.machine, DESCRIPTOR, [0i32, 0, 4, 1]);
        r.call(45, &[1, DESCRIPTOR]);
        r.call(38, &[]);
        assert_eq!(r.read(target, staging, 4, 4), [0xff0000ff; 4]);
    }
    write_value(&mut r.machine, ARRAY, [output, 16, 112]);
    r.call(18, &[0, 1, ARRAY, ARRAY + 4, ARRAY + 8]);
    r.clear(view, [0., 0., 0., 1.]);
    write_value(&mut r.machine, DESCRIPTOR, [0i32, 0, 4, 1]);
    r.call(45, &[1, DESCRIPTOR]);
    r.call(38, &[]);
    assert_eq!(r.read(target, staging, 4, 4), [0xff000000; 4]);

    r.machine.cpu.write(CODE_BYTES, vs).unwrap();
    r.machine.cpu.write(ARRAY, b"POSITION\0TEXCOORD\0").unwrap();
    let elements = [
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY,
            Format: 2,
            ..Default::default()
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: ARRAY + 9,
            Format: 16,
            InputSlot: 1,
            InputSlotClass: 1,
            InstanceDataStepRate: 1,
            ..Default::default()
        },
    ];
    write_value(&mut r.machine, DESCRIPTOR, elements);
    let layout = create_object(
        &mut r.machine,
        r.device,
        11,
        &[DESCRIPTOR, 2, CODE_BYTES, vs.len() as u32],
    );
    r.call(17, &[layout]);
    let instance_data = buffer(&mut r.machine, r.device, Bind::VERTEX, 16);
    update_dynamic(&mut r.machine, r.context, instance_data, &[0.0f32; 4]);
    write_value(&mut r.machine, ARRAY, [output, instance_data, 16, 8, 16, 0]);
    r.call(18, &[0, 2, ARRAY, ARRAY + 8, ARRAY + 16]);
    update_dynamic(&mut r.machine, r.context, indices, &[0u16, 1, 2, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 20,
            MiscFlags: Misc::INDIRECT,
            ..Default::default()
        },
    );
    let arguments = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY, [3u32, 2, 0, 0, 0]);
    r.call(48, &[arguments, 0, 0, ARRAY, 0, 0]);
    for method in [39, 40] {
        r.clear(view, [0., 0., 0., 1.]);
        r.call(method, &[arguments, 0]);
        assert_eq!(r.read(target, staging, 4, 4), [0xff0000ff; 4]);
    }
    write_value(&mut r.machine, ARRAY, [0u32; 3]);
    r.call(18, &[1, 1, ARRAY, ARRAY + 4, ARRAY + 8]);
    update_dynamic(&mut r.machine, r.context, indices, &[4u16, 1, 2, 3]);
    write_value(&mut r.machine, ARRAY, [3u32, 2, 1, u32::MAX, 5]);
    r.call(48, &[arguments, 0, 0, ARRAY, 0, 0]);
    r.clear(view, [0., 0., 0., 1.]);
    r.call(39, &[arguments, 0]);
    assert_eq!(r.read(target, staging, 4, 4), [0xff0000ff; 4]);

    let vertices = buffer(&mut r.machine, r.device, Bind::VERTEX, 112);
    r.call(47, &[vertices, output]);
    let source = buffer(&mut r.machine, r.device, Bind::INDEX, 8);
    update_dynamic(&mut r.machine, r.context, source, &[0u16, 1, 2, 0]);
    r.call(47, &[indices, source]);
    write_value(&mut r.machine, ARRAY, [vertices, 16, 16]);
    r.call(18, &[0, 1, ARRAY, ARRAY + 4, ARRAY + 8]);
    r.clear(view, [0., 0., 0., 1.]);
    r.call(12, &[3, 0, 0]);
    assert_eq!(r.read(target, staging, 4, 4), [0xff0000ff; 4]);
}

// spec: GFX-REC-7 GFX-CACHE-1
#[test]
fn guest_constant_updates_keep_recorded_draws_in_order() {
    const UPDATES: u32 = 24;
    const DRAWS_PER_UPDATE: u32 = 8;
    let width = UPDATES * DRAWS_PER_UPDATE;
    let mut r = Raster::new();
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let (target, _, staging) = r.target(width, 28);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            BindFlags: Bind::CONSTANT,
            ..Default::default()
        },
    );
    let default = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let no_overwrite: Vec<_> = (0..UPDATES / 3)
        .map(|_| buffer(&mut r.machine, r.device, Bind::CONSTANT, 16))
        .collect();
    let mut expected = Vec::new();
    #[cfg(feature = "d3d9-counters")]
    let before = gpu::traffic(&r.machine.ext).unwrap();
    for update in 0..UPDATES {
        let (color, pixel) = match (update / 3 + update % 3) % 3 {
            0 => ([1.0f32, 0., 0., 1.], 0xff00_00ff),
            1 => ([0.0, 1., 0., 1.], 0xff00_ff00),
            _ => ([0.0, 0., 1., 1.], 0xffff_0000),
        };
        let constant = if update % 3 == 0 {
            write_value(&mut r.machine, ARRAY + 16, color);
            r.call(48, &[default, 0, 0, ARRAY + 16, 0, 0]);
            default
        } else {
            let (constant, access) = if update % 3 == 1 {
                (r.constants, 4)
            } else {
                (no_overwrite[(update / 3) as usize], 5)
            };
            let mapped = map(&mut r.machine, r.context, constant, access);
            write_value(&mut r.machine, mapped.pData, color);
            r.call(15, &[constant, 0]);
            constant
        };
        write_value(&mut r.machine, ARRAY, constant);
        r.call(16, &[0, 1, ARRAY]);
        for draw in 0..DRAWS_PER_UPDATE {
            let x = (update * DRAWS_PER_UPDATE + draw) as i32;
            write_value(&mut r.machine, DESCRIPTOR, [x, 0, x + 1, 1]);
            r.call(45, &[1, DESCRIPTOR]);
            r.call(13, &[3, 3 * draw]);
            expected.push(pixel);
        }
    }
    assert_eq!(r.read(target, staging, width as usize, 4), expected);
    #[cfg(feature = "d3d9-counters")]
    {
        let traffic = gpu::traffic(&r.machine.ext).unwrap();
        let counters = gpu::frame_counters(&r.machine.ext).unwrap();
        let variants = gpu::variant_counters(&r.machine.ext).unwrap();
        assert_eq!(variants.misses, 2);
        assert_eq!(variants.hits, 2 * u64::from(width) - 2);
        // Each draw uploads a 32-byte parameter header with one padded
        // pair of fetches. Guest constants still upload once per update.
        assert_eq!(
            traffic.upload_bytes - before.upload_bytes,
            u64::from(UPDATES) * 16 + u64::from(width) * 48
        );
        // The draws and the staging download share the copy submission.
        assert_eq!(traffic.submissions - before.submissions, 1);
        assert_eq!(
            traffic.readback_bytes - before.readback_bytes,
            u64::from(width) * 4
        );
        assert_eq!(counters.constant_time_maps, u64::from(UPDATES / 3) * 2);
    }
}

// spec: GFX-STAGE-2
#[test]
fn shader_dispatch_indirect_consumes_recorded_group_counts() {
    let mut r = Raster::new();
    r.shader(
        18,
        69,
        include_bytes!("../../../../../tests/fixtures/shader-core/cs_5_0.dxbc"),
    );
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 64,
            BindFlags: Bind::UNORDERED,
            MiscFlags: Misc::STRUCTURED,
            StructureByteStride: 4,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let view = create_object(&mut r.machine, r.device, 8, &[output, 0]);
    write_value(&mut r.machine, ARRAY, view);
    r.call(68, &[0, 1, ARRAY, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            MiscFlags: Misc::INDIRECT,
            ..Default::default()
        },
    );
    let indirect = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY, [99u32, 2, 1, 1]);
    r.call(48, &[indirect, 0, 0, ARRAY, 0, 0]);
    let query = r.query(4, false);
    r.call(27, &[query]);
    r.call(42, &[indirect, 4]);
    r.call(41, &[1, 1, 1]);
    r.call(28, &[query]);
    let stats: [u64; 11] = r.query_data(query);
    assert_eq!(stats, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 24]);

    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let expected: Vec<_> = (0..16).map(|id: u32| (id ^ 7).pow(2)).collect();
    assert_eq!(r.read(output, staging, 16, 4), expected);
}

// spec: GFX-STAGE-3
#[test]
fn class_instances_select_interface_bodies_through_guest_vtables() {
    let mut r = Raster::new();
    let linkage = create_object(&mut r.machine, r.device, 19, &[]);
    let bytes = include_bytes!("../../../../../tests/fixtures/shader-core/linkage.dxbc");
    r.machine.cpu.write(CODE_BYTES, bytes).unwrap();
    let shader = create_object(
        &mut r.machine,
        r.device,
        15,
        &[CODE_BYTES, bytes.len() as u32, linkage],
    );
    let (target, _, staging) = r.target(1, 2);
    for (name, expected) in [
        (b"Blue\0".as_slice(), [0.0f32, 0., 0.5, 1.]),
        (b"Red\0".as_slice(), [0.5f32, 0., 0., 1.]),
    ] {
        r.machine.cpu.write(ARRAY, name).unwrap();
        let instance = create_object(&mut r.machine, linkage, 8, &[ARRAY, 0, 0, 0, 0]);
        write_value(&mut r.machine, ARRAY, instance);
        r.call(9, &[shader, ARRAY, 1]);
        method(&mut r.machine, instance, 2, &[]);
        r.draw(0..1, [0.; 4]);
        assert_eq!(r.read(target, staging, 4, 4), expected.map(f32::to_bits));
    }
}

// spec: GFX-STAGE-3
#[test]
fn class_instances_bind_named_array_members_and_explicit_offsets() {
    use adv_abi::types::D3D11_CLASS_INSTANCE_DESC;
    let mut r = Raster::new();
    let linkage = create_object(&mut r.machine, r.device, 19, &[]);
    let bytecode = include_bytes!("../../../../../tests/fixtures/d3d11/stage_members.dxbc");
    r.machine.cpu.write(CODE_BYTES, bytecode).unwrap();
    let shader = create_object(
        &mut r.machine,
        r.device,
        15,
        &[CODE_BYTES, bytecode.len() as u32, linkage],
    );
    let names = ARRAY + 0x100;
    r.machine
        .cpu
        .write(names, b"namedTint\0StageTint\0missing\0")
        .unwrap();
    let named0 = create_object(&mut r.machine, linkage, 7, &[names, 0]);
    let named1 = create_object(&mut r.machine, linkage, 7, &[names, 1]);
    let named2 = create_object(&mut r.machine, linkage, 7, &[names, 2]);
    let missing = create_object(&mut r.machine, linkage, 7, &[names + 20, 3]);
    let created = create_object(&mut r.machine, linkage, 8, &[names + 10, 3, 4, 5, 2]);
    let named = b"namedTint\0".as_slice();
    let empty = b"\0".as_slice();
    let missing_name = b"missing\0".as_slice();
    let class_name = b"StageTint\0".as_slice();
    for (instance, offsets, created, id, index, name, ty) in [
        (named0, [0; 4], 0, 0, 0, named, empty),
        (named1, [0; 4], 0, 0, 1, named, empty),
        (named2, [0; 4], 0, 0, 2, named, empty),
        (missing, [0; 4], 0, 1, 3, missing_name, empty),
        (created, [3, 4, 5, 2], 1, 0, 0, empty, class_name),
    ] {
        assert_eq!(method(&mut r.machine, instance, 8, &[DESCRIPTOR]), 0);
        let desc: D3D11_CLASS_INSTANCE_DESC =
            GuestPtr::new(DESCRIPTOR).read(&r.machine.cpu).unwrap();
        assert_eq!(
            [
                desc.ConstantBuffer,
                desc.BaseConstantBufferOffset,
                desc.BaseTexture,
                desc.BaseSampler
            ],
            offsets
        );
        assert_eq!(
            (
                desc.InstanceId,
                desc.InstanceIndex,
                desc.TypeId,
                desc.Created
            ),
            (id, index, 0, created)
        );
        for (slot, text) in [(9, name), (10, ty)] {
            assert_eq!(method(&mut r.machine, instance, slot, &[0, DESCRIPTOR]), 0);
            assert_eq!(
                r.machine.cpu.read_u32(DESCRIPTOR).unwrap(),
                text.len() as u32
            );
            assert_eq!(
                method(&mut r.machine, instance, slot, &[ARRAY, DESCRIPTOR]),
                0
            );
            let mut bytes = vec![0; text.len()];
            r.machine.cpu.read(ARRAY, &mut bytes).unwrap();
            assert_eq!(bytes, text);
            r.machine.cpu.write(ARRAY, &[0xa5; 3]).unwrap();
            write_value(&mut r.machine, DESCRIPTOR, 2u32);
            assert_eq!(
                method(&mut r.machine, instance, slot, &[ARRAY, DESCRIPTOR]),
                0
            );
            assert_eq!(
                r.machine.cpu.read_u32(DESCRIPTOR).unwrap(),
                text.len() as u32
            );
            let mut bytes = [0; 3];
            r.machine.cpu.read(ARRAY, &mut bytes).unwrap();
            assert_eq!(
                bytes,
                if text.len() > 1 {
                    [text[0], 0, 0xa5]
                } else {
                    [0, 0xa5, 0xa5]
                }
            );
        }
    }
    let (target, _, staging) = r.target(1, 28);
    let constants = buffer(&mut r.machine, r.device, Bind::CONSTANT, 32);
    let instance_constants = buffer(&mut r.machine, r.device, Bind::CONSTANT, 80);
    update_dynamic(
        &mut r.machine,
        r.context,
        constants,
        &[1.0f32, 0., 0., 1., 0., 1., 0., 1.],
    );
    update_dynamic(
        &mut r.machine,
        r.context,
        instance_constants,
        &[
            0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 1.0f32, 1.,
        ],
    );
    write_value(&mut r.machine, ARRAY, [constants, 0, 0, instance_constants]);
    r.call(16, &[0, 4, ARRAY]);
    let resources = [0xff00ffffu32, 0xffffff00, 0xffff00ff].map(|color| {
        write_value(&mut r.machine, ARRAY + 32, color);
        write_value(
            &mut r.machine,
            ARRAY + 48,
            D3D11_SUBRESOURCE_DATA {
                pSysMem: ARRAY + 32,
                SysMemPitch: 4,
                SysMemSlicePitch: 4,
            },
        );
        let texture = r.texture(1, 1, 28, Bind::SHADER, ARRAY + 48);
        create_object(&mut r.machine, r.device, 7, &[texture, 0])
    });
    write_value(
        &mut r.machine,
        ARRAY,
        [resources[0], resources[1], 0, 0, 0, resources[2]],
    );
    r.call(8, &[0, 6, ARRAY]);
    let sampler = r.object(
        23,
        D3D11_SAMPLER_DESC {
            AddressU: 3,
            AddressV: 3,
            AddressW: 3,
            ComparisonFunc: 1,
            MaxLOD: f32::MAX,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY, [sampler; 3]);
    r.call(10, &[0, 3, ARRAY]);
    let selection = buffer(&mut r.machine, r.device, Bind::CONSTANT, 16);
    write_value(&mut r.machine, ARRAY, selection);
    r.call(16, &[4, 1, ARRAY]);
    for (instances, index, pixel) in [
        ([named0, named1], 0u32, 0xff0000ff),
        ([named0, named1], 1, 0xff00ff00),
        ([created, named1], 0, 0xffff0000),
    ] {
        update_dynamic(&mut r.machine, r.context, selection, &[index, 0, 0, 0]);
        write_value(&mut r.machine, ARRAY, instances);
        r.call(9, &[shader, ARRAY, 2]);
        write_value(&mut r.machine, DESCRIPTOR, [0i32, 0, 1, 1]);
        r.call(45, &[1, DESCRIPTOR]);
        r.call(13, &[3, 0]);
        assert_eq!(r.read(target, staging, 1, 4), [pixel]);
    }
}

// spec: GFX-TESS-1
#[test]
fn hull_phases_and_domain_shader_stream_tessellated_patches_through_guest_vtables() {
    use crate::shader::tessellator::{Domain, Partitioning, SurfaceOutput, tessellate};
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let mut r = Raster::new();
    let domain_shader = include_bytes!("../../../../../tests/fixtures/shader-core/ds_5_0.dxbc");
    r.shader(17, 64, domain_shader);
    r.machine.cpu.write(ARRAY, b"SV_Position\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_SO_DECLARATION_ENTRY {
            SemanticName: ARRAY,
            ComponentCount: 4,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY + 16, 16u32);
    let stream = create_object(
        &mut r.machine,
        r.device,
        14,
        &[
            CODE_BYTES,
            domain_shader.len() as u32,
            DESCRIPTOR,
            1,
            ARRAY + 16,
            1,
            u32::MAX,
            0,
        ],
    );
    r.call(23, &[stream, 0, 0]);
    r.call(24, &[35]); // Three-control-point patch list.
    let mesh = tessellate(
        Domain::Tri {
            edges: [1.; 3],
            inside: 3.,
            output: SurfaceOutput::TriangleCw,
        },
        Partitioning::FractionalEven,
    );
    let expected: Vec<_> = mesh
        .indices
        .iter()
        .flat_map(|&index| {
            let [u, v, w] = mesh.points[index as usize];
            [3. * v - u - w, u + v - 3. * w, 0.5, 1.].map(f32::to_bits)
        })
        .collect();
    let count = expected.len() * 2;
    let size = count as u32 * 4;
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: size,
            BindFlags: Bind::STREAM_OUTPUT,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: size,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let query = r.object(
        24,
        adv_abi::types::D3D11_QUERY_DESC {
            Query: 6,
            MiscFlags: 0,
        },
    );
    for shader in [
        include_bytes!("../../../../../tests/fixtures/shader-core/hs_5_0.dxbc").as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/encoded_hull_join.dxbc")
            .as_slice(),
        include_bytes!("../../../../../tests/fixtures/shader-core/limited_hull.dxbc").as_slice(),
    ] {
        r.shader(16, 60, shader);
        write_value(&mut r.machine, ARRAY, [output, 0]);
        r.call(37, &[1, ARRAY, ARRAY + 4]);
        r.call(27, &[query]);
        r.call(21, &[3, 2, 0, 0]);
        r.call(28, &[query]);
        let actual = r.read(output, staging, count, 4);
        assert_eq!(&actual[..expected.len()], &expected);
        assert_eq!(&actual[expected.len()..], &expected);
        r.call(29, &[query, DESCRIPTOR, 16, 0]);
        let statistics: [u64; 2] = GuestPtr::new(DESCRIPTOR).read(&r.machine.cpu).unwrap();
        assert_eq!(statistics, [2 * (mesh.indices.len() / 3) as u64; 2]);
    }
}

// spec: GFX-STAGE-5
#[test]
fn geometry_shader_selects_viewport_scissor_and_attachment_slice() {
    let mut r = Raster::new();
    r.shader(13, 23, &crate::shader::dxbc::geometry_routing_fixture());
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    write_value(&mut r.machine, ARRAY + 32, [0u32; 4]);
    write_value(
        &mut r.machine,
        ARRAY,
        [adv_abi::types::D3D11_SUBRESOURCE_DATA {
            pSysMem: ARRAY + 32,
            SysMemPitch: 16,
            SysMemSlicePitch: 16,
        }; 2],
    );
    let target = r.image(
        D3D11_TEXTURE2D_DESC {
            Width: 4,
            Height: 1,
            MipLevels: 1,
            ArraySize: 2,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: Bind::RENDER_TARGET,
            ..Default::default()
        },
        ARRAY,
    );
    let view = create_object(&mut r.machine, r.device, 9, &[target, 0]);
    r.targets(4, &[view]);
    let mut vp = D3D11_VIEWPORT {
        Width: 2.,
        Height: 1.,
        MaxDepth: 1.,
        ..Default::default()
    };
    let first = vp;
    vp.TopLeftX = 2.;
    write_value(&mut r.machine, DESCRIPTOR, [first, vp]);
    r.call(44, &[2, DESCRIPTOR]);
    write_value(&mut r.machine, DESCRIPTOR, [[0i32, 0, 2, 1], [3, 0, 4, 1]]);
    r.call(45, &[2, DESCRIPTOR]);
    update_dynamic(
        &mut r.machine,
        r.context,
        r.constants,
        &[1.0f32, 0., 0., 1.],
    );
    r.call(13, &[3, 0]);
    let staging = r.texture(4, 1, 28, 0, 0);
    for (slice, expected) in [(0, [0; 4]), (1, [0, 0, 0, 0xff0000ff])] {
        r.call(46, &[staging, 0, 0, 0, 0, target, slice, 0]);
        let mapped = map(&mut r.machine, r.context, staging, 1);
        let pixels: [u32; 4] = GuestPtr::new(mapped.pData).read(&r.machine.cpu).unwrap();
        r.call(15, &[staging, 0]);
        assert_eq!(pixels, expected, "array slice {slice}");
    }
}

// spec: GFX-STAGE-4
#[test]
fn pixel_shader_writes_an_om_uav_without_color_or_depth_attachments() {
    let mut r = Raster::new();
    let code = crate::shader::dxbc::pixel_uav_fixture();
    r.shader(15, 9, &code);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 4,
            BindFlags: Bind::UNORDERED,
            MiscFlags: Misc::STRUCTURED,
            StructureByteStride: 4,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let uav = create_object(&mut r.machine, r.device, 8, &[output, 0]);
    r.targets(1, &[]);
    write_value(&mut r.machine, ARRAY, uav);
    r.call(34, &[0, 0, 0, 0, 1, ARRAY, 0]);
    r.draw(0..1, [0.; 4]);

    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 4,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    assert_eq!(r.read(output, staging, 1, 4), [17]);
}

#[test]
fn instanced_geometry_streams_each_instance_in_order() {
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let mut r = Raster::new();
    let gs = include_bytes!("../../../../../tests/fixtures/shader-core/instanced_geometry.dxbc");
    r.machine.cpu.write(CODE_BYTES, gs).unwrap();
    r.machine.cpu.write(ARRAY, b"SV_PrimitiveID\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_SO_DECLARATION_ENTRY {
            SemanticName: ARRAY,
            ComponentCount: 1,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY + 16, 4u32);
    let shader = create_object(
        &mut r.machine,
        r.device,
        14,
        &[
            CODE_BYTES,
            gs.len() as u32,
            DESCRIPTOR,
            1,
            ARRAY + 16,
            1,
            u32::MAX,
            0,
        ],
    );
    r.call(23, &[shader, 0, 0]);
    r.call(24, &[1]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            BindFlags: Bind::STREAM_OUTPUT,
            ..Default::default()
        },
    );
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY, [output, 0]);
    r.call(37, &[1, ARRAY, ARRAY + 4]);
    r.call(13, &[1, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..Default::default()
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    assert_eq!(r.read(output, staging, 4, 4), [0, 0, 1, 1]);
}

// spec: GFX-SHADER-6 GFX-SHADER-7
#[test]
fn tessellated_geometry_streams_a_patch_across_scratch_windows() {
    use crate::shader::tessellator::{Domain, Partitioning, SurfaceOutput, tessellate};
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let mut r = Raster::new();
    r.shader(
        16,
        60,
        include_bytes!("../../../../../tests/fixtures/d3d11/stage_wide_hull.dxbc"),
    );
    r.shader(
        17,
        64,
        include_bytes!("../../../../../tests/fixtures/shader-core/ds_5_0.dxbc"),
    );
    let gs = include_bytes!("../../../../../tests/fixtures/d3d11/stage_wide_geometry.dxbc");
    r.machine.cpu.write(CODE_BYTES, gs).unwrap();
    r.machine.cpu.write(ARRAY, b"SV_Position\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_SO_DECLARATION_ENTRY {
            SemanticName: ARRAY,
            ComponentCount: 4,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY + 16, 16u32);
    let shader = create_object(
        &mut r.machine,
        r.device,
        14,
        &[
            CODE_BYTES,
            gs.len() as u32,
            DESCRIPTOR,
            1,
            ARRAY + 16,
            1,
            u32::MAX,
            0,
        ],
    );
    r.call(23, &[shader, 0, 0]);
    r.call(24, &[35]);
    let mesh = tessellate(
        Domain::Tri {
            edges: [64.; 3],
            inside: 64.,
            output: SurfaceOutput::TriangleCw,
        },
        Partitioning::FractionalEven,
    );
    let count = mesh.indices.len() * 4;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: count as u32 * 4,
        BindFlags: Bind::STREAM_OUTPUT,
        ..Default::default()
    };
    write_value(&mut r.machine, DESCRIPTOR, desc);
    let output = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            Usage: 3,
            CPUAccessFlags: 0x20000,
            BindFlags: 0,
            ..desc
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(&mut r.machine, ARRAY, [output, 0]);
    r.call(37, &[1, ARRAY, ARRAY + 4]);
    let query = r.query(4, false);
    let so = r.query(6, false);
    r.call(27, &[so]);
    r.call(27, &[query]);
    r.call(13, &[3, 0]);
    r.call(28, &[query]);
    r.call(28, &[so]);
    let actual = r.read(output, staging, count, 4);
    for (&index, vertex) in mesh.indices.iter().zip(actual.as_chunks::<4>().0) {
        let [u, v, w] = mesh.points[index as usize];
        assert_eq!(
            *vertex,
            [3. * v - u - w, u + v - 3. * w, 0.5, 1.].map(f32::to_bits)
        );
    }
    let primitives = mesh.indices.len() as u64 / 3;
    assert_eq!(r.query_data::<[u64; 2]>(so), [primitives; 2]);
    let stats: [u64; 11] = r.query_data(query);
    assert_eq!(
        stats,
        [
            3,
            1,
            3,
            primitives,
            primitives,
            0,
            0,
            0,
            1,
            mesh.points.len() as u64,
            0
        ]
    );
}

// spec: GFX-STAGE-5 GFX-SHADER-7
#[test]
fn volume_views_clear_and_route_to_mip_relative_w_slices() {
    use adv_abi::types::{D3D11_RENDER_TARGET_VIEW_DESC, D3D11_TEXTURE3D_DESC};
    let mut r = Raster::new();
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let desc = D3D11_TEXTURE3D_DESC {
        Width: 8,
        Height: 2,
        Depth: 8,
        MipLevels: 2,
        Format: 28,
        BindFlags: Bind::RENDER_TARGET,
        ..Default::default()
    };
    write_value(&mut r.machine, DESCRIPTOR, desc);
    let texture = create_object(&mut r.machine, r.device, 6, &[DESCRIPTOR, 0]);
    let mut view = |first, count| {
        write_value(
            &mut r.machine,
            DESCRIPTOR,
            D3D11_RENDER_TARGET_VIEW_DESC {
                Format: 28,
                ViewDimension: 8,
                Anonymous: bytemuck::cast([1u32, first, count]),
            },
        );
        create_object(&mut r.machine, r.device, 9, &[texture, DESCRIPTOR])
    };
    let whole = view(0, u32::MAX);
    let partial = view(1, 2);
    r.clear(whole, [0., 0., 1., 1.]);
    r.clear(partial, [0., 1., 0., 1.]);
    r.targets(4, &[partial]);
    r.draw(0..4, [1., 0., 0., 1.]);
    r.shader(13, 23, &crate::shader::dxbc::geometry_routing_fixture());
    let viewport = D3D11_VIEWPORT {
        Width: 4.,
        Height: 1.,
        MaxDepth: 1.,
        ..Default::default()
    };
    write_value(&mut r.machine, DESCRIPTOR, [viewport; 2]);
    r.call(44, &[2, DESCRIPTOR]);
    write_value(&mut r.machine, DESCRIPTOR, [[0i32, 0, 4, 1]; 2]);
    r.call(45, &[2, DESCRIPTOR]);
    update_dynamic(
        &mut r.machine,
        r.context,
        r.constants,
        &[1.0f32, 1., 0., 1.],
    );
    let query = r.query(4, false);
    r.call(27, &[query]);
    r.call(13, &[3, 0]);
    r.call(28, &[query]);
    let stats: [u64; 11] = r.query_data(query);
    assert_eq!(stats, [3, 1, 3, 1, 1, 1, 1, 4, 0, 0, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_TEXTURE3D_DESC {
            Width: 4,
            Height: 1,
            Depth: 4,
            MipLevels: 1,
            Usage: 3,
            CPUAccessFlags: 0x20000,
            BindFlags: 0,
            ..desc
        },
    );
    let staging = create_object(&mut r.machine, r.device, 6, &[DESCRIPTOR, 0]);
    r.call(46, &[staging, 0, 0, 0, 0, texture, 1, 0]);
    let mapped = map(&mut r.machine, r.context, staging, 1);
    for (slice, expected) in [0xffff0000u32, 0xff0000ff, 0xff00ffff, 0xffff0000]
        .into_iter()
        .enumerate()
    {
        let actual: [u32; 4] = GuestPtr::new(mapped.pData + slice as u32 * mapped.DepthPitch)
            .read(&r.machine.cpu)
            .unwrap();
        assert_eq!(actual, [expected; 4], "W slice {slice}");
    }
    r.call(15, &[staging, 0]);
}

// spec: GFX-STAGE-1
#[test]
fn stream_overflow_predicates_gate_expanded_draws() {
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let mut r = Raster::new();
    let gs = include_bytes!("../../../../../tests/fixtures/d3d11/stage_wide_geometry.dxbc");
    r.machine.cpu.write(CODE_BYTES, gs).unwrap();
    r.machine.cpu.write(ARRAY, b"SV_Position\0").unwrap();
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_SO_DECLARATION_ENTRY {
            SemanticName: ARRAY,
            ComponentCount: 4,
            ..Default::default()
        },
    );
    write_value(&mut r.machine, ARRAY + 16, 16u32);
    let shader = create_object(
        &mut r.machine,
        r.device,
        14,
        &[
            CODE_BYTES,
            gs.len() as u32,
            DESCRIPTOR,
            1,
            ARRAY + 16,
            1,
            u32::MAX,
            0,
        ],
    );
    r.call(23, &[shader, 0, 0]);
    let predicate = r.query(7, true);
    let streams = [9, 11, 13, 15].map(|kind| {
        write_value(
            &mut r.machine,
            DESCRIPTOR,
            adv_abi::types::D3D11_QUERY_DESC {
                Query: kind,
                MiscFlags: 0,
            },
        );
        assert_eq!(
            method(&mut r.machine, r.device, 25, &[DESCRIPTOR, OUT]),
            0x80070057
        );
        r.query(kind, false)
    });
    let so = r.query(6, false);
    for query in streams.into_iter().chain([predicate, so]) {
        r.call(27, &[query]);
    }
    r.call(13, &[3, 0]);
    for query in streams.into_iter().chain([predicate, so]) {
        r.call(28, &[query]);
    }
    assert_eq!(r.query_data::<u32>(predicate), 1);
    for (query, expected) in streams.into_iter().zip([1u32, 0, 0, 0]) {
        assert_eq!(r.query_data::<u32>(query), expected);
    }
    assert_eq!(r.query_data::<[u64; 2]>(so), [0, 1]);
    let stats = r.query(4, false);
    r.call(27, &[stats]);
    r.call(30, &[predicate, 1]);
    r.call(13, &[3, 0]);
    r.call(30, &[predicate, 0]);
    r.call(13, &[3, 0]);
    r.call(30, &[0, 0]);
    r.call(28, &[stats]);
    assert_eq!(
        r.query_data::<[u64; 11]>(stats),
        [3, 1, 3, 1, 1, 0, 0, 0, 0, 0, 0]
    );

    r.call(23, &[0, 0, 0]);
    r.shader(
        15,
        9,
        include_bytes!("../../../../../tests/fixtures/d3d11/guest_color.dxbc"),
    );
    let (target, view, staging) = r.target(1, 28);
    r.clear(view, [0., 0., 1., 1.]);
    r.call(30, &[predicate, 1]);
    r.draw(0..1, [1., 0., 0., 1.]);
    assert_eq!(r.read(target, staging, 1, 4), [0xffff0000]);
    r.call(30, &[predicate, 0]);
    r.draw(0..1, [1., 0., 0., 1.]);
    assert_eq!(r.read(target, staging, 1, 4), [0xff0000ff]);
    r.call(30, &[0, 0]);
}

// spec: GFX-INTEROP-2
#[test]
fn nt_shared_texture_survives_handle_duplication_and_keyed_handoff() {
    let mut r = Raster::new();
    let (other, other_context) = create(&mut r.machine, 1, 0, &[0xb000]);
    let texture = r.image(
        D3D11_TEXTURE2D_DESC {
            Width: 2,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: Bind::RENDER_TARGET,
            MiscFlags: Misc::SHARED_NTHANDLE | Misc::SHARED_KEYEDMUTEX,
            ..Default::default()
        },
        0,
    );
    let view = create_object(&mut r.machine, r.device, 9, &[texture, 0]);
    let query = |machine: &mut Machine<JitCpu>, pointer, iid: Iid| {
        machine.cpu.write(IID, &iid).unwrap();
        assert_eq!(method(machine, pointer, 0, &[IID, OUT]), 0);
        machine.cpu.read_u32(OUT).unwrap()
    };
    let keyed = query(&mut r.machine, texture, IID_IDXGIKEYEDMUTEX);
    let resource = query(&mut r.machine, texture, IID_IDXGIRESOURCE1);
    r.machine.cpu.write_u32(OUT, 0x1234).unwrap();
    assert_eq!(method(&mut r.machine, resource, 8, &[OUT]), 0x80070057);
    assert_eq!(r.machine.cpu.read_u32(OUT).unwrap(), 0x1234);
    let name = ARRAY + 0x100;
    let wide: Vec<_> = "Local\\T14Texture".encode_utf16().chain([0]).collect();
    r.machine
        .cpu
        .write(name, bytemuck::cast_slice(&wide))
        .unwrap();
    assert_eq!(
        method(&mut r.machine, resource, 13, &[0, 0x80000001, name, OUT]),
        0
    );
    let handle = r.machine.cpu.read_u32(OUT).unwrap();
    let duplicate = r.machine.sys.objects.duplicate(handle).unwrap();
    assert!(r.machine.sys.objects.close(handle).is_some());
    r.machine.cpu.write(IID, &IID_ID3D11TEXTURE2D).unwrap();
    assert_eq!(method(&mut r.machine, other, 48, &[duplicate, IID, OUT]), 0);
    let alias = r.machine.cpu.read_u32(OUT).unwrap();
    assert_eq!(
        method(&mut r.machine, other, 49, &[name, 0x80000000, IID, OUT]),
        0
    );
    let by_name = r.machine.cpu.read_u32(OUT).unwrap();
    assert!(r.machine.sys.objects.close(duplicate).is_some());
    let other_keyed = query(&mut r.machine, alias, IID_IDXGIKEYEDMUTEX);
    assert_eq!(method(&mut r.machine, other_keyed, 8, &[1, 0, 0]), 258);
    assert_eq!(method(&mut r.machine, keyed, 8, &[0, 0, 0]), 0);
    r.clear(view, [0., 1., 0., 1.]);
    assert_eq!(method(&mut r.machine, other_keyed, 8, &[0, 0, 0]), 258);
    assert_eq!(method(&mut r.machine, keyed, 9, &[9, 1]), 0);
    assert_eq!(method(&mut r.machine, other_keyed, 8, &[9, 1, 0]), 0);

    r.device = other;
    r.context = other_context;
    let staging = r.texture(2, 1, 28, 0, 0);
    assert_eq!(r.read(by_name, staging, 2, 4), [0xff00ff00; 2]);
    assert_eq!(method(&mut r.machine, other_keyed, 9, &[0, 0]), 0);
}

// spec: GFX-INTEROP-2
#[test]
fn packed_d24s8_cpu_writes_preserve_both_aspects() {
    let mut r = Raster::new();
    let description = D3D11_TEXTURE2D_DESC {
        Width: 3,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: 45,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: 3,
        CPUAccessFlags: 0x10000,
        ..Default::default()
    };
    let upload = r.image(description, 0);
    let readback = r.image(
        D3D11_TEXTURE2D_DESC {
            CPUAccessFlags: 0x20000,
            ..description
        },
        0,
    );
    let render = r.image(
        D3D11_TEXTURE2D_DESC {
            Usage: 0,
            CPUAccessFlags: 0,
            BindFlags: Bind::DEPTH_STENCIL,
            ..description
        },
        0,
    );
    let expected = [0x34555555u32, 0x92805104, 0xeafffffe];
    let mapped = map(&mut r.machine, r.context, upload, 2);
    write_value(&mut r.machine, mapped.pData, expected);
    r.call(15, &[upload, 0]);
    r.call(47, &[render, upload]);
    assert_eq!(r.read(render, readback, 3, 4), expected);
}

// spec: GFX-CTX-1
#[test]
fn deferred_replay_owns_update_data_and_is_repeatable() {
    let mut r = Raster::new();
    let buffer = D3D11_BUFFER_DESC {
        ByteWidth: 4,
        ..Default::default()
    };
    write_value(&mut r.machine, DESCRIPTOR, buffer);
    let target = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            Usage: 3,
            CPUAccessFlags: 0x20000,
            ..buffer
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let deferred = create_object(&mut r.machine, r.device, 27, &[0]);
    write_value(&mut r.machine, INIT, 0x12345678u32);
    assert_eq!(
        method(&mut r.machine, deferred, 48, &[target, 0, 0, INIT, 0, 0]),
        0
    );
    let list = create_object(&mut r.machine, deferred, 114, &[0]);
    write_value(&mut r.machine, INIT, 0x87654321u32);
    r.call(48, &[target, 0, 0, INIT, 0, 0]);
    assert_eq!(r.read(target, staging, 1, 4), [0x87654321]);
    let nested = create_object(&mut r.machine, r.device, 44, &[0]);
    assert_eq!(method(&mut r.machine, nested, 58, &[list, 0]), 0);
    let combined = create_object(&mut r.machine, nested, 114, &[0]);
    assert_eq!(method(&mut r.machine, list, 2, &[]), 0);
    for _ in 0..2 {
        r.call(58, &[combined, 1]);
        assert_eq!(r.read(target, staging, 1, 4), [0x12345678]);
        r.call(48, &[target, 0, 0, INIT, 0, 0]);
    }
}

// spec: GFX-CTX-1
#[test]
fn deferred_map_requires_an_initial_discard_and_replays_its_bytes() {
    let mut r = Raster::new();
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 4,
        Usage: 2,
        BindFlags: Bind::VERTEX,
        CPUAccessFlags: 0x10000,
        ..Default::default()
    };
    write_value(&mut r.machine, DESCRIPTOR, desc);
    let buffer = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    write_value(
        &mut r.machine,
        DESCRIPTOR,
        D3D11_BUFFER_DESC {
            Usage: 3,
            BindFlags: 0,
            CPUAccessFlags: 0x20000,
            ..desc
        },
    );
    let staging = create_object(&mut r.machine, r.device, 3, &[DESCRIPTOR, 0]);
    let context = create_object(&mut r.machine, r.device, 27, &[0]);
    assert_eq!(
        method(&mut r.machine, context, 14, &[buffer, 0, 5, 0, OUT]),
        0x887c0004
    );
    let deferred_map = map(&mut r.machine, context, buffer, 4);
    let immediate_map = map(&mut r.machine, r.context, buffer, 4);
    assert_ne!(deferred_map.pData, immediate_map.pData);
    write_value(&mut r.machine, deferred_map.pData, 0xc1234567u32);
    write_value(&mut r.machine, immediate_map.pData, 0x81234567u32);
    assert_eq!(method(&mut r.machine, context, 15, &[buffer, 0]), 0);
    let list = create_object(&mut r.machine, context, 114, &[1]);
    assert_eq!(
        method(&mut r.machine, context, 14, &[buffer, 0, 5, 0, OUT]),
        0x887c0004
    );
    r.call(58, &[list, 0]);
    assert_eq!(r.read(buffer, staging, 1, 4), [0xc1234567]);
}

// spec: GFX-CTX-1
#[test]
fn deferred_dynamic_texture_replays_rows_from_its_own_snapshot() {
    let mut r = Raster::new();
    let deferred = create_object(&mut r.machine, r.device, 27, &[0]);
    for size in [2, 64] {
        let target = texture(&mut r.machine, r.device, 2, Bind::SHADER, 0x10000, 0, size);
        let staging = texture(&mut r.machine, r.device, 3, 0, 0x20000, 0, size);
        let input = map(&mut r.machine, deferred, target, 4);
        for y in 0..size {
            write_value(&mut r.machine, input.pData + y * input.RowPitch, y + 1);
        }
        assert_eq!(method(&mut r.machine, deferred, 15, &[target, 0]), 0);
        let list = create_object(&mut r.machine, deferred, 114, &[0]);
        for _ in 0..2 {
            let changed = map(&mut r.machine, r.context, target, 4);
            write_value(&mut r.machine, changed.pData, 0u32);
            r.call(15, &[target, 0]);
            r.call(58, &[list, 0]);
            r.call(47, &[staging, target]);
            let output = map(&mut r.machine, r.context, staging, 1);
            for y in 0..size {
                let ptr = GuestPtr::<u32>::new(output.pData + y * output.RowPitch);
                assert_eq!(ptr.read(&r.machine.cpu).unwrap(), y + 1);
            }
            r.call(15, &[staging, 0]);
        }
    }
}

// spec: GFX-QUERY-1
#[test]
fn event_and_disjoint_queries_defer_submission_until_flush_or_getdata() {
    let mut r = Raster::new();
    let (_, view, _) = r.target(4, 28);
    let event = r.query(0, false);
    let timestamp = r.query(2, false);
    let disjoint = r.query(3, false);

    // Record a draw followed by End(Event) and Begin/End(Disjoint): neither
    // should force an immediate recording submission before Flush/GetData.
    r.clear(view, [0.25, 0.5, 0.75, 1.0]);
    r.draw(0..4, [1.0, 0.0, 0.0, 1.0]);
    r.call(27, &[disjoint]);
    r.call(28, &[event]);
    r.call(28, &[disjoint]);
    let executed_after_end = r
        .machine
        .ext
        .get::<crate::d3d11::glue::State>()
        .execution
        .as_ref()
        .unwrap()
        .recording
        .executed;
    assert_eq!(executed_after_end, 0);

    // D3D11_ASYNC_GETDATA_DONOTFLUSH (1) must return S_FALSE without flushing.
    assert_eq!(
        method(&mut r.machine, r.context, 29, &[event, DESCRIPTOR, 4, 1]),
        1
    );
    assert_eq!(
        method(
            &mut r.machine,
            r.context,
            29,
            &[disjoint, DESCRIPTOR, 16, 1]
        ),
        1
    );
    let executed_after_donotflush = r
        .machine
        .ext
        .get::<crate::d3d11::glue::State>()
        .execution
        .as_ref()
        .unwrap()
        .recording
        .executed;
    assert_eq!(executed_after_donotflush, 0);

    // Flush submits recorded work and attaches completion so DONOTFLUSH polls
    // reach S_OK once the GPU finishes.
    r.call(111, &[]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = method(&mut r.machine, r.context, 29, &[event, DESCRIPTOR, 4, 1]);
        if status == 0 {
            let value: u32 = GuestPtr::new(DESCRIPTOR).read(&r.machine.cpu).unwrap();
            assert_eq!(value, 1);
            break;
        }
        assert_eq!(status, 1);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let first_disjoint: [u64; 2] = r.query_data(disjoint);

    // Re-issuing End(Event) / End(Disjoint) + End(Timestamp) without Flush must
    // still complete via GetData(..., 0) and return consistent disjoint data.
    r.draw(0..4, [0.0, 1.0, 0.0, 1.0]);
    r.call(27, &[disjoint]);
    r.call(28, &[timestamp]);
    r.call(28, &[disjoint]);
    r.call(28, &[event]);
    assert_eq!(
        method(&mut r.machine, r.context, 29, &[event, DESCRIPTOR, 4, 1]),
        1
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = method(&mut r.machine, r.context, 29, &[event, DESCRIPTOR, 4, 0]);
        if status == 0 {
            let value: u32 = GuestPtr::new(DESCRIPTOR).read(&r.machine.cpu).unwrap();
            assert_eq!(value, 1);
            break;
        }
        assert_eq!(status, 1);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let second_disjoint: [u64; 2] = r.query_data(disjoint);
    assert_eq!(second_disjoint, first_disjoint);
    let _ts: u64 = r.query_data(timestamp);
}
