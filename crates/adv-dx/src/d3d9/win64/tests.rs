//! A 64-bit caller draws and presents through the full handlers.
use super::*;
use crate::win64::tests::{Arg, CALLBACK, DATA, Guest, UNMAPPED, args, slot};
use adv_cpu::body::Stop;
use adv_device::gpu::test_support;

mod bridged;

const RECTS: u64 = DATA + 0x100;
const REGION: u64 = DATA + 0x200;

/// Images published so far.
#[derive(Default)]
struct Presents(u64);

#[derive(Default)]
struct Surfaces {
    next: u32,
    targets: BTreeMap<u32, Target>,
}

struct Win64Fixture {
    guest: Guest,
    device: u64,
    back: u32,
    _service: adv_sync::background::Service,
}

impl Win64Fixture {
    fn image(&mut self, surface: u32) -> adv_device::gpu::Image {
        let env = self.guest.env();
        let surface_id = resources::resource(&env, surface).unwrap().surface.unwrap();
        env.ext.get::<Surfaces>().targets[&surface_id].image.clone()
    }

    fn pixels(&mut self, image: &adv_device::gpu::Image) -> Vec<u8> {
        let mut env = self.guest.env();
        let ids: Vec<_> = env
            .services
            .objects
            .hosts_in::<adv_abi::com::ComObject<Payload>>(com(&env).namespace())
            .filter_map(|(id, _)| {
                matches!(
                    com(&env).get_identity(&env.services.objects, id),
                    Some(Payload::Device(_))
                )
                .then_some(id)
            })
            .collect();
        for id in ids {
            let _ = dirty::flush_all(&mut env, id, |_| ServiceOutcome::Return(0));
            let token = 1;
            let _ = recording::flush(&mut env, id, token, recording::Reason::Readback);
            recording::unlock(&mut env, id, token);
        }
        let mut transfer = env
            .ext
            .get_mut::<State>()
            .gpu
            .as_mut()
            .unwrap()
            .readback(image, None)
            .unwrap();
        transfer.take_completion_job().unwrap()();
        transfer.poll().unwrap().unwrap()
    }
}

fn fixture() -> Win64Fixture {
    let mut m = crate::d3d9::tests::machine();
    m.sys.objects = Objects::default();
    m.ext.get_mut::<State>().com = Com::new(&mut m.sys.objects).unwrap();
    let gpu = adv_device::gpu::test_support::request(!cfg!(any(
        target_os = "macos",
        target_os = "android"
    )))
    .unwrap();
    let wake = std::sync::Arc::new(adv_sync::WakeEvent::new().unwrap());
    let mut builder = adv_sync::background::Builder::new((*wake).clone()).unwrap();
    let sender = builder.sender(8, 8).unwrap();
    let service = builder.start().unwrap();
    m.ext.insert(Surfaces::default());
    m.ext.insert(Presents::default());
    let state = m.ext.get_mut::<State>();
    state.gpu = Some(gpu);
    state.sender = Some(Rc::new(RefCell::new(sender)));
    state.wake = Some(wake);
    state.provider.insert = |ext, target| {
        let s = ext.get_mut::<Surfaces>();
        s.next += 1;
        s.targets.insert(s.next, target);
        Ok(s.next)
    };
    state.provider.target = |ext, surface| ext.get::<Surfaces>().targets.get(&surface).cloned();
    state.provider.replace = |ext, surface, target| {
        *ext.get_mut::<Surfaces>().targets.get_mut(&surface).unwrap() = target;
        Ok(())
    };
    state.provider.remove = |ext, _, surface| {
        ext.get_mut::<Surfaces>().targets.remove(&surface).unwrap();
        Ok(())
    };
    state.provider.present = |env, _, surface, _, gpu| {
        let target = (env.ext.get::<State>().provider.target)(env.ext, surface).unwrap();
        let serial = env.ext.get::<Presents>().0 + 1;
        test_support::present(gpu, &target.image, None, serial)?;
        env.ext.get_mut::<Presents>().0 = serial;
        Ok(serial)
    };
    state.provider.present_copy = state.provider.present;
    state.provider.presentation_serial = |ext, _, _| Some(ext.get::<Presents>().0);
    let mut guest = Guest::new(m);
    let factory = guest.call64("d3d9.dll", "Direct3DCreate9", args![32u32]);
    assert_ne!(factory, 0);
    let params = PresentParameters64::from_nine(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        BackBufferCount: 1,
        SwapEffect: 1,
        hDeviceWindow: 0x7788,
        Windowed: 1,
        ..D3DPRESENT_PARAMETERS::default()
    });
    guest.put(RECORD, params);
    let created = guest.method(
        factory,
        slot("IDirect3D9", "CreateDevice"),
        args![0u32, 1i32, 0x7788u64, 0x22u32, RECORD, OUT],
    );
    assert_eq!(created, 0);
    let device = guest.get::<u64>(OUT);
    assert_ne!(device, 0);
    let back = {
        let env = guest.env();
        let id = super::device(&env, device as u32)
            .unwrap()
            .chain
            .back_buffer
            .unwrap();
        let Some(Payload::Resource(r)) = com(&env).get_identity(&env.services.objects, id) else {
            panic!()
        };
        r.pointer
    };
    Win64Fixture {
        guest,
        device,
        back,
        _service: service,
    }
}

/// Call a method of `device` through its 64-bit vtable.
fn device_call(guest: &mut Guest, device: u64, name: &str, arguments: &[Arg]) -> u32 {
    guest.method(device, slot("IDirect3DDevice9", name), arguments)
}

/// A buffer of the device holding `bytes`.
fn buffer(guest: &mut Guest, device: u64, face: &str, format: u32, bytes: &[u8]) -> u64 {
    let length = bytes.len() as u32;
    let create = args![length, 0u32, format, 1u32, OUT, 0u64];
    let created = device_call(guest, device, &format!("Create{face}"), create);
    assert_eq!(created, 0);
    let buffer = guest.get::<u64>(OUT);
    let face = format!("IDirect3D{face}9");
    let mut call = |name, arguments: &[Arg]| guest.method(buffer, slot(&face, name), arguments);
    assert_eq!(call("Lock", args![0u32, 0u32, OUT, 0u32]), 0);
    let at = guest.get::<u64>(OUT);
    guest.vm.memory.write(at, bytes).unwrap();
    let mut call = |name, arguments: &[Arg]| guest.method(buffer, slot(&face, name), arguments);
    assert_eq!(call("Unlock", args![]), 0);
    buffer
}

// spec: GFX-REC-1
#[test]
fn draws_reach_the_target_with_and_without_indices() {
    const FVF: u32 = 0x44; // D3DFVF_XYZRHW | D3DFVF_DIFFUSE
    let mut f = fixture();
    let device = f.device;
    let mut vertices = Vec::new();
    // The second triangle is the first in another color.
    for color in [0xff40_80c0u32, 0xffc0_8040] {
        for (x, y) in [(1f32, 1f32), (15., 1.), (1., 11.)] {
            vertices.extend([x, y, 0., 1.].map(f32::to_bits));
            vertices.push(color);
        }
    }
    let vertices = bytemuck::cast_slice(&vertices);
    let vertices = buffer(&mut f.guest, device, "VertexBuffer", FVF, vertices);
    let indices = [0xffffu16, 0, 1, 2];
    let indices = bytemuck::cast_slice(&indices);
    let indices = buffer(&mut f.guest, device, "IndexBuffer", 101, indices);

    let mut pixel = [[0; 4]; 2];
    for (indexed, pixel) in pixel.iter_mut().enumerate() {
        let mut call =
            |name: &str, arguments: &[Arg]| device_call(&mut f.guest, device, name, arguments);
        assert_eq!(call("SetFVF", args![FVF]), 0);
        assert_eq!(call("SetRenderState", args![22u32, 1u32]), 0);
        let stream = args![0u32, vertices, 0u32, 20u32];
        assert_eq!(call("SetStreamSource", stream), 0);
        assert_eq!(call("SetIndices", args![indices]), 0);
        assert_eq!(call("DrawPrimitive", args![4u32, 0u32, 1u32]), INVALID);
        assert_eq!(call("BeginScene", args![]), 0);
        assert_eq!(call("DrawPrimitive", args![9u32, 0u32, 0u32]), INVALID);
        let drawn = if indexed == 0 {
            call("DrawPrimitive", args![4u32, 0u32, 1u32])
        } else {
            // The base vertex is the second triangle's; four arguments, with
            // the start and count, are on the stack.
            let draw = args![4u32, 3i32, 0u32, 3u32, 1u32, 1u32];
            call("DrawIndexedPrimitive", draw)
        };
        assert_eq!(drawn, 0);
        assert_eq!(call("EndScene", args![]), 0);
        let back = f.image(f.back);
        let at = (2 * 16 + 2) * 4;
        pixel.copy_from_slice(&f.pixels(&back)[at..at + 4]);
    }
    assert_eq!(pixel, [[192, 128, 64, 255], [64, 128, 192, 255]]);
}

// spec: GFX-REC-1
#[test]
fn presents_read_64_bit_regions_once_the_device_is_known() {
    let mut f = fixture();
    let device = f.device;
    let guest = &mut f.guest;
    let presents = |guest: &Guest| guest.ext.get::<Presents>().0;
    let present = |guest: &mut Guest, source: u64, dirty: u64| {
        let present = args![source, 0u64, 0u64, dirty];
        device_call(guest, device, "Present", present)
    };
    assert_eq!(present(guest, 0, 0), 0);
    assert_eq!(presents(guest), 1);
    let rect = |right| RECT {
        left: 2,
        top: 2,
        right,
        bottom: 6,
    };
    guest.put(RECTS, rect(8));
    assert_eq!(present(guest, RECTS, 0), 0);
    assert_eq!(presents(guest), 2);

    guest.put(RECTS, rect(2));
    guest.put(REGION, [32u32, 1, 0, 0, 0, 0, 0, 0]);
    for (source, dirty) in [
        (RECTS, 0),
        (UNMAPPED - 8, 0),
        // Only a COPY chain takes a dirty region, whole or not.
        (0, REGION),
        (0, UNMAPPED - 16),
    ] {
        assert_eq!(present(guest, source, dirty), INVALID);
    }
    let name = "IDirect3DDevice9::Present";
    let nobody = args![device + 8, 0u64, 0u64, 0u64, 0u64];
    assert_eq!(guest.call("d3d9.dll", name, nobody), INVALID);
    let elsewhere = args![0u64, 0u64, 1u64 << 32 | 0x7788, 0u64];
    let elsewhere = device_call(guest, device, "Present", elsewhere);
    assert_eq!(elsewhere, UNAVAILABLE);
    let name = "IDirect3DDevice9Ex::PresentEx";
    let flags = args![device, 0u64, 0u64, 0u64, 0u64, 0x8000u32];
    assert_eq!(guest.call("d3d9.dll", name, flags), INVALID);
    assert_eq!(presents(guest), 2);
}

#[test]
fn dirty_regions_are_measured_before_they_are_read() {
    let mut f = fixture();
    let guest = &mut f.guest;
    let header = |size, kind, count, bytes| [size, kind, count, bytes, 0u32, 0, 0, 0];
    let mut read = |at: u64, header: [u32; 8]| {
        guest.put(at, header);
        let entry: crate::win64::Entry = |call| {
            let (dirty,) = call.arguments::<(GuestPtr64<()>,)>()?;
            let null = GuestPtr64::default();
            let read = regions(call, (null, null, dirty));
            Ok(ServiceOutcome::Return(read.map_or_else(|code| code, |_| 0)))
        };
        guest.run(entry, args![at])
    };
    assert_eq!(read(REGION, header(32, 1, 2, 32)), 0);
    assert_eq!(read(REGION, header(32, 1, 2, 31)), INVALID);
    assert_eq!(read(REGION, header(24, 1, 0, 0)), INVALID);
    assert_eq!(read(REGION, header(32, 2, 0, 0)), INVALID);
    assert_eq!(read(REGION, header(32, 1, 1 << 28, 0)), INVALID);
    // The header is mapped, the rectangle it counts is not.
    assert_eq!(read(UNMAPPED - 32, header(32, 1, 0, 0)), 0);
    assert_eq!(read(UNMAPPED - 32, header(32, 1, 1, 0)), INVALID);
}

const RECORD: u64 = DATA + 0x400;
const OUT: u64 = DATA + 0x800;

/// A setter that reads a record and the getter that returns it, which take the
/// same arguments around its address.
struct Record {
    set: &'static str,
    get: &'static str,
    leading: Vec<Arg>,
    words: Vec<u32>,
    trailing: Vec<Arg>,
}

impl Record {
    fn new(set: &'static str, get: &'static str, leading: &[Arg], words: Vec<u32>) -> Self {
        Self {
            set,
            get,
            leading: leading.to_vec(),
            words,
            trailing: Vec::new(),
        }
    }
    fn arguments(&self, at: u64) -> Vec<Arg> {
        [&self.leading[..], args![at], &self.trailing[..]].concat()
    }
    fn put(&self, guest: &mut Guest) {
        let bytes = bytemuck::cast_slice(&self.words);
        guest.vm.memory.write(RECORD, bytes).unwrap();
    }
}

fn records() -> Vec<Record> {
    let bits = |values: &[f32]| values.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    let matrix: Vec<f32> = (0..16).map(|i| 1.0 + i as f32).collect();
    let viewport = [vec![1, 2, 8, 6], bits(&[0.0, 0.5])].concat();
    let plane = bits(&[1.0, 2.0, 3.0, 4.0]);
    let mut records = vec![
        Record::new("SetViewport", "GetViewport", &[], viewport),
        Record::new("SetScissorRect", "GetScissorRect", &[], vec![1, 2, 9, 8]),
        Record::new("SetTransform", "GetTransform", args![2u32], bits(&matrix)),
        Record::new("SetClipPlane", "GetClipPlane", args![3u32], plane),
    ];
    for (set, get, words) in [
        ("SetVertexShaderConstantF", "GetVertexShaderConstantF", 8),
        ("SetVertexShaderConstantI", "GetVertexShaderConstantI", 8),
        ("SetVertexShaderConstantB", "GetVertexShaderConstantB", 2),
        ("SetPixelShaderConstantF", "GetPixelShaderConstantF", 8),
        ("SetPixelShaderConstantI", "GetPixelShaderConstantI", 8),
        ("SetPixelShaderConstantB", "GetPixelShaderConstantB", 2),
    ] {
        records.push(Record {
            trailing: args![2u32].to_vec(),
            ..Record::new(set, get, args![5u32], vec![1; words])
        });
    }
    records
}

fn body(guest: &mut Guest, device: u64, name: &str, arguments: &[Arg]) -> Result<u32, Stop> {
    let mut services = adv_cpu::body::Services::default();
    direct::body_services_ext(&guest.ext, &mut services);
    let name = format!("IDirect3DDevice9::{name}");
    let arguments = [args![device], arguments].concat();
    guest.body("d3d9.dll", &name, &arguments, services)
}

// spec: GFX-REC-1
#[test]
fn calls_a_recording_device_stops_finish_in_their_full_entries() {
    let mut f = fixture();
    let device = f.device;
    let guest = &mut f.guest;
    assert_eq!(device_call(guest, device, "BeginStateBlock", args![]), 0);
    let read = |guest: &mut Guest, record: &Record| {
        let (get, arguments) = (record.get, record.arguments(OUT));
        guest.put(OUT, [0xccu8; 128]);
        assert_eq!(device_call(guest, device, get, &arguments), 0, "{get}");
        let full = guest.get::<[u32; 32]>(OUT);
        // A body answers the same.
        guest.put(OUT, [0xccu8; 128]);
        assert_eq!(body(guest, device, get, &arguments), Ok(0), "{get}");
        assert_eq!(guest.get::<[u32; 32]>(OUT), full, "{get}");
        let (read, rest) = full.split_at(record.words.len());
        assert!(rest.iter().all(|&word| word == 0xcccc_cccc), "{get}");
        read.to_vec()
    };
    for record in &records() {
        let before = read(guest, record);
        assert_ne!(before, record.words, "{}", record.get);
        record.put(guest);
        let (set, arguments) = (record.set, record.arguments(RECORD));
        let stopped = body(guest, device, set, &arguments);
        assert_eq!(stopped, Err(Stop::Guest), "{set}");
        assert_eq!(device_call(guest, device, set, &arguments), 0, "{set}");
        // Recorded, not made.
        assert_eq!(read(guest, record), before, "{}", record.get);
    }
    assert_eq!(device_call(guest, device, "EndStateBlock", args![OUT]), 0);
    let block = guest.get::<u64>(OUT);
    let mut call = |name: &str| {
        let name = format!("IDirect3DStateBlock9::{name}");
        guest.call("d3d9.dll", &name, args![block])
    };
    assert_eq!(call("Apply"), 0);
    assert_eq!(call("Capture"), 0);
    for record in &records() {
        assert_eq!(read(guest, record), record.words, "{}", record.get);
    }
}

// spec: GFX-REC-1
#[test]
fn full_entries_settle_the_device_then_judge_what_they_read() {
    let mut f = fixture();
    let device = f.device;
    let guest = &mut f.guest;
    for record in &records() {
        let (set, get) = (record.set, record.get);
        record.put(guest);
        let mut call = |this: u64, name: &str, at: u64| {
            let arguments = [args![this], &record.arguments(at)].concat();
            let name = format!("IDirect3DDevice9::{name}");
            guest.accesses("d3d9.dll", &name, &arguments)
        };
        for this in [0, device + 8, device | 1 << 32] {
            assert_eq!(call(this, set, RECORD), (INVALID, 0), "{set}");
            assert_eq!(call(this, get, OUT), (INVALID, 0), "{get}");
        }
        assert_eq!(call(device, set, UNMAPPED - 4).0, INVALID, "{set}");
        assert_eq!(call(device, get, UNMAPPED - 4).0, INVALID, "{get}");
        assert_eq!(call(device, set, RECORD).0, 0, "{set}");
        assert_eq!(call(device, get, OUT).0, 0, "{get}");
        let read = guest.get::<[u32; 32]>(OUT);
        assert_eq!(read[..record.words.len()], record.words, "{get}");
    }
    let mut call = |name: &str, arguments: &[Arg]| device_call(guest, device, name, arguments);
    // Values no device takes, and names it does not have.
    assert_eq!(call("SetTransform", args![1u32, RECORD]), UNAVAILABLE);
    assert_eq!(call("MultiplyTransform", args![1u32, RECORD]), UNAVAILABLE);
    assert_eq!(call("GetTransform", args![1u32, OUT]), INVALID);
    assert_eq!(call("SetClipPlane", args![6u32, RECORD]), INVALID);
    assert_eq!(call("GetClipPlane", args![6u32, OUT]), INVALID);
    let past = args![255u32, RECORD, 2u32];
    assert_eq!(call("SetVertexShaderConstantF", past), INVALID);
    assert_eq!(call("GetVertexShaderConstantF", past), INVALID);
    let none = args![0u32, 0u64, 0u32];
    assert_eq!(call("SetPixelShaderConstantF", none), 0);
    assert_eq!(call("GetPixelShaderConstantF", none), 0);
    guest.put(RECORD, [f32::NAN; 16]);
    let mut call = |name: &str, arguments: &[Arg]| device_call(guest, device, name, arguments);
    assert_eq!(call("SetTransform", args![2u32, RECORD]), INVALID);
    assert_eq!(call("MultiplyTransform", args![2u32, RECORD]), INVALID);
    assert_eq!(call("SetClipPlane", args![0u32, RECORD]), INVALID);
}

// spec: GFX-REC-1
#[test]
fn scalar_getters_and_texture_levels_answer_without_their_bodies() {
    let mut f = fixture();
    let device = f.device;
    let guest = &mut f.guest;
    let create = args![8u32, 4u32, 2u32, 0u32, 21u32, 1u32, OUT, 0u64];
    assert_eq!(device_call(guest, device, "CreateTexture", create), 0);
    let texture = guest.get::<u64>(OUT);
    for (set, get, option, value) in [
        ("SetRenderState", "GetRenderState", args![22u32], 1u32),
        (
            "SetTextureStageState",
            "GetTextureStageState",
            args![0u32, 1u32],
            2,
        ),
        ("SetSamplerState", "GetSamplerState", args![0u32, 5u32], 2),
        ("SetFVF", "GetFVF", args![], 0x44),
        ("SetStreamSourceFreq", "GetStreamSourceFreq", args![0u32], 1),
    ] {
        let arguments = [option, args![value]].concat();
        assert_eq!(device_call(guest, device, set, &arguments), 0, "{set}");
        let mut get_at = |at: u64| {
            let arguments = [option, args![at]].concat();
            device_call(guest, device, get, &arguments)
        };
        assert_eq!(get_at(UNMAPPED), INVALID, "{get}");
        assert_eq!(get_at(OUT), 0, "{get}");
        assert_eq!(guest.get::<u32>(OUT), value, "{get}");
    }
    let mut level = |this: u64, level: u32, at: u64| {
        let name = "IDirect3DTexture9::GetLevelDesc";
        guest.call("d3d9.dll", name, args![this, level, at])
    };
    assert_eq!(level(texture, 1, OUT), 0);
    assert_eq!(level(texture, 2, OUT), INVALID);
    assert_eq!(level(device, 0, OUT), INVALID);
    assert_eq!(level(texture, 0, UNMAPPED - 8), INVALID);
    let desc = guest.get::<D3DSURFACE_DESC>(OUT);
    assert_eq!((desc.Width, desc.Height, desc.Format), (4, 2, 21));
}
