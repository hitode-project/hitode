//! Pixels a 64-bit caller moves, on the device's GPU.
use super::*;
use crate::d3d11::caps::FeatureLevel;
use crate::d3d11::desc::Bind;
use adv_abi::gfx_iids::*;
use adv_abi::types::{D3D11_BOX, D3D11_TEXTURE3D_DESC, DXGI_SAMPLE_DESC};
use std::sync::Arc;

const SOFTWARE_ADAPTER: bool = !cfg!(any(target_vendor = "apple", target_os = "android"));
const LIST: &str = "ID3D11DeviceContext2";
const IID: u64 = DATA + 0x40;

/// `D3D11_MAPPED_SUBRESOURCE`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Mapped {
    data: u64,
    row_pitch: u32,
    depth_pitch: u32,
}

fn fixture() -> Fixture {
    fixture_on(super::super::super::tests::machine())
}

/// A guest whose objects have at most 64 references each.
fn frugal() -> Fixture {
    let limits = adv_machine::ObjectLimits {
        references: 64,
        ..Default::default()
    };
    fixture_on(super::super::super::tests::machine_with_limits(limits))
}

/// A device that answers for Direct3D 10 too, and that interface of it.
fn fixture_10() -> (Fixture, u64) {
    let machine = super::super::super::tests::machine();
    let mut f = Fixture::of(with_gpu(machine), 0x8000_0000);
    let device = f.device;
    let device = f.face(device, IID_ID3D10DEVICE1);
    (f, device)
}

fn fixture_on(machine: Machine<adv_cpu::JitCpu>) -> Fixture {
    Fixture::of(with_gpu(machine), 0)
}

fn with_gpu(mut machine: Machine<adv_cpu::JitCpu>) -> Machine<adv_cpu::JitCpu> {
    let gpu = adv_device::gpu::Gpu::request(SOFTWARE_ADAPTER).unwrap();
    let level = FeatureLevel::L11_0;
    let report = crate::d3d11::caps::tests::fixture_report(level);
    let state = machine.ext.get_mut::<State>();
    state.devices.reports[level.column()] = Some(Arc::new(report));
    state.execution = Some(gpu::Execution::new(gpu));
    machine
}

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

impl Fixture {
    fn create<T: Pod>(&mut self, name: &str, desc: T) -> u64 {
        self.guest.put(DESC, desc);
        self.guest.put(OUT, JUNK);
        assert_eq!(self.device(name, args![DESC, 0u64, OUT]), 0);
        self.guest.get(OUT)
    }

    /// `this` as the interface that goes by `iid`.
    fn face(&mut self, this: u64, iid: Iid) -> u64 {
        self.guest.put(IID, iid);
        self.guest.put(OUT, JUNK);
        assert_eq!(self.guest.method(this, 0, args![IID, OUT]), 0);
        self.guest.get(OUT)
    }

    /// Whether the front takes the first subresource for mapped, by a map it
    /// has seen no end of.
    fn is_mapped(&mut self, resource: u64) -> bool {
        let env = self.guest.env();
        let table = table(&env);
        let object = table.get_mut(&mut env.services.objects, resource as u32);
        let storage = object.and_then(Object::mapping).unwrap();
        storage.capture_revision().is_none()
    }

    fn on(&mut self, context: u64, name: &str, arguments: &[Arg]) -> u32 {
        let arguments = [args![context], arguments].concat();
        let name = format!("{LIST}::{name}");
        self.guest.call("d3d11.dll", &name, &arguments)
    }

    fn map(&mut self, context: u64, resource: u64, access: u32) -> (u32, Mapped) {
        self.guest.put(OUT, [JUNK; 2]);
        let map = args![resource, 0u32, access, 0u32, OUT];
        let answer = self.on(context, "Map", map);
        (answer, self.guest.get(OUT))
    }

    /// The `size` first words of each of `rows` rows of a staging resource.
    fn read(&mut self, staging: u64, source: u64, [size, rows, slices]: [u32; 3]) -> Vec<u32> {
        let context = self.context;
        assert_eq!(self.on(context, "CopyResource", args![staging, source]), 0);
        let (answer, mapped) = self.map(context, staging, 1);
        assert_eq!(answer, 0);
        let mut words = Vec::new();
        for z in 0..slices {
            for y in 0..rows {
                let at = u64::from(z * mapped.depth_pitch + y * mapped.row_pitch);
                words.extend(self.guest.words(mapped.data + at, size));
            }
        }
        self.on(context, "Unmap", args![staging, 0u32]);
        words
    }

    fn deferred(&mut self) -> u64 {
        self.guest.put(OUT, JUNK);
        assert_eq!(self.device("CreateDeferredContext", args![0u32, OUT]), 0);
        self.guest.get(OUT)
    }

    fn finish(&mut self, deferred: u64) -> u64 {
        self.guest.put(OUT, JUNK);
        let finish = args![0u32, OUT];
        assert_eq!(self.on(deferred, "FinishCommandList", finish), 0);
        self.guest.get(OUT)
    }
}

/// Rows of `pitch` bytes that end where memory does, with their pixels.
fn rows(f: &mut Fixture, size: u32, rows: u32, pitch: u64) -> (u64, Vec<u32>) {
    let start = UNMAPPED - (u64::from(rows - 1) * pitch + 4 * u64::from(size));
    let mut pixels = Vec::new();
    for y in 0..rows {
        for x in 0..size {
            let pixel = 0xff00_0000 | y << 8 | x;
            let at = start + u64::from(y) * pitch + 4 * u64::from(x);
            f.guest.put(at, pixel);
            pixels.push(pixel);
        }
    }
    (start, pixels)
}

fn staging(desc: D3D11_TEXTURE2D_DESC) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Usage: 3,
        BindFlags: 0,
        CPUAccessFlags: 0x2_0000,
        MiscFlags: 0,
        ..desc
    }
}

// Gate a real copy's notification independently of GPU speed. Only the
// submission callback has the wake, so worker admission cannot satisfy it.
fn parked_map(
    f: &mut Fixture,
    source: u64,
    dest: u64,
) -> (
    u32,
    adv_machine::ServiceContinuation,
    std::sync::mpsc::Sender<()>,
) {
    use adv_machine::Wait;
    let wake = adv_sync::WakeEvent::new().unwrap();
    let state = f.guest.ext.get_mut::<State>();
    let table = state.table;
    state.execution.as_mut().unwrap().wake = Some(wake.clone());
    assert_eq!(f.on(f.context, "CopyResource", args![dest, source]), 0);
    let object = table
        .get_mut(&mut f.guest.services.objects, dest as u32)
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let fence = object
        .pending()
        .get_mut(&0)
        .unwrap()
        .ready
        .replace(receive)
        .unwrap();
    f.guest.put(OUT, [JUNK; 2]);
    let args = args![f.context, dest, 0u32, 1u32, 0u32, OUT];
    let outcome = f
        .guest
        .outcome("d3d11.dll", "ID3D11DeviceContext2::Map", args);
    let Some(ServiceOutcome::Block {
        wait: Wait::Object {
            handle,
            deadline: None,
        },
        then,
        allow_time_skip: false,
    }) = outcome
    else {
        panic!("pending Map must park its caller");
    };
    assert!(wake.wait(Some(std::time::Duration::from_secs(10))).unwrap());
    fence.try_recv().unwrap();
    assert!(!pump_map(&mut f.guest));
    assert!(!f.guest.services.try_acquire(0, handle));
    assert_eq!(f.guest.get::<[u64; 2]>(OUT), [JUNK; 2]);
    (handle, then, send)
}

fn pump_map(guest: &mut Guest) -> bool {
    crate::d3d11::pump64(&mut guest.vm, &mut guest.services, &mut guest.ext, 1).unwrap()
}

fn resume_map(guest: &mut Guest, handle: u32, then: adv_machine::ServiceContinuation) -> u32 {
    use adv_machine::{Resume, WakeReason};
    assert!(pump_map(guest));
    assert!(!pump_map(guest));
    assert!(guest.services.try_acquire(0, handle));
    let result = then(&mut guest.env(), Resume::Woke(WakeReason::Signaled));
    assert!(crate::win64::settle(guest, result).is_none());
    assert!(guest.services.objects.get(handle).is_none());
    guest.state.regs[adv_abi::guest::ms_x64::Gpr::Rax as usize] as u32
}

// spec: GFX-REC-7 GFX-REC-8
#[test]
fn staging_map_resumes_on_its_fence_and_publishes_once() {
    let mut f = fixture();
    let source = f.create("CreateTexture2D", image(2));
    let dest = f.create("CreateTexture2D", staging(image(2)));
    let lock = device::state(&f.guest.env(), f.device as u32)
        .ok()
        .unwrap()
        .thread_lock;
    #[cfg(feature = "d3d9-counters")]
    let before = gpu::traffic(&f.guest.ext).unwrap();
    f.guest.put(WORDS, [1u32, 2, 3, 4]);
    let update = args![source, 0u32, 0u64, WORDS, 8u32, 0u32];
    assert_eq!(f.on(f.context, "UpdateSubresource", update), 0);
    let (event, then, send) = parked_map(&mut f, source, dest);
    assert!(f.guest.ext.get::<State>().current_context.is_none());
    let context = f.context;
    f.guest.within(|guest| {
        let name = "ID3D11DeviceContext2::Map";
        let probe = args![context, dest, 0u32, 1u32, 0x100000u32, OUT];
        assert_eq!(guest.call("d3d11.dll", name, probe), 0x887a000a);
        let invalid = args![context, dest, 0u32, 2u32, 0u32, OUT];
        assert_eq!(guest.call("d3d11.dll", name, invalid), INVALID);
    });
    assert!(f.guest.services.try_acquire(1, lock));
    send.send(()).unwrap();
    assert!(!pump_map(&mut f.guest));
    assert!(!f.guest.services.try_acquire(0, lock));
    assert!(f.guest.services.objects.abandon_mutexes(1));
    assert!(f.guest.services.try_acquire(1, lock));
    assert!(!pump_map(&mut f.guest));
    f.guest.services.release_mutex(lock);
    assert_eq!(resume_map(&mut f.guest, event, then), 0);
    let mapped = f.guest.get::<Mapped>(OUT);
    assert_eq!(f.guest.words(mapped.data, 2), [1, 2]);
    assert_eq!(
        f.guest.words(mapped.data + u64::from(mapped.row_pitch), 2),
        [3, 4]
    );
    #[cfg(feature = "d3d9-counters")]
    {
        let after = gpu::traffic(&f.guest.ext).unwrap();
        assert_eq!(after.submissions - before.submissions, 1);
        assert_eq!(after.readback_bytes - before.readback_bytes, 16);
        assert_eq!(gpu::frame_counters(&f.guest.ext).unwrap().maps, 1);
    }
}

// spec: GFX-REC-7
#[test]
fn staging_map_rechecks_a_copy_replaced_after_wakeup() {
    use adv_machine::{Resume, WakeReason};
    let mut f = fixture();
    let source = f.create("CreateTexture2D", image(2));
    let dest = f.create("CreateTexture2D", staging(image(2)));
    let (event, then, send) = parked_map(&mut f, source, dest);
    send.send(()).unwrap();
    assert!(pump_map(&mut f.guest));
    assert!(f.guest.services.try_acquire(0, event));
    let waiter = f.guest.state.clone();
    f.guest.put(WORDS, [9u32, 8, 7, 6]);
    let update = args![source, 0u32, 0u64, WORDS, 8u32, 0u32];
    assert_eq!(f.on(f.context, "UpdateSubresource", update), 0);
    let (_, other, send) = parked_map(&mut f, source, dest);
    drop(other);
    f.guest.state = waiter;
    let resumed = then(&mut f.guest.env(), Resume::Woke(WakeReason::Signaled));
    let ServiceOutcome::Block { then, .. } = resumed else {
        panic!("the later copy is pending");
    };
    assert!(!f.guest.services.try_acquire(0, event));
    send.send(()).unwrap();
    assert_eq!(resume_map(&mut f.guest, event, then), 0);
    assert_eq!(f.guest.words(f.guest.get::<Mapped>(OUT).data, 2), [9, 8]);
}

// spec: GFX-REC-7 GFX-RES-1
#[test]
fn staging_map_rechecks_lifetime_and_access_and_reaps_abandoned_waits() {
    let mut f = fixture();
    let source = f.create("CreateTexture2D", image(2));
    let dest = f.create("CreateTexture2D", staging(image(2)));
    // Only new contents are read back again.
    let mut changed = 0u32;
    let mut parked_map = |f: &mut Fixture, source, dest| {
        changed += 1;
        f.guest.put(WORDS, [changed; 4]);
        let update = args![source, 0u32, 0u64, WORDS, 8u32, 0u32];
        assert_eq!(f.on(f.context, "UpdateSubresource", update), 0);
        parked_map(f, source, dest)
    };
    let (event, then, send) = parked_map(&mut f, source, dest);
    drop(then);
    assert!(!pump_map(&mut f.guest));
    assert!(f.guest.services.objects.get(event).is_none());
    send.send(()).unwrap();
    let (event, then, send) = parked_map(&mut f, source, dest);
    drop(send);
    assert_eq!(resume_map(&mut f.guest, event, then), 0x887a0005);
    let (event, then, send) = parked_map(&mut f, source, dest);
    f.guest
        .within(|guest| assert_eq!(guest.method(dest, 2, &[]), 0));
    assert!(send.send(()).is_err());
    assert_eq!(resume_map(&mut f.guest, event, then), INVALID);
    let dest = f.create("CreateTexture2D", staging(image(2)));
    let (event, then, send) = parked_map(&mut f, source, dest);
    f.guest.vm.memory.unmap(DATA, 4096).unwrap();
    send.send(()).unwrap();
    assert_eq!(resume_map(&mut f.guest, event, then), INVALID);
}

// spec: GFX-RES-1
#[test]
fn updates_read_only_the_rows_they_name() {
    let mut f = fixture();
    let context = f.context;
    let desc = image(4);
    let texture = f.create("CreateTexture2D", desc);
    let copy = f.create("CreateTexture2D", staging(desc));
    let all = [4, 4, 1];
    for pitch in [16u64, 24] {
        let (data, pixels) = rows(&mut f, 4, 4, pitch);
        let update = args![texture, 0u32, 0u64, data, pitch as u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", update), 0);
        assert_eq!(f.read(copy, texture, all), pixels, "{pitch}");
        // One row more than there is changes nothing.
        f.guest.put(DATA, [0u32; 64]);
        let update = args![texture, 0u32, 0u64, data + 4, pitch as u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", update), INVALID);
        assert_eq!(f.read(copy, texture, all), pixels, "{pitch}");
    }

    let area = |left, right| D3D11_BOX {
        left,
        top: 1,
        front: 0,
        right,
        bottom: 3,
        back: 1,
    };
    let (_, mut pixels) = rows(&mut f, 4, 4, 16);
    f.guest.put(WORDS, [1u32, 2, 0xdead_beef, 3, 4]);
    f.guest.put(DESC, area(1, 3));
    let update = args![texture, 0u32, DESC, WORDS, 12u32, 0u32, 0u32];
    assert_eq!(f.on(context, "UpdateSubresource1", update), 0);
    pixels.splice(5..7, [1, 2]);
    pixels.splice(9..11, [3, 4]);
    assert_eq!(f.read(copy, texture, all), pixels);

    // An empty box reads nothing, and one outside the texture is refused.
    for (right, answer) in [(1, 0), (5, INVALID)] {
        f.guest.put(DESC, area(1, right));
        let update = args![texture, 0u32, DESC, UNMAPPED, 12u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", update), answer);
    }
    let boxless = args![texture, 0u32, UNMAPPED, WORDS, 12u32, 0u32];
    assert_eq!(f.on(context, "UpdateSubresource", boxless), INVALID);
    let last = args![texture, 0u32, 0u64, u64::MAX - 40, 24u32, 0u32];
    assert_eq!(f.on(context, "UpdateSubresource", last), INVALID);
    assert_eq!(f.read(copy, texture, all), pixels);
}

// spec: GFX-RES-1
#[test]
fn volumes_and_buffers_update_in_place() {
    let mut f = fixture();
    let context = f.context;
    let desc = D3D11_TEXTURE3D_DESC {
        Width: 2,
        Height: 2,
        Depth: 2,
        MipLevels: 1,
        Format: 28,
        BindFlags: 8,
        ..Default::default()
    };
    let volume = f.create("CreateTexture3D", desc);
    let copy = f.create(
        "CreateTexture3D",
        D3D11_TEXTURE3D_DESC {
            Usage: 3,
            BindFlags: 0,
            CPUAccessFlags: 0x2_0000,
            ..desc
        },
    );
    // Rows of three pixels and slices of seven.
    let source: [u32; 12] = std::array::from_fn(|index| index as u32 + 1);
    let start = UNMAPPED - 48;
    f.guest.put(start, source);
    let update = args![volume, 0u32, 0u64, start, 12u32, 28u32];
    assert_eq!(f.on(context, "UpdateSubresource", update), 0);
    let voxels = f.read(copy, volume, [2, 2, 2]);
    assert_eq!(voxels, [1, 2, 4, 5, 8, 9, 11, 12]);

    for bind in [Bind::VERTEX, Bind::CONSTANT] {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 32,
            BindFlags: bind,
            ..Default::default()
        };
        let buffer = f.create("CreateBuffer", desc);
        let read = D3D11_BUFFER_DESC {
            Usage: 3,
            BindFlags: 0,
            CPUAccessFlags: 0x2_0000,
            ..desc
        };
        let copy = f.create("CreateBuffer", read);
        let update = args![buffer, 0u32, 0u64, UNMAPPED - 32, 0u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", update), 0);
        assert_eq!(f.read(copy, buffer, [8, 1, 1]), source[4..]);
        let update = args![buffer, 0u32, 0u64, UNMAPPED - 31, 0u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", update), INVALID);
        assert_eq!(f.read(copy, buffer, [8, 1, 1]), source[4..]);
    }
}

// spec: GFX-CTX-1
#[test]
fn command_lists_replay_64_bit_calls() {
    let mut f = fixture();
    let context = f.context;
    let desc = D3D11_TEXTURE2D_DESC {
        MipLevels: 2,
        MiscFlags: crate::d3d11::desc::Misc::RESOURCE_CLAMP,
        ..image(4)
    };
    let texture = f.create("CreateTexture2D", desc);
    let copy = f.create("CreateTexture2D", staging(desc));
    let all = [4, 4, 1];
    let deferred = f.deferred();
    let min_lod = |f: &mut Fixture| {
        let env = f.guest.env();
        let object = ops::object(&env, table(&env), texture as u32);
        object.ok().unwrap().min_lod()
    };

    let (data, pixels) = rows(&mut f, 4, 4, 24);
    let update = args![texture, 0u32, 0u64, data, 24u32, 0u32];
    assert_eq!(f.on(deferred, "UpdateSubresource", update), 0);
    let clamp = args![texture, 1.0f32];
    assert_eq!(f.on(deferred, "SetResourceMinLOD", clamp), 0);
    assert_eq!(f.on(deferred, "IASetPrimitiveTopology", args![4u32]), 0);
    // Another device's or no resource cannot be recorded.
    let nothing = args![0u64, 1.0f32];
    assert_eq!(f.on(deferred, "SetResourceMinLOD", nothing), INVALID);
    let list = f.finish(deferred);
    assert_eq!((list >> 32, min_lod(&mut f)), (0, Some(0.0)));

    // The list owns what it was given.
    f.guest.put(data, [0u32; 16]);
    f.guest.put(WORDS, [7u32; 16]);
    for _ in 0..2 {
        let clear = args![texture, 0u32, 0u64, WORDS, 16u32, 0u32];
        assert_eq!(f.on(context, "UpdateSubresource", clear), 0);
        assert_eq!(
            f.on(context, "SetResourceMinLOD", args![texture, 0.0f32]),
            0
        );
        assert_eq!(f.on(context, "ExecuteCommandList", args![list, 1u32]), 0);
        assert_eq!(min_lod(&mut f), Some(1.0));
        assert_eq!(f.read(copy, texture, all), pixels);
    }
    // The deferred context starts over without its state.
    f.guest.put(OUT, JUNK);
    f.on(deferred, "IAGetPrimitiveTopology", args![OUT]);
    assert_eq!(f.guest.get::<u32>(OUT), 0);
}

// spec: GFX-CTX-1
#[test]
fn dynamic_buffers_map_guest_memory_directly() {
    let mut f = fixture();
    let context = f.context;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: 2,
        BindFlags: Bind::VERTEX,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    };
    let buffer = f.create("CreateBuffer", desc);
    let read = D3D11_BUFFER_DESC {
        Usage: 3,
        BindFlags: 0,
        CPUAccessFlags: 0x2_0000,
        ..desc
    };
    let copy = f.create("CreateBuffer", read);
    let deferred = f.deferred();
    // A list knows nothing of the bytes a NO_OVERWRITE map would keep.
    assert_eq!(f.map(deferred, buffer, 5).0, 0x887c_0004);
    let mut maps = Vec::new();
    for (context, word) in [(deferred, 0xc123_4567u32), (context, 0x8123_4567)] {
        let (answer, mapped) = f.map(context, buffer, 4);
        assert_eq!(answer, 0);
        f.guest.put(mapped.data + 4, word);
        f.on(context, "Unmap", args![buffer, 0u32]);
        maps.push(mapped.data);
    }
    assert_ne!(maps[0], maps[1]);
    assert_eq!(f.read(copy, buffer, [4, 1, 1])[1], 0x8123_4567);
    let list = f.finish(deferred);
    assert_eq!(f.on(context, "ExecuteCommandList", args![list, 0u32]), 0);
    assert_eq!(f.read(copy, buffer, [4, 1, 1])[1], 0xc123_4567);

    // Part of a buffer, by a box, to another place.
    let target = f.create(
        "CreateBuffer",
        D3D11_BUFFER_DESC {
            Usage: 0,
            CPUAccessFlags: 0,
            ..desc
        },
    );
    let area = D3D11_BOX {
        left: 4,
        top: 0,
        front: 0,
        right: 8,
        bottom: 1,
        back: 1,
    };
    f.guest.put(DESC, area);
    let part = args![target, 0u32, 8u32, 0u32, 0u32, buffer, 0u32, DESC];
    assert_eq!(f.on(context, "CopySubresourceRegion", part), 0);
    assert_eq!(f.read(copy, target, [4, 1, 1])[2], 0xc123_4567);
}

/// The pixels of [`scattered`] rows.
const SCATTERED: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

/// Two slices of two rows of two pixels, `pitch` and `slice` bytes apart from
/// `start`, with nothing between the pages they are on.
fn scattered(f: &mut Fixture, start: u64, pitch: u64, slice: u64) {
    let (rows, _) = SCATTERED.as_chunks::<2>();
    for (at, &row) in [0, pitch, slice, slice + pitch].into_iter().zip(rows) {
        let page = (start + at) & !0xfff;
        let all = adv_cpu::amd64::Permissions {
            read: true,
            write: true,
            execute: false,
        };
        f.guest.vm.memory.map_zeroed(page, 0x1000, all).unwrap();
        f.guest.put(start + at, row);
    }
}

fn volume(f: &mut Fixture) -> (u64, u64) {
    let desc = D3D11_TEXTURE3D_DESC {
        Width: 2,
        Height: 2,
        Depth: 2,
        MipLevels: 1,
        Format: 28,
        BindFlags: 8,
        ..Default::default()
    };
    let copy = D3D11_TEXTURE3D_DESC {
        Usage: 3,
        BindFlags: 0,
        CPUAccessFlags: 0x2_0000,
        ..desc
    };
    (
        f.create("CreateTexture3D", desc),
        f.create("CreateTexture3D", copy),
    )
}

// spec: GFX-RES-1 GFX-SAMPLER-4 GFX-CTX-1
#[test]
fn updates_need_no_memory_between_the_rows_they_name() {
    use adv_machine::text_records;
    // Addresses below 4 GiB are ones that text records can name.
    for (start, pitch, slice, recorded) in [
        (0x1_9000_0ff8u64, 0x3000u32, 0x9000u32, None),
        (0x7100_0ff8, 0x3000, 0x9000, Some(0x7100_0ff8u32)),
        // Rows 768 MiB apart from first to last.
        (0x10_0000_0ff8, 0x1000_0000, 0x2000_0000, None),
    ] {
        let mut f = fixture();
        let context = f.context;
        let (volume, copy) = volume(&mut f);
        scattered(&mut f, start, pitch.into(), slice.into());
        let update = args![volume, 0u32, 0u64, start, pitch, slice];
        let clear = |f: &mut Fixture| {
            f.guest.put(WORDS, [0u32; 8]);
            let clear = args![volume, 0u32, 0u64, WORDS, 8u32, 16u32];
            assert_eq!(f.on(context, "UpdateSubresource", clear), 0);
            assert_eq!(f.read(copy, volume, [2, 2, 2]), [0; 8]);
        };
        assert_eq!(f.on(context, "UpdateSubresource", update), 0);
        assert_eq!(f.read(copy, volume, [2, 2, 2]), SCATTERED);
        clear(&mut f);

        // A deferred context keeps the rows, not what lies between.
        let deferred = f.deferred();
        assert_eq!(f.on(deferred, "UpdateSubresource", update), 0);
        let missing = args![volume, 0u32, 0u64, start + 8, pitch, slice];
        assert_eq!(f.on(deferred, "UpdateSubresource", missing), INVALID);
        let list = f.finish(deferred);
        assert_eq!(f.on(context, "ExecuteCommandList", args![list, 0u32]), 0);
        assert_eq!(f.read(copy, volume, [2, 2, 2]), SCATTERED);
        clear(&mut f);

        // Nor does noting where text comes from need it.
        text_records::set_ext(&mut f.guest.ext, true);
        // Only pixels that hold text are followed.
        let drawn = text_records::Plane {
            bits: 0x1000,
            stride: 0x10_0000,
            bpp: 32,
            origin: [0; 2],
            size: [2, 0xfff],
        };
        let line = text_records::DrawnLine {
            sequence: 0,
            thread: 0,
            dc: 0,
            plane: Some(drawn),
            font: 0,
            face: String::new(),
            height: 0,
            clip: None,
            glyphs: Vec::new(),
        };
        let mut records = text_records::records(&f.guest.ext).unwrap();
        records.push(text_records::TextRecord::Line(line));
        drop(records);
        assert_eq!(f.on(context, "UpdateSubresource", update), 0);
        let batch = text_records::take(&mut f.guest.ext);
        text_records::set_ext(&mut f.guest.ext, false);
        assert_eq!(f.read(copy, volume, [2, 2, 2]), SCATTERED);
        let sources = batch.records.iter().filter_map(|record| match record {
            text_records::TextRecord::Move(moved) => match moved.source {
                text_records::Store::Memory(plane) => Some((plane.bits, plane.stride)),
                _ => None,
            },
            _ => None,
        });
        // What they name is the caller's own rows.
        let named = recorded.map(|data| (data, pitch as i32));
        assert_eq!(sources.collect::<Vec<_>>(), Vec::from_iter(named));
    }
}

/// Take every reference `this` has left to give, and tell how many.
fn exhaust(f: &mut Fixture, this: u64) -> u32 {
    let mut taken = 0;
    let mut last = 0;
    loop {
        let count = f.guest.method(this, 1, &[]);
        if count <= last {
            return taken;
        }
        (taken, last) = (taken + 1, count);
        assert!(taken < 64);
    }
}

// spec: GFX-CTX-1
#[test]
fn a_resource_that_cannot_be_kept_is_not_recorded() {
    let mut f = frugal();
    let context = f.context;
    let desc = D3D11_TEXTURE2D_DESC {
        MipLevels: 2,
        MiscFlags: crate::d3d11::desc::Misc::RESOURCE_CLAMP,
        ..image(4)
    };
    let texture = f.create("CreateTexture2D", desc);
    let dynamic = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: 2,
        BindFlags: Bind::VERTEX,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    };
    let buffer = f.create("CreateBuffer", dynamic);
    let deferred = f.deferred();
    let clamp = args![texture, 1.0f32];
    let references = |f: &mut Fixture| [texture, buffer].map(|this| f.guest.check_interface(this));
    let before = references(&mut f);

    let taken = [texture, buffer].map(|this| exhaust(&mut f, this));
    let kept = owned(&f.guest.env());
    for _ in 0..2 {
        assert_ne!(f.on(deferred, "SetResourceMinLOD", clamp), 0);
        // Nor does the storage of its map stay behind.
        assert_ne!(f.map(deferred, buffer, 4).0, 0);
        assert_eq!(owned(&f.guest.env()), kept);
    }
    for (this, taken) in [texture, buffer].into_iter().zip(taken) {
        for _ in 0..taken {
            f.guest.method(this, 2, &[]);
        }
    }
    assert_eq!(references(&mut f), before);

    // What failed left no trace that takes a resource for kept, so it is now.
    assert_eq!(f.on(deferred, "SetResourceMinLOD", clamp), 0);
    let (answer, mapped) = f.map(deferred, buffer, 4);
    assert_eq!(answer, 0);
    f.guest.put(mapped.data, [9u32; 4]);
    f.on(deferred, "Unmap", args![buffer, 0u32]);
    let list = f.finish(deferred);
    // The list alone keeps both until it goes.
    for this in [texture, buffer] {
        assert_eq!(f.guest.method(this, 2, &[]), 0);
    }
    assert_eq!(f.on(context, "ExecuteCommandList", args![list, 0u32]), 0);
    assert_eq!(f.guest.method(list, 2, &[]), 0);
}

// spec: GFX-INTEROP-2
#[test]
fn a_keyed_mutex_is_waited_for_without_a_context_of_the_machines() {
    use crate::win64::settle;
    use adv_machine::{Resume, ServiceOutcome, Wait, WakeReason};
    const DLL: &str = "d3d11.dll";
    let mut f = fixture();
    let desc = D3D11_TEXTURE2D_DESC {
        // Shared by a keyed mutex and an NT handle.
        MiscFlags: 0x100 | 0x800,
        ..image(2)
    };
    let texture = f.create("CreateTexture2D", desc);
    f.guest.put(DESC, IID_IDXGIKEYEDMUTEX);
    assert_eq!(f.guest.method(texture, 0, args![DESC, OUT]), 0);
    let mutex = f.guest.get::<u64>(OUT);
    f.guest.check_interface(mutex);
    let (acquire, release) = (
        "IDXGIKeyedMutex::AcquireSync",
        "IDXGIKeyedMutex::ReleaseSync",
    );
    let first = args![mutex, 0u64, 0u32];
    assert_eq!(f.guest.call(DLL, acquire, first), 0);

    let start = f.guest.services.clock.now_us();
    for (timeout, limit) in [(5u32, Some(start + 5000)), (u32::MAX, None)] {
        let key = 1u64 << 40;
        let wait_for = args![mutex, key, timeout];
        let outcome = f.guest.outcome(DLL, acquire, wait_for);
        let Some(ServiceOutcome::Block { wait, then, .. }) = outcome else {
            panic!("another has the mutex");
        };
        assert!(matches!(wait, Wait::Object { deadline, .. } if deadline == limit));
        let reason = if limit.is_some() {
            WakeReason::Timeout
        } else {
            let waiter = f.guest.state.clone();
            let give = args![mutex, key];
            assert_eq!(f.guest.call(DLL, release, give), 0);
            f.guest.state = waiter;
            WakeReason::Signaled
        };
        let resumed = then(&mut f.guest.env(), Resume::Woke(reason));
        assert!(settle(&mut f.guest, resumed).is_none());
        let answer = f.guest.state.regs[adv_abi::guest::ms_x64::Gpr::Rax as usize];
        assert_eq!(answer, if limit.is_some() { 258 } else { 0 });
    }
}

// spec: GFX-RES-1
#[test]
fn direct3d_10_updates_read_the_callers_rows() {
    let (mut f, device) = fixture_10();
    let desc = image(4);
    f.guest.put(DESC, desc);
    let create = args![device, DESC, 0u64, OUT];
    let name = "ID3D10Device1::CreateTexture2D";
    assert_eq!(f.guest.call("d3d11.dll", name, create), 0);
    let texture = f.guest.get::<u64>(OUT);
    let copy = f.create("CreateTexture2D", staging(desc));
    let all = [4, 4, 1];
    let update = |f: &mut Fixture, device: u64, [area, data]: [u64; 2], pitch: u32| {
        let update = args![device, texture, 0u32, area, data, pitch, 0u32];
        let name = "ID3D10Device1::UpdateSubresource";
        let answer = f.guest.call("d3d11.dll", name, update);
        (answer, f.read(copy, texture, all))
    };
    let mut pixels = Vec::new();
    for pitch in [16u32, 24] {
        let (data, drawn) = rows(&mut f, 4, 4, pitch.into());
        pixels = drawn;
        assert_eq!(
            update(&mut f, device, [0, data], pitch),
            (0, pixels.clone())
        );
        f.guest.put(DATA, [0u32; 64]);
        let missing = update(&mut f, device, [0, data + 4], pitch);
        assert_eq!(missing, (INVALID, pixels.clone()));
    }
    let area = D3D11_BOX {
        left: 1,
        top: 1,
        front: 0,
        right: 3,
        bottom: 3,
        back: 1,
    };
    f.guest.put(DESC, area);
    f.guest.put(WORDS, [1u32, 2, 0xdead_beef, 3, 4]);
    pixels.splice(5..7, [1, 2]);
    pixels.splice(9..11, [3, 4]);
    let drawn = update(&mut f, device, [DESC, WORDS], 12);
    assert_eq!(drawn, (0, pixels.clone()));

    // Only a device can update.
    f.guest.put(WORDS, [9u32; 16]);
    for this in [0, texture, device | 1 << 32, device + 8] {
        let refused = update(&mut f, this, [0, WORDS], 16);
        assert_eq!(refused, (INVALID, pixels.clone()), "{this:#x}");
    }
    // Nor does one while Direct3D 11 has the device's state.
    f.guest.put(ARRAY, 0xb000u32);
    f.guest.put(IID, IID_ID3D11DEVICE);
    let create = args![0u32, ARRAY, 1u32, 7u32, IID, 0u64, OUT];
    assert_eq!(f.device("CreateDeviceContextState", create), 0);
    let state = f.guest.get::<u64>(OUT);
    let context = f.context;
    let swap = args![state, OUT];
    assert_eq!(f.on(context, "SwapDeviceContextState", swap), 0);
    assert_eq!(update(&mut f, device, [0, WORDS], 16), (0, pixels));
}

/// Everything a refused map could have left: whether `buffer` is mapped, and
/// what the machine owns.
fn left(f: &mut Fixture, buffer: u64) -> (bool, impl PartialEq + std::fmt::Debug + use<>) {
    (f.is_mapped(buffer), owned(&f.guest.env()))
}

fn dynamic_buffer() -> D3D11_BUFFER_DESC {
    D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: 2,
        BindFlags: Bind::VERTEX,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    }
}

// spec: GFX-RES-1
#[test]
fn a_map_that_cannot_be_told_of_is_none() {
    const DISCARD: u32 = 4;
    const NO_OVERWRITE: u32 = 5;
    const NEEDS_DISCARD: u32 = 0x887c_0004;
    const OUT_OF_MEMORY: u32 = 0x8007_000e;
    let mut f = fixture();
    let context = f.context;
    let buffer = f.create("CreateBuffer", dynamic_buffer());
    let deferred = f.deferred();
    let fixed = f.guest.read_only([JUNK; 2]);
    let before = left(&mut f, buffer);
    assert!(!before.0);
    for context in [context, deferred] {
        for out in [fixed, UNMAPPED - 8, 0] {
            let map = args![buffer, 0u32, DISCARD, 0u32, out];
            assert_eq!(f.on(context, "Map", map), INVALID, "{out:#x}");
            assert_eq!(left(&mut f, buffer), before, "{out:#x}");
        }
    }
    // Immediate Map is zero-copy over storage allocated at CreateBuffer time.
    // Deferred Map allocates a per-list shadow; for a page-sized buffer that
    // cannot come from an already-committed slab, starving memory fails with
    // OUT_OF_MEMORY and clears the whole output.
    let big = f.create(
        "CreateBuffer",
        D3D11_BUFFER_DESC {
            ByteWidth: 4096,
            ..dynamic_buffer()
        },
    );
    f.guest.put(OUT, [JUNK; 3]);
    let map = args![deferred, big, 0u32, DISCARD, 0u32, OUT];
    let name = "ID3D11DeviceContext2::Map";
    let refused = f.guest.starved(|guest| guest.call("d3d11.dll", name, map));
    assert_eq!(refused, OUT_OF_MEMORY);
    assert_eq!(f.guest.get::<[u64; 3]>(OUT), [0, 0, JUNK]);
    assert!(!f.is_mapped(big));
    assert_eq!(f.map(deferred, buffer, NO_OVERWRITE).0, NEEDS_DISCARD);
    // What the list has already is not forgotten with a later map.
    let (answer, mapped) = f.map(deferred, buffer, DISCARD);
    assert_eq!(answer, 0);
    f.guest.put(mapped.data, [5u32, 6, 7, 8]);
    f.on(deferred, "Unmap", args![buffer, 0u32]);
    let other = f.create(
        "CreateBuffer",
        D3D11_BUFFER_DESC {
            Usage: 3,
            BindFlags: 0,
            CPUAccessFlags: 0x2_0000,
            ..dynamic_buffer()
        },
    );
    assert_eq!(f.map(deferred, buffer, NO_OVERWRITE).0, 0);
    f.on(deferred, "Unmap", args![buffer, 0u32]);
    let list = f.finish(deferred);
    let run = args![list, 0u32];
    assert_eq!(f.on(context, "ExecuteCommandList", run), 0);
    assert_eq!(f.read(other, buffer, [4, 1, 1]), [5, 6, 7, 8]);
}

// spec: GFX-RES-1
#[test]
fn a_map_by_another_interface_that_cannot_be_told_of_is_none() {
    use adv_abi::types::D3D10_BUFFER_DESC;
    let desc = D3D11_TEXTURE2D_DESC {
        Usage: 2,
        CPUAccessFlags: 0x1_0000,
        ..image(4)
    };
    let flat = adv_abi::types::D3D11_TEXTURE1D_DESC {
        Width: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: 28,
        Usage: 2,
        BindFlags: 8,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    };
    let deep = D3D11_TEXTURE3D_DESC {
        Width: 4,
        Height: 4,
        Depth: 2,
        MipLevels: 1,
        Format: 28,
        Usage: 2,
        BindFlags: 8,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    };
    let buffer = D3D10_BUFFER_DESC {
        ByteWidth: 16,
        Usage: 2,
        BindFlags: Bind::VERTEX,
        CPUAccessFlags: 0x1_0000,
        ..Default::default()
    };
    // What each map leaves of its output: pointers alone, or pitches too.
    for (kind, face, bytes) in [
        ("Buffer", "ID3D10Buffer", 8usize),
        ("Texture1D", "ID3D10Texture1D", 8),
        ("Texture2D", "ID3D10Texture2D", 12),
        ("Texture3D", "ID3D10Texture3D", 16),
        ("Texture2D", "IDXGISurface2", 16),
    ] {
        let (mut f, device) = fixture_10();
        match kind {
            "Buffer" => f.guest.put(DESC, buffer),
            "Texture1D" => f.guest.put(DESC, flat),
            "Texture2D" => f.guest.put(DESC, desc),
            _ => f.guest.put(DESC, deep),
        }
        let create = format!("ID3D10Device1::Create{kind}");
        let arguments = args![device, DESC, 0u64, OUT];
        assert_eq!(f.guest.call("d3d11.dll", &create, arguments), 0, "{face}");
        let mut this = f.guest.get::<u64>(OUT);
        if face == "IDXGISurface2" {
            this = f.face(this, IID_IDXGISURFACE2);
        }
        let map = format!("{face}::Map");
        // D3D10_MAP_WRITE_DISCARD, or DXGI_MAP_WRITE | DXGI_MAP_DISCARD.
        let arguments = |out: u64| match face {
            "ID3D10Buffer" => args![this, 4u32, 0u32, out].to_vec(),
            "IDXGISurface2" => args![this, out, 6u32].to_vec(),
            _ => args![this, 0u32, 4u32, 0u32, out].to_vec(),
        };
        let fixed = f.guest.read_only([JUNK; 2]);
        for out in [fixed, UNMAPPED - 4, 0] {
            let refused = f.guest.call("d3d11.dll", &map, &arguments(out));
            assert_eq!(refused, INVALID, "{face} {out:#x}");
            assert!(!f.is_mapped(this), "{face} {out:#x}");
        }
        // Zero-copy 64-bit resource storage was allocated at creation time, so
        // Map succeeds without allocating new pages even when starved.
        f.guest.put(OUT, [0xaau8; 24]);
        let starved = |guest: &mut Guest| guest.call("d3d11.dll", &map, &arguments(OUT));
        let done = f.guest.starved(starved);
        assert_eq!(done, 0, "{face}");
        let output = f.guest.get::<[u8; 24]>(OUT);
        if face == "IDXGISurface2" {
            // A pointer is aligned, and nothing lies before it.
            assert_eq!(output[4..8], [0xaa; 4]);
        }
        assert!(
            output[bytes..].iter().all(|&byte| byte == 0xaa),
            "{face} {output:x?}"
        );
        assert!(f.is_mapped(this), "{face}");
    }
}

// spec: GFX-RES-1
#[test]
fn rows_out_of_reach_take_no_memory() {
    // More than any host has, which only the caller's address tells.
    const LAYOUT: [u64; 3] = [1 << 20, 1 << 20, 1 << 10];
    let mut f = fixture();
    let pitches = (2 << 20, 1 << 31);
    f.guest.on_call(|call| {
        let env = call.env();
        assert!(
            crate::d3d11::resource::GuestRows::new(env.vm.mem(), UNMAPPED, LAYOUT, pitches)
                .is_err()
        );
    });
}

// spec: GFX-DXGI-1
#[test]
fn a_duplication_nobody_receives_does_not_keep_its_device() {
    let mut machine = super::super::super::tests::machine();
    let pixels = adv_device::surface::Snapshot::default();
    let display = adv_device::surface::SurfaceStore::new(8, 6, 0x50_0000, 0x1_0000, pixels);
    machine.ext.insert(display.unwrap());
    configure_swap_chains(
        &mut machine,
        19045,
        |_, _, _| None,
        |_, _, _, _| ServiceOutcome::Return(0),
        None,
    );
    let mut f = fixture_on(machine);
    let device = f.device;
    let face = f.face(device, IID_IDXGIDEVICE);
    // GetAdapter of the device, then EnumOutputs of that.
    assert_eq!(f.guest.method(face, 7, args![OUT]), 0);
    let adapter = f.guest.get::<u64>(OUT);
    assert_eq!(f.guest.method(adapter, 7, args![0u32, OUT]), 0);
    let output = f.guest.get::<u64>(OUT);
    let fixed = f.guest.read_only(JUNK);
    let before = f.guest.check_interface(device);
    let name = "IDXGIOutput6::DuplicateOutput";
    for out in [fixed, UNMAPPED, 0] {
        let duplicate = args![output, device, out];
        assert_ne!(f.guest.call("dxgi.dll", name, duplicate), 0);
        assert_eq!(f.guest.check_interface(device), before);
    }
    let duplicate = args![output, device, OUT];
    assert_eq!(f.guest.call("dxgi.dll", name, duplicate), 0);
    assert_eq!(f.guest.check_interface(device), before + 1);
}
