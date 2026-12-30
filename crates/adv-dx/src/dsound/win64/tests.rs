//! A playback device, its buffers and their 3D controls used by a 64-bit caller.
use super::*;
use crate::win64::Host;
use crate::win64::tests::{Arg, DATA, Guest, UNMAPPED, args, check_registered};

const FORMAT: u64 = DATA + 0x100;
const OUT: u64 = DATA + 0x200;
const IID: u64 = DATA + 0x300;
const SCRATCH: u64 = DATA + 0x400;
const JUNK: u64 = 0x1122_3344_5566_7788;
const BYTES: u32 = 44100;
const BAD_FORMAT: u32 = 0x8878_0064;
/// Control of volume, pan, frequency and positions.
const CONTROLS: u32 = CTRL_VOLUME | CTRL_PAN | CTRL_FREQUENCY | 0x100;

struct Fixture {
    guest: Guest,
    device: u64,
}

fn desc(flags: u32, bytes: u32, format: u64) -> BufferDesc64 {
    BufferDesc64 {
        size: BUFFER_DESC1,
        flags,
        bytes,
        _reserved: 0,
        format: GuestPtr64::new(format),
    }
}

impl Fixture {
    fn new() -> Self {
        let mut guest = Guest::new(super::super::tests::machine());
        guest.put(OUT, JUNK);
        let create = args![0u64, OUT, 0u64];
        assert_eq!(guest.call("dsound.dll", "DirectSoundCreate8", create), 0);
        let device = guest.get::<u64>(OUT);
        let mut fixture = Self { guest, device };
        fixture.publish(device, "IDirectSound8");
        fixture.put_format(&Format::default().bytes());
        fixture
    }

    fn publish(&mut self, this: u64, interface: &'static str) {
        let methods = table(interface)
            .iter()
            .map(|(name, _)| format!("{interface}::{name}"));
        self.guest.publish(this as u32, "dsound.dll", methods);
    }

    fn put_format(&mut self, bytes: &[u8]) {
        self.guest.space.write(FORMAT, bytes).unwrap();
    }

    fn call(&mut self, interface: &str, this: u64, name: &str, arguments: &[Arg]) -> u32 {
        let slot = table(interface).iter().position(|&(n, _)| n == name);
        self.guest.method(this, slot.unwrap() as u16, arguments)
    }
    fn buffer_call(&mut self, this: u64, name: &str, arguments: &[Arg]) -> u32 {
        self.call("IDirectSoundBuffer8", this, name, arguments)
    }

    /// CreateSoundBuffer's result and output.
    fn create(&mut self, desc: BufferDesc64) -> (u32, u64) {
        self.guest.put(DATA, desc);
        self.guest.put(OUT, JUNK);
        let create = args![DATA, OUT, 0u64];
        let hr = self.call("IDirectSound8", self.device, "CreateSoundBuffer", create);
        (hr, self.guest.get(OUT))
    }
    fn buffer(&mut self, flags: u32, bytes: u32, format: u64) -> u64 {
        let (hr, buffer) = self.create(desc(flags, bytes, format));
        assert_eq!(hr, 0);
        self.publish(buffer, "IDirectSoundBuffer8");
        buffer
    }
    fn query(&mut self, this: u64, iid: [u8; 16], interface: &'static str) -> u64 {
        self.guest.put(IID, iid);
        assert_eq!(self.buffer_call(this, "QueryInterface", args![IID, OUT]), 0);
        let face = self.guest.get::<u64>(OUT);
        self.publish(face, interface);
        face
    }
    fn state<R>(&mut self, buffer: u64, read: impl FnOnce(&Buffer) -> R) -> R {
        let e = self.guest.env();
        read(
            e.ext
                .get::<Sound>()
                .buffer(&e.sys.objects, buffer as u32)
                .unwrap(),
        )
    }
}

fn table(interface: &str) -> &'static [(&'static str, u8)] {
    let (_, methods) = INTERFACES
        .iter()
        .find(|(name, _)| *name == interface)
        .unwrap();
    methods
}

#[test]
fn records_and_methods_match_the_windows_headers() {
    use std::mem::offset_of;
    assert_eq!((BUFFER_DESC1, BUFFER_DESC), (24, 40));
    assert_eq!(offset_of!(BufferDesc64, format), 16);
    assert_eq!(size_of::<PositionNotify64>(), 16);
    assert_eq!(offset_of!(PositionNotify64, event), 8);
    let mut registry = Registry::default();
    register(&mut registry);
    check_registered(&registry, "dsound.dll", METHODS);
    let creators = ["#1", "DirectSoundCreate", "DirectSoundCreate8"];
    check_registered(&registry, "dsound.dll", &creators);
}

#[test]
fn device_creators_clear_their_output_before_they_refuse() {
    let mut guest = Guest::new(super::super::tests::machine());
    for (guid, outer, expected) in [
        (0u64, DATA, 0x8004_0110),
        (UNMAPPED, 0, INVALID),
        (IID, 0, NO_DRIVER),
    ] {
        guest.put(IID, [7u8; 16]);
        guest.put(OUT, JUNK);
        let hr = guest.call("dsound.dll", "DirectSoundCreate", args![guid, OUT, outer]);
        assert_eq!((hr, guest.get::<u64>(OUT)), (expected, 0));
    }
    let hr = guest.call("dsound.dll", "#1", args![0u64, UNMAPPED, 0u64]);
    assert_eq!(hr, INVALID);
}

// spec: DEV-AUDIO-7
#[test]
fn buffers_are_created_from_the_64_bit_description() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    assert_eq!(f.state(buffer, |b| (b.len, b.flags)), (BYTES, CONTROLS));

    // The 32-bit sizes are no version of this structure.
    for size in [20, 36, 0, 41] {
        let wrong = BufferDesc64 {
            size,
            ..desc(CONTROLS, BYTES, FORMAT)
        };
        assert_eq!(f.create(wrong), (INVALID, 0), "{size}");
    }
    assert_eq!(f.create(desc(CONTROLS, BYTES, 0)), (INVALID, 0));
    assert_eq!(f.create(desc(CONTROLS, BYTES, UNMAPPED)), (INVALID, 0));
    assert_eq!(f.create(desc(CONTROLS, 0, FORMAT)), (INVALID, 0));
    // The primary buffer takes no format, and is only one.
    assert_eq!(f.create(desc(1, 0, FORMAT)), (INVALID, 0));
    let (hr, primary) = f.create(desc(1, 0, 0));
    assert_eq!(hr, 0);
    assert_eq!(f.create(desc(1, 0, 0)), (0, primary));

    // An aggregated call leaves its output, and nothing reads its description.
    f.guest.put(OUT, JUNK);
    let create = args![UNMAPPED, OUT, DATA];
    let hr = f.call("IDirectSound8", f.device, "CreateSoundBuffer", create);
    assert_eq!((hr, f.guest.get::<u64>(OUT)), (0x8004_0110, JUNK));
}

// spec: DEV-AUDIO-7
#[test]
fn locks_return_64_bit_addresses_for_both_pieces() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let (p1, n1, p2, n2) = (OUT, OUT + 8, OUT + 16, OUT + 24);
    let lock = |f: &mut Fixture, offset: u32, bytes: u32, first: u64| {
        f.guest.put(OUT, [JUNK; 4]);
        let lock = args![offset, bytes, first, n1, p2, n2, 0u32];
        f.buffer_call(buffer, "Lock", lock)
    };
    assert_eq!(lock(&mut f, BYTES - 100, 300, p1), 0);
    let storage = u64::from(f.state(buffer, Buffer::storage_addr));
    let end = storage + u64::from(BYTES) - 100;
    assert_eq!(f.guest.get::<u64>(p1), end);
    assert_eq!(f.guest.get::<u32>(n1), 100);
    assert_eq!(f.guest.get::<u64>(p2), storage);
    assert_eq!(f.guest.get::<u32>(n2), 200);

    // A piece with bits above its real address is not the one locked.
    let unlock = args![end | 1 << 32, 100u32, 0u64, 0u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), INVALID);
    let unlock = args![end, 100u32, storage, 200u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), 0);
    assert!(f.state(buffer, |b| b.locks.is_empty()));

    // Refusals clear every output, except that nothing follows a missing one.
    assert_eq!(lock(&mut f, BYTES, 4, p1), INVALID);
    assert_eq!(f.guest.get::<[u64; 2]>(p1)[0], 0);
    assert_eq!(f.guest.get::<u64>(p2), 0);
    assert_eq!(lock(&mut f, 0, 4, 0), INVALID);
    assert_eq!(f.guest.get::<u64>(p2), JUNK);
}

// spec: DEV-AUDIO-7
#[test]
fn buffer_state_changes_through_its_vtable() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let get = |f: &mut Fixture, name: &str| {
        let hr = f.buffer_call(buffer, name, args![SCRATCH]);
        (hr, f.guest.get::<u32>(SCRATCH) as i32)
    };
    for (set, value, getter) in [
        ("SetVolume", -500, "GetVolume"),
        ("SetPan", 300, "GetPan"),
        ("SetFrequency", 22050, "GetFrequency"),
    ] {
        assert_eq!(f.buffer_call(buffer, set, args![value]), 0, "{set}");
        assert_eq!(get(&mut f, getter), (0, value), "{getter}");
    }
    assert_eq!(f.buffer_call(buffer, "SetVolume", args![1i32]), INVALID);
    assert_eq!(
        f.buffer_call(buffer, "SetCurrentPosition", args![400u32]),
        0
    );
    let cursors = args![SCRATCH, 0u64];
    assert_eq!(f.buffer_call(buffer, "GetCurrentPosition", cursors), 0);
    assert_eq!(f.guest.get::<u32>(SCRATCH), 400);

    assert_eq!(
        f.buffer_call(buffer, "Play", args![0u32, 1u32, 1u32]),
        INVALID
    );
    assert_eq!(get(&mut f, "GetStatus"), (0, 0));
    assert_eq!(f.buffer_call(buffer, "Play", args![0u32, 0u32, 1u32]), 0);
    assert_eq!(get(&mut f, "GetStatus"), (0, 5));
    assert_eq!(f.buffer_call(buffer, "Stop", args![]), 0);
    assert_eq!(get(&mut f, "GetStatus"), (0, 0));

    f.guest.put(SCRATCH, [20u32, 0, 0, 0, 0]);
    assert_eq!(f.buffer_call(buffer, "GetCaps", args![SCRATCH]), 0);
    assert_eq!(f.guest.get::<[u32; 5]>(SCRATCH)[2], BYTES);
    assert_eq!(f.buffer_call(buffer, "AddRef", args![]), 2);
    assert_eq!(f.buffer_call(buffer, "Release", args![]), 1);
    assert_eq!(f.buffer_call(buffer, "Release", args![]), 0);
    let gone = args![buffer, SCRATCH];
    let hr = f
        .guest
        .call("dsound.dll", "IDirectSoundBuffer8::GetVolume", gone);
    assert_eq!(hr, INVALID);
}

// spec: DEV-AUDIO-7
#[test]
fn set_format_settles_the_buffer_and_header_before_the_extended_fields() {
    let mut f = Fixture::new();
    let secondary = f.buffer(CONTROLS, BYTES, FORMAT);
    let primary = f.buffer(1, 0, 0);
    let set = |f: &mut Fixture, buffer: u64, at: u64| f.buffer_call(buffer, "SetFormat", args![at]);
    // The buffer and its device's level refuse even a pointer to nowhere.
    assert_eq!(set(&mut f, secondary, UNMAPPED), INVALID_CALL);
    assert_eq!(set(&mut f, primary, UNMAPPED), PRIORITY_NEEDED);
    let level = args![0u64, 2u32];
    assert_eq!(
        f.call("IDirectSound8", f.device, "SetCooperativeLevel", level),
        0
    );
    assert_eq!(set(&mut f, primary, 0), INVALID);
    assert_eq!(set(&mut f, primary, UNMAPPED), INVALID);

    // An extensible header at the end of memory: one without extra bytes is
    // whole, and taken although the mixer's fields would be out of reach.
    let mut header = Format::default().bytes()[..16].to_vec();
    header[..2].copy_from_slice(&[0xfe, 0xff]);
    header.extend([0, 0]);
    let last = UNMAPPED - header.len() as u64;
    f.guest.space.write(last, &header).unwrap();
    assert_eq!(set(&mut f, primary, last), 0);
    assert_eq!(f.state(primary, |b| b.described.clone()), header);
    let bits = f.state(primary, |b| b.format.bits);
    assert_eq!(bits, Format::default().bits);
    // An inconsistent header is refused as itself.
    header[12] = 3;
    f.guest.space.write(last, &header).unwrap();
    assert_eq!(set(&mut f, primary, last), INVALID);
    // One that promises bytes past the end cannot be read.
    header[12] = 4;
    header[16] = 22;
    f.guest.space.write(last, &header).unwrap();
    assert_eq!(set(&mut f, primary, last), INVALID);

    let mono = Format {
        channels: 1,
        rate: 22050,
        ..Format::default()
    };
    f.put_format(&mono.bytes());
    assert_eq!(set(&mut f, primary, FORMAT), 0);
    let kept = f.state(primary, |b| (b.format.channels, b.format.rate));
    assert_eq!(kept, (1, 22050));
    let get = args![SCRATCH, 18u32, OUT];
    assert_eq!(f.buffer_call(primary, "GetFormat", get), 0);
    assert_eq!(f.guest.get::<u32>(OUT), 18);
    assert_eq!(f.guest.get::<[u8; 16]>(SCRATCH), mono.bytes()[..16]);
}

// spec: DEV-AUDIO-7
#[test]
fn an_inconsistent_header_is_refused_without_the_bytes_it_promises() {
    let mut f = Fixture::new();
    let primary = f.buffer(1, 0, 0);
    let level = args![0u64, 2u32];
    let set_level = f.call("IDirectSound8", f.device, "SetCooperativeLevel", level);
    assert_eq!(set_level, 0);
    let kept = f.state(primary, |b| b.described.clone());

    let mut header = Format::default().bytes()[..16].to_vec();
    header[..2].copy_from_slice(&[0xfe, 0xff]);
    header.extend([22, 0]);
    // The header ends with its page, and nothing is mapped after it.
    let last = UNMAPPED - header.len() as u64;
    let name = "IDirectSoundBuffer8::SetFormat";
    let mut set = |align: u8| {
        header[12] = align;
        f.guest.space.write(last, &header).unwrap();
        f.guest.accesses("dsound.dll", name, args![primary, last])
    };
    let header_alone = set(3);
    let extended = set(4);
    // Checking a range and reading it are one access each. The consistent
    // header is read again with its extra bytes, whose check then fails.
    assert_eq!(header_alone, (INVALID, 2));
    assert_eq!(extended, (INVALID, 5));
    assert_eq!(f.state(primary, |b| b.described.clone()), kept);
}

// spec: DEV-AUDIO-7
#[test]
fn unusable_formats_are_told_from_invalid_ones() {
    let mut f = Fixture::new();
    let odd = Format {
        rate: 300_000,
        ..Format::default()
    };
    f.put_format(&odd.bytes());
    assert_eq!(f.create(desc(CONTROLS, BYTES, FORMAT)), (BAD_FORMAT, 0));
}

#[test]
fn notifications_are_16_byte_records_with_wide_events() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let notify = f.query(buffer, IID_NOTIFY, "IDirectSoundNotify");
    let event = f
        .guest
        .env()
        .sys
        .objects
        .insert(adv_machine::Object::Event {
            manual_reset: false,
            signaled: false,
        });
    let record = |offset, event: u64| PositionNotify64 {
        offset,
        _padding: 0xdead_beef,
        event: Handle64(event),
    };
    let set = |f: &mut Fixture, count: u32, at: u64| {
        let set = args![count, at];
        f.call(
            "IDirectSoundNotify",
            notify,
            "SetNotificationPositions",
            set,
        )
    };
    let event = u64::from(event);
    f.guest.put(SCRATCH, record(8, event));
    f.guest.put(SCRATCH + 16, record(u32::MAX, event));
    assert_eq!(set(&mut f, 2, SCRATCH), 0);
    let entries = f.state(buffer, |b| b.notifications.clone());
    assert_eq!(entries, [(8, event as u32), (u32::MAX, event as u32)]);
    // A handle is judged whole, and before a later record is read.
    f.guest.put(UNMAPPED - 16, record(0, event | 1 << 32));
    assert_eq!(set(&mut f, 2, UNMAPPED - 16), INVALID);
    f.guest.put(UNMAPPED - 16, record(0, event));
    assert_eq!(set(&mut f, 2, UNMAPPED - 16), INVALID);
    let kept = f.state(buffer, |b| b.notifications.clone());
    assert_eq!(kept, entries);
}

// spec: DEV-AUDIO-7
#[test]
fn spatial_setters_take_floats_from_registers_and_the_stack() {
    let mut f = Fixture::new();
    let mono = Format {
        channels: 1,
        ..Format::default()
    };
    f.put_format(&mono.bytes());
    let buffer = f.buffer(CTRL_3D | CTRL_VOLUME, BYTES, FORMAT);
    let source = f.query(buffer, IID_BUFFER_3D, "IDirectSound3DBuffer");
    let set = |f: &mut Fixture, name: &str, arguments: &[Arg]| {
        f.call("IDirectSound3DBuffer", source, name, arguments)
    };
    let position = args![1.0f32, -2.0f32, 3.5f32, 0u32];
    assert_eq!(set(&mut f, "SetPosition", position), 0);
    let applied = |b: &Buffer| b.spatial.unwrap().applied;
    let at = Vector::from_words([1.0f32, -2.0, 3.5].map(f32::to_bits));
    assert_eq!(f.state(buffer, applied).position, at);
    assert_eq!(set(&mut f, "SetConeAngles", args![30u32, 60u32, 0u32]), 0);
    let source_state = f.state(buffer, applied);
    assert_eq!(
        (source_state.inside_cone, source_state.outside_cone),
        (30, 60)
    );
    assert_eq!(set(&mut f, "SetMinDistance", args![0.0f32, 0u32]), INVALID);
    assert_eq!(set(&mut f, "SetMode", args![1u32, 2u32]), INVALID);

    let primary = f.buffer(1 | CTRL_3D, 0, 0);
    let listener = f.query(primary, IID_LISTENER, "IDirectSound3DListener");
    let tell = |f: &mut Fixture, name: &str, arguments: &[Arg]| {
        f.call("IDirectSound3DListener", listener, name, arguments)
    };
    let current = |f: &Fixture| f.guest.m.ext.get::<Sound>().listener.applied;
    // Deferred until the listener commits.
    assert_eq!(tell(&mut f, "SetDopplerFactor", args![2.5f32, 1u32]), 0);
    assert_eq!(current(&f).doppler_factor, 1.0);
    assert_eq!(tell(&mut f, "CommitDeferredSettings", args![]), 0);
    assert_eq!(current(&f).doppler_factor, 2.5);
    assert_eq!(
        tell(&mut f, "SetRolloffFactor", args![10.5f32, 0u32]),
        INVALID
    );
    let turn = args![1.0f32, 0.0f32, 0.0f32, 0.0f32, 1.0f32, 0.0f32, 0u32];
    assert_eq!(tell(&mut f, "SetOrientation", turn), 0);
    let front = Vector::from_words([1.0f32, 0.0, 0.0].map(f32::to_bits));
    assert_eq!(current(&f).front, front);
}
