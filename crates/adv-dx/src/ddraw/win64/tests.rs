//! A 64-bit caller of DirectDraw, its surfaces and its callbacks.
use super::*;
use crate::ddraw::front::modes::tests::setup;
use crate::ddraw::{
    IID_DDRAW, IID_DDRAW2, IID_DDRAW4, IID_DDRAW7, IID_SURFACE, IID_SURFACE2, IID_SURFACE3,
    IID_SURFACE4, IID_SURFACE7, INVALID,
};
use crate::win64::Host;
use crate::win64::tests::{Arg, CALLBACK, DATA, Guest, UNMAPPED, args};
use adv_abi::Registry;
use adv_abi::com::Header64;

const OUT: u64 = DATA + 0x100;
const IID: u64 = DATA + 0x140;
const DESC: u64 = DATA + 0x200;
const FX: u64 = DATA + 0x300;
const RECTS: u64 = DATA + 0x400;
const REGION: u64 = DATA + 0x500;
const JUNK: u64 = 0x1122_3344_5566_7788;
/// A caller's own data, which no 32-bit pointer reaches.
const CONTEXT: u64 = 0x7fff_1234_5678_9abc;

/// The members of a 64-bit `DDSURFACEDESC2` these tests use.
const HEIGHT: u64 = DESC + 8;
const PITCH: u64 = DESC + 16;
const PIXELS: u64 = DESC + 40;
const FORMAT: u64 = DESC + 80;
const CAPS: u64 = DESC + 112;
const DESC_SIZE: u32 = 136;

const NOT_FOUND: u32 = 0x8876_00ff;
const MORE_DATA: u32 = 0x8876_02b2;

struct Fixture {
    guest: Guest,
    device: u64,
}

impl Fixture {
    fn new() -> Self {
        let (machine, _) = setup(false, false, Registry::default());
        let mut guest = Guest::new(machine);
        guest.put(IID, IID_DDRAW7);
        guest.put(OUT, JUNK);
        let create = args![0u64, OUT, IID, 0u64];
        assert_eq!(guest.call("ddraw.dll", "DirectDrawCreateEx", create), 0);
        let device = guest.get(OUT);
        let mut fixture = Self { guest, device };
        let cooperate = args![0u64, 8u32];
        assert_eq!(fixture.device("SetCooperativeLevel", cooperate), 0);
        fixture
    }

    fn call(&mut self, face: &str, this: u64, name: &str, arguments: &[Arg]) -> u32 {
        let arguments = [args![this], arguments].concat();
        let name = format!("{face}::{name}");
        self.guest.call("ddraw.dll", &name, &arguments)
    }
    fn device(&mut self, name: &str, arguments: &[Arg]) -> u32 {
        self.call("IDirectDraw7", self.device, name, arguments)
    }
    fn surface(&mut self, this: u64, name: &str, arguments: &[Arg]) -> u32 {
        self.call("IDirectDrawSurface7", this, name, arguments)
    }

    /// An 8 by 4 surface of 32-bit pixels in system memory.
    fn create(&mut self) -> u64 {
        self.guest.put(DESC, [0u8; DESC_SIZE as usize]);
        // DDSD_CAPS | DDSD_HEIGHT | DDSD_WIDTH | DDSD_PIXELFORMAT
        self.guest.put(DESC, [DESC_SIZE, 0x1007, 4, 8]);
        let rgb = [32u32, 0x40, 0, 32, 0xff_0000, 0xff00, 0xff, 0];
        self.guest.put(FORMAT, rgb);
        self.guest.put(CAPS, 0x840u32);
        self.guest.put(OUT, JUNK);
        let create = args![DESC, OUT, 0u64];
        assert_eq!(self.device("CreateSurface", create), 0);
        self.guest.get(OUT)
    }

    /// Start a method that enters guest code before it returns.
    fn enter(&mut self, face: &str, this: u64, name: &str, arguments: &[Arg]) -> (u64, [u64; 5]) {
        let arguments = [args![this], arguments].concat();
        let name = format!("{face}::{name}");
        let outcome = self.guest.outcome("ddraw.dll", &name, &arguments);
        assert!(outcome.is_none(), "{name}");
        self.guest.entered_code()
    }
}

// spec: GFX-DDRAW-19
#[test]
fn creation_takes_selectors_and_returns_whole_pointers() {
    let mut f = Fixture::new();
    for selector in [0u64, 1, 2] {
        f.guest.put(OUT, JUNK);
        let create = args![selector, OUT, 0u64];
        assert_eq!(f.guest.call("ddraw.dll", "DirectDrawCreate", create), 0);
        let pointer = f.guest.get::<u64>(OUT);
        assert!(pointer != 0 && pointer >> 32 == 0, "{pointer:#x}");
    }
    let nowhere = args![0u64, UNMAPPED, 0u64];
    let refused = f.guest.call("ddraw.dll", "DirectDrawCreate", nowhere);
    assert_eq!(refused, INVALID);
    f.guest.put(OUT, JUNK);
    f.guest.put(IID, [0xa5u8; 16]);
    let unknown = args![0u64, OUT, IID, 0u64];
    let refused = f.guest.call("ddraw.dll", "DirectDrawCreateEx", unknown);
    assert_eq!(refused, INVALID);
    assert_eq!(f.guest.get::<u64>(OUT), JUNK);
}

#[test]
fn surfaces_are_described_and_locked_in_64_bit_records() {
    let mut f = Fixture::new();
    let surface = f.create();
    assert_eq!(surface >> 32, 0);

    f.guest.put(DESC, [0xa5u8; DESC_SIZE as usize + 8]);
    f.guest.put(DESC, DESC_SIZE);
    assert_eq!(f.surface(surface, "GetSurfaceDesc", args![DESC]), 0);
    assert_eq!(f.guest.get::<[u32; 2]>(HEIGHT), [4, 8]);
    assert_eq!(f.guest.get::<u32>(FORMAT + 12), 32);
    // Nothing past the record changes.
    let after = f.guest.get::<u64>(DESC + u64::from(DESC_SIZE));
    assert_eq!(after, 0xa5a5_a5a5_a5a5_a5a5);

    let lock = args![0u64, DESC, 1u32, 0u64];
    assert_eq!(f.surface(surface, "Lock", lock), 0);
    let pixels = f.guest.get::<u64>(PIXELS);
    let pitch = f.guest.get::<u32>(PITCH);
    assert!(pixels != 0 && pitch >= 32);
    let last = pixels + u64::from(3 * pitch + 28);
    f.guest.put(last, [1u8, 2, 3, 4]);
    assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);
    // The surface kept what its caller wrote.
    assert_eq!(f.surface(surface, "Lock", lock), 0);
    assert_eq!(f.guest.get::<[u8; 4]>(last), [1, 2, 3, 4]);
    assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);

    // A description of the wrong size is refused as Win32 refuses it.
    f.guest.put(DESC, 124u32);
    assert_eq!(f.surface(surface, "GetSurfaceDesc", args![DESC]), INVALID);
    let unreadable = args![UNMAPPED];
    assert_eq!(f.surface(surface, "GetSurfaceDesc", unreadable), INVALID);
}

#[test]
fn a_fill_reads_its_color_beside_a_pointer() {
    let mut f = Fixture::new();
    let surface = f.create();
    f.guest.put(FX, [0u8; 128]);
    f.guest.put(FX, 128u32);
    // The other half of the union is whatever the caller left there.
    f.guest.put(FX + 104, [0x11_2233u32, 0xdead_beef]);
    f.guest.put(RECTS, [2i32, 1, 4, 3]);
    let fill = args![RECTS, 0u64, 0u64, 0x0100_0400u32, FX];
    assert_eq!(f.surface(surface, "Blt", fill), 0);

    f.guest.put(DESC, DESC_SIZE);
    let lock = args![0u64, DESC, 1u32, 0u64];
    assert_eq!(f.surface(surface, "Lock", lock), 0);
    let (pixels, pitch) = (f.guest.get::<u64>(PIXELS), f.guest.get::<u32>(PITCH));
    let pixel = |x: u32, y: u32| {
        let at = pixels + u64::from(y * pitch + 4 * x);
        f.guest.get::<u32>(at) & 0xff_ffff
    };
    assert_eq!([pixel(2, 1), pixel(3, 2)], [0x11_2233; 2]);
    assert_eq!([pixel(1, 1), pixel(4, 2), pixel(2, 3)], [0; 3]);
}

// spec: GFX-DDRAW-19
#[test]
fn callbacks_run_in_64_bit_code_until_they_stop() {
    let mut f = Fixture::new();
    let enumerate = args![0u32, 0u64, CONTEXT, CALLBACK];
    let mut modes = Vec::new();
    let (mut code, mut given) = f.enter("IDirectDraw7", f.device, "EnumDisplayModes", enumerate);
    let end = loop {
        assert_eq!((code, given[1]), (CALLBACK, CONTEXT));
        let desc = f.guest.get::<[u32; 5]>(given[0]);
        assert_eq!(desc[0], DESC_SIZE);
        modes.push([desc[3], desc[2]]);
        if let Some(end) = f.guest.answer(1) {
            break end;
        }
        (code, given) = f.guest.entered_code();
    };
    assert_eq!(end, 0);
    assert!(modes.len() > 1 && modes.contains(&[640, 480]), "{modes:?}");

    f.enter("IDirectDraw7", f.device, "EnumDisplayModes", enumerate);
    assert_eq!(f.guest.answer(0), Some(0));

    // Code that cannot run is refused like a null callback.
    for callback in [0u64, UNMAPPED, DATA] {
        let enumerate = args![0u32, 0u64, CONTEXT, callback];
        assert_eq!(f.device("EnumDisplayModes", enumerate), INVALID);
    }
}

#[test]
fn device_enumeration_passes_names_the_callback_can_read() {
    let mut f = Fixture::new();
    for (name, wide) in [
        ("DirectDrawEnumerateExA", false),
        ("DirectDrawEnumerateExW", true),
    ] {
        let enumerate = args![CALLBACK, CONTEXT, 0u32];
        let outcome = f.guest.outcome("ddraw.dll", name, enumerate);
        assert!(outcome.is_none(), "{name}");
        let (code, [guid, description, driver, context, monitor]) = f.guest.entered_code();
        assert_eq!((code, guid, context, monitor), (CALLBACK, 0, CONTEXT, 0));
        for text in [description, driver] {
            let letters = f.guest.get::<[u8; 2]>(text);
            assert_eq!((letters[0] != 0, letters[1] == 0), (true, wide));
        }
        let mut end = f.guest.answer(1);
        while end.is_none() {
            end = f.guest.answer(1);
        }
        assert_eq!(end, Some(0));
    }
}

/// An interface the guest implements, whose methods are at `CALLBACK`.
fn unknown(f: &mut Fixture, at: u64) {
    let vtable = GuestPtr64::new(at + 0x20);
    let counter = GuestPtr64::default();
    f.guest.put(at, Header64 { vtable, counter });
    let methods = [CALLBACK + 0x10, CALLBACK + 0x20, CALLBACK + 0x30];
    f.guest.put(at + 0x20, methods);
}

#[test]
fn private_data_keeps_bytes_and_64_bit_interfaces() {
    let mut f = Fixture::new();
    let surface = f.create();
    let (size, data) = (OUT + 0x20, RECTS);
    f.guest.put(IID, [7u8; 16]);
    f.guest.put(data, *b"abcde");
    let set = args![IID, data, 5u32, 0u32];
    assert_eq!(f.surface(surface, "SetPrivateData", set), 0);
    f.guest.put(data, [0u8; 8]);
    f.guest.put(size, 4u32);
    let get = args![IID, data, size];
    assert_eq!(f.surface(surface, "GetPrivateData", get), MORE_DATA);
    assert_eq!(f.guest.get::<u32>(size), 5);
    assert_eq!(f.surface(surface, "GetPrivateData", get), 0);
    assert_eq!(&f.guest.get::<[u8; 8]>(data), b"abcde\0\0\0");

    // The surface holds a reference to an interface it is given, whose size is
    // that of a 64-bit pointer.
    let interface = REGION;
    unknown(&mut f, interface);
    f.guest.put(IID, [8u8; 16]);
    let short = args![IID, interface, 4u32, 1u32];
    assert_eq!(f.surface(surface, "SetPrivateData", short), INVALID);
    let face = "IDirectDrawSurface7";
    let set = args![IID, interface, 8u32, 1u32];
    let (code, given) = f.enter(face, surface, "SetPrivateData", set);
    assert_eq!((code, given[0]), (CALLBACK + 0x20, interface));
    assert_eq!(f.guest.answer(2), Some(0));

    f.guest.put(size, 4u32);
    assert_eq!(f.surface(surface, "GetPrivateData", get), MORE_DATA);
    assert_eq!(f.guest.get::<u32>(size), 8);
    let (code, given) = f.enter(face, surface, "GetPrivateData", get);
    assert_eq!((code, given[0]), (CALLBACK + 0x20, interface));
    assert_eq!(f.guest.answer(3), Some(0));
    assert_eq!(f.guest.get::<u64>(data), interface);
    assert_eq!(f.guest.get::<u32>(size), 8);

    let (code, given) = f.enter(face, surface, "FreePrivateData", args![IID]);
    assert_eq!((code, given[0]), (CALLBACK + 0x30, interface));
    assert_eq!(f.guest.answer(1), Some(0));
    assert_eq!(f.surface(surface, "GetPrivateData", get), NOT_FOUND);
}

#[test]
fn clippers_move_whole_regions() {
    let mut f = Fixture::new();
    f.guest.put(OUT, JUNK);
    assert_eq!(f.device("CreateClipper", args![0u32, OUT, 0u64]), 0);
    let clipper = f.guest.get::<u64>(OUT);
    let mut region = [0u32; 16];
    region[..8].copy_from_slice(&[32, 1, 2, 32, 0, 0, 8, 4]);
    region[8..].copy_from_slice(&[0, 0, 4, 4, 4, 0, 8, 2]);
    f.guest.put(REGION, region);
    let face = "IDirectDrawClipper";
    assert_eq!(f.call(face, clipper, "SetClipList", args![REGION, 0u32]), 0);
    f.guest.put(REGION, [0u32; 16]);
    let size = OUT + 0x20;
    let get = args![0u64, 0u64, size];
    assert_eq!(f.call(face, clipper, "GetClipList", get), 0);
    assert_eq!(f.guest.get::<u32>(size), 64);
    let get = args![0u64, REGION, size];
    assert_eq!(f.call(face, clipper, "GetClipList", get), 0);
    let copied = f.guest.get::<[u32; 16]>(REGION);
    assert_eq!((copied[2], &copied[8..]), (2, &region[8..]));
}

impl Fixture {
    /// `this` as the version of an interface that goes by `iid`.
    fn query(&mut self, this: u64, iid: [u8; 16]) -> u64 {
        self.guest.put(IID, iid);
        self.guest.put(OUT, JUNK);
        assert_eq!(self.guest.method(this, 0, args![IID, OUT]), 0);
        self.guest.get(OUT)
    }

    /// Describe 32-bit pixels of the caller's, in rows of 40 bytes.
    fn describe_own(&mut self, flags: u32, pixels: u64) {
        self.guest.put(DESC, [0u8; DESC_SIZE as usize]);
        self.guest.put(DESC, [DESC_SIZE, flags | 0x808, 4, 8, 40]);
        self.guest.put(PIXELS, pixels);
        let rgb = [32u32, 0x40, 0, 32, 0xff_0000, 0xff00, 0xff, 0];
        self.guest.put(FORMAT, rgb);
    }

    fn lock(&mut self, surface: u64) -> (u64, u32) {
        self.guest.put(DESC, DESC_SIZE);
        let lock = args![0u64, DESC, 1u32, 0u64];
        assert_eq!(self.surface(surface, "Lock", lock), 0);
        (self.guest.get(PIXELS), self.guest.get(PITCH))
    }
}

// spec: GFX-DDRAW-19
#[test]
fn every_version_of_an_object_has_a_64_bit_table() {
    let mut f = Fixture::new();
    let (device, surface) = (f.device, f.create());
    let versions = [IID_DDRAW, IID_DDRAW2, IID_DDRAW4, IID_DDRAW7];
    let tables = versions.map(|iid| {
        let version = f.query(device, iid);
        f.guest.check_interface(version);
        f.guest.get::<u64>(version)
    });
    // Only the first sets a display mode without a refresh rate.
    assert_ne!(tables[0], tables[3]);
    let versions = [IID_SURFACE, IID_SURFACE2, IID_SURFACE3, IID_SURFACE4];
    for iid in versions {
        let version = f.query(surface, iid);
        f.guest.check_interface(version);
    }

    f.guest.put(OUT, JUNK);
    assert_eq!(f.device("CreateClipper", args![0u32, OUT, 0u64]), 0);
    let clipper = f.guest.get::<u64>(OUT);
    assert_eq!(f.guest.check_interface(clipper), 1);
    // The last reference takes the interface, whose address is then no one's.
    assert_eq!(f.guest.method(clipper, 2, &[]), 0);
    let name = "IDirectDrawClipper::GetClipList";
    let gone = args![clipper, 0u64, 0u64, OUT];
    assert_eq!(f.guest.call("ddraw.dll", name, gone), INVALID_OBJECT);
}

#[test]
fn surfaces_keep_pixels_of_their_callers_above_4_gib() {
    let mut f = Fixture::new();
    let pixels = UNMAPPED - 4 * 40;
    assert!(pixels >> 32 != 0);
    f.guest.put(pixels, 0x0011_2233u32);
    f.describe_own(0x1007, pixels);
    f.guest.put(CAPS, 0x840u32);
    f.guest.put(OUT, JUNK);
    assert_eq!(f.device("CreateSurface", args![DESC, OUT, 0u64]), 0);
    let surface = f.guest.get::<u64>(OUT);
    // Its lock gives the caller's own address back.
    assert_eq!(f.lock(surface), (pixels, 40));
    f.guest.put(pixels + 40, 0x0044_5566u32);
    assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);

    let fill = |f: &mut Fixture, surface: u64, area: [i32; 4], color: u32| {
        f.guest.put(FX, [0u8; 128]);
        f.guest.put(FX, 128u32);
        f.guest.put(FX + 104, color);
        f.guest.put(RECTS, area);
        let fill = args![RECTS, 0u64, 0u64, 0x0100_0400u32, FX];
        assert_eq!(f.surface(surface, "Blt", fill), 0);
    };
    fill(&mut f, surface, [7, 3, 8, 4], 0x77_8899);
    let pixel = |f: &Fixture, at: u64| f.guest.get::<u32>(at) & 0xff_ffff;
    assert_eq!(pixel(&f, pixels + 3 * 40 + 28), 0x77_8899);
    // And its blits read what the caller left there.
    let copy = f.create();
    f.guest.put(RECTS, [0i32, 0, 8, 4]);
    let blit = args![0u32, 0u32, surface, RECTS, 0u32];
    assert_eq!(f.surface(copy, "BltFast", blit), 0);
    let (copied, pitch) = f.lock(copy);
    assert_eq!(pixel(&f, copied), 0x11_2233);
    assert_eq!(pixel(&f, copied + u64::from(pitch)), 0x44_5566);
    assert_eq!(f.surface(copy, "Unlock", args![0u64]), 0);

    // Other pixels take their place, and leave the first alone.
    let others = DATA + 0x2000;
    f.describe_own(0, others);
    f.guest.put(DESC, [DESC_SIZE, 0x800]);
    assert_eq!(f.surface(surface, "SetSurfaceDesc", args![DESC, 0u32]), 0);
    assert_eq!(f.lock(surface).0, others);
    assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);
    fill(&mut f, surface, [0, 0, 1, 1], 0x12_3456);
    assert_eq!(
        [pixel(&f, others), pixel(&f, pixels)],
        [0x12_3456, 0x11_2233]
    );

    // Read-only pixels are no storage.
    let fixed = f.guest.read_only(0u32);
    f.describe_own(0x1007, fixed);
    f.guest.put(CAPS, 0x840u32);
    f.guest.put(OUT, JUNK);
    let refused = f.device("CreateSurface", args![DESC, OUT, 0u64]);
    assert_eq!(refused, INVALID);
}

#[test]
fn an_unlock_takes_pixels_or_a_rectangle_by_the_version_it_is_called_on() {
    let mut f = Fixture::new();
    let surface = f.create();
    for (version, iid) in [(1, IID_SURFACE), (2, IID_SURFACE2), (3, IID_SURFACE3)] {
        let old = f.query(surface, iid);
        f.guest.put(DESC, 120u32);
        let lock = args![0u64, DESC, 1u32, 0u64];
        assert_eq!(f.surface(old, "Lock", lock), 0, "{version}");
        // The pixels are where the older record has them too.
        let pixels = f.guest.get::<u64>(PIXELS);
        assert!(pixels >> 32 != 0);
        // Addresses that lie elsewhere name no lock.
        let refused = f.surface(old, "Unlock", args![pixels ^ 1 << 32]);
        assert_ne!(refused, 0, "{version}");
        assert_eq!(f.surface(old, "Unlock", args![pixels]), 0, "{version}");
    }
    for (version, iid) in [(4, IID_SURFACE4), (7, IID_SURFACE7)] {
        let new = f.query(surface, iid);
        f.guest.put(RECTS, [1i32, 1, 5, 3]);
        f.guest.put(DESC, DESC_SIZE);
        let lock = args![RECTS, DESC, 1u32, 0u64];
        assert_eq!(f.surface(new, "Lock", lock), 0, "{version}");
        // A rectangle has to be readable, and be the one that is locked.
        assert_ne!(f.surface(new, "Unlock", args![UNMAPPED - 8]), 0);
        assert_eq!(f.surface(new, "Unlock", args![RECTS]), 0, "{version}");
    }
}

#[test]
fn a_size_is_read_from_its_caller_whatever_it_claims() {
    let mut f = Fixture::new();
    let last = UNMAPPED - 4;
    for (claimed, answer) in [
        (0u32, INVALID),
        (3, INVALID),
        (4, 0),
        (380, INVALID),
        (381, INVALID),
    ] {
        // Only the size itself is there to read.
        f.guest.put(last, claimed);
        let get = args![last, 0u64];
        let other = args![0u64, last];
        // What an earlier call left in memory of the machine's says nothing.
        f.guest.put(DESC, 380u32);
        assert_eq!(f.device("GetCaps", args![DESC, 0u64]), 0);
        assert_eq!(f.device("GetCaps", get), answer, "{claimed}");
        assert_eq!(f.device("GetCaps", other), answer, "{claimed}");
        assert_eq!(f.guest.get::<u32>(last), claimed);
    }
}

#[test]
fn outputs_that_share_memory_keep_the_last_write() {
    const MIB: u32 = 1 << 20;
    let mut f = Fixture::new();
    f.guest.put(CAPS, [0x1000u32, 0, 0, 0]);
    // The value the last write leaves is no less a write.
    for before in [32 * MIB, 64 * MIB, 0] {
        f.guest.put(OUT, before);
        let get = args![CAPS, OUT, OUT];
        assert_eq!(f.device("GetAvailableVidMem", get), 0);
        assert_eq!(f.guest.get::<u32>(OUT), 32 * MIB, "{before}");
    }
}

// spec: GFX-DDRAW-19
#[test]
fn outputs_that_cannot_be_written_change_nothing() {
    let mut f = Fixture::new();
    let surface = f.create();
    let references = [f.device, surface].map(|this| f.guest.check_interface(this));
    let count = |f: &mut Fixture| f.guest.env().sys.objects.object_count();
    let objects = count(&mut f);
    let fixed = f.guest.read_only([DESC_SIZE; 2]);
    f.guest.put(IID, IID_SURFACE);
    f.guest.put(CAPS, [0x840u32, 0, 0, 0]);
    let lock = args![0u64, fixed, 1u32, 0u64];
    for (on_device, name, arguments) in [
        (true, "QueryInterface", args![IID, fixed]),
        (true, "CreateSurface", args![DESC, fixed, 0u64]),
        (true, "CreateClipper", args![0u32, fixed, 0u64]),
        (false, "QueryInterface", args![IID, fixed]),
        (false, "GetDDInterface", args![fixed]),
        (false, "Lock", lock),
    ] {
        f.guest.put(DESC, [DESC_SIZE, 0x1007, 4, 8]);
        let refused = if on_device {
            f.device(name, arguments)
        } else {
            f.surface(surface, name, arguments)
        };
        assert_ne!(refused, 0, "{name}");
        assert_eq!(count(&mut f), objects, "{name}");
        let after = [f.device, surface].map(|this| f.guest.check_interface(this));
        assert_eq!(after, references, "{name}");
    }
    // The refused lock is none.
    f.lock(surface);
    assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);
}

#[cfg(feature = "gpu")]
#[test]
fn a_palette_method_needs_a_palette_even_before_there_is_directdraw() {
    let mut guest = crate::win64::tests::guest();
    let mut registry = Registry::default();
    crate::ddraw::front::palette::register(&mut registry);
    assert!(
        registry
            .get("ddraw.dll", "IDirectDrawPalette::GetCaps")
            .is_some()
    );
    *guest.m.sys.thunks.resolver_mut::<Registry>().unwrap() = registry;
    assert!(guest.m.ext.try_get::<State>().is_none());
    for this in [0u64, DATA, 0xe000_0000, 0x1_e000_0000] {
        for name in ["GetCaps", "GetEntries", "SetEntries", "QueryInterface"] {
            let name = format!("IDirectDrawPalette::{name}");
            let call = args![this, 0u32, 0u32, 1u32, OUT];
            assert_eq!(guest.call("ddraw.dll", &name, call), INVALID_OBJECT);
        }
        let release = args![this];
        let name = "IDirectDrawPalette::Release";
        assert_eq!(guest.call("ddraw.dll", name, release), 0);
    }
}

#[test]
fn a_description_that_runs_past_the_last_address_is_out_of_reach() {
    let mut f = Fixture::new();
    let surface = f.create();
    for before in 0..u64::from(DESC_SIZE) {
        let desc = u64::MAX - before;
        for refused in [
            f.device("CreateSurface", args![desc, OUT, 0u64]),
            f.device("GetDisplayMode", args![desc]),
            f.surface(surface, "GetSurfaceDesc", args![desc]),
            f.surface(surface, "SetSurfaceDesc", args![desc, 0u32]),
            f.surface(surface, "Lock", args![0u64, desc, 1u32, 0u64]),
        ] {
            assert_ne!(refused, 0, "{desc:#x}");
        }
    }
    f.lock(surface);
}

#[test]
fn a_description_leaves_out_what_a_surface_keeps() {
    const PLACE: u64 = 0x1_9000_0000;
    // DDSD_LPSURFACE, and DDSD_HEIGHT | DDSD_WIDTH | DDSD_PITCH.
    const PIXELS_ONLY: u32 = 0x800;
    const SIZE: u32 = 0xe;
    // More than 16 MiB, whose last row alone tells its size.
    const LARGE: [u32; 3] = [2100, 2100, 8400];
    let mut f = Fixture::new();
    let writable = adv_cpu::amd64::Permissions {
        read: true,
        write: true,
        execute: false,
    };
    f.guest
        .space
        .map_zeroed(PLACE, 0x120_0000, writable)
        .unwrap();
    for [height, width, pitch] in [[4u32, 8, 40], LARGE] {
        f.describe_own(0x1007, PLACE);
        f.guest.put(HEIGHT, [height, width, pitch]);
        f.guest.put(CAPS, 0x840u32);
        assert_eq!(f.device("CreateSurface", args![DESC, OUT, 0u64]), 0);
        let surface = f.guest.get::<u64>(OUT);
        let others = PLACE + 64;
        let end = others + u64::from(height * pitch);
        // What the flags leave out holds whatever was there before.
        for left in [0u32, 1, 0xffff_ffff] {
            f.describe_own(0, others);
            f.guest.put(DESC + 4, [PIXELS_ONLY, left, left, left]);
            let set = args![DESC, 0u32];
            assert_eq!(f.surface(surface, "SetSurfaceDesc", set), 0, "{left:#x}");
            assert_eq!(f.lock(surface), (others, pitch));
            assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);
            f.guest.put(RECTS, [0, height as i32 - 1, 1, height as i32]);
            f.guest.put(FX, [0u8; 128]);
            f.guest.put(FX, 128u32);
            f.guest.put(FX + 104, left ^ 0x12_3456);
            let fill = args![RECTS, 0u64, 0u64, 0x0100_0400u32, FX];
            assert_eq!(f.surface(surface, "Blt", fill), 0, "{left:#x}");
            let last = f.guest.get::<u32>(end - u64::from(pitch));
            assert_eq!(last & 0xff_ffff, (left ^ 0x12_3456) & 0xff_ffff);
        }
        // And what they name is the description's.
        f.describe_own(0, PLACE);
        f.guest.put(DESC + 4, [PIXELS_ONLY | SIZE, 2, 8, 32]);
        assert_eq!(f.surface(surface, "SetSurfaceDesc", args![DESC, 0u32]), 0);
        assert_eq!(f.lock(surface), (PLACE, 32));
        assert_eq!(f.surface(surface, "Unlock", args![0u64]), 0);
        assert_eq!(f.surface(surface, "Release", args![]), 0);
    }
}

#[test]
fn surfaces_that_share_pixels_are_unlocked_by_them() {
    let mut f = Fixture::new();
    let pixels = DATA + 0x2000;
    let mut own = |[height, width]: [u32; 2], pixels: u64| {
        f.describe_own(0x1007, pixels);
        f.guest.put(HEIGHT, [height, width, 4 * width]);
        f.guest.put(CAPS, 0x840u32);
        assert_eq!(f.device("CreateSurface", args![DESC, OUT, 0u64]), 0);
        f.guest.get::<u64>(OUT)
    };
    let small = own([2, 8], pixels);
    let large = own([8, 8], pixels);
    let inner = own([1, 8], pixels + 32);
    for iid in [IID_SURFACE, IID_SURFACE2, IID_SURFACE3] {
        for (surface, at) in [(large, pixels), (inner, pixels + 32), (small, pixels)] {
            let old = f.query(surface, iid);
            f.guest.put(DESC, 120u32);
            let lock = args![0u64, DESC, 1u32, 0u64];
            assert_eq!(f.surface(old, "Lock", lock), 0);
            assert_eq!(f.guest.get::<u64>(PIXELS), at);
            // Another's pixels are not the ones that are locked.
            let other = pixels + 32 - (at - pixels);
            assert_eq!(f.surface(old, "Unlock", args![other]), INVALID);
            assert_eq!(f.surface(old, "Unlock", args![at]), 0);
        }
    }
}

// spec: GFX-DDRAW-19
#[test]
fn a_clipper_nobody_receives_is_not_counted() {
    let mut f = Fixture::new();
    let surface = f.create();
    assert_eq!(f.device("CreateClipper", args![0u32, OUT, 0u64]), 0);
    let clipper = f.guest.get::<u64>(OUT);
    assert_eq!(f.surface(surface, "SetClipper", args![clipper]), 0);
    let before = f.guest.check_interface(clipper);
    let fixed = f.guest.read_only(JUNK);
    for out in [fixed, UNMAPPED, 0] {
        assert_ne!(f.surface(surface, "GetClipper", args![out]), 0);
        assert_eq!(f.guest.check_interface(clipper), before);
    }
    assert_eq!(f.surface(surface, "GetClipper", args![OUT]), 0);
    assert_eq!(f.guest.get::<u64>(OUT), clipper);
    assert_eq!(f.guest.check_interface(clipper), before + 1);
}

#[test]
fn every_native_method_is_registered() {
    let mut registry = Registry::default();
    crate::ddraw::register(&mut registry);
    #[cfg(feature = "gpu")]
    crate::ddraw::front::palette::register(&mut registry);
    crate::win64::tests::check_registered(&registry, "ddraw.dll", METHODS);
    #[cfg(feature = "gpu")]
    crate::win64::tests::check_registered(&registry, "ddraw.dll", palette_entries::METHODS);
}
