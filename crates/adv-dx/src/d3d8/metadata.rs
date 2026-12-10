use super::Kind;

pub(super) struct Interface {
    pub kind: Kind,
    pub name: &'static str,
    pub iid: [u8; 16],
    pub methods: &'static [Method],
}

pub(super) struct Method {
    pub name: &'static str,
    /// Win32 stack arguments, including the COM `this` pointer.
    pub argc: u8,
}

macro_rules! methods {
    ($($name:literal => $argc:literal),* $(,)?) => { &[$(Method { name: $name, argc: $argc }),*] };
}

// IID bytes use the little-endian in-memory representation of DEFINE_GUID.
pub(super) const INTERFACES: &[Interface] = &[
    Interface {
        kind: Kind::Factory,
        name: "IDirect3D8",
        iid: [
            0xda, 0xe8, 0xd9, 0x1d, 0x77, 0x1c, 0x40, 0x4d, 0xb0, 0xcf, 0x98, 0xfe, 0xfd, 0xff,
            0x95, 0x12,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "RegisterSoftwareDevice" => 2,
        "GetAdapterCount" => 1,
        "GetAdapterIdentifier" => 4,
        "GetAdapterModeCount" => 2,
        "EnumAdapterModes" => 4,
        "GetAdapterDisplayMode" => 3,
        "CheckDeviceType" => 6,
        "CheckDeviceFormat" => 7,
        "CheckDeviceMultiSampleType" => 6,
        "CheckDepthStencilMatch" => 6,
        "GetDeviceCaps" => 4,
        "GetAdapterMonitor" => 2,
        "CreateDevice" => 7,
        ],
    },
    Interface {
        kind: Kind::Device,
        name: "IDirect3DDevice8",
        iid: [
            0xdf, 0xe5, 0x85, 0x73, 0xe8, 0x8f, 0xd5, 0x41, 0x86, 0xb6, 0xd7, 0xb4, 0x85, 0x47,
            0xb6, 0xcf,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "TestCooperativeLevel" => 1,
        "GetAvailableTextureMem" => 1,
        "ResourceManagerDiscardBytes" => 2,
        "GetDirect3D" => 2,
        "GetDeviceCaps" => 2,
        "GetDisplayMode" => 2,
        "GetCreationParameters" => 2,
        "SetCursorProperties" => 4,
        "SetCursorPosition" => 4,
        "ShowCursor" => 2,
        "CreateAdditionalSwapChain" => 3,
        "Reset" => 2,
        "Present" => 5,
        "GetBackBuffer" => 4,
        "GetRasterStatus" => 2,
        "SetGammaRamp" => 3,
        "GetGammaRamp" => 2,
        "CreateTexture" => 8,
        "CreateVolumeTexture" => 9,
        "CreateCubeTexture" => 7,
        "CreateVertexBuffer" => 6,
        "CreateIndexBuffer" => 6,
        "CreateRenderTarget" => 7,
        "CreateDepthStencilSurface" => 6,
        "CreateImageSurface" => 5,
        "CopyRects" => 6,
        "UpdateTexture" => 3,
        "GetFrontBuffer" => 2,
        "SetRenderTarget" => 3,
        "GetRenderTarget" => 2,
        "GetDepthStencilSurface" => 2,
        "BeginScene" => 1,
        "EndScene" => 1,
        "Clear" => 7,
        "SetTransform" => 3,
        "GetTransform" => 3,
        "MultiplyTransform" => 3,
        "SetViewport" => 2,
        "GetViewport" => 2,
        "SetMaterial" => 2,
        "GetMaterial" => 2,
        "SetLight" => 3,
        "GetLight" => 3,
        "LightEnable" => 3,
        "GetLightEnable" => 3,
        "SetClipPlane" => 3,
        "GetClipPlane" => 3,
        "SetRenderState" => 3,
        "GetRenderState" => 3,
        "BeginStateBlock" => 1,
        "EndStateBlock" => 2,
        "ApplyStateBlock" => 2,
        "CaptureStateBlock" => 2,
        "DeleteStateBlock" => 2,
        "CreateStateBlock" => 3,
        "SetClipStatus" => 2,
        "GetClipStatus" => 2,
        "GetTexture" => 3,
        "SetTexture" => 3,
        "GetTextureStageState" => 4,
        "SetTextureStageState" => 4,
        "ValidateDevice" => 2,
        "GetInfo" => 4,
        "SetPaletteEntries" => 3,
        "GetPaletteEntries" => 3,
        "SetCurrentTexturePalette" => 2,
        "GetCurrentTexturePalette" => 2,
        "DrawPrimitive" => 4,
        "DrawIndexedPrimitive" => 6,
        "DrawPrimitiveUP" => 5,
        "DrawIndexedPrimitiveUP" => 9,
        "ProcessVertices" => 6,
        "CreateVertexShader" => 5,
        "SetVertexShader" => 2,
        "GetVertexShader" => 2,
        "DeleteVertexShader" => 2,
        "SetVertexShaderConstant" => 4,
        "GetVertexShaderConstant" => 4,
        "GetVertexShaderDeclaration" => 4,
        "GetVertexShaderFunction" => 4,
        "SetStreamSource" => 4,
        "GetStreamSource" => 4,
        "SetIndices" => 3,
        "GetIndices" => 3,
        "CreatePixelShader" => 3,
        "SetPixelShader" => 2,
        "GetPixelShader" => 2,
        "DeletePixelShader" => 2,
        "SetPixelShaderConstant" => 4,
        "GetPixelShaderConstant" => 4,
        "GetPixelShaderFunction" => 4,
        "DrawRectPatch" => 4,
        "DrawTriPatch" => 4,
        "DeletePatch" => 2,
        ],
    },
    Interface {
        kind: Kind::Texture,
        name: "IDirect3DTexture8",
        iid: [
            0x75, 0xd5, 0xcd, 0xe4, 0x66, 0x28, 0x01, 0x4f, 0xb1, 0x2e, 0x7e, 0xec, 0xe1, 0xec,
            0x93, 0x58,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "SetPriority" => 2,
        "GetPriority" => 1,
        "PreLoad" => 1,
        "GetType" => 1,
        "SetLOD" => 2,
        "GetLOD" => 1,
        "GetLevelCount" => 1,
        "GetLevelDesc" => 3,
        "GetSurfaceLevel" => 3,
        "LockRect" => 5,
        "UnlockRect" => 2,
        "AddDirtyRect" => 2,
        ],
    },
    Interface {
        kind: Kind::CubeTexture,
        name: "IDirect3DCubeTexture8",
        iid: [
            0x68, 0xb9, 0xe5, 0x3e, 0xca, 0x2a, 0x34, 0x4c, 0x8b, 0xb5, 0x7e, 0x0c, 0x3d, 0x19,
            0xb7, 0x50,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "SetPriority" => 2,
        "GetPriority" => 1,
        "PreLoad" => 1,
        "GetType" => 1,
        "SetLOD" => 2,
        "GetLOD" => 1,
        "GetLevelCount" => 1,
        "GetLevelDesc" => 3,
        "GetCubeMapSurface" => 4,
        "LockRect" => 6,
        "UnlockRect" => 3,
        "AddDirtyRect" => 3,
        ],
    },
    Interface {
        kind: Kind::VolumeTexture,
        name: "IDirect3DVolumeTexture8",
        iid: [
            0xfa, 0xaa, 0x8a, 0x4b, 0x0f, 0x14, 0xba, 0x42, 0x91, 0x31, 0x59, 0x7e, 0xaf, 0xaa,
            0x2e, 0xad,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "SetPriority" => 2,
        "GetPriority" => 1,
        "PreLoad" => 1,
        "GetType" => 1,
        "SetLOD" => 2,
        "GetLOD" => 1,
        "GetLevelCount" => 1,
        "GetLevelDesc" => 3,
        "GetVolumeLevel" => 3,
        "LockBox" => 5,
        "UnlockBox" => 2,
        "AddDirtyBox" => 2,
        ],
    },
    Interface {
        kind: Kind::Surface,
        name: "IDirect3DSurface8",
        iid: [
            0xca, 0xeb, 0x6e, 0xb9, 0x26, 0xb3, 0xa5, 0x4e, 0x88, 0x2f, 0x2f, 0xf5, 0xba, 0xe0,
            0x21, 0xdd,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "GetContainer" => 3,
        "GetDesc" => 2,
        "LockRect" => 4,
        "UnlockRect" => 1,
        ],
    },
    Interface {
        kind: Kind::Volume,
        name: "IDirect3DVolume8",
        iid: [
            0xf5, 0x49, 0x73, 0xbd, 0xf1, 0x14, 0xe4, 0x42, 0x9c, 0x79, 0x97, 0x23, 0x80, 0xdb,
            0x40, 0xc0,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "GetContainer" => 3,
        "GetDesc" => 2,
        "LockBox" => 4,
        "UnlockBox" => 1,
        ],
    },
    Interface {
        kind: Kind::VertexBuffer,
        name: "IDirect3DVertexBuffer8",
        iid: [
            0xc7, 0xea, 0xee, 0x8a, 0xf9, 0x05, 0xd4, 0x44, 0xb5, 0x91, 0x00, 0x0b, 0x0d, 0xf1,
            0xcb, 0x95,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "SetPriority" => 2,
        "GetPriority" => 1,
        "PreLoad" => 1,
        "GetType" => 1,
        "Lock" => 5,
        "Unlock" => 1,
        "GetDesc" => 2,
        ],
    },
    Interface {
        kind: Kind::IndexBuffer,
        name: "IDirect3DIndexBuffer8",
        iid: [
            0x9a, 0x9c, 0x68, 0x0e, 0x3d, 0x05, 0xa0, 0x44, 0x9d, 0x92, 0xdb, 0x0e, 0x3d, 0x75,
            0x0f, 0x86,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "GetDevice" => 2,
        "SetPrivateData" => 5,
        "GetPrivateData" => 4,
        "FreePrivateData" => 2,
        "SetPriority" => 2,
        "GetPriority" => 1,
        "PreLoad" => 1,
        "GetType" => 1,
        "Lock" => 5,
        "Unlock" => 1,
        "GetDesc" => 2,
        ],
    },
    Interface {
        kind: Kind::SwapChain,
        name: "IDirect3DSwapChain8",
        iid: [
            0x8b, 0x08, 0x8c, 0x92, 0xb9, 0x76, 0x6b, 0x4c, 0xa5, 0x36, 0xa5, 0x90, 0x85, 0x38,
            0x76, 0xcd,
        ],
        methods: methods![
        "QueryInterface" => 3,
        "AddRef" => 1,
        "Release" => 1,
        "Present" => 5,
        "GetBackBuffer" => 4,
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // spec: GFX-D3D8-1
    fn exposes_the_ten_adapted_interfaces_with_expected_iids() {
        assert_eq!(INTERFACES.len(), 10);
        assert_eq!(
            INTERFACES[0].iid,
            [
                0xda, 0xe8, 0xd9, 0x1d, 0x77, 0x1c, 0x40, 0x4d, 0xb0, 0xcf, 0x98, 0xfe, 0xfd, 0xff,
                0x95, 0x12
            ]
        );
        assert_eq!(INTERFACES[1].methods.len(), 97);
        assert_eq!(INTERFACES[9].methods[3].name, "Present");
        assert_eq!(INTERFACES[9].methods[4].name, "GetBackBuffer");
    }

    #[test]
    // spec: GFX-D3D8-1
    fn slot_layout_snapshot_matches_the_adapted_abi() {
        // FNV-1a over every interface name, method name and argument count in
        // vtable order. A shifted slot, a misspelled method or a wrong argc
        // changes the snapshot.
        let hash = {
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            let mut feed = |bytes: &[u8]| {
                for &byte in bytes {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
            };
            for interface in INTERFACES {
                feed(interface.name.as_bytes());
                feed(&[0]);
                for method in interface.methods {
                    feed(method.name.as_bytes());
                    feed(&[method.argc, 0]);
                }
            }
            hash
        };
        assert_eq!(hash, 0x7ece_ce33_ac31_6db2);
    }

    #[test]
    // spec: GFX-D3D8-1
    fn device_slots_follow_the_sdk_order() {
        let device = &INTERFACES[1].methods;
        // The retail SDK assigns these methods to fixed vtable slots; a shifted
        // table would call the wrong method on every guest dispatch.
        for (slot, name) in [
            (0, "QueryInterface"),
            (3, "TestCooperativeLevel"),
            (14, "Reset"),
            (15, "Present"),
            (16, "GetBackBuffer"),
            (20, "CreateTexture"),
            (21, "CreateVolumeTexture"),
            (22, "CreateCubeTexture"),
            (23, "CreateVertexBuffer"),
            (25, "CreateRenderTarget"),
            (28, "CopyRects"),
            (31, "SetRenderTarget"),
            (36, "Clear"),
            (50, "SetRenderState"),
            (60, "GetTexture"),
            (70, "DrawPrimitive"),
            (75, "CreateVertexShader"),
            (77, "GetVertexShader"),
            (79, "SetVertexShaderConstant"),
            (81, "GetVertexShaderDeclaration"),
            (83, "SetStreamSource"),
            (85, "SetIndices"),
            (87, "CreatePixelShader"),
            (96, "DeletePatch"),
        ] {
            assert_eq!(device[slot].name, name, "slot {slot}");
        }
        assert_eq!(device[75].argc, 5);
        assert_eq!(device[87].argc, 3);
    }
}
