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
