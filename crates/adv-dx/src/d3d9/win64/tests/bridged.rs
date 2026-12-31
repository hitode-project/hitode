//! Methods the Win32 handlers answer.
use super::*;
use adv_abi::com::Header64;

const DLL: &str = "d3d9.dll";
const JUNK: u64 = 0x1122_3344_5566_7788;
const MORE_DATA: u32 = 0x8876_0867;
const NOT_FOUND: u32 = 0x8876_0866;
const FVF: u32 = 0x44; // D3DFVF_XYZRHW | D3DFVF_DIFFUSE

/// Three corners of a triangle in one color.
fn triangle(color: u32) -> [[u32; 5]; 3] {
    [(1f32, 1f32), (15., 1.), (1., 11.)].map(|(x, y)| {
        let [x, y, z, w] = [x, y, 0., 1.].map(f32::to_bits);
        [x, y, z, w, color]
    })
}

// spec: GFX-REC-1
#[test]
fn immediate_draws_read_only_the_vertices_they_use() {
    let mut f = fixture();
    let device = u64::from(f.device);
    let mut colors = [[0; 4]; 2];
    for (indexed, pixel) in colors.iter_mut().enumerate() {
        let mut guest = Guest::new(f.m);
        // Vertices before the first an indexed draw names are never read:
        // here they would lie before the caller's memory.
        let vertices = [UNMAPPED - 60, DATA][indexed];
        let color = [0xff40_80c0, 0xffc0_8040][indexed];
        guest.put(vertices, triangle(color));
        guest.put(RECTS, [2u16, 3, 4]);
        let first = DATA - 40;
        let mut call =
            |name: &str, arguments: &[Arg]| device_call(&mut guest, device, name, arguments);
        assert_eq!(call("SetFVF", args![FVF]), 0);
        assert_eq!(call("SetRenderState", args![22u32, 1u32]), 0);
        assert_eq!(call("BeginScene", args![]), 0);
        if indexed == 0 {
            let name = "DrawPrimitiveUP";
            assert_eq!(call(name, args![4u32, 1u32, vertices, 20u32]), 0);
            for (count, at) in [(1u32, 0), (1, vertices + 4), (0x4000_0000, vertices)] {
                let draw = args![4u32, count, at, 20u32];
                assert_eq!(call(name, draw), INVALID, "{count} at {at:#x}");
            }
        } else {
            let mut draw = |minimum: u32, count: u32, indices: u64| {
                let draw = args![4u32, minimum, count, 1u32, indices, 101u32, first, 20u32];
                call("DrawIndexedPrimitiveUP", draw)
            };
            assert_eq!(draw(2, 3, RECTS), 0);
            // Nor is the one it names without using it.
            assert_eq!(draw(1, 4, RECTS), 0);
            assert_eq!(draw(2, 3, UNMAPPED - 4), INVALID);
        }
        assert_eq!(call("EndScene", args![]), 0);
        f.m = guest.suspend();
        let back = f.image(f.back);
        let at = (2 * 16 + 2) * 4;
        pixel.copy_from_slice(&f.pixels(&back)[at..at + 4]);
    }
    assert_eq!(colors, [[192, 128, 64, 255], [64, 128, 192, 255]]);
}

/// A lockable 8 by 4 surface in system memory.
fn surface(guest: &mut Guest, device: u64) -> u64 {
    guest.put(OUT, JUNK);
    let create = args![8u32, 4u32, 21u32, 2u32, OUT, 0u64];
    let created = device_call(guest, device, "CreateOffscreenPlainSurface", create);
    assert_eq!(created, 0);
    let surface = guest.get::<u64>(OUT);
    assert_eq!(surface >> 32, 0);
    surface
}

// spec: GFX-RES-1
#[test]
fn surfaces_lock_into_64_bit_records() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let surface = surface(&mut guest, device);
    fn on(guest: &mut Guest, this: u64, name: &str, arguments: &[Arg]) -> (u32, [u64; 3]) {
        let answer = guest.method(this, slot("IDirect3DSurface9", name), arguments);
        (answer, guest.get(OUT))
    }
    let whole = args![OUT, 0u64, 0u32];
    assert_eq!(on(&mut guest, surface, "LockRect", whole).0, 0);
    let (refused, [pitch, bits, _]) = on(&mut guest, surface, "LockRect", whole);
    assert_eq!((refused, pitch as u32), (INVALID, 32));
    let last = bits + 3 * 32 + 28;
    guest.put(last, 0x0102_0304u32);
    assert_eq!(on(&mut guest, surface, "UnlockRect", args![]).0, 0);
    let nowhere = args![UNMAPPED - 8, 0u64, 0u32];
    assert_eq!(on(&mut guest, surface, "LockRect", nowhere).0, INVALID);

    // The refused lock left the surface free, with what its caller wrote.
    let corner = RECT {
        left: 7,
        top: 3,
        right: 8,
        bottom: 4,
    };
    guest.put(RECTS, corner);
    let area = args![OUT, RECTS, 0x10u32];
    let (answer, [_, bits, _]) = on(&mut guest, surface, "LockRect", area);
    assert_eq!((answer, bits), (0, last));
    assert_eq!(guest.get::<u32>(bits), 0x0102_0304);
    assert_eq!(on(&mut guest, surface, "UnlockRect", args![]).0, 0);

    let mut call = |name: &str, arguments: &[Arg]| on(&mut guest, surface, name, arguments);
    let (answer, desc) = call("GetDesc", args![OUT]);
    let desc: [u32; 6] = bytemuck::cast(desc);
    assert_eq!((answer, desc[0]), (0, 21));
    let (answer, [parent, ..]) = call("GetDevice", args![OUT]);
    assert_eq!((answer, parent), (0, device));
}

// spec: GFX-RES-1
#[test]
fn private_data_holds_64_bit_interfaces() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let surface = surface(&mut guest, device);
    let (guid, size, data) = (DATA, DATA + 0x20, DATA + 0x40);
    let interface = REGION;
    let vtable = GuestPtr64::new(interface + 0x20);
    let counter = GuestPtr64::default();
    guest.put(interface, Header64 { vtable, counter });
    guest.put(interface + 0x20, [CALLBACK, CALLBACK + 1, CALLBACK + 2]);

    let set = args![surface, guid, interface, 8u32, 1u32];
    let name = "IDirect3DSurface9::SetPrivateData";
    assert!(guest.outcome(DLL, name, set).is_none());
    let (code, given) = guest.entered_code();
    assert_eq!((code, given[0]), (CALLBACK + 1, interface));
    assert_eq!(guest.answer(2), Some(0));

    let name = "IDirect3DSurface9::GetPrivateData";
    let get = args![surface, guid, data, size];
    guest.put(size, 7u32);
    assert_eq!(guest.call(DLL, name, get), MORE_DATA);
    assert_eq!(guest.get::<u32>(size), 8);
    guest.put(data, [JUNK; 2]);
    assert!(guest.outcome(DLL, name, get).is_none());
    let (code, given) = guest.entered_code();
    assert_eq!((code, given[0]), (CALLBACK + 1, interface));
    assert_eq!(guest.answer(3), Some(0));
    assert_eq!(guest.get::<[u64; 2]>(data), [interface, JUNK]);

    let name = "IDirect3DSurface9::FreePrivateData";
    let free = args![surface, guid];
    assert!(guest.outcome(DLL, name, free).is_none());
    let (code, given) = guest.entered_code();
    assert_eq!((code, given[0]), (CALLBACK + 2, interface));
    assert_eq!(guest.answer(1), Some(0));
    assert_eq!(guest.call(DLL, name, free), NOT_FOUND);

    guest.put(data, *b"bytes");
    let set = args![surface, guid, data, 5u32, 0u32];
    let name = "IDirect3DSurface9::SetPrivateData";
    assert_eq!(guest.call(DLL, name, set), 0);
    guest.put(data, [0u8; 5]);
    guest.put(size, 5u32);
    let name = "IDirect3DSurface9::GetPrivateData";
    assert_eq!(guest.call(DLL, name, get), 0);
    assert_eq!(&guest.get::<[u8; 5]>(data), b"bytes");
}

// spec: GFX-REC-1
#[test]
fn shaders_and_declarations_are_measured_by_their_ends() {
    const SHADER: [u32; 8] = [
        0xfffe_0200,
        0x0200_001f,
        0x8000_0000,
        0x900f_0000,
        0x0200_0001,
        0xc00f_0000,
        0x90e4_0000,
        0xffff,
    ];
    /// A float3 position, then D3DDECL_END.
    const ELEMENTS: [u16; 8] = [0, 0, 2, 0, 0xff, 0, 17, 0];
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let code = UNMAPPED - 32;
    guest.put(code, SHADER);
    let create = "CreateVertexShader";
    let past = device_call(&mut guest, device, create, args![code + 4, OUT]);
    assert_eq!(past, INVALID);
    assert_eq!(device_call(&mut guest, device, create, args![code, OUT]), 0);
    let shader = guest.get::<u64>(OUT);
    let name = "IDirect3DVertexShader9::GetFunction";
    guest.put(DATA, 0u32);
    assert_eq!(guest.call(DLL, name, args![shader, 0u64, DATA]), 0);
    assert_eq!(guest.get::<u32>(DATA), 32);
    assert_eq!(guest.call(DLL, name, args![shader, RECORD, DATA]), 0);
    assert_eq!(guest.get::<[u32; 8]>(RECORD), SHADER);

    let elements = UNMAPPED - 16;
    guest.put(elements, ELEMENTS);
    let create = "CreateVertexDeclaration";
    let created = device_call(&mut guest, device, create, args![elements, OUT]);
    assert_eq!(created, 0);
    let declaration = guest.get::<u64>(OUT);
    let name = "IDirect3DVertexDeclaration9::GetDeclaration";
    guest.put(RECORD, [JUNK; 3]);
    guest.put(DATA, 0u32);
    let get = args![declaration, RECORD, DATA];
    assert_eq!(guest.call(DLL, name, get), 0);
    assert_eq!(guest.get::<u32>(DATA), 2);
    let read = guest.get::<[u64; 3]>(RECORD);
    assert_eq!(
        (bytemuck::cast_slice(&read[..2]), read[2]),
        (&ELEMENTS[..], JUNK)
    );
}

#[test]
fn device_records_have_64_bit_windows() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    // AdapterOrdinal, DeviceType, hFocusWindow and BehaviorFlags.
    guest.put(OUT, [JUNK; 4]);
    let get = "GetCreationParameters";
    assert_eq!(device_call(&mut guest, device, get, args![OUT]), 0);
    let read = guest.get::<[u64; 4]>(OUT);
    assert_eq!(read[..2], [1 << 32, 0x7788]);
    assert_eq!((read[2] as u32, read[3]), (0x22, JUNK));

    guest.put(OUT, JUNK);
    let get = args![0u32, OUT];
    assert_eq!(device_call(&mut guest, device, "GetSwapChain", get), 0);
    let chain = guest.get::<u64>(OUT);
    guest.put(OUT, [0u8; 64]);
    let name = "IDirect3DSwapChain9::GetPresentParameters";
    assert_eq!(guest.call(DLL, name, args![chain, OUT]), 0);
    let parameters = guest.get::<[u32; 16]>(OUT);
    // hDeviceWindow is at 32, after which everything lies four bytes on.
    assert_eq!(parameters[..4], [16, 12, 22, 1]);
    assert_eq!((parameters[8], parameters[10]), (0x7788, 1));
}

// spec: GFX-REC-1
#[test]
fn immediate_draws_need_no_more_than_the_attributes_they_read() {
    /// Between vertices of 20 bytes lie four that no draw reads.
    const STRIDE: u64 = 24;
    let mut f = fixture();
    let device = u64::from(f.device);
    let mut colors = [[0; 4]; 2];
    for (indexed, pixel) in colors.iter_mut().enumerate() {
        let mut guest = Guest::new(f.m);
        let color = [0xff40_80c0, 0xffc0_8040][indexed];
        // The last attribute ends where memory does, 68 bytes from the first.
        let vertices = UNMAPPED - (2 * STRIDE + 20);
        for (index, vertex) in (0u64..).zip(triangle(color)) {
            guest.put(vertices + STRIDE * index, vertex);
        }
        // The first and last an index names are not those of the range.
        guest.put(RECTS, [1002u16, 1000, 1001]);
        let first = vertices.wrapping_sub(1000 * STRIDE);
        let mut call =
            |name: &str, arguments: &[Arg]| device_call(&mut guest, device, name, arguments);
        assert_eq!(call("SetFVF", args![FVF]), 0);
        assert_eq!(call("SetRenderState", args![22u32, 1u32]), 0);
        assert_eq!(call("BeginScene", args![]), 0);
        let mut draw = |shift: u64| {
            if indexed == 0 {
                let draw = args![4u32, 1u32, vertices + shift, STRIDE as u32];
                return call("DrawPrimitiveUP", draw);
            }
            let (data, stride) = (first + shift, STRIDE as u32);
            let draw = args![4u32, 900u32, 200u32, 1u32, RECTS, 101u32, data, stride];
            call("DrawIndexedPrimitiveUP", draw)
        };
        assert_eq!(draw(0), 0);
        // One byte more is not there.
        assert_eq!(draw(1), INVALID);
        assert_eq!(call("EndScene", args![]), 0);
        f.m = guest.suspend();
        let back = f.image(f.back);
        let at = (2 * 16 + 2) * 4;
        pixel.copy_from_slice(&f.pixels(&back)[at..at + 4]);
    }
    assert_eq!(colors, [[192, 128, 64, 255], [64, 128, 192, 255]]);
}

// spec: GFX-REC-1
#[test]
fn vertices_out_of_reach_never_lead_to_the_machines_own_memory() {
    const STRIDE: u32 = 20;
    let mut f = fixture();
    let device = u64::from(f.device);
    let back = f.back;
    let mut guest = Guest::new(f.m);
    // Vertices of the machine's own, at every low address an offset from a
    // small number or from nothing could lead to.
    let vertices = bytemuck::cast_slice(&triangle(0xff40_80c0)).to_vec();
    let env = crate::win64::Host::env(&mut guest);
    let own = env
        .sys
        .vm
        .alloc(env.cpu, 0x1000, adv_cpu::backend::Prot::RW);
    let own = own.unwrap();
    env.cpu.write(own, &vertices).unwrap();
    let mut call = |name: &str, arguments: &[Arg]| device_call(&mut guest, device, name, arguments);
    assert_eq!(call("SetFVF", args![FVF]), 0);
    assert_eq!(call("SetRenderState", args![22u32, 1u32]), 0);
    assert_eq!(call("BeginScene", args![]), 0);
    let first = own / STRIDE;
    for data in [0x10u64, u64::from(own % STRIDE), 0x5000, UNMAPPED, 1 << 47] {
        // Its first vertex is there at a stride from the start.
        for minimum in [first, first - 1, 0] {
            guest.put(RECTS, [0u32, 1, 2].map(|index| index + first));
            let draw = args![4u32, minimum, first + 3, 1u32, RECTS, 102u32, data, STRIDE];
            let drawn = device_call(&mut guest, device, "DrawIndexedPrimitiveUP", draw);
            assert_eq!(drawn, INVALID, "{data:#x} from {minimum}");
        }
    }
    let end = device_call(&mut guest, device, "EndScene", args![]);
    assert_eq!(end, 0);
    f.m = guest.suspend();
    let image = f.image(back);
    let at = (2 * 16 + 2) * 4;
    assert_ne!(f.pixels(&image)[at..at + 3], [192, 128, 64]);
}

// spec: GFX-RES-1
#[test]
fn every_interface_has_a_64_bit_table() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let mut tables = vec![guest.get::<u64>(device)];
    guest.check_interface(device);
    guest.put(RECORD, [0u16, 0, 2, 0, 0xff, 0, 17, 0]);
    for (name, arguments) in [
        ("GetDirect3D", args![OUT]),
        ("GetSwapChain", args![0u32, OUT]),
        ("GetRenderTarget", args![0u32, OUT]),
        (
            "CreateTexture",
            args![8u32, 4u32, 1u32, 0u32, 21u32, 1u32, OUT, 0u64],
        ),
        (
            "CreateVertexBuffer",
            args![64u32, 0u32, 0u32, 1u32, OUT, 0u64],
        ),
        (
            "CreateIndexBuffer",
            args![64u32, 0u32, 101u32, 1u32, OUT, 0u64],
        ),
        ("CreateVertexDeclaration", args![RECORD, OUT]),
        ("CreateStateBlock", args![1u32, OUT]),
        ("CreateQuery", args![8u32, OUT]),
    ] {
        let before = guest.check_interface(device);
        guest.put(OUT, JUNK);
        assert_eq!(
            device_call(&mut guest, device, name, arguments),
            0,
            "{name}"
        );
        let object = guest.get::<u64>(OUT);
        guest.check_interface(object);
        tables.push(guest.get::<u64>(object));

        // One its caller cannot be told of is not made, or not counted.
        let count = |guest: &mut Guest| {
            let env = crate::win64::Host::env(guest);
            env.sys.objects.object_count()
        };
        let objects = (count(&mut guest), guest.check_interface(object));
        let references = guest.check_interface(device);
        let fixed = guest.read_only(JUNK);
        let place = |argument: &Arg| matches!(argument, Arg::Wide(at) if *at == OUT);
        let mut arguments = arguments.to_vec();
        let output = arguments.iter().position(place).unwrap();
        arguments[output] = fixed.into();
        let refused = device_call(&mut guest, device, name, &arguments);
        assert_eq!(refused, INVALID, "{name}");
        let after = (count(&mut guest), guest.check_interface(object));
        assert_eq!(after, objects, "{name}");
        assert_eq!(guest.check_interface(device), references, "{name}");
        guest.method(object, 2, &[]);
        assert_eq!(guest.check_interface(device), before, "{name}");
    }
    let count = tables.len();
    tables.sort_unstable();
    tables.dedup();
    assert_eq!(tables.len(), count, "tables of different interfaces");
}

// spec: GFX-RES-1
#[test]
fn a_lock_that_cannot_be_told_of_is_none() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let surface = surface(&mut guest, device);
    let create = args![64u32, 0u32, 0u32, 1u32, OUT, 0u64];
    assert_eq!(
        device_call(&mut guest, device, "CreateVertexBuffer", create),
        0
    );
    let buffer = guest.get::<u64>(OUT);
    let fixed = guest.read_only([JUNK; 2]);
    let lock = slot("IDirect3DSurface9", "LockRect");
    let refused = guest.method(surface, lock, args![fixed, 0u64, 0u32]);
    assert_eq!(refused, INVALID);
    // A lock that was left would refuse another.
    assert_eq!(guest.method(surface, lock, args![OUT, 0u64, 0u32]), 0);
    let unlock = slot("IDirect3DSurface9", "UnlockRect");
    assert_eq!(guest.method(surface, unlock, &[]), 0);

    let lock = slot("IDirect3DVertexBuffer9", "Lock");
    let refused = guest.method(buffer, lock, args![0u32, 0u32, fixed, 0u32]);
    assert_eq!(refused, INVALID);
    let env = crate::win64::Host::env(&mut guest);
    assert_eq!(buffers::buffer(&env, buffer as u32).unwrap().locks, 0);
}

// spec: GFX-RES-1
#[test]
fn a_locked_buffer_is_its_callers_until_it_is_unlocked() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let bytes: [u8; 64] = std::array::from_fn(|index| index as u8);
    let buffer = buffer(&mut guest, device, "VertexBuffer", 0, &bytes);
    let lock = |guest: &mut Guest, [offset, size, flags]: [u32; 3]| {
        let slot = slot("IDirect3DVertexBuffer9", "Lock");
        assert_eq!(
            guest.method(buffer, slot, args![offset, size, OUT, flags]),
            0
        );
        guest.get::<u64>(OUT)
    };
    let unlock = |guest: &mut Guest| {
        let slot = slot("IDirect3DVertexBuffer9", "Unlock");
        assert_eq!(guest.method(buffer, slot, &[]), 0);
    };
    // Two locks share the bytes both are of.
    let whole = lock(&mut guest, [0, 0, 0]);
    let part = lock(&mut guest, [16, 8, 0]);
    assert_eq!(
        (part, guest.get::<u64>(part)),
        (whole + 16, guest.get(whole + 16))
    );
    assert_eq!(guest.get::<[u8; 32]>(whole)[..], bytes[..32]);
    guest.put(part, JUNK);
    assert_eq!(guest.get::<u64>(whole + 16), JUNK);
    unlock(&mut guest);
    unlock(&mut guest);
    // What a read-only lock's caller writes goes nowhere.
    let read = lock(&mut guest, [16, 8, 0x10]);
    assert_eq!(guest.get::<u64>(read), JUNK);
    guest.put(read, 0u64);
    unlock(&mut guest);
    let env = crate::win64::Host::env(&mut guest);
    let storage = buffers::buffer(&env, buffer as u32).unwrap().storage;
    let mut stored = [0; 8];
    env.cpu.read(storage + 16, &mut stored).unwrap();
    assert_eq!(u64::from_le_bytes(stored), JUNK);
}

// spec: GFX-RES-1
#[test]
fn a_read_only_lock_stays_one_when_another_ends() {
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    let bytes: [u8; 64] = std::array::from_fn(|index| index as u8);
    let buffer = buffer(&mut guest, device, "VertexBuffer", 0, &bytes);
    let stored = |guest: &mut Guest| {
        let env = crate::win64::Host::env(guest);
        let storage = buffers::buffer(&env, buffer as u32).unwrap().storage;
        let mut stored = [0u8; 64];
        env.cpu.read(storage, &mut stored).unwrap();
        stored
    };
    let (lock, unlock) = ["Lock", "Unlock"]
        .map(|name| slot("IDirect3DVertexBuffer9", name))
        .into();
    // D3DLOCK_READONLY, of the whole and of a part.
    for size in [0u32, 8] {
        for size in [0, size] {
            let lock = guest.method(buffer, lock, args![0u32, size, OUT, 0x10u32]);
            assert_eq!(lock, 0);
        }
        let at = guest.get::<u64>(OUT);
        assert_eq!(guest.method(buffer, unlock, &[]), 0);
        assert_eq!(guest.get::<[u8; 64]>(at), bytes);
        guest.put(at, JUNK);
        assert_eq!(guest.method(buffer, unlock, &[]), 0);
        assert_eq!(stored(&mut guest), bytes);
    }
    // One that writes does so whichever of the two ends first.
    let locks = [(0u32, 0x10u32), (8, 0)];
    for (size, flags) in locks {
        let lock = guest.method(buffer, lock, args![0u32, size, OUT, flags]);
        assert_eq!(lock, 0);
    }
    let at = guest.get::<u64>(OUT);
    assert_eq!(guest.method(buffer, unlock, &[]), 0);
    guest.put(at, JUNK);
    assert_eq!(guest.method(buffer, unlock, &[]), 0);
    assert_eq!(stored(&mut guest)[..8], JUNK.to_le_bytes());
}

// spec: GFX-REC-1
#[test]
fn vertices_too_far_apart_never_lead_to_interfaces() {
    const STRIDE: u32 = 2048;
    const POOL: u32 = 0xe000_0000;
    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);
    // Any three vertices in a row are the triangle, wherever the first is. The
    // interfaces in use are on the last page.
    let env = crate::win64::Host::env(&mut guest);
    for index in 4..8 {
        let vertex = triangle(0xff40_80c0)[index as usize % 3];
        let bytes = bytemuck::cast_slice(&vertex);
        env.cpu.write(POOL + index * STRIDE, bytes).unwrap();
    }
    let mut call = |name: &str, arguments: &[Arg]| device_call(&mut guest, device, name, arguments);
    assert_eq!(call("SetFVF", args![FVF]), 0);
    assert_eq!(call("SetRenderState", args![22u32, 1u32]), 0);
    assert_eq!(call("BeginScene", args![]), 0);
    // From where windows open to interfaces, and to pixels of the caller's.
    for minimum in [0xc_0000u32, 0x6_0000, 0xb_fffe, 1, 0] {
        guest.put(RECTS, [0u32, 1, 2].map(|index| index + minimum));
        let vertices = if minimum < 2 { 0xc_0000 } else { 3 };
        let data = UNMAPPED;
        let draw = args![4u32, minimum, vertices, 1u32, RECTS, 102u32, data, STRIDE];
        let drawn = device_call(&mut guest, device, "DrawIndexedPrimitiveUP", draw);
        assert_eq!(drawn, INVALID, "from {minimum:#x}");
    }
    // The same draw of vertices that are there goes through.
    guest.put(DATA, triangle(0xff40_80c0));
    guest.put(RECTS, [0u32, 1, 2]);
    let draw = args![4u32, 0u32, 3u32, 1u32, RECTS, 102u32, DATA, 20u32];
    let drawn = device_call(&mut guest, device, "DrawIndexedPrimitiveUP", draw);
    assert_eq!(drawn, 0);
    assert_eq!(device_call(&mut guest, device, "EndScene", args![]), 0);
}

// spec: GFX-CAP-1, GFX-RES-1
#[test]
fn native_d3d9_exports_factory_device_and_query_entries_match_win32() {
    use adv_abi::types::{
        D3DADAPTER_IDENTIFIER9, D3DCAPS9, D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DDISPLAYMODEFILTER,
    };

    let f = fixture();
    let device = u64::from(f.device);
    let mut guest = Guest::new(f.m);

    assert_eq!(guest.call(DLL, "DebugSetMute", args![]), 0);

    // Direct3DCreate9 & IDirect3D9 queries.
    assert_eq!(guest.call64(DLL, "Direct3DCreate9", args![1u32]), 0);
    let factory = guest.call64(DLL, "Direct3DCreate9", args![32u32]);
    assert_ne!(factory, 0);
    guest.check_interface(factory);
    let fc = |guest: &mut Guest, name: &str, arguments: &[Arg]| {
        guest.method(factory, slot("IDirect3D9", name), arguments)
    };
    assert_eq!(fc(&mut guest, "GetAdapterCount", args![]), 1);
    assert_eq!(
        fc(&mut guest, "GetAdapterIdentifier", args![0u32, 0u32, OUT]),
        0
    );
    let ident = guest.get::<D3DADAPTER_IDENTIFIER9>(OUT);
    assert_eq!({ ident.DriverVersion }, 1);
    let count = fc(&mut guest, "GetAdapterModeCount", args![0u32, 22u32]);
    assert!(count >= 1);
    assert_eq!(
        fc(
            &mut guest,
            "EnumAdapterModes",
            args![0u32, 22u32, 0u32, OUT]
        ),
        0
    );
    let mode = guest.get::<D3DDISPLAYMODE>(OUT);
    assert_eq!(mode.Format, 22);
    assert_eq!(fc(&mut guest, "GetAdapterDisplayMode", args![0u32, OUT]), 0);
    assert_eq!(
        fc(
            &mut guest,
            "CheckDeviceType",
            args![0u32, 1i32, 22u32, 21u32, 1i32]
        ),
        0
    );
    assert_eq!(
        fc(
            &mut guest,
            "CheckDeviceFormat",
            args![0u32, 1i32, 22u32, 0u32, 3i32, 21u32]
        ),
        0
    );
    guest.put(OUT, 0u32);
    assert_eq!(
        fc(
            &mut guest,
            "CheckDeviceMultiSampleType",
            args![0u32, 1i32, 21u32, 1i32, 0i32, OUT]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(OUT), 1);
    assert_eq!(
        fc(
            &mut guest,
            "CheckDepthStencilMatch",
            args![0u32, 1i32, 22u32, 21u32, 75u32]
        ),
        0
    );
    assert_eq!(
        fc(
            &mut guest,
            "CheckDeviceFormatConversion",
            args![0u32, 1i32, 21u32, 21u32]
        ),
        0
    );
    assert_eq!(fc(&mut guest, "GetDeviceCaps", args![0u32, 1i32, OUT]), 0);
    assert_eq!(guest.get::<D3DCAPS9>(OUT).DeviceType, 1);
    assert_eq!(
        guest.call64(DLL, "IDirect3D9::GetAdapterMonitor", args![factory, 0u32]),
        0x0001_0001
    );
    assert_eq!(guest.method(factory, 2, args![]), 0);

    // Direct3DCreate9Ex & IDirect3D9Ex methods.
    guest.put(OUT, JUNK);
    assert_eq!(guest.call(DLL, "Direct3DCreate9Ex", args![32u32, OUT]), 0);
    let factory_ex = guest.get::<u64>(OUT);
    guest.check_interface(factory_ex);
    let filter = D3DDISPLAYMODEFILTER {
        Size: size_of::<D3DDISPLAYMODEFILTER>() as u32,
        Format: 22,
        ScanLineOrdering: 1,
    };
    guest.put(RECORD, filter);
    assert!(
        guest.method(
            factory_ex,
            slot("IDirect3D9Ex", "GetAdapterModeCountEx"),
            args![0u32, RECORD]
        ) >= 1
    );
    guest.put(
        OUT,
        D3DDISPLAYMODEEX {
            Size: size_of::<D3DDISPLAYMODEEX>() as u32,
            ..D3DDISPLAYMODEEX::default()
        },
    );
    assert_eq!(
        guest.method(
            factory_ex,
            slot("IDirect3D9Ex", "GetAdapterDisplayModeEx"),
            args![0u32, OUT, DATA]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(DATA), 1);
    assert_eq!(
        guest.method(
            factory_ex,
            slot("IDirect3D9Ex", "GetAdapterLUID"),
            args![0u32, OUT]
        ),
        0
    );
    assert_eq!(guest.get::<u64>(OUT), 1);
    assert_eq!(guest.method(factory_ex, 2, args![]), 0);

    // Device Clear, lighting/material, clip status, palette, query, and Ex stubs.
    assert_eq!(
        device_call(
            &mut guest,
            device,
            "Clear",
            args![0u32, 0u64, 1u32, 0xff11_2233u32, 1.0f32, 0u32]
        ),
        0
    );
    guest.put(RECORD, [1.0f32; 17]);
    assert_eq!(
        device_call(&mut guest, device, "SetMaterial", args![RECORD]),
        0
    );
    assert_eq!(
        device_call(&mut guest, device, "GetMaterial", args![OUT]),
        0
    );
    assert_eq!(guest.get::<[f32; 17]>(OUT), [1.0; 17]);
    let mut light = [0u32; 26];
    light[0] = 3; // directional
    guest.put(RECORD, light);
    assert_eq!(
        device_call(&mut guest, device, "SetLight", args![0u32, RECORD]),
        0
    );
    assert_eq!(
        device_call(&mut guest, device, "LightEnable", args![0u32, 1i32]),
        0
    );
    assert_eq!(
        device_call(&mut guest, device, "GetLightEnable", args![0u32, OUT]),
        0
    );
    assert_eq!(guest.get::<i32>(OUT), 128);
    guest.put(RECORD, [7u32, 9]);
    assert_eq!(
        device_call(&mut guest, device, "SetClipStatus", args![RECORD]),
        0
    );
    assert_eq!(
        device_call(&mut guest, device, "GetClipStatus", args![OUT]),
        0
    );
    assert_eq!(guest.get::<[u32; 2]>(OUT), [7, 9]);

    // Query roundtrip (event query).
    assert_eq!(
        device_call(&mut guest, device, "CreateQuery", args![8i32, OUT]),
        0
    );
    let query = guest.get::<u64>(OUT);
    assert_eq!(
        guest.method(query, slot("IDirect3DQuery9", "GetType"), args![]),
        8
    );
    assert_eq!(
        guest.method(query, slot("IDirect3DQuery9", "GetDataSize"), args![]),
        4
    );
    assert_eq!(
        guest.method(query, slot("IDirect3DQuery9", "Issue"), args![1u32]),
        0
    );
    guest.put(OUT, 0u32);
    assert_eq!(
        guest.method(
            query,
            slot("IDirect3DQuery9", "GetData"),
            args![OUT, 4u32, 1u32]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(OUT), 1);
    assert_eq!(guest.method(query, 2, args![]), 0);

    // Unimplemented Ex stubs return UNAVAILABLE cleanly.
    for stub in [
        "IDirect3DDevice9Ex::SetConvolutionMonoKernel",
        "IDirect3DDevice9Ex::ComposeRects",
        "IDirect3DDevice9Ex::GetGPUThreadPriority",
        "IDirect3DDevice9Ex::SetGPUThreadPriority",
        "IDirect3DDevice9Ex::CheckResourceResidency",
        "IDirect3DSwapChain9Ex::GetPresentStats",
    ] {
        assert_eq!(guest.call(DLL, stub, args![device]), UNAVAILABLE, "{stub}");
    }

    // Releasing a resource with 64-bit IUnknown private data releases the private interface.
    let s = surface(&mut guest, device);
    let interface = REGION;
    let vtable = GuestPtr64::new(interface + 0x20);
    let counter = GuestPtr64::default();
    guest.put(interface, Header64 { vtable, counter });
    guest.put(interface + 0x20, [CALLBACK, CALLBACK + 1, CALLBACK + 2]);
    let set = args![s, DATA, interface, 8u32, 1u32];
    assert!(
        guest
            .outcome(DLL, "IDirect3DSurface9::SetPrivateData", set)
            .is_none()
    );
    assert_eq!(guest.entered_code().0, CALLBACK + 1);
    assert_eq!(guest.answer(2), Some(0));
    assert!(
        guest
            .outcome(DLL, "IDirect3DSurface9::Release", args![s])
            .is_none()
    );
    let (code, given) = guest.entered_code();
    assert_eq!((code, given[0]), (CALLBACK + 2, interface));
    assert_eq!(guest.answer(1), Some(0));
}
