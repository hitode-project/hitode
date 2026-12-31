//! Methods the Win32 handlers answer.
use super::*;
use crate::d3d11::desc::Bind;
use adv_abi::gfx_iids::{IID_ID3D10DEVICE1, IID_ID3D11BUFFER};
use adv_abi::types::{D3D10_BUFFER_DESC, D3D11_VIEWPORT, DXGI_SAMPLE_DESC};

const DLL: &str = "d3d11.dll";
const MORE_DATA: u32 = 0x887a_0003;

// spec: GFX-CTX-1
#[test]
fn bindings_are_returned_as_64_bit_arrays() {
    let mut f = Fixture::new();
    let buffer = f.buffer(Bind::CONSTANT);
    f.guest.put(ARRAY, [buffer, 0, buffer]);
    let set = args![2u32, 3u32, ARRAY];
    assert_eq!(f.context("VSSetConstantBuffers", set), 0);
    f.guest.put(MORE, [JUNK; 5]);
    let get = args![1u32, 4u32, MORE];
    f.context("VSGetConstantBuffers", get);
    assert_eq!(f.guest.get::<[u64; 5]>(MORE), [0, buffer, 0, buffer, JUNK]);

    let buffer = f.buffer(Bind::VERTEX);
    f.guest.put(ARRAY, buffer);
    f.guest.put(WORDS, [16u32, 8]);
    let set = args![1u32, 1u32, ARRAY, WORDS, WORDS + 4];
    assert_eq!(f.context("IASetVertexBuffers", set), 0);
    f.guest.put(MORE, [JUNK; 5]);
    let get = args![0u32, 2u32, MORE, MORE + 16, MORE + 24];
    f.context("IAGetVertexBuffers", get);
    let all = f.guest.get::<[u64; 5]>(MORE);
    assert_eq!(all, [0, buffer, 16 << 32, 8 << 32, JUNK]);

    // The count is the caller's room, then what it got.
    let view = D3D11_VIEWPORT {
        Width: 8.,
        Height: 4.,
        MaxDepth: 1.,
        ..Default::default()
    };
    f.guest.put(WORDS, view);
    f.context("RSSetViewports", args![1u32, WORDS]);
    f.guest.put(OUT, 2u32);
    f.guest.put(MORE, [1u8; 48]);
    f.context("RSGetViewports", args![OUT, MORE]);
    assert_eq!(f.guest.get::<u32>(OUT), 1);
    let got = f.guest.get::<D3D11_VIEWPORT>(MORE);
    assert_eq!(bytemuck::bytes_of(&got), bytemuck::bytes_of(&view));
}

// spec: GFX-RES-1
#[test]
fn private_data_and_descriptions_reach_64_bit_memory() {
    let mut f = Fixture::new();
    let buffer = f.buffer(Bind::CONSTANT);
    let mut call = |name: &str, arguments: &[Arg]| {
        let arguments = [args![buffer], arguments].concat();
        let name = format!("ID3D11Buffer::{name}");
        let answer = f.guest.call(DLL, &name, &arguments);
        (answer, f.guest.get::<[u32; 6]>(MORE))
    };
    call("GetDesc", args![MORE]);
    let (_, desc) = call("GetDesc", args![MORE]);
    assert_eq!((desc[0], desc[2]), (256, Bind::CONSTANT));

    let (guid, size) = (DATA + 0x20, DATA + 0x10);
    let set = args![guid, 8u32, MORE];
    assert_eq!(call("SetPrivateData", set).0, 0);
    let get = args![guid, size, MORE + 8];
    assert_eq!(call("GetPrivateData", get).0, MORE_DATA);
    let (answer, bytes) = call("GetPrivateData", get);
    assert_eq!((answer, &bytes[2..4]), (0, &desc[..2]));

    // A null interface is kept, and is as large as any other.
    let set = args![guid, 0u64];
    assert_eq!(call("SetPrivateDataInterface", set).0, 0);
    f.guest.put(size, 8u32);
    f.guest.put(MORE, JUNK);
    let name = "ID3D11Buffer::GetPrivateData";
    let get = args![buffer, guid, size, MORE];
    assert_eq!(f.guest.call(DLL, name, get), 0);
    assert_eq!(f.guest.get::<u32>(size), 8);
    assert_eq!(f.guest.get::<u64>(MORE), 0);
}

// spec: GFX-INTEROP-1
#[test]
fn direct3d_10_resources_read_64_bit_initial_data() {
    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(machine, 0x8000_0000);
    f.guest.put(DESC, IID_ID3D10DEVICE1);
    f.guest.put(OUT, JUNK);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let device = f.guest.get::<u64>(OUT);
    let create = |f: &mut Fixture, name: &str, initial: u64| {
        f.guest.put(OUT, JUNK);
        let name = format!("ID3D10Device1::{name}");
        let answer = f.guest.call(DLL, &name, args![device, DESC, initial, OUT]);
        (answer, f.guest.get::<u64>(OUT))
    };
    let stored = |f: &mut Fixture, resource: u64, index| {
        let env = f.guest.env();
        let object = ops::object(&env, table(&env), resource as u32)
            .ok()
            .unwrap();
        object.initial_data(index).map(<[u8]>::to_vec)
    };
    let data = |at: u64, row_pitch, slice_pitch| device::win64::SubresourceData64 {
        data: GuestPtr64::new(at),
        row_pitch,
        slice_pitch,
    };
    let desc = D3D10_BUFFER_DESC {
        ByteWidth: 32,
        BindFlags: Bind::VERTEX,
        ..Default::default()
    };
    f.guest.put(DESC, desc);
    let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
    f.guest.put(UNMAPPED - 32, bytes);
    f.guest.put(ARRAY, data(UNMAPPED - 32, 0, 0));
    let (answer, buffer) = create(&mut f, "CreateBuffer", ARRAY);
    assert_eq!(answer, 0);
    assert_eq!(stored(&mut f, buffer, 0).unwrap(), bytes);
    f.guest.put(DESC + 0x80, IID_ID3D11BUFFER);
    let query = args![buffer, DESC + 0x80, OUT];
    assert_eq!(f.guest.call(DLL, "ID3D10Buffer::QueryInterface", query), 0);
    assert_eq!(f.guest.get::<u64>(OUT) >> 32, 0);

    f.guest.put(ARRAY, data(UNMAPPED - 31, 0, 0));
    assert_eq!(create(&mut f, "CreateBuffer", ARRAY).0, INVALID);

    // Two levels of one image, each with its own rows.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2,
        Height: 2,
        MipLevels: 2,
        ArraySize: 1,
        Format: 28,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: 8,
        ..Default::default()
    };
    f.guest.put(DESC, desc);
    f.guest.put(ARRAY, data(UNMAPPED - 24, 16, 0));
    f.guest.put(ARRAY + 16, data(UNMAPPED - 4, 0, 0));
    let (answer, texture) = create(&mut f, "CreateTexture2D", ARRAY);
    assert_eq!(answer, 0);
    let rows = [&bytes[8..16], &bytes[24..32]].concat();
    assert_eq!(stored(&mut f, texture, 0).unwrap(), rows);
    assert_eq!(stored(&mut f, texture, 1).unwrap(), bytes[28..]);
}

#[test]
fn core_creation_reads_wide_levels() {
    let mut guest = Guest::new(super::super::super::tests::machine());
    guest.put(ARRAY, 0x9300u32);
    guest.put(OUT, JUNK);
    let create = args![0u64, 0u64, 2u32, 0u64, 0u32, ARRAY, 1u32, 8u32, 0u64, OUT];
    assert_eq!(guest.call(DLL, "D3D11CoreCreateDevice", create), 1);
    assert_eq!(guest.get::<u64>(OUT), JUNK & !0xffff_ffff | 0x9300);
}

const STAGES: [&str; 6] = ["VS", "HS", "DS", "GS", "PS", "CS"];

// spec: GFX-CTX-1
#[test]
fn the_count_of_class_instances_is_one_value() {
    let mut f = Fixture::new();
    for stage in STAGES {
        let name = format!("{stage}GetShader");
        // Only the count itself is there to write, which no instances follow.
        let count = UNMAPPED - 4;
        for room in [0u32, 5] {
            f.guest.put(count, room);
            f.guest.put(OUT, JUNK);
            f.context(&name, args![OUT, 0u64, count]);
            assert_eq!(f.guest.get::<u32>(count), 0, "{name} of {room}");
            assert_eq!(f.guest.get::<u64>(OUT), 0, "{name} of {room}");
        }
        // An array lies wherever its caller has room, and stays as it is.
        f.guest.put(count, 2u32);
        f.guest.put(MORE, [JUNK; 3]);
        f.context(&name, args![OUT, MORE, count]);
        assert_eq!(f.guest.get::<u32>(count), 0, "{name}");
        assert_eq!(f.guest.get::<[u64; 3]>(MORE), [JUNK; 3], "{name}");
        f.guest.put(count, 0u32);
        f.context(&name, args![OUT, UNMAPPED, count]);
        assert_eq!(f.guest.get::<u32>(count), 0, "{name}");
    }
}

// spec: GFX-INTEROP-1
#[test]
fn every_interface_has_a_64_bit_table() {
    use adv_abi::gfx_iids::{IID_ID3D11RESOURCE, IID_IDXGIDEVICE, IID_IDXGISURFACE};
    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(machine, 0x8000_0000);
    let buffer = f.buffer(Bind::CONSTANT);
    f.guest.put(DESC, image(3));
    assert_eq!(f.device("CreateTexture2D", args![DESC, 0u64, OUT]), 0);
    let texture = f.guest.get::<u64>(OUT);
    let mut found = Vec::new();
    for (this, faces) in [
        (f.device, &[IID_IDXGIDEVICE, IID_ID3D10DEVICE1][..]),
        (f.context, &[]),
        (buffer, &[IID_ID3D11BUFFER, IID_ID3D11RESOURCE]),
        (texture, &[IID_ID3D11RESOURCE, IID_IDXGISURFACE]),
    ] {
        let before = f.guest.check_interface(this);
        found.push(f.guest.get::<u64>(this));
        for &iid in faces {
            f.guest.put(DESC, iid);
            f.guest.put(OUT, JUNK);
            assert_eq!(f.guest.method(this, 0, args![DESC, OUT]), 0);
            let face = f.guest.get::<u64>(OUT);
            f.guest.check_interface(face);
            f.guest.method(face, 2, &[]);
            // One nobody receives is not counted.
            let fixed = f.guest.read_only(JUNK);
            assert_ne!(f.guest.method(this, 0, args![DESC, fixed]), 0);
            assert_eq!(f.guest.check_interface(this), before);
        }
    }
    found.sort_unstable();
    found.dedup();
    assert_eq!(found.len(), 4, "tables of different interfaces");
}

/// A square image of 8-bit colors with all its levels.
fn image(size: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size,
        Height: size,
        MipLevels: 1,
        ArraySize: 1,
        Format: 28,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: 8,
        ..Default::default()
    }
}

// spec: GFX-INTEROP-1
#[test]
fn a_direct3d_10_device_method_needs_a_device() {
    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(machine, 0x8000_0000);
    f.guest.put(DESC, IID_ID3D10DEVICE1);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let device = f.guest.get::<u64>(OUT);
    let buffer = f.buffer(Bind::CONSTANT);
    // An interface that was one, whose address is no one's now.
    let stale = f.buffer(Bind::VERTEX);
    assert_eq!(f.guest.method(stale, 2, &[]), 0);
    for this in [0, stale, device | 1 << 32, device + 8, buffer, UNMAPPED] {
        for (name, arguments) in [
            ("ID3D10Device1::Draw", args![this, 3u32, 0u32]),
            ("ID3D10Device1::CreateQuery", args![this, UNMAPPED, OUT]),
            ("ID3D10Device1::GetTextFilterSize", args![this, OUT, OUT]),
            ("ID3D10Device1::ClearState", args![this]),
            #[cfg(feature = "gpu")]
            ("IDXGIKeyedMutex::AcquireSync", args![this, 0u64, 0u32]),
            #[cfg(feature = "gpu")]
            ("IDXGIKeyedMutex::ReleaseSync", args![this, 0u64]),
        ] {
            f.guest.put(OUT, JUNK);
            assert_ne!(f.guest.call(DLL, name, arguments), 0, "{name} {this:#x}");
            assert_eq!(f.guest.get::<u64>(OUT), JUNK, "{name} {this:#x}");
        }
        for name in ["AddRef", "Release"] {
            let name = format!("ID3D10Device1::{name}");
            assert_eq!(f.guest.call(DLL, &name, args![this]), 0, "{this:#x}");
        }
    }
}

// spec: GFX-INTEROP-1
#[test]
fn outputs_that_cannot_be_written_change_nothing() {
    let mut f = Fixture::new();
    let buffer = f.buffer(Bind::CONSTANT);
    f.guest.put(ARRAY, [buffer; 2]);
    f.context("VSSetConstantBuffers", args![0u32, 1u32, ARRAY]);
    let fixed = f.guest.read_only([JUNK; 2]);
    let everything = |f: &mut Fixture| {
        let objects = [f.device, f.context, buffer].map(|this| f.guest.check_interface(this));
        (f.guest.env().sys.objects.object_count(), objects)
    };
    let before = everything(&mut f);
    for (name, desc) in [
        // D3D11_QUERY_EVENT, and D3D11_QUERY_OCCLUSION_PREDICATE.
        ("CreateQuery", [0u32, 0]),
        ("CreatePredicate", [5, 0]),
        ("CreateBuffer", [256, 0]),
        ("GetImmediateContext", [0; 2]),
        ("CreateDeferredContext", [0; 2]),
    ] {
        f.guest.put(DESC, buffer_desc(1));
        if desc[0] != 256 {
            f.guest.put(DESC, desc);
        }
        let answer = match name {
            "CreateBuffer" => f.device(name, args![DESC, 0u64, fixed]),
            "GetImmediateContext" => f.device(name, args![fixed]),
            "CreateDeferredContext" => f.device(name, args![0u32, fixed]),
            _ => f.device(name, args![DESC, fixed]),
        };
        assert!(answer != 0 || name.starts_with("Get"), "{name}");
        assert_eq!(everything(&mut f), before, "{name}");
    }
    f.context("VSGetConstantBuffers", args![0u32, 1u32, fixed]);
    f.context("GetDevice", args![fixed]);
    assert_eq!(everything(&mut f), before);
}

// spec: GFX-INTEROP-1
#[test]
fn direct3d_10_cubes_take_the_data_of_six_faces() {
    let mut guest = Guest::new(super::super::super::tests::machine());
    // A level that has arrays of textures only where they are cubes.
    guest.put(ARRAY, [0x9300u32; 2]);
    assert_eq!(create_device_with(&mut guest, 0x8000_0000, ARRAY, OUT), 0);
    assert_eq!(guest.get::<u32>(OUT + 16), 0x9300);
    let [device, context] = guest.get::<[u64; 2]>(OUT);
    let mut f = Fixture {
        guest,
        device,
        context,
    };
    f.guest.put(DESC, IID_ID3D10DEVICE1);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let device = f.guest.get::<u64>(OUT);
    // D3D10_RESOURCE_MISC_TEXTURECUBE.
    let cube = D3D11_TEXTURE2D_DESC {
        ArraySize: 6,
        MiscFlags: 4,
        ..image(2)
    };
    f.guest.put(DESC, cube);
    let entry = |data: u64| device::win64::SubresourceData64 {
        data: GuestPtr64::new(data),
        row_pitch: 8,
        slice_pitch: 0,
    };
    for face in 0..6u64 {
        // Each face ends where it has to, and the last where memory does.
        let data = UNMAPPED - 16 * (6 - face);
        f.guest.put(data, [face as u8 + 1; 16]);
        f.guest.put(ARRAY + 16 * face, entry(data));
    }
    let create = args![device, DESC, ARRAY, OUT];
    let name = "ID3D10Device1::CreateTexture2D";
    assert_eq!(f.guest.call(DLL, name, create), 0);
    let texture = f.guest.get::<u64>(OUT) as u32;
    let env = f.guest.env();
    let object = ops::object(&env, table(&env), texture).ok().unwrap();
    for face in 0..6 {
        let stored = object.initial_data(face).unwrap();
        assert_eq!(stored, [face as u8 + 1; 16], "face {face}");
    }
}

// spec: GFX-INTEROP-1
#[test]
fn direct3d_10_relations_nobody_receives_are_not_counted() {
    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(machine, 0x8000_0000);
    f.guest.put(DESC, IID_ID3D10DEVICE1);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let device = f.guest.get::<u64>(OUT);
    f.guest.put(DESC, image(4));
    let texture = {
        let create = args![device, DESC, 0u64, OUT];
        let name = "ID3D10Device1::CreateTexture2D";
        assert_eq!(f.guest.call(DLL, name, create), 0);
        f.guest.get::<u64>(OUT)
    };
    let create = args![device, texture, 0u64, OUT];
    let name = "ID3D10Device1::CreateShaderResourceView";
    assert_eq!(f.guest.call(DLL, name, create), 0);
    let view = f.guest.get::<u64>(OUT);
    let fixed = f.guest.read_only(JUNK);
    for (this, name, found) in [
        (texture, "ID3D10Texture2D::GetDevice", device),
        (view, "ID3D10ShaderResourceView1::GetDevice", device),
        (view, "ID3D10ShaderResourceView1::GetResource", texture),
    ] {
        let before = f.guest.check_interface(found);
        for out in [fixed, UNMAPPED, 0] {
            f.guest.call(DLL, name, args![this, out]);
            assert_eq!(f.guest.check_interface(found), before, "{name}");
        }
        f.guest.call(DLL, name, args![this, OUT]);
        let got = f.guest.get::<u64>(OUT);
        assert_eq!(f.guest.check_interface(found), before + 1, "{name}");
        f.guest.method(got, 2, &[]);
    }
}

// spec: GFX-INTEROP-1
#[test]
fn native_d3d11_dxgi_and_d3d10_entries_match_win32_semantics() {
    use adv_abi::gfx_iids::{IID_IDXGIDEVICE3, IID_IDXGIRESOURCE1};
    use adv_abi::types::{D3D10_VIEWPORT, D3D11_QUERY_DESC, DXGI_SURFACE_DESC};

    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(machine, 0x8000_0000);

    // ID3D11Device2::CreateClassLinkage & GetResourceTiling
    f.guest.put(OUT, JUNK);
    assert_eq!(f.device("CreateClassLinkage", args![OUT]), 0);
    let linkage = f.guest.get::<u64>(OUT);
    assert_ne!(linkage, 0);
    f.guest.method(linkage, 2, &[]);

    let buffer = f.buffer(Bind::VERTEX);
    f.guest.put(WORDS, [0x99u32; 8]);
    assert_eq!(
        f.device(
            "GetResourceTiling",
            args![buffer, WORDS, 0u64, 0u64, WORDS + 4, 0u32, 0u64]
        ),
        0
    );
    assert_eq!(f.guest.get::<[u32; 2]>(WORDS), [0, 0]);

    // ID3D11DeviceContext2::GetType, GetContextFlags, GetResourceMinLOD, tile ops, queries
    assert_eq!(f.context("GetType", args![]), 0);
    assert_eq!(f.context("GetContextFlags", args![]), 0);
    assert_eq!(f.context("DiscardResource", args![buffer]), 0);
    assert_eq!(f.context("UpdateTileMappings", args![buffer]), INVALID);
    f.guest.put(
        DESC,
        D3D11_QUERY_DESC {
            Query: 0, // D3D11_QUERY_EVENT
            MiscFlags: 0,
        },
    );
    assert_eq!(f.device("CreateQuery", args![DESC, OUT]), 0);
    let query = f.guest.get::<u64>(OUT);
    assert_eq!(
        f.guest.call(DLL, "ID3D11Query::GetDataSize", args![query]),
        4
    );
    f.guest.put(WORDS, [0x99u32; 2]);
    assert_eq!(
        f.guest
            .call(DLL, "ID3D11Query::GetDesc", args![query, WORDS]),
        0
    );
    assert_eq!(f.guest.get::<[u32; 2]>(WORDS), [0, 0]);
    f.guest.method(query, 2, &[]);

    // IDXGIDevice3 priority, latency, residency, offer/reclaim, CreateSurface
    f.guest.put(DESC, IID_IDXGIDEVICE3);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let dxgi_dev = f.guest.get::<u64>(OUT);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::SetGPUThreadPriority",
            args![dxgi_dev, 3i32]
        ),
        0
    );
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::GetGPUThreadPriority",
            args![dxgi_dev, WORDS]
        ),
        0
    );
    assert_eq!(f.guest.get::<i32>(WORDS), 3);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::SetMaximumFrameLatency",
            args![dxgi_dev, 5u32]
        ),
        0
    );
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::GetMaximumFrameLatency",
            args![dxgi_dev, WORDS]
        ),
        0
    );
    assert_eq!(f.guest.get::<u32>(WORDS), 5);

    f.guest.put(ARRAY, [buffer]);
    f.guest.put(WORDS, 0u32);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::QueryResourceResidency",
            args![dxgi_dev, ARRAY, WORDS, 1u32]
        ),
        0
    );
    assert_eq!(f.guest.get::<u32>(WORDS), 1);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::OfferResources",
            args![dxgi_dev, 1u32, ARRAY, 2u32]
        ),
        0
    );
    f.guest.put(WORDS, 99u32);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::ReclaimResources",
            args![dxgi_dev, 1u32, ARRAY, WORDS]
        ),
        0
    );
    assert_eq!(f.guest.get::<u32>(WORDS), 0);

    let surf_desc = DXGI_SURFACE_DESC {
        Width: 4,
        Height: 4,
        Format: 28,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
    };
    f.guest.put(DESC, surf_desc);
    f.guest.put(OUT, JUNK);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIDevice3::CreateSurface",
            args![dxgi_dev, DESC, 1u32, 16u32, 0u64, OUT]
        ),
        0
    );
    let surface = f.guest.get::<u64>(OUT);
    assert_ne!(surface, 0);
    f.guest.method(surface, 2, &[]);
    f.guest.method(dxgi_dev, 2, &[]);

    // IDXGIResource1 usage & eviction priority
    f.guest.put(DESC, IID_IDXGIRESOURCE1);
    assert_eq!(f.guest.method(buffer, 0, args![DESC, OUT]), 0);
    let res = f.guest.get::<u64>(OUT);
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIResource1::SetEvictionPriority",
            args![res, 0x7800_0000u32]
        ),
        0
    );
    assert_eq!(
        f.guest.call(
            DLL,
            "IDXGIResource1::GetEvictionPriority",
            args![res, WORDS]
        ),
        0
    );
    assert_eq!(f.guest.get::<u32>(WORDS), 0x7800_0000);
    f.guest.method(res, 2, &[]);

    // ID3D10Device1 text filter, viewports conversion, flags masking
    f.guest.put(DESC, IID_ID3D10DEVICE1);
    assert_eq!(f.device("QueryInterface", args![DESC, OUT]), 0);
    let dev10 = f.guest.get::<u64>(OUT);
    assert_eq!(
        f.guest.call(
            DLL,
            "ID3D10Device1::SetTextFilterSize",
            args![dev10, 3u32, 5u32]
        ),
        0
    );
    assert_eq!(
        f.guest.call(
            DLL,
            "ID3D10Device1::GetTextFilterSize",
            args![dev10, WORDS, WORDS + 4]
        ),
        0
    );
    assert_eq!(f.guest.get::<[u32; 2]>(WORDS), [3, 5]);
    assert_eq!(
        f.guest
            .call(DLL, "ID3D10Device1::GetCreationFlags", args![dev10])
            & 0xc000_0000,
        0
    );
    let vp10 = D3D10_VIEWPORT {
        TopLeftX: 2,
        TopLeftY: 4,
        Width: 32,
        Height: 16,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    f.guest.put(WORDS, vp10);
    assert_eq!(
        f.guest.call(
            DLL,
            "ID3D10Device1::RSSetViewports",
            args![dev10, 1u32, WORDS]
        ),
        0
    );
    f.guest.put(OUT, 1u32);
    assert_eq!(
        f.guest.call(
            DLL,
            "ID3D10Device1::RSGetViewports",
            args![dev10, OUT, MORE]
        ),
        0
    );
    let got_vp10 = f.guest.get::<D3D10_VIEWPORT>(MORE);
    assert_eq!(bytemuck::bytes_of(&got_vp10), bytemuck::bytes_of(&vp10));
    f.guest.method(dev10, 2, &[]);
}
