use super::super::stretch::tests::{Fixture, STACK, env};
use super::*;
use adv_cpu::backend::{Guest, Reg};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    frame: [u32; 2],
    target: [i32; 4],
    constriction: [i32; 2],
    flags: u32,
    /// Cr, Cb, Y, Alpha.
    background: [u16; 4],
    rest: [u32; 19],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Sample {
    times: [u32; 4],
    format: u32,
    surface: u32,
    source: [i32; 4],
    destination: [i32; 4],
    rest: [u32; 18],
}

fn params(target: [i32; 4], background: [u16; 4]) -> Params {
    Params {
        target,
        background,
        ..bytemuck::Zeroable::zeroed()
    }
}

fn sample(surface: u32, source: [i32; 4], destination: [i32; 4]) -> Sample {
    Sample {
        surface,
        source,
        destination,
        ..bytemuck::Zeroable::zeroed()
    }
}

/// The result of a blit, or `None` when the front declines it.
fn blit(f: &mut Fixture, target: u32, params: Params, samples: &[Sample]) -> Option<u32> {
    let params = f.packet(params);
    let mut list = [sample(0, [0; 4], [0; 4]); 3];
    list[..samples.len()].copy_from_slice(samples);
    let list = f.packet(list);
    f.m.cpu.set_reg(Reg::Esp, STACK);
    for (index, value) in [0, 0, target, params, list, samples.len() as u32, 0]
        .into_iter()
        .enumerate()
    {
        f.m.cpu.write_u32(STACK + index as u32 * 4, value).unwrap();
    }
    let outcome = process(&mut env(&mut f.m))?;
    Some(f.finish(outcome))
}

/// Black in studio range, opaque.
const BLACK: [u16; 4] = [0x8000, 0x8000, 0x1000, 0xffff];

// spec: GFX-COPY-5, NAT-BODY-23
#[test]
fn video_blits_fill_the_background_and_scale_clipped_samples_into_plain_surfaces() {
    let mut f = Fixture::new();
    let source = f.surface(2, 2, 22, 0);
    let target = f.surface(8, 8, 22, 0);
    let device = f.device;
    f.okay(
        "IDirect3DDevice9::ColorFill",
        &[device, source, 0, 0xffff0000],
    );
    f.okay(
        "IDirect3DDevice9::ColorFill",
        &[device, target, 0, 0xff0000ff],
    );
    // The first sample is clipped by the target rectangle and the second lies
    // outside it. White background, row 0 and column 0 stay untouched.
    let white = [0x8000, 0x8000, 0xeb00, 0xffff];
    let samples = [
        sample(source, [0, 0, 2, 2], [4, 1, 12, 9]),
        sample(source, [0, 0, 2, 2], [0, 0, 1, 1]),
    ];
    assert_eq!(
        blit(&mut f, target, params([1, 1, 8, 8], white), &samples),
        Some(0)
    );
    let image = f.image(target);
    let pixels = f.pixels(&image);
    let at = |x: usize, y: usize| <[u8; 3]>::try_from(&pixels[(y * 8 + x) * 4..][..3]).unwrap();
    assert_eq!(at(0, 0), [255, 0, 0]);
    assert_eq!(at(7, 0), [255, 0, 0]);
    assert_eq!(at(0, 7), [255, 0, 0]);
    assert_eq!(at(1, 1), [255; 3]);
    assert_eq!(at(3, 7), [255; 3]);
    assert_eq!(at(4, 1), [0, 0, 255]);
    assert_eq!(at(7, 7), [0, 0, 255]);
}

// spec: NAT-BODY-23
#[test]
fn clipping_a_sample_keeps_its_scale() {
    let mut f = Fixture::new();
    let source = f.surface(2, 1, 22, 0);
    let target = f.surface(4, 1, 22, 0);
    let device = f.device;
    let halves = [(0, 0xffff0000), (1, 0xff0000ff)];
    for (left, color) in halves {
        let half = f.packet([left, 0, left + 1, 1]);
        f.okay(
            "IDirect3DDevice9::ColorFill",
            &[device, source, half, color],
        );
    }
    // Eight pixels wide, of which the target shows the middle four.
    let samples = [sample(source, [0, 0, 2, 1], [-2, 0, 6, 1])];
    assert_eq!(
        blit(&mut f, target, params([0, 0, 4, 1], BLACK), &samples),
        Some(0)
    );
    let image = f.image(target);
    let pixels = f.pixels(&image);
    let (red, blue) = ([0, 0, 255, 255], [255, 0, 0, 255]);
    assert_eq!(pixels, [red, red, blue, blue].concat());

    let samples = [sample(source, [0, 0, 2, 1], [0, 0, 8, 1])];
    assert_eq!(
        blit(&mut f, target, params([0, 0, 4, 1], BLACK), &samples),
        Some(0)
    );
    let pixels = f.pixels(&image);
    assert_eq!(pixels, [red; 4].concat());
}

// spec: NAT-BODY-23
#[test]
fn a_failed_sample_keeps_the_rest_of_the_blit() {
    let mut f = Fixture::new();
    let source = f.surface(2, 2, 22, 0);
    let target = f.surface(4, 4, 22, 0);
    let device = f.device;
    f.okay(
        "IDirect3DDevice9::ColorFill",
        &[device, source, 0, 0xff00ff00],
    );
    let samples = [
        sample(source, [0, 0, 9, 9], [0, 0, 2, 4]),
        sample(source, [0, 0, 2, 2], [2, 0, 4, 4]),
    ];
    assert_eq!(
        blit(&mut f, target, params([0, 0, 4, 4], BLACK), &samples),
        Some(0)
    );
    let image = f.image(target);
    let pixels = f.pixels(&image);
    assert_eq!(pixels[..3], [0; 3]);
    assert_eq!(pixels[12..15], [0, 255, 0]);
}

// spec: NAT-BODY-23
#[test]
fn translucent_backgrounds_fail_and_foreign_surfaces_are_declined() {
    let mut f = Fixture::new();
    let source = f.surface(2, 2, 22, 0);
    let target = f.surface(4, 4, 22, 0);
    let whole = params([0, 0, 4, 4], BLACK);
    let mut translucent = whole;
    translucent.background[3] = 0x8000;
    assert_eq!(blit(&mut f, target, translucent, &[]), Some(E_INVALIDARG));
    let submitted = f.submissions();
    let foreign = f.packet(0u32);
    assert_eq!(blit(&mut f, foreign, whole, &[]), None);
    let good = sample(source, [0, 0, 2, 2], [0, 0, 4, 4]);
    let bad = sample(foreign, [0, 0, 2, 2], [0, 0, 4, 4]);
    assert_eq!(blit(&mut f, target, whole, &[good, bad]), None);
    assert_eq!(f.submissions(), submitted);
}

#[test]
fn backgrounds_convert_from_studio_range_and_saturate() {
    assert_eq!(background(0x1000, 0x8000, 0x8000), 0xff000000);
    assert_eq!(background(0xeb00, 0x8000, 0x8000), 0xffffffff);
    assert_eq!(background(0, 0x8000, 0x8000), 0xff000000);
    assert_eq!(background(0xff00, 0x8000, 0x8000), 0xffffffff);
}

// spec: GFX-COPY-4, GFX-COPY-5, NAT-BODY-23
#[test]
fn planar_video_surfaces_preserve_their_planes_and_convert_for_the_processor() {
    let mut f = Fixture::new();
    let target = f.surface(4, 2, 22, 0);
    // Two red pixels followed by two blue ones, with distinct U and V planes.
    for (fourcc, chroma) in [
        (*b"I420", [90, 240, 240, 110]),
        (*b"IYUV", [90, 240, 240, 110]),
        (*b"YV12", [240, 110, 90, 240]),
        (*b"NV12", [90, 240, 240, 110]),
    ] {
        let format = u32::from_le_bytes(fourcc);
        let desc = f.packet([4u32, 2, 0, format]);
        assert!(supports_input(&env(&mut f.m), desc).is_some());
        let source = f.surface(4, 2, format, 0);
        let lock = f.lock(source, 0, 0);
        assert_eq!(lock.Pitch, 4);
        let mut bytes = [81, 81, 41, 41, 81, 81, 41, 41, 0, 0, 0, 0];
        bytes[8..].copy_from_slice(&chroma);
        f.m.cpu.write(lock.pBits, &bytes).unwrap();
        f.okay("IDirect3DSurface9::UnlockRect", &[source]);
        let rect = [0, 0, 4, 2];
        assert_eq!(
            blit(
                &mut f,
                target,
                params(rect, BLACK),
                &[sample(source, rect, rect)]
            ),
            Some(0)
        );
        let image = f.image(target);
        let pixels = f.pixels(&image);
        for row in pixels.as_chunks::<16>().0 {
            assert!(row[2] >= 253 && row[0] <= 2, "{fourcc:?} {row:?}");
            assert!(row[8] >= 253 && row[10] <= 2, "{fourcc:?} {row:?}");
        }
        let lock = f.lock(source, 0, 0x10);
        let mut returned = [0; 12];
        f.m.cpu.read(lock.pBits, &mut returned).unwrap();
        assert_eq!(returned, bytes);
        f.okay("IDirect3DSurface9::UnlockRect", &[source]);
    }
}
