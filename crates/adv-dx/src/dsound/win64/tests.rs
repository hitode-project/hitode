//! A playback device, its buffers and their 3D controls used by a 64-bit caller.
use super::*;
use crate::win64::tests::{Arg, CALLBACK, DATA, Guest, UNMAPPED, args, check_registered};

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
        fixture.put_format(&Format::default().bytes());
        fixture
    }

    fn put_format(&mut self, bytes: &[u8]) {
        self.guest.vm.memory.write(FORMAT, bytes).unwrap();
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
        buffer
    }
    fn query(&mut self, this: u64, iid: [u8; 16]) -> u64 {
        self.guest.put(IID, iid);
        assert_eq!(self.buffer_call(this, "QueryInterface", args![IID, OUT]), 0);
        self.guest.get(OUT)
    }
    fn state<R>(&mut self, buffer: u64, read: impl FnOnce(&Buffer) -> R) -> R {
        read(
            self.guest
                .ext
                .get::<Sound>()
                .buffer(&self.guest.services.objects, buffer as u32)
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
    assert_eq!(size_of::<EffectDesc64>(), 40);
    let mut registry = Registry::default();
    register(&mut registry);
    check_registered(&registry, "dsound.dll", METHODS);
    let creators = [
        "#1",
        "DirectSoundCreate",
        "DirectSoundCreate8",
        "DirectSoundCaptureCreate",
        "DirectSoundCaptureCreate8",
        "DirectSoundFullDuplexCreate",
        "DirectSoundEnumerateA",
        "DirectSoundEnumerateW",
        "GetDeviceID",
    ];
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
    let storage = f.state(buffer, Buffer::storage_addr);
    assert!(storage >> 32 != 0, "64-bit shared audio ring: {storage:#x}");
    let end = storage + u64::from(BYTES) - 100;
    assert_eq!(f.guest.get::<u64>(p1), end);
    assert_eq!(f.guest.get::<u32>(n1), 100);
    assert_eq!(f.guest.get::<u64>(p2), storage);
    assert_eq!(f.guest.get::<u32>(n2), 200);

    // A piece with other bits above its address is not the one locked.
    let unlock = args![end ^ 1 << 32, 100u32, 0u64, 0u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), INVALID);
    f.guest.put(end + 96, 0x0102_0304u32);
    f.guest.put(storage, 0x0506_0708u32);
    let unlock = args![end, 100u32, storage, 200u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), 0);
    // Both pieces reached the buffer's zero-copy shared audio alias.
    let alias = f.state(buffer, |b| b.storage.as_ref().unwrap().read_alias.clone());
    let read_u32 = |offset: usize| {
        u32::from_le_bytes([
            alias.load_u8(offset),
            alias.load_u8(offset + 1),
            alias.load_u8(offset + 2),
            alias.load_u8(offset + 3),
        ])
    };
    assert_eq!(
        [read_u32((BYTES - 4) as usize), read_u32(0)],
        [0x0102_0304, 0x0506_0708]
    );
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
    f.guest.vm.memory.write(last, &header).unwrap();
    assert_eq!(set(&mut f, primary, last), 0);
    assert_eq!(f.state(primary, |b| b.described.clone()), header);
    let bits = f.state(primary, |b| b.format.bits);
    assert_eq!(bits, Format::default().bits);
    // An inconsistent header is refused as itself.
    header[12] = 3;
    f.guest.vm.memory.write(last, &header).unwrap();
    assert_eq!(set(&mut f, primary, last), INVALID);
    // One that promises bytes past the end cannot be read.
    header[12] = 4;
    header[16] = 22;
    f.guest.vm.memory.write(last, &header).unwrap();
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
        f.guest.vm.memory.write(last, &header).unwrap();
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
    let notify = f.query(buffer, IID_NOTIFY);
    let event = f.guest.services.objects.insert(adv_machine::Object::Event {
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
    let source = f.query(buffer, IID_BUFFER_3D);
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
    let listener = f.query(primary, IID_LISTENER);
    let tell = |f: &mut Fixture, name: &str, arguments: &[Arg]| {
        f.call("IDirectSound3DListener", listener, name, arguments)
    };
    let current = |f: &Fixture| f.guest.ext.get::<Sound>().listener.applied;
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

// spec: DEV-AUDIO-7
#[test]
fn spatial_getters_write_64_bit_memory() {
    let mut f = Fixture::new();
    let mono = Format {
        channels: 1,
        ..Format::default()
    };
    f.put_format(&mono.bytes());
    let buffer = f.buffer(CTRL_3D | CTRL_VOLUME, BYTES, FORMAT);
    let face = "IDirectSound3DBuffer";
    let source = f.query(buffer, IID_BUFFER_3D);
    let position = args![1.0f32, -2.0f32, 3.5f32, 0u32];
    assert_eq!(f.call(face, source, "SetPosition", position), 0);
    f.guest.put(SCRATCH, [JUNK; 9]);
    assert_eq!(f.call(face, source, "GetPosition", args![SCRATCH]), 0);
    let read = f.guest.get::<[f32; 3]>(SCRATCH);
    assert_eq!(read, [1.0, -2.0, 3.5]);

    f.guest.put(SCRATCH, 64u32);
    let all = args![SCRATCH];
    assert_eq!(f.call(face, source, "GetAllParameters", all), 0);
    let mut parameters = f.guest.get::<[u32; 16]>(SCRATCH);
    assert_eq!(parameters[1..4], [1.0f32, -2.0, 3.5].map(f32::to_bits));
    assert_eq!(f.guest.get::<u64>(SCRATCH + 64), JUNK);
    parameters[1] = 4.0f32.to_bits();
    f.guest.put(SCRATCH, parameters);
    let set = args![SCRATCH, 0u32];
    assert_eq!(f.call(face, source, "SetAllParameters", set), 0);
    let applied = f.state(buffer, |b| b.spatial.unwrap().applied.position);
    let at = Vector::from_words([4.0f32, -2.0, 3.5].map(f32::to_bits));
    assert_eq!(applied, at);

    let primary = f.buffer(1 | CTRL_3D, 0, 0);
    let face = "IDirectSound3DListener";
    let listener = f.query(primary, IID_LISTENER);
    let get = args![SCRATCH, SCRATCH + 16];
    assert_eq!(f.call(face, listener, "GetOrientation", get), 0);
    let vectors = f.guest.get::<[f32; 7]>(SCRATCH);
    assert_eq!(vectors[..3], [0., 0., 1.]);
    assert_eq!(vectors[4..], [0., 1., 0.]);
}

// spec: DEV-AUDIO-7
#[test]
fn effects_are_described_in_40_byte_records() {
    // GUID_DSFX_STANDARD_GARGLE and _ECHO, and the first one's interface.
    let classes = [
        0xdafd8210_5711_4b91_9fe3_f75b7ae279bf,
        0xef3e932c_d40b_4f51_8ccf_3f98f1b29d5d,
    ];
    let interface = 0xd616f352_d622_11ce_aac5_0020af0b99a3u128;
    let guid = |text: u128| {
        let mut bytes = text.to_be_bytes();
        bytes[..4].reverse();
        bytes[4..6].reverse();
        bytes[6..8].reverse();
        bytes
    };
    let mut f = Fixture::new();
    let buffer = f.buffer(CTRL_FX, BYTES, FORMAT);
    let results = OUT + 0x20;
    let set = |f: &mut Fixture, second_size: u32| {
        f.guest.put(SCRATCH, [0u8; 80]);
        for (at, class, size) in [(SCRATCH, 0, 40), (SCRATCH + 40, 1, second_size)] {
            f.guest.put(at, size);
            f.guest.put(at + 8, guid(classes[class]));
        }
        f.guest.put(results, [u32::MAX; 3]);
        let set = args![2u32, SCRATCH, results];
        let answer = f.buffer_call(buffer, "SetFX", set);
        (answer, f.guest.get::<[u32; 3]>(results))
    };
    assert_eq!(set(&mut f, 32), (INVALID, [u32::MAX; 3]));
    assert_eq!(set(&mut f, 40), (0, [2, 2, u32::MAX]));

    f.guest.put(IID, guid(classes[0]));
    f.guest.put(IID + 16, guid(interface));
    f.guest.put(OUT, JUNK);
    let find = args![IID, 0u32, IID + 16, OUT];
    assert_eq!(f.buffer_call(buffer, "GetObjectInPath", find), 0);
    let effect = f.guest.get::<u64>(OUT);
    let mut call = |name: &str| {
        let name = format!("IDirectSoundFX::{name}");
        f.guest.call("dsound.dll", &name, args![effect, SCRATCH])
    };
    // The rate and shape of a gargle, and nothing after them.
    assert_eq!(call("GetAllParameters"), 0);
    assert_eq!(call("SetAllParameters"), 0);
    let words = f.guest.get::<[u32; 3]>(SCRATCH);
    assert_eq!(
        words,
        [
            20,
            0,
            u32::from_le_bytes(guid(classes[0])[..4].try_into().unwrap())
        ]
    );
}

// spec: DEV-AUDIO-7
#[test]
fn enumeration_calls_64_bit_code_for_each_device() {
    const CONTEXT: u64 = 0x7fff_1234_5678_9abc;
    let mut f = Fixture::new();
    for (name, wide) in [
        ("DirectSoundEnumerateA", false),
        ("DirectSoundEnumerateW", true),
    ] {
        let enumerate = args![CALLBACK, CONTEXT];
        assert!(f.guest.outcome("dsound.dll", name, enumerate).is_none());
        let mut guids = Vec::new();
        loop {
            let (code, [guid, description, _, context, _]) = f.guest.entered_code();
            assert_eq!((code, context), (CALLBACK, CONTEXT));
            let letters = f.guest.get::<[u8; 2]>(description);
            assert_eq!((letters[0] != 0, letters[1] == 0), (true, wide));
            guids.push(guid);
            if let Some(end) = f.guest.answer(1) {
                assert_eq!(end, 0);
                break;
            }
        }
        // The primary device has no GUID, the others do.
        assert!(guids.len() > 1 && guids[0] == 0 && guids[1] != 0, "{name}");
        // A callback that has seen enough ends it.
        assert!(f.guest.outcome("dsound.dll", name, enumerate).is_none());
        assert_eq!(f.guest.answer(0), Some(0));
    }
    let nothing = args![0u64, CONTEXT];
    let refused = f.guest.call("dsound.dll", "DirectSoundEnumerateA", nothing);
    assert_eq!(refused, INVALID);
}

// spec: DEV-AUDIO-7
#[test]
fn every_interface_has_a_64_bit_table() {
    let mut f = Fixture::new();
    assert_eq!(f.guest.check_interface(f.device), 1);
    // A source in space has one channel, and can notify.
    let mono = Format {
        channels: 1,
        ..Format::default()
    };
    f.put_format(&mono.bytes());
    let buffer = f.buffer(CTRL_3D | 0x100, BYTES, FORMAT);
    assert_eq!(f.guest.check_interface(buffer), 1);
    let (listed, primary) = f.create(desc(1, 0, 0));
    assert_eq!(listed, 0);
    f.guest.check_interface(primary);
    let listener = f.query(primary, IID_LISTENER);
    f.guest.check_interface(listener);
    for iid in [IID_NOTIFY, IID_BUFFER_3D] {
        let alias = f.query(buffer, iid);
        assert_ne!(alias, buffer);
        f.guest.check_interface(alias);
        assert_eq!(f.guest.method(alias, 2, &[]), 0);
    }
    // The last reference takes the interface, whose address is then no one's.
    assert_eq!(f.guest.method(buffer, 2, &[]), 0);
    let name = "IDirectSoundBuffer8::GetStatus";
    let gone = args![buffer, SCRATCH];
    assert_eq!(f.guest.call("dsound.dll", name, gone), INVALID);
}

// spec: DEV-AUDIO-7
#[test]
fn a_lock_that_cannot_be_told_of_is_none() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let fixed = f.guest.read_only([JUNK; 2]);
    let outputs = [(fixed, OUT), (OUT, fixed)];
    for (first, size) in outputs {
        let lock = args![0u32, 64u32, first, size, 0u64, 0u64, 0u32];
        assert_ne!(f.buffer_call(buffer, "Lock", lock), 0);
        assert!(f.state(buffer, |b| b.locks.is_empty()));
    }
    let objects = f.guest.services.objects.object_count();
    f.guest.put(DATA, desc(CONTROLS, BYTES, FORMAT));
    let create = args![DATA, fixed, 0u64];
    assert_ne!(
        f.call("IDirectSound8", f.device, "CreateSoundBuffer", create),
        0
    );
    f.guest.put(IID, IID_NOTIFY);
    let query = args![IID, fixed];
    assert_ne!(f.buffer_call(buffer, "QueryInterface", query), 0);
    assert_eq!(f.guest.services.objects.object_count(), objects);
    assert_eq!(f.guest.check_interface(buffer), 1);
}

// spec: DEV-AUDIO-7
#[test]
fn an_unlock_leaves_the_pieces_after_the_first_it_refuses() {
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let lock = args![BYTES - 100, 300u32, OUT, OUT + 8, OUT + 16, OUT + 24, 0u32];
    assert_eq!(f.buffer_call(buffer, "Lock", lock), 0);
    let (first, second) = (f.guest.get::<u64>(OUT), f.guest.get::<u64>(OUT + 16));
    for wrong in [first ^ 1 << 32, first + 4] {
        let unlock = args![wrong, 100u32, second, 200u32];
        assert_eq!(f.buffer_call(buffer, "Unlock", unlock), INVALID);
        assert_eq!(f.state(buffer, |b| b.locks.len()), 2);
    }
    f.guest.put(first, 0x0102_0304u32);
    f.guest.put(second, 0x0506_0708u32);
    // A null piece is none, and ends only the second lock.
    let unlock = args![0u64, 0u32, second, 200u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), 0);
    assert_eq!(f.state(buffer, |b| b.locks.len()), 1);
    let own = f.state(buffer, Buffer::storage_addr);
    assert_eq!(f.guest.get::<u32>(own), 0x0506_0708);
    let unlock = args![first, 100u32, 0u64, 0u32];
    assert_eq!(f.buffer_call(buffer, "Unlock", unlock), 0);
    assert!(f.state(buffer, |b| b.locks.is_empty()));
    assert_eq!(
        f.guest.get::<u32>(own + u64::from(BYTES - 100)),
        0x0102_0304
    );
}

// spec: DEV-AUDIO-7
#[test]
fn a_duplicate_keeps_its_lock_of_the_samples_it_shares() {
    // Its two ends are too far apart to have pages in common.
    const BYTES: u32 = 0x4_0000;
    let mut f = Fixture::new();
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let duplicate = args![buffer, OUT];
    let device = f.device;
    let answer = f.call("IDirectSound8", device, "DuplicateSoundBuffer", duplicate);
    assert_eq!(answer, 0);
    let duplicate = f.guest.get::<u64>(OUT);
    let lock = |f: &mut Fixture, buffer: u64, offset: u32, bytes: u32| {
        let lock = args![offset, bytes, OUT, OUT + 8, OUT + 16, OUT + 24, 0u32];
        let answer = f.buffer_call(buffer, "Lock", lock);
        (answer, f.guest.get::<u64>(OUT))
    };
    let own = f.state(buffer, Buffer::storage_addr);
    let (answer, at) = lock(&mut f, duplicate, 0, 64);
    assert_eq!((answer, at), (0, own));
    // The same bytes and then more, each until its own unlock.
    for (bytes, word) in [(64u32, 0x0102_0304u32), (128, 0x0506_0708)] {
        assert_eq!(lock(&mut f, buffer, 0, bytes), (0, at));
        let unlock = args![at, bytes, 0u64, 0u32];
        assert_eq!(f.buffer_call(buffer, "Unlock", unlock), 0);
        f.guest.put(at, word);
        assert_eq!(f.guest.get::<u32>(own), word);
    }
    // Starving the 64-bit address space rejects new buffer allocation cleanly.
    f.guest.put(DATA, desc(CONTROLS, BYTES, FORMAT));
    let create = [args![device], args![DATA, OUT, 0u64]].concat();
    let refused = f
        .guest
        .starved(|guest| guest.call("dsound.dll", "IDirectSound8::CreateSoundBuffer", &create));
    assert_eq!(refused, OUT_OF_MEMORY);
    f.guest.put(at, 0x090a_0b0cu32);
    let unlock = args![at, 64u32, 0u64, 0u32];
    assert_eq!(f.buffer_call(duplicate, "Unlock", unlock), 0);
    assert_eq!(f.guest.get::<u32>(own), 0x090a_0b0c);
}

// spec: DEV-AUDIO-7
#[test]
fn native_device_id_capture_duplex_and_property_set_match_win32() {
    let mut f = Fixture::new();

    // GetDeviceID resolves default playback aliases to the fixed device GUID.
    f.guest.put(IID, enumeration::DEFAULT_PLAYBACK[0]);
    f.guest.put(OUT, [0u8; 16]);
    assert_eq!(
        f.guest.call("dsound.dll", "GetDeviceID", args![IID, OUT]),
        0
    );
    assert_eq!(f.guest.get::<[u8; 16]>(OUT), enumeration::PLAYBACK_DEVICE);
    f.guest.put(IID, [0u8; 16]);
    assert_eq!(
        f.guest.call("dsound.dll", "GetDeviceID", args![IID, OUT]),
        NO_DRIVER
    );
    assert_eq!(
        f.guest.call("dsound.dll", "GetDeviceID", args![0u64, OUT]),
        INVALID
    );

    // DirectSoundCaptureCreate/8 and DirectSoundFullDuplexCreate clear outputs and return NO_DRIVER.
    for name in ["DirectSoundCaptureCreate", "DirectSoundCaptureCreate8"] {
        f.guest.put(OUT, JUNK);
        assert_eq!(
            f.guest.call("dsound.dll", name, args![0u64, OUT, 0u64]),
            NO_DRIVER
        );
        assert_eq!(f.guest.get::<u64>(OUT), 0);
        assert_eq!(
            f.guest.call("dsound.dll", name, args![0u64, OUT, DATA]),
            capture::NO_AGGREGATION
        );
    }
    f.guest.put(OUT, [JUNK; 3]);
    assert_eq!(
        f.guest.call(
            "dsound.dll",
            "DirectSoundFullDuplexCreate",
            args![
                0u64,
                0u64,
                0u64,
                0u64,
                0u64,
                2u32,
                OUT,
                OUT + 8,
                OUT + 16,
                0u64
            ]
        ),
        NO_DRIVER
    );
    assert_eq!(f.guest.get::<[u64; 3]>(OUT), [0, 0, 0]);

    // IKsPropertySet returns E_PROP_ID_UNSUPPORTED on valid property-set interfaces.
    let buffer = f.buffer(CONTROLS, BYTES, FORMAT);
    let props = f.query(buffer, IID_PROPERTIES);
    assert_eq!(
        f.call(
            "IKsPropertySet",
            props,
            "QuerySupport",
            args![IID, 0u32, OUT]
        ),
        PROPERTY_UNSUPPORTED
    );
    assert_eq!(
        f.call(
            "IKsPropertySet",
            props,
            "Get",
            args![IID, 0u32, 0u64, 0u32, 0u64, 0u32, OUT]
        ),
        PROPERTY_UNSUPPORTED
    );
    assert_eq!(
        f.call(
            "IKsPropertySet",
            props,
            "Set",
            args![IID, 0u32, 0u64, 0u32, 0u64, 0u32]
        ),
        PROPERTY_UNSUPPORTED
    );
}
