use crate::d3d9::stretch::tests::Fixture;
use adv_device::gpu::AlphaMode;

fn check_clear(primary_opaque: bool) {
    const ARGB: u32 = 21;
    const XRGB: u32 = 22;
    const WIDTH: usize = 4;
    const HEIGHT: usize = 3;
    const FULL: u32 = 0x4050_6070;
    const PARTIAL: u32 = 0x8090_a0b0;

    let mut f = Fixture::new();
    let d = f.device;
    let argb = f.render_target(WIDTH as u32, HEIGHT as u32, ARGB);
    let xrgb = f.render_target(WIDTH as u32, HEIGHT as u32, XRGB);
    let (primary, secondary) = if primary_opaque {
        (xrgb, argb)
    } else {
        (argb, xrgb)
    };
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, primary]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 1, secondary]);
    f.okay("IDirect3DDevice9::Clear", &[d, 0, 0, 1, FULL, 0, 0]);
    let rect = f.packet([1i32, 1, 3, 2]);
    f.okay("IDirect3DDevice9::Clear", &[d, 1, rect, 1, PARTIAL, 0, 0]);

    let argb = f.image(argb);
    // Normal XRGB readback substitutes opaque alpha. Read the same storage
    // with alpha enabled to verify what was actually written by Clear.
    let xrgb = f.target(xrgb).with_alpha_mode(AlphaMode::Stored).image;
    for (image, opaque) in [(argb, false), (xrgb, true)] {
        let pixels = f.pixels(&image);
        assert_eq!(pixels.len(), WIDTH * HEIGHT * 4);
        for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i % WIDTH, i / WIDTH);
            let mut expected = if (1..3).contains(&x) && y == 1 {
                PARTIAL.to_le_bytes()
            } else {
                FULL.to_le_bytes()
            };
            if opaque {
                expected[3] = 255;
            }
            assert_eq!(*pixel, expected, "opaque={opaque} pixel ({x}, {y})");
        }
    }
}

// spec: GFX-PASS-1, GFX-REC-4
#[test]
fn mrt_clear_preserves_primary_argb_alpha() {
    check_clear(false);
}

// spec: GFX-PASS-1, GFX-REC-4
#[test]
fn mrt_clear_preserves_secondary_argb_alpha() {
    check_clear(true);
}

fn check_mixed_r5g6b5_clear(primary_r5g6b5: bool) {
    const ARGB: u32 = 21;
    const R5G6B5: u32 = 23;
    const WIDTH: usize = 4;
    const HEIGHT: usize = 3;
    const COLOR: u32 = 0x4050_6070;

    let mut f = Fixture::new();
    let supports_565 =
        f.m.ext
            .get::<crate::d3d9::State>()
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.supports_color_target(adv_device::gpu::TexelFormat::B5g6r5));
    if !supports_565 {
        return;
    }
    let d = f.device;
    let argb = f.render_target(WIDTH as u32, HEIGHT as u32, ARGB);
    let r5g6b5 = f.render_target(WIDTH as u32, HEIGHT as u32, R5G6B5);
    let (primary, secondary) = if primary_r5g6b5 {
        (r5g6b5, argb)
    } else {
        (argb, r5g6b5)
    };
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, primary]);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 1, secondary]);
    f.okay("IDirect3DDevice9::Clear", &[d, 0, 0, 1, COLOR, 0, 0]);

    let argb_img = f.image(argb);
    let argb_px = f.pixels(&argb_img);
    assert!(
        argb_px
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == COLOR.to_le_bytes()),
        "primary_r5g6b5={primary_r5g6b5}: ARGB target must not be quantized to 5-6-5, got {:?}",
        &argb_px[..4]
    );

    let r5g6b5_img = f.image(r5g6b5);
    let r5g6b5_px = f.pixels(&r5g6b5_img);
    // COLOR = 0x4050_6070 -> R=0x50 (80>>3=10 -> 82), G=0x60 (96>>2=24 -> 97), B=0x70 (112>>3=14 -> 115), A=255
    let want_565 = [115u8, 97, 82, 255];
    for p in r5g6b5_px.as_chunks::<4>().0 {
        assert!(
            p[0].abs_diff(want_565[0]) <= 1
                && p[1].abs_diff(want_565[1]) <= 1
                && p[2].abs_diff(want_565[2]) <= 1
                && p[3] == 255,
            "primary_r5g6b5={primary_r5g6b5}: R5G6B5 target got {p:?}, want {want_565:?}"
        );
    }
}

// spec: GFX-PASS-1
#[test]
fn mrt_clear_quantizes_r5g6b5_per_attachment_only() {
    check_mixed_r5g6b5_clear(false);
    check_mixed_r5g6b5_clear(true);
}
