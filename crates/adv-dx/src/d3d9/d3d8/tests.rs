//! Direct3D 8 calls routed through the slots its vtables publish, over the
//! Direct3D 9 front and one GPU test device.
use super::*;
use crate::d3d9::stretch::tests::Fixture;
use adv_abi::Registry;
use adv_cpu::backend::Guest;

pub(in crate::d3d9) fn parameters() -> PresentParameters {
    PresentParameters {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        BackBufferCount: 1,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        ..PresentParameters::default()
    }
}

struct Eight(Fixture);
impl Eight {
    fn new() -> Self {
        Self(Fixture::build(
            adv_machine::ObjectLimits::default(),
            false,
            Dialect::D3D8,
        ))
    }
    /// Call `Interface::Method` through the module and name its slot uses.
    fn call(&mut self, name: &str, args: &[u32]) -> u32 {
        let (interface, method) = name.split_once("::").unwrap();
        let interface = FACES
            .iter()
            .find(|(_, eight)| *eight == interface)
            .unwrap()
            .1;
        let (module, method) = source(interface, method);
        let outcome = self.0.call_in(module, &method, args);
        self.0.finish(outcome)
    }
    fn okay(&mut self, name: &str, args: &[u32]) {
        assert_eq!(self.call(name, args), 0, "{name}");
    }
    fn packet<T: bytemuck::Pod>(&mut self, value: T) -> u32 {
        self.0.packet(value)
    }
    fn read<T: bytemuck::Pod>(&mut self, address: u32) -> T {
        GuestPtr::<T>::new(address).read(&self.0.m.cpu).unwrap()
    }
    fn device(&self) -> u32 {
        self.0.device
    }
    fn texture(&mut self, width: u32, height: u32, levels: u32, format: u32, pool: u32) -> u32 {
        let output = self.packet(0u32);
        let device = self.device();
        self.okay(
            "IDirect3DDevice8::CreateTexture",
            &[device, width, height, levels, 0, format, pool, output],
        );
        self.read(output)
    }
}

// spec: GFX-D3D8-1, GFX-FIXED-2, GFX-RES-1
#[test]
fn validate_device_accepts_fixed_texture_stage_operations() {
    let mut eight = Eight::new();
    let device = eight.device();
    let texture = eight.texture(1, 1, 1, 21, 0);
    eight.okay("IDirect3DDevice8::SetTexture", &[device, 0, texture]);
    for (op, arg2) in [(4, 2), (7, 2), (12, 1), (13, 1)] {
        eight.okay(
            "IDirect3DDevice8::SetTextureStageState",
            &[device, 0, 1, op],
        );
        eight.okay(
            "IDirect3DDevice8::SetTextureStageState",
            &[device, 0, 3, arg2],
        );
        let passes = eight.packet(0u32);
        eight.okay("IDirect3DDevice8::ValidateDevice", &[device, passes]);
        assert_eq!(eight.read::<u32>(passes), 1);
    }
}

// spec: GFX-D3D8-1
#[test]
fn every_direct3d8_slot_has_a_handler_and_shared_slots_keep_the_stack_contract() {
    let mut registry = Registry::default();
    crate::d3d9::register(&mut registry);
    for (nine, eight) in FACES {
        for signature in adv_abi::signature::com_signatures()
            .iter()
            .filter(|s| s.module == eight)
        {
            let (module, method) = source(eight, signature.name);
            assert!(
                registry.get(module, &method).is_some(),
                "{eight}::{} has no {module} handler",
                signature.name
            );
            if module == "d3d9.dll" {
                let (interface, name) = method.split_once("::").unwrap();
                assert!(interface == nine || name.ends_with("ConstantF"));
                let shared = adv_abi::signature::lookup_com(interface, name).unwrap();
                assert_eq!(shared.stack_words(), signature.stack_words(), "{method}");
                assert_eq!(shared.return_kind, signature.return_kind, "{method}");
            }
        }
    }
}

// spec: GFX-D3D8-1
#[test]
fn direct3d8_objects_answer_only_direct3d8_interfaces() {
    let mut f = Eight::new();
    let device = f.device();
    let output = f.packet(0u32);
    let iid = f.packet(IID_IDIRECT3DDEVICE8);
    f.okay("IDirect3DDevice8::QueryInterface", &[device, iid, output]);
    assert_eq!(f.read::<u32>(output), device);
    assert_eq!(f.call("IDirect3DDevice8::Release", &[device]), 1);
    let iid = f.packet(IID_DEVICE);
    assert_eq!(
        f.call("IDirect3DDevice8::QueryInterface", &[device, iid, output]),
        NO_INTERFACE
    );
    let texture = f.texture(8, 8, 1, 21, 1);
    for (iid, expected) in [
        (IID_IDIRECT3DTEXTURE8, 0),
        (IID_IDIRECT3DBASETEXTURE8, 0),
        (IID_IDIRECT3DRESOURCE8, 0),
        (resources::IID_TEXTURE, NO_INTERFACE),
    ] {
        let iid = f.packet(iid);
        assert_eq!(
            f.call("IDirect3DTexture8::QueryInterface", &[texture, iid, output]),
            expected
        );
        if expected == 0 {
            assert_eq!(f.read::<u32>(output), texture);
            assert_eq!(f.call("IDirect3DTexture8::Release", &[texture]), 1);
        }
    }
    let factory = f.packet(0u32);
    f.okay("IDirect3DDevice8::GetDirect3D", &[device, factory]);
    let factory = f.read::<u32>(factory);
    let iid = f.packet(IID_IDIRECT3D8);
    f.okay("IDirect3D8::QueryInterface", &[factory, iid, output]);
}

// spec: GFX-D3D8-3
#[test]
fn windowed_direct3d8_presents_immediately_unless_it_asks_for_copy_vsync() {
    let mut f = Eight::new();
    let parameters = |f: &mut Eight| {
        let e = super::super::stretch::tests::env(&mut f.0.m);
        device(&e, f.0.device).unwrap().chain.parameters
    };
    let created = parameters(&mut f);
    assert_eq!(created.SwapEffect, 1);
    assert_eq!(created.PresentationInterval, INTERVAL_IMMEDIATE);
    let input = f.packet(PresentParameters {
        SwapEffect: COPY_VSYNC,
        BackBufferWidth: 0,
        ..super::tests::parameters()
    });
    let device = f.device();
    f.okay("IDirect3DDevice8::Reset", &[device, input]);
    let reset = parameters(&mut f);
    assert_eq!((reset.SwapEffect, reset.PresentationInterval), (3, 1));
    let written: PresentParameters = f.read(input);
    assert_eq!(written.SwapEffect, COPY_VSYNC);
    assert_eq!(
        written.BackBufferWidth, 16,
        "the window's width completes it"
    );
    let input = f.packet(PresentParameters {
        FullScreen_PresentationInterval: 1,
        ..super::tests::parameters()
    });
    assert_eq!(f.call("IDirect3DDevice8::Reset", &[device, input]), INVALID);
}

// spec: GFX-D3D8-1
#[test]
fn direct3d8_caps_are_the_direct3d9_prefix_within_direct3d8_shader_models() {
    let mut f = Eight::new();
    set_shader_caps(
        &mut f.0.m.ext,
        ShaderCaps {
            sm2: true,
            sm3: true,
        },
    );
    let device = f.device();
    let output = f.packet(<Caps as bytemuck::Zeroable>::zeroed());
    f.okay("IDirect3DDevice8::GetDeviceCaps", &[device, output]);
    let caps: Caps = f.read(output);
    let e = super::super::stretch::tests::env(&mut f.0.m);
    let nine = capabilities::caps(&e).unwrap();
    assert_eq!(caps.DeviceType, nine.DeviceType);
    assert_eq!(caps.DevCaps, nine.DevCaps);
    assert_eq!(caps.RasterCaps, nine.RasterCaps | 0x4000);
    assert_ne!(nine.Caps2 & capabilities::CAN_AUTOGEN_MIPMAP, 0);
    assert_eq!(
        caps.Caps2,
        (nine.Caps2 & !capabilities::CAN_AUTOGEN_MIPMAP) | 0x8_0000
    );
    assert_eq!(
        (
            caps.VertexShaderVersion,
            caps.MaxVertexShaderConst,
            caps.PixelShaderVersion
        ),
        (0xfffe_0101, 96, 0xffff_0104)
    );
    assert_eq!(caps.MaxPixelShaderValue, nine.PixelShader1xMaxValue);
}

// spec: GFX-D3D8-1
#[test]
fn direct3d8_level_descriptions_carry_their_size() {
    let mut f = Eight::new();
    let output = f.packet(SurfaceDesc::default());
    for (format, width, height, sizes) in [
        (21, 64, 32, &[8192, 2048, 512, 128, 32, 8, 4][..]),
        (format::DXT1, 64, 64, &[2048, 512, 128, 32, 8, 8, 8][..]),
        // A 15-texel R5G6B5 row reports a 32-byte pitch.
        (23, 30, 10, &[600, 160][..]),
    ] {
        let levels = if format == 23 { 2 } else { 0 };
        let texture = f.texture(width, height, levels, format, 1);
        for (level, &size) in sizes.iter().enumerate() {
            f.okay(
                "IDirect3DTexture8::GetLevelDesc",
                &[texture, level as u32, output],
            );
            let desc: SurfaceDesc = f.read(output);
            assert_eq!((desc.Format, desc.Size), (format, size), "level {level}");
        }
        assert_eq!(f.call("IDirect3DTexture8::Release", &[texture]), 0);
    }
}

impl Eight {
    fn references(&mut self) -> u32 {
        let device = self.device();
        self.call("IDirect3DDevice8::AddRef", &[device]);
        self.call("IDirect3DDevice8::Release", &[device])
    }
    fn words(&mut self, words: &[u32]) -> u32 {
        let address = self.packet([0u32; 32]);
        for (i, word) in words.iter().enumerate() {
            self.0
                .m
                .cpu
                .write_u32(address + i as u32 * 4, *word)
                .unwrap();
        }
        address
    }
    fn get(&mut self, name: &str, args: &[u32]) -> u32 {
        let output = self.packet(0xdead_beefu32);
        let mut args = args.to_vec();
        args.push(output);
        self.okay(name, &args);
        self.read(output)
    }
}
const DECLARATION: [u32; 3] = [0x2000_0000, 0x4002_0000, u32::MAX];
const VERTEX_SHADER: [u32; 5] = [0xfffe_0101, 1, 0xc00f_0000, 0x90e4_0000, 0xffff];
const PIXEL_SHADER: [u32; 5] = [0xffff_0101, 1, 0x800f_0000, 0x90e4_0000, 0xffff];

// spec: GFX-D3D8-2
#[test]
fn shader_handles_bind_declarations_without_referencing_the_device() {
    let mut f = Eight::new();
    set_shader_caps(
        &mut f.0.m.ext,
        ShaderCaps {
            sm2: true,
            sm3: false,
        },
    );
    let device = f.device();
    let references = f.references();
    let declaration = f.words(&DECLARATION);
    let function = f.words(&VERTEX_SHADER);
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateVertexShader",
        &[device, declaration, 0, output, 0],
    );
    let fixed = f.read::<u32>(output);
    f.okay(
        "IDirect3DDevice8::CreateVertexShader",
        &[device, declaration, function, output, 0],
    );
    let programmable = f.read::<u32>(output);
    let pixel = f.words(&PIXEL_SHADER);
    f.okay(
        "IDirect3DDevice8::CreatePixelShader",
        &[device, pixel, output],
    );
    let pixel = f.read::<u32>(output);
    assert_eq!((fixed & 1, programmable & 1), (1, 1));
    assert_eq!(
        f.references(),
        references,
        "handles hold no device reference"
    );

    f.okay("IDirect3DDevice8::SetVertexShader", &[device, programmable]);
    assert_eq!(
        f.get("IDirect3DDevice8::GetVertexShader", &[device]),
        programmable
    );
    f.okay("IDirect3DDevice8::SetVertexShader", &[device, fixed]);
    assert_eq!(f.get("IDirect3DDevice8::GetVertexShader", &[device]), fixed);
    f.okay("IDirect3DDevice8::SetVertexShader", &[device, 0x142]);
    assert_eq!(f.get("IDirect3DDevice8::GetVertexShader", &[device]), 0x142);
    assert_eq!(
        f.call("IDirect3DDevice8::SetVertexShader", &[device, 0x77]),
        INVALID
    );

    f.okay("IDirect3DDevice8::SetPixelShader", &[device, pixel]);
    assert_eq!(f.get("IDirect3DDevice8::GetPixelShader", &[device]), pixel);
    assert_eq!(f.references(), references);

    let size = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::GetVertexShaderFunction",
        &[device, programmable, 0, size],
    );
    assert_eq!(f.read::<u32>(size), 20);
    let copy = f.packet([0u32; 5]);
    f.okay(
        "IDirect3DDevice8::GetVertexShaderFunction",
        &[device, programmable, copy, size],
    );
    assert_eq!(f.read::<[u32; 5]>(copy), VERTEX_SHADER);
    f.okay(
        "IDirect3DDevice8::GetVertexShaderDeclaration",
        &[device, fixed, 0, size],
    );
    assert_eq!(f.read::<u32>(size), 12);

    for (delete, handle) in [
        ("IDirect3DDevice8::DeleteVertexShader", fixed),
        ("IDirect3DDevice8::DeleteVertexShader", programmable),
        ("IDirect3DDevice8::DeletePixelShader", pixel),
    ] {
        f.okay(delete, &[device, handle]);
        assert_eq!(f.call(delete, &[device, handle]), INVALID);
    }
    assert_eq!(
        f.call("IDirect3DDevice8::SetVertexShader", &[device, fixed]),
        INVALID
    );
    f.okay("IDirect3DDevice8::SetVertexShader", &[device, 0x142]);
    f.okay("IDirect3DDevice8::SetPixelShader", &[device, 0]);
    assert_eq!(f.references(), references);
}

// spec: GFX-D3D8-2, GFX-D3D8-3
#[test]
fn state_blocks_last_until_deleted_or_reset_and_shader_handles_outlive_reset() {
    let mut f = Eight::new();
    set_shader_caps(
        &mut f.0.m.ext,
        ShaderCaps {
            sm2: true,
            sm3: false,
        },
    );
    let device = f.device();
    let references = f.references();
    f.okay("IDirect3DDevice8::SetRenderState", &[device, 47, 3]);
    let token = f.get("IDirect3DDevice8::CreateStateBlock", &[device, 1]);
    assert_ne!(token, 0);
    assert_eq!(
        f.references(),
        references,
        "tokens hold no device reference"
    );
    f.okay("IDirect3DDevice8::BeginStateBlock", &[device]);
    f.okay("IDirect3DDevice8::SetRenderState", &[device, 47, 5]);
    let recorded = f.get("IDirect3DDevice8::EndStateBlock", &[device]);
    f.okay("IDirect3DDevice8::SetRenderState", &[device, 47, 0]);
    f.okay("IDirect3DDevice8::ApplyStateBlock", &[device, recorded]);
    assert_eq!(f.get("IDirect3DDevice8::GetRenderState", &[device, 47]), 5);
    f.okay("IDirect3DDevice8::DeleteStateBlock", &[device, recorded]);
    // Windows applies a deleted token as a no-op.
    f.okay("IDirect3DDevice8::ApplyStateBlock", &[device, recorded]);
    assert_eq!(f.get("IDirect3DDevice8::GetRenderState", &[device, 47]), 5);
    assert_eq!(
        f.call("IDirect3DDevice8::DeleteStateBlock", &[device, recorded]),
        INVALID
    );

    let declaration = f.words(&DECLARATION);
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateVertexShader",
        &[device, declaration, 0, output, 0],
    );
    let shader = f.read::<u32>(output);
    // Reset releases the remaining blocks; shader handles survive it.
    let input = f.packet(super::tests::parameters());
    f.okay("IDirect3DDevice8::Reset", &[device, input]);
    assert_eq!(f.references(), references);
    f.okay("IDirect3DDevice8::ApplyStateBlock", &[device, token]);
    assert_eq!(f.get("IDirect3DDevice8::GetRenderState", &[device, 47]), 0);
    assert_eq!(
        f.call("IDirect3DDevice8::DeleteStateBlock", &[device, token]),
        INVALID
    );
    f.okay("IDirect3DDevice8::SetVertexShader", &[device, shader]);
    f.okay("IDirect3DDevice8::DeleteVertexShader", &[device, shader]);
    assert_eq!(f.references(), references);
}

// spec: GFX-D3D8-3
#[test]
fn reset_with_a_default_buffer_outstanding_reports_the_device_lost() {
    let mut f = Eight::new();
    let device = f.device();
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateVertexBuffer",
        &[device, 64, 8, 0, 0, output],
    );
    let buffer = f.read::<u32>(output);
    let input = f.packet(super::tests::parameters());
    assert_eq!(
        f.call("IDirect3DDevice8::Reset", &[device, input]),
        DEVICE_LOST
    );
    assert_eq!(
        f.call("IDirect3DDevice8::TestCooperativeLevel", &[device]),
        DEVICE_NOT_RESET
    );
    assert_eq!(f.call("IDirect3DVertexBuffer8::Release", &[buffer]), 0);
    f.okay("IDirect3DDevice8::Reset", &[device, input]);
}

// spec: GFX-D3D8-4
#[test]
fn indices_carry_the_base_vertex_into_state_blocks() {
    let mut f = Eight::new();
    let device = f.device();
    let output = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateIndexBuffer",
        &[device, 12, 8, 101, 1, output],
    );
    let buffer = f.read::<u32>(output);
    f.okay("IDirect3DDevice8::SetIndices", &[device, buffer, 5]);
    let token = f.get("IDirect3DDevice8::CreateStateBlock", &[device, 1]);
    f.okay("IDirect3DDevice8::SetIndices", &[device, buffer, 9]);
    let base = f.packet(0u32);
    f.okay("IDirect3DDevice8::GetIndices", &[device, output, base]);
    assert_eq!((f.read::<u32>(output), f.read::<u32>(base)), (buffer, 9));
    f.call("IDirect3DIndexBuffer8::Release", &[buffer]);
    f.okay("IDirect3DDevice8::ApplyStateBlock", &[device, token]);
    f.okay("IDirect3DDevice8::GetIndices", &[device, output, base]);
    assert_eq!(f.read::<u32>(base), 5);
    f.call("IDirect3DIndexBuffer8::Release", &[buffer]);
}

// spec: GFX-D3D8-4
#[test]
fn retired_states_keep_their_direct3d8_meaning() {
    let mut f = Eight::new();
    let device = f.device();
    for (state, value) in [(10, 0), (30, 0), (40, 0), (47, 0), (164, 1f32.to_bits())] {
        assert_eq!(
            f.get("IDirect3DDevice8::GetRenderState", &[device, state]),
            value
        );
    }
    // POINTSIZE_MIN starts at 0, and DEBUGMONITORTOKEN reads nothing.
    assert_eq!(f.get("IDirect3DDevice8::GetRenderState", &[device, 155]), 0);
    assert_eq!(
        f.get("IDirect3DDevice8::GetRenderState", &[device, 165]),
        0xdead_beef
    );
    assert_eq!(
        f.call("IDirect3DDevice8::SetRenderState", &[device, 47, 17]),
        INVALID
    );
    assert_eq!(
        f.call("IDirect3DDevice8::SetRenderState", &[device, 40, 1]),
        UNAVAILABLE
    );
    // ADDRESSU is a sampler state in Direct3D 9.
    f.okay(
        "IDirect3DDevice8::SetTextureStageState",
        &[device, 1, 13, 3],
    );
    assert_eq!(
        f.get("IDirect3DDevice8::GetTextureStageState", &[device, 1, 13]),
        3
    );
    let e = super::super::stretch::tests::env(&mut f.0.m);
    let hot = device_ref(&e, device).hot.borrow();
    assert_eq!(fixed::sampler_value(&hot.fixed, 1, 1), Some(3));
    drop(hot);
    // ZBIAS steps follow the bound depth format.
    let surface = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateDepthStencilSurface",
        &[device, 16, 12, 80, 0, surface],
    );
    let surface = f.read::<u32>(surface);
    f.okay("IDirect3DDevice8::SetRenderTarget", &[device, 0, surface]);
    let e = super::super::stretch::tests::env(&mut f.0.m);
    assert_eq!(
        device_ref(&e, device).hot.borrow().zbias_scale,
        Some(1. / 65535.)
    );
    f.okay("IDirect3DDevice8::SetRenderTarget", &[device, 0, 0]);
    let e = super::super::stretch::tests::env(&mut f.0.m);
    assert_eq!(device_ref(&e, device).hot.borrow().zbias_scale, None);
    f.call("IDirect3DSurface8::Release", &[surface]);
}
fn device_ref<'a>(env: &'a Env<'_>, pointer: u32) -> &'a Device {
    device(env, pointer).unwrap()
}

impl Eight {
    fn image(&mut self, bytes: impl Fn(u32) -> u8) -> u32 {
        let device = self.device();
        let output = self.packet(0u32);
        self.okay(
            "IDirect3DDevice8::CreateImageSurface",
            &[device, 4, 4, 21, output],
        );
        let surface = self.read(output);
        let pixels: Vec<u8> = (0..64).map(&bytes).collect();
        self.fill(surface, &pixels);
        surface
    }
    /// The 4x4 A8R8G8B8 surface's bytes, row after row.
    fn pixels(&mut self, surface: u32) -> Vec<u8> {
        let locked = self.packet([0u32; 2]);
        self.okay("IDirect3DSurface8::LockRect", &[surface, locked, 0, 0x10]);
        let [pitch, bits] = self.read::<[u32; 2]>(locked);
        let mut pixels = vec![0; 64];
        for row in 0..4 {
            self.0
                .m
                .cpu
                .read(bits + row * pitch, &mut pixels[row as usize * 16..][..16])
                .unwrap();
        }
        self.okay("IDirect3DSurface8::UnlockRect", &[surface]);
        pixels
    }
    fn fill(&mut self, surface: u32, pixels: &[u8]) {
        let locked = self.packet([0u32; 2]);
        self.okay("IDirect3DSurface8::LockRect", &[surface, locked, 0, 0]);
        let [pitch, bits] = self.read::<[u32; 2]>(locked);
        for row in 0..4 {
            self.0
                .m
                .cpu
                .write(bits + row * pitch, &pixels[row as usize * 16..][..16])
                .unwrap();
        }
        self.okay("IDirect3DSurface8::UnlockRect", &[surface]);
    }
}

// spec: GFX-D3D8-5
#[test]
fn copy_rects_copies_rows_between_lockable_surfaces() {
    let mut f = Eight::new();
    let device = f.device();
    let source = f.image(|i| i as u8 + 1);
    let destination = f.image(|_| 0);
    // Two texels of row 1 land at (0, 2); a missing point array would keep
    // each rectangle's own corner.
    let rect = f.packet([1i32, 1, 3, 2]);
    let point = f.packet([0i32, 2]);
    f.okay(
        "IDirect3DDevice8::CopyRects",
        &[device, source, rect, 1, destination, point],
    );
    let mut expected = vec![0; 64];
    expected[32..40].copy_from_slice(&f.pixels(source)[20..28]);
    assert_eq!(f.pixels(destination), expected);

    // A whole copy into a managed texture level.
    let texture = f.texture(4, 4, 1, 21, 1);
    let level = f.packet(0u32);
    f.okay("IDirect3DTexture8::GetSurfaceLevel", &[texture, 0, level]);
    let level = f.read::<u32>(level);
    f.okay(
        "IDirect3DDevice8::CopyRects",
        &[device, source, 0, 0, level, 0],
    );
    let whole = f.pixels(source);
    assert_eq!(f.pixels(level), whole);

    // Formats must match and a whole copy names one rectangle at most.
    let other = f.packet(0u32);
    f.okay(
        "IDirect3DDevice8::CreateImageSurface",
        &[device, 4, 4, 22, other],
    );
    let other = f.read::<u32>(other);
    assert_eq!(
        f.call(
            "IDirect3DDevice8::CopyRects",
            &[device, source, 0, 0, other, 0]
        ),
        INVALID
    );
    assert_eq!(
        f.call(
            "IDirect3DDevice8::CopyRects",
            &[device, source, 0, 2, destination, 0]
        ),
        INVALID
    );
    let outside = f.packet([3i32, 3, 5, 4]);
    assert_eq!(
        f.call(
            "IDirect3DDevice8::CopyRects",
            &[device, source, outside, 1, destination, 0]
        ),
        INVALID
    );
    for surface in [source, destination, level, other] {
        f.call("IDirect3DSurface8::Release", &[surface]);
    }
    f.call("IDirect3DTexture8::Release", &[texture]);
}

// spec: GFX-D3D8-1
#[test]
fn compressed_textures_need_whole_blocks_at_the_top_level() {
    let mut f = Eight::new();
    let device = f.device();
    let output = f.packet(0u32);
    assert_eq!(
        f.call(
            "IDirect3DDevice8::CreateTexture",
            &[device, 6, 6, 0, 0, format::DXT5, 1, output]
        ),
        INVALID
    );
}

// spec: GFX-SWAP-1, GFX-D3D8-1
#[test]
fn d3d8_additional_swap_chain_exposes_swap_chain8_and_back_buffer() {
    let mut f = Eight::new();
    let device = f.device();
    let output = f.packet(0u32);
    let params = f.packet(PresentParameters {
        BackBufferWidth: 8,
        BackBufferHeight: 6,
        BackBufferFormat: 22,
        BackBufferCount: 1,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        ..PresentParameters::default()
    });
    f.okay(
        "IDirect3DDevice8::CreateAdditionalSwapChain",
        &[device, params, output],
    );
    let chain = f.read::<u32>(output);
    f.okay("IDirect3DSwapChain8::GetBackBuffer", &[chain, 0, 0, output]);
    let back = f.read::<u32>(output);
    assert_ne!(back, 0);
    assert_eq!(f.call("IDirect3DSurface8::Release", &[back]), 0);
    assert_eq!(f.call("IDirect3DSwapChain8::Release", &[chain]), 0);
}
