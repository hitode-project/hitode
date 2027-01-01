//! The AMD64 drivers under guest code: a [`Machine64`] calls them through
//! their mapped images and tables, and traps stand in for the win32u.so and
//! user32.dll functions they call.
use super::*;
use adv_abi::dll64::Export64;
use adv_device::AudioControl;
use adv_device::surface::{PresentedFrames, Snapshot, SurfaceStore};
use adv_machine::amd64::{GRANULE, PAGE, Placement, RW, RX, Stack64, Stop64, USER_END};
use adv_machine::{Clock, GuestVm};
use adv_pe::Pe64Image;

use crate::user::{input, surface::FUNCS as SURFACE_FUNCS};

mod desktop;
mod drawing;
mod modules;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod server;

const HIGH: std::ops::Range<u64> = (1 << 32)..USER_END;

fn reserve(vm: &mut Vm64, bytes: u32, range: std::ops::Range<u64>) -> Result<u64, String> {
    let size = u64::from(bytes.max(1));
    let at = vm
        .reserve_in(Placement::ApertureTopDown, size, range, GRANULE)
        .map_err(|e| format!("test memory: {e:?}"))?;
    if let Err(error) = vm.commit(at, size, RW) {
        vm.unmap(at).map_err(|e| format!("{e:?}"))?;
        return Err(format!("test memory: {error:?}"));
    }
    Ok(at.0)
}

const HWND: u64 = 0x1_0020;
const RETURNED: u32 = 1;
const STYLE: u32 = 0x14cf_0000;
/// The stand-ins have identifiers from here on, in the order of [`fakes`].
const FAKE: u32 = 100;
/// Windows modules and the functions the drivers call from them.
const DLLS: [(&str, &[&str]); 4] = [
    (
        "user32.dll",
        &[
            "ClientToScreen",
            "CreateWindowExW",
            "DispatchMessageW",
            "GetActiveWindow",
            "GetAncestor",
            "GetCapture",
            "GetClassNameW",
            "GetClientRect",
            "GetDC",
            "GetFocus",
            "GetForegroundWindow",
            "GetMenuItemCount",
            "GetMenuItemInfoW",
            "GetMessageW",
            "GetWindow",
            "GetWindowLongW",
            "GetWindowRect",
            "InternalGetWindowText",
            "PostMessageW",
            "ReleaseDC",
            "SendMessageW",
            "SetCursorPos",
            "SetWindowPos",
        ],
    ),
    ("gdi32.dll", &["GetDIBits", "GetObjectW"]),
    (
        "ntdll.dll",
        &[
            "NtClose",
            "NtCreateEvent",
            "NtCreateThreadEx",
            "NtSetEvent",
            "NtTerminateThread",
            "NtWaitForMultipleObjects",
            "NtWaitForSingleObject",
            "RtlAllocateHeap",
            "RtlEnterCriticalSection",
            "RtlLeaveCriticalSection",
            "RtlSizeHeap",
        ],
    ),
    ("winmm.dll", &["DriverCallback"]),
];
/// The functions of `struct gdi_device_manager`.
const MANAGER: [&str; 4] = ["add_gpu", "add_source", "add_monitor", "add_modes"];

fn fakes() -> impl Iterator<Item = &'static str> {
    WIN32U
        .into_iter()
        .chain(MANAGER)
        .chain(DLLS.into_iter().flat_map(|(_, names)| names).copied())
}
const USER_DRIVER_FUNCS: u64 = 1208;

/// A window as user32 knows it.
#[derive(Clone, Copy)]
struct Peer {
    hwnd: u64,
    parent: u64,
    class: &'static str,
    style: u32,
    /// The control's identifier, or a top-level window's menu.
    id: u32,
}

struct World {
    guest: Machine64,
    services: Services,
    ext: Ext,
    drivers: Drivers,
    stack: Stack64,
    returned: GuestVa,
    fakes: GuestVa,
    /// Above 4 GiB, for what a caller passes by reference.
    data: u64,
    /// The calls the stand-ins got, and seven arguments of each.
    calls: Vec<(&'static str, [u64; 7])>,
    windows: Vec<Peer>,
    /// The memory the last bitmap was made over.
    pixels: u64,
    /// The thread that runs.
    context: CtxId,
    /// The stand-ins of [`desktop`]'s functions, and what they know.
    desktop: desktop::Desktop,
}

impl World {
    /// A process whose first thread has a queue the drivers know.
    fn new() -> Self {
        let mut world = Self::without_queue();
        input::open_queue(&mut world.ext, 0);
        world
    }

    fn without_queue() -> Self {
        let mut services = Services::new(Clock::virtual_time());
        let mut ext = Ext::default();
        let mut guest = Machine64::new(0x1000);
        let arena = guest.vm.alloc_storage(0x1_0000, PAGE as u32).unwrap();
        let store = SurfaceStore::new_wide(4, 2, arena, 0x1_0000, Snapshot::default()).unwrap();
        ext.insert(store);
        ext.insert(AudioControl::new(false));
        let provider = Provider {
            completed: |_, _| None,
        };
        let drivers = install(&mut guest, &mut services, &mut ext, provider).unwrap();
        let returned = guest.vm.install_thunks(&[RETURNED]).unwrap();
        let ids: Vec<_> = (FAKE..).zip(fakes()).map(|(id, _)| id).collect();
        let fakes_at = guest.vm.install_thunks(&ids).unwrap();
        let stack = Stack64::new(&mut guest.vm, 0x2_0000, 0x1_0000).unwrap();
        let data = reserve(&mut guest.vm, 0x1_0000, HIGH).unwrap();
        let mut world = Self {
            guest,
            services,
            ext,
            drivers,
            stack,
            returned,
            fakes: fakes_at,
            data,
            calls: Vec::new(),
            windows: vec![Peer {
                hwnd: HWND,
                parent: 0,
                class: "Game",
                style: STYLE,
                id: 0,
            }],
            pixels: 0,
            context: 0,
            desktop: desktop::Desktop::default(),
        };
        let win32u = |name: &[u8]| {
            let index = fakes().position(|fake| fake.as_bytes() == name)?;
            Some(GuestVa(fakes_at.0 + 2 * index as u64))
        };
        bind_win32u(&mut world.ext, win32u).unwrap();
        world.load_windows_modules();
        world
    }

    fn fake(&self, name: &str) -> GuestVa {
        let index = fakes().position(|fake| fake == name).unwrap();
        GuestVa(self.fakes.0 + 2 * index as u64)
    }

    fn write(&mut self, at: u64, bytes: &[u8]) {
        self.guest.vm.memory.write(at, bytes).unwrap();
    }
    fn write_words(&mut self, at: u64, words: &[u32]) {
        for (index, word) in words.iter().enumerate() {
            self.write(at + 4 * index as u64, &word.to_le_bytes());
        }
    }
    fn write_u64(&mut self, at: u64, value: u64) {
        self.write(at, &value.to_le_bytes());
    }
    fn u64(&self, at: u64) -> u64 {
        pointer(&self.guest.vm.memory, at).unwrap()
    }
    fn u32(&self, at: u64) -> u32 {
        word_mem(&self.guest.vm.memory, at)
            .map(u32::from_le_bytes)
            .unwrap()
    }

    /// Map `image` as a loader does, and give its base.
    fn map(&mut self, image: &[u8]) -> u64 {
        let pe = Pe64Image::parse(image).unwrap();
        let vm = &mut self.guest.vm;
        let base = reserve(vm, pe.mapped_size(), HIGH).unwrap();
        for region in pe.regions() {
            let at = base + u64::from(region.rva);
            vm.memory.write(at, region.data).unwrap();
        }
        for fixup in pe.relocations_for(base).unwrap() {
            let at = base + u64::from(fixup.rva);
            vm.memory.write(at, &fixup.value.to_le_bytes()).unwrap();
        }
        for region in pe.regions() {
            if region.characteristics & adv_pe::scn::MEM_EXECUTE != 0 {
                let at = GuestVa(base + u64::from(region.rva));
                let size = u64::from(region.virtual_size).next_multiple_of(PAGE);
                vm.protect(at, size, RX).unwrap();
            }
        }
        base
    }

    /// The Windows modules in the module list of the thread's PEB, after a
    /// namesake beside the program.
    fn load_windows_modules(&mut self) {
        let mut modules = vec![(0xdead_0000, "C:\\game\\user32.dll".to_string())];
        for (dll, names) in DLLS {
            let exports: Vec<_> = (1..)
                .zip(names)
                .map(|(ordinal, name)| Export64 {
                    name,
                    ordinal,
                    thunk: self.fake(name),
                })
                .collect();
            let image = ModuleImage64::build(dll, None, &exports, &[], &[]).unwrap();
            let base = self.map(image.bytes());
            modules.push((base, format!("C:\\windows\\system32\\{dll}")));
        }
        let at = reserve(&mut self.guest.vm, 0x1_0000, HIGH).unwrap();
        let (teb, peb, ldr) = (at, at + 0x1000, at + 0x2000);
        self.write_u64(teb + 0x60, peb);
        self.write_u64(peb + 0x18, ldr);
        let mut last = ldr + 0x10;
        for (index, (base, path)) in modules.into_iter().enumerate() {
            let entry = at + 0x3000 + 0x400 * index as u64;
            let text = entry + 0x100;
            let units: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
            self.write(text, &units);
            let name = 2 * (path.rfind('\\').unwrap() + 1);
            self.write_u64(entry + 0x30, base);
            for (field, from) in [(0x48, 0), (0x58, name)] {
                let len = (units.len() - from) as u16;
                self.write(entry + field, &len.to_le_bytes());
                self.write_u64(entry + field + 8, text + from as u64);
            }
            self.write_u64(last, entry);
            last = entry;
        }
        self.write_u64(last, ldr + 0x10);
        self.guest.state.gs_base = teb;
    }

    /// Call the guest function at `target`, as a caller whose own registers
    /// must survive.
    fn call(&mut self, abi: Abi, target: u64, args: &[u64]) -> u64 {
        let (registers, first) = abi_places(abi);
        let state = &mut self.guest.state;
        for (index, register) in state.regs.iter_mut().enumerate() {
            *register = 0x5555_0000_0000 + index as u64;
        }
        for (index, register) in state.xmm.iter_mut().enumerate() {
            *register = [index as u8 + 1; 16];
        }
        let rsp = self.stack.top.0 - 0x208;
        state.regs[RSP] = rsp;
        for (&register, &arg) in registers.iter().zip(args) {
            state.regs[register] = arg;
        }
        state.rip = target;
        state.abi = abi_mode(abi);
        let before = state.clone();
        self.write_u64(rsp, self.returned.0);
        for (index, &arg) in args.iter().skip(registers.len()).enumerate() {
            self.write_u64(rsp + 8 + first + 8 * index as u64, arg);
        }
        self.finish();
        let state = &self.guest.state;
        assert_eq!(state.regs[RSP], rsp + 8);
        assert_eq!(state.abi, before.abi);
        let kept: &[usize] = match abi {
            Abi::Unix => &[3, 5, 12, 13, 14, 15],
            Abi::Windows => &PRESERVED,
        };
        for &register in kept {
            assert_eq!(state.regs[register], before.regs[register], "{register}");
        }
        if abi == Abi::Windows {
            assert_eq!(state.xmm[6..], before.xmm[6..]);
        }
        state.regs[0]
    }

    /// Run the guest until the call under way returns, or its thread ends.
    fn finish(&mut self) {
        loop {
            match self.guest.run(1000) {
                Stop64::HostCall(RETURNED) => return,
                Stop64::HostCall(TRAP) => {
                    let flow = handle(
                        &mut self.guest,
                        &mut self.services,
                        &mut self.ext,
                        self.context,
                    )
                    .unwrap();
                    assert_eq!(flow, Some(Flow::Run));
                }
                Stop64::HostCall(id) => {
                    let other =
                        handle(&mut self.guest, &mut self.services, &mut self.ext, 0).unwrap();
                    assert_eq!(other, None);
                    let name = fakes().nth((id - FAKE) as usize).unwrap();
                    self.stand_in(name);
                    if name == "NtTerminateThread" {
                        return;
                    }
                }
                stop => panic!("{stop:?} at {:#x}", self.guest.state.rip),
            }
        }
    }

    /// Answer the call to `name`, and use every register it may.
    fn stand_in(&mut self, name: &'static str) {
        let abi = if DLLS.iter().any(|(_, names)| names.contains(&name)) {
            Abi::Windows
        } else {
            Abi::Unix
        };
        let (registers, first) = abi_places(abi);
        let state = &self.guest.state;
        let rsp = state.regs[RSP];
        assert_eq!(rsp % 16, 8, "{name}: misaligned stack");
        assert_eq!(state.abi, abi_mode(abi), "{name}");
        let args: [u64; 7] = std::array::from_fn(|index| match registers.get(index) {
            Some(&register) => state.regs[register],
            None => self.u64(rsp + 8 + first + 8 * (index - registers.len()) as u64),
        });
        self.calls.push((name, args));
        let result = match name {
            "NtGdiCreateCompatibleDC" => 0x21,
            "NtGdiDdDDICreateDCFromMemory" => {
                self.pixels = self.u64(args[0]);
                let words: Vec<_> = (2..6).map(|i| self.u32(args[0] + 4 * i)).collect();
                // D3DDDIFMT_A8R8G8B8, Width, Height and Pitch.
                assert_eq!(words, [21, 4, 2, 16]);
                assert_eq!(self.u64(args[0] + 24), 0x21);
                // hDc and hBitmap.
                self.write_words(args[0] + 40, &[0x31]);
                self.write_words(args[0] + 48, &[0x41]);
                0
            }
            "window_surface_create" => {
                let surface = reserve(&mut self.guest.vm, args[0] as u32, HIGH).unwrap();
                let mut rect = [0; 16];
                self.guest.vm.memory.read(args[3], &mut rect).unwrap();
                self.write_u64(surface, args[1]);
                self.write(surface + 40, &rect);
                self.write_words(surface + 96, &EMPTY);
                self.write_words(surface + 124, &[u32::MAX]);
                surface
            }
            "ClientToScreen" => {
                self.write_words(args[1], &[100, 50]);
                1
            }
            _ if desktop::NAMES.contains(&name) => self.desktop(name, args),
            _ if name.starts_with("Get") || name.starts_with("Send") => self.window(name, args),
            "InternalGetWindowText" | "NtWaitForSingleObject" => 0,
            _ => 1,
        };
        let state = &mut self.guest.state;
        let volatile: &[usize] = match abi {
            Abi::Unix => &[1, 2, 6, 7, 8, 9, 10, 11],
            Abi::Windows => &[1, 2, 8, 9, 10, 11],
        };
        for &register in volatile {
            state.regs[register] = 0xbad0_bad0_bad0_bad0;
        }
        if abi == Abi::Unix {
            state.xmm.fill([0xba; 16]);
        }
        state.regs[0] = result;
        // The trap's own RET follows.
    }

    /// Answer a query about [`Self::windows`].
    fn window(&mut self, name: &str, args: [u64; 7]) -> u64 {
        const LVM_GETITEMCOUNT: u64 = 0x1004;
        const LVM_GETITEMTEXTW: u64 = 0x1073;
        const STM_GETIMAGE: u64 = 0x173;
        let peer = self.windows.iter().find(|peer| peer.hwnd == args[0]);
        let peer = peer.copied();
        let text = |world: &mut Self, at: u64, text: &str| {
            let units = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes);
            world.write(at, &units.collect::<Vec<_>>());
        };
        match (name, args[1]) {
            ("GetAncestor", _) => peer.unwrap().parent,
            ("GetWindowLongW", index) => match index as i32 {
                -16 => peer.unwrap().style.into(),
                -12 => peer.unwrap().id.into(),
                _ => 0,
            },
            ("GetClassNameW", at) => {
                text(self, at, peer.unwrap().class);
                1
            }
            // A bar of one item, with a submenu of one item.
            ("GetMenuItemCount", _) => u64::from(matches!(args[0], 0x77 | 0x78)),
            ("GetMenuItemInfoW", 0) => {
                let info = args[3];
                assert_eq!((self.u32(info), self.u32(info + 4)), (80, 0x1c7));
                assert_eq!(self.u32(info + 64), 255);
                let submenu = if args[0] == 0x77 { 0x78 } else { 0 };
                // fState, wID, hSubMenu and hbmpItem.
                self.write_words(info + 12, &[8, 0x99]);
                self.write_u64(info + 24, submenu);
                self.write_u64(info + 72, 0);
                let at = self.u64(info + 56);
                text(self, at, if submenu != 0 { "File" } else { "Open" });
                1
            }
            ("SendMessageW", LVM_GETITEMCOUNT) => 1,
            ("SendMessageW", LVM_GETITEMTEXTW) => {
                let item = args[3];
                assert_eq!((self.u32(item), self.u32(item + 4)), (1, 0));
                assert_eq!(self.u32(item + 32), 256);
                let at = self.u64(item + 24);
                text(self, at, "First");
                5
            }
            ("SendMessageW", STM_GETIMAGE) => 0x55,
            ("GetObjectW", size) => {
                assert_eq!((args[0], size), (0x55, 32));
                // bmType, bmWidth and bmHeight.
                self.write_words(args[2], &[0, 1, 2]);
                32
            }
            ("GetDC", _) => 0x66,
            ("GetDIBits", _) => {
                assert_eq!((args[0], args[1], args[3]), (0x66, 0x55, 2));
                self.write(args[4], &[1, 2, 3, 0, 4, 5, 6, 0]);
                2
            }
            _ => 0,
        }
    }

    /// The calls since the last look.
    fn calls(&mut self) -> Vec<(&'static str, [u64; 7])> {
        std::mem::take(&mut self.calls)
    }

    fn frame(&mut self, frames: &mut PresentedFrames) -> ((u32, u32), Vec<u8>) {
        let store = self.ext.get_mut::<SurfaceStore>();
        frames.update(store);
        let frame = &store.presenter;
        ((frame.width, frame.height), frame.bgra.clone())
    }
}

const EMPTY: [u32; 4] = [0x7fff_ffff, 0x7fff_ffff, 0x8000_0000, 0x8000_0000];

/// `struct user_driver_funcs` as Wine 11 lays it out for AMD64, and
/// `struct window_surface_funcs` behind it.
const TABLE: [(&str, u64); 11] = [
    ("UpdateDisplayDevices", 0x3a8),
    ("CreateWindow", 0x3b8),
    ("DestroyWindow", 0x3c8),
    ("ProcessEvents", 0x3e0),
    ("SetDesktopWindow", 0x400),
    ("SetWindowStyle", 0x430),
    ("CreateWindowSurface", 0x478),
    ("WindowPosChanged", 0x488),
    ("SurfaceSetClip", 0x4c0),
    ("SurfaceFlush", 0x4c8),
    ("SurfaceDestroy", 0x4d0),
];

impl World {
    /// Attach the user driver through its image, and give win32u's table.
    fn attach(&mut self) -> u64 {
        let image = self.drivers.user.bytes().to_vec();
        let base = self.map(&image);
        let entry = Pe64Image::parse(&image).unwrap().headers().entry_rva;
        assert_ne!(entry, 0);
        let main = base + u64::from(entry);
        // DLL_THREAD_ATTACH does nothing.
        assert_eq!(self.call(Abi::Windows, main, &[base, 2, 0]), 1);
        assert_eq!(self.calls(), []);
        assert_eq!(self.call(Abi::Windows, main, &[base, 1, 0]), 1);
        let calls = self.calls();
        let [(name, [table, version, ..])] = calls[..] else {
            panic!("{calls:?}");
        };
        assert_eq!((name, version), ("__wine_set_user_driver", 108));
        assert!(table >> 32 != 0);
        table
    }

    fn driver(&mut self, table: u64, name: &str, args: &[u64]) -> u64 {
        let (_, offset) = TABLE.into_iter().find(|entry| entry.0 == name).unwrap();
        let target = self.u64(table + offset);
        self.call(Abi::Unix, target, args)
    }
}

// spec: WINE-DLL-1 WINE-GFX-3
#[test]
fn the_user_driver_attaches_with_wines_amd64_table() {
    let mut world = World::new();
    let image = Pe64Image::parse(world.drivers.user.bytes()).unwrap();
    assert_eq!(world.drivers.user.name(), "wineadv.drv");
    assert!(image.exports().unwrap().is_empty());
    let table = world.attach();
    let names: Vec<_> = crate::user::FUNCS
        .iter()
        .map(|func| func.name)
        .chain(SURFACE_FUNCS.map(|(name, _)| name))
        .collect();
    assert_eq!(names, TABLE.map(|(name, _)| name));
    // Unset functions are null, and set ones are distinct traps.
    let mut set = Vec::new();
    for offset in (0..USER_DRIVER_FUNCS + 32).step_by(8) {
        let entry = world.u64(table + offset);
        let named = TABLE.iter().any(|&(_, at)| at == offset);
        assert_eq!(entry != 0, named, "{offset:#x}");
        if named {
            let mut trap = [0; 2];
            world.guest.vm.memory.read(entry, &mut trap).unwrap();
            assert_eq!(trap, [0xcc, 0xc3]);
            set.push(entry);
        }
    }
    set.sort_unstable();
    set.dedup();
    assert_eq!(set.len(), TABLE.len());
}

// spec: WINE-GFX-9
#[test]
fn an_amd64_display_goes_through_the_device_manager() {
    let mut world = World::new();
    let table = world.attach();
    let manager = world.data;
    for (index, name) in MANAGER.into_iter().enumerate() {
        let entry = world.fake(name);
        world.write_u64(manager + 8 * index as u64, entry.0);
    }
    let param = 0x7000_0000_1234;
    assert_eq!(
        world.driver(table, "UpdateDisplayDevices", &[manager, param]),
        0
    );
    let calls = world.calls();
    assert_eq!(calls.iter().map(|call| call.0).collect::<Vec<_>>(), MANAGER);
    // add_gpu(name, pci_id, vulkan_uuid, param), add_source(name, flags, dpi,
    // param), add_monitor(monitor, param), add_modes(current, count, modes, param).
    assert_eq!(calls[0].1[3], param);
    let [name, flags, dpi, last, ..] = calls[1].1;
    assert_eq!((flags, dpi, last), (0x15, 96, param));
    assert_eq!(world.u64(name), u64::from_le_bytes(*b"Default\0"));
    let [monitor, last, ..] = calls[2].1;
    assert!(monitor >> 32 != 0);
    assert_eq!(last, param);
    let words: Vec<_> = (0..12).map(|i| world.u32(monitor + 4 * i)).collect();
    // rc_monitor, rc_work, then no EDID.
    let expected = [0, 0, 2560, 1440, 0, 0, 2560, 1400, 0, 0, 0, 0];
    assert_eq!(words, expected);
    let [current, count, modes, last, ..] = calls[3].1;
    assert_eq!((count, last), (14, param));
    // DEVMODEW's dmPelsWidth and dmPelsHeight.
    let size = |world: &World, mode: u64| (world.u32(mode + 172), world.u32(mode + 176));
    assert_eq!(size(&world, current), (2560, 1440));
    assert_eq!(size(&world, modes), (640, 480));
    assert_eq!(size(&world, modes + 220), (800, 600));
}

// spec: WINE-GFX-3 WINE-GFX-4 WINE-GFX-7 WINE-IN-1
#[test]
fn an_amd64_window_lives_from_creation_to_destruction() {
    let mut frames = PresentedFrames::new();
    let mut world = World::new();
    let table = world.attach();
    assert_eq!(world.driver(table, "SetDesktopWindow", &[0x1_0010]), 0);
    assert_eq!(world.driver(table, "CreateWindow", &[HWND]), 1);

    // CreateWindowSurface(hwnd, layered, rect, surface **).
    let (rects, output) = (world.data, world.data + 0x100);
    let screen = [100, 50, 104, 52];
    world.write_words(rects, &screen.repeat(3));
    world.write_words(rects + 0x40, &[0, 0, 4, 2]);
    let made = world.driver(
        table,
        "CreateWindowSurface",
        &[HWND, 0, rects + 0x40, output],
    );
    assert_eq!(made, 1);
    let calls = world.calls();
    let create = calls.last().unwrap();
    let names: Vec<_> = calls.iter().map(|call| call.0).collect();
    assert_eq!(
        names,
        [
            "NtGdiCreateCompatibleDC",
            "NtGdiDdDDICreateDCFromMemory",
            "NtGdiDeleteObjectApp",
            "NtGdiDeleteObjectApp",
            "window_surface_create"
        ]
    );
    assert_eq!((calls[2].1[0], calls[3].1[0]), (0x31, 0x21));
    let [size, funcs, hwnd, _, info, bitmap, _] = create.1;
    assert_eq!((size, hwnd, bitmap), (160, HWND, 0x41));
    assert_eq!(funcs, table + 0x4c0);
    assert!(info >> 32 == 0);
    let surface = world.u64(output);
    assert!(surface >> 32 != 0);
    let pixels = world.pixels;
    assert!(pixels >> 32 != 0);

    // WindowPosChanged(hwnd, after, owner, flags, rects, surface).
    let shown = [HWND, 0, 0, 0x40, rects, surface];
    assert_eq!(world.driver(table, "WindowPosChanged", &shown), 0);
    let calls = world.calls();
    assert_eq!(calls[0].0, "ClientToScreen");
    let window = crate::user::window(&world.ext, HWND as u32).unwrap();
    assert!(window.visible);
    assert_eq!(
        (window.client, window.origin),
        ([100, 50, 104, 52], (100, 50))
    );

    // flush(surface, rect, dirty, color_info, color_bits, shape_changed,
    // shape_info, shape_bits): the last two arguments are on the stack.
    let red = [0, 0, 255, 255].repeat(8);
    world.write(pixels, &red);
    let whole = rects + 0x40;
    let flush = [surface, whole, whole, 0, pixels, 0, 0, 0];
    assert_eq!(world.driver(table, "SurfaceFlush", &flush), 1);
    assert_eq!(world.frame(&mut frames), ((4, 2), red));

    // A thread that waits publishes what it drew, unless the surface is locked.
    let green = [0, 255, 0, 255].repeat(8);
    world.write(pixels, &green);
    world.write_words(surface + 96, &[0, 0, 4, 2]);
    for (locked, bounds) in [(1, [0, 0, 4, 2]), (0, EMPTY)] {
        world.write_words(surface + 56, &[locked]);
        let outcome = flush_on_wait(&mut world.guest.vm, &mut world.services, &mut world.ext, 0);
        assert!(outcome.is_none());
        let left: Vec<_> = (0..4).map(|i| world.u32(surface + 96 + 4 * i)).collect();
        assert_eq!(left, bounds);
    }
    assert_eq!(world.frame(&mut frames), ((4, 2), green));

    // Another thread's wait publishes only dirt nobody has for a while.
    let blue = [255, 0, 0, 255].repeat(8);
    world.write(pixels, &blue);
    world.write_words(surface + 96, &[0, 0, 4, 2]);
    for (pause, bounds) in [(0, [0, 0, 4, 2]), (60, EMPTY)] {
        std::thread::sleep(std::time::Duration::from_millis(pause));
        let outcome = flush_on_wait(&mut world.guest.vm, &mut world.services, &mut world.ext, 1);
        assert!(outcome.is_none());
        let left: Vec<_> = (0..4).map(|i| world.u32(surface + 96 + 4 * i)).collect();
        assert_eq!(left, bounds);
    }
    assert_eq!(world.frame(&mut frames), ((4, 2), blue));

    // SetWindowStyle(hwnd, GWL_STYLE, STYLESTRUCT *).
    world.write_words(world.data + 0x200, &[STYLE, STYLE | 0x0800_0000]);
    let styled = [HWND, -16i32 as u32 as u64, world.data + 0x200];
    assert_eq!(world.driver(table, "SetWindowStyle", &styled), 0);

    // ProcessEvents(mask) hands host input to NtUserSendHardwareInput.
    let ext = &mut world.ext;
    input::presented(ext);
    input::post(ext, input::Pointer::Frame, 0x200, 0, 1 << 16 | 2).unwrap();
    world.calls();
    assert_eq!(world.driver(table, "ProcessEvents", &[0x1cff]), 1);
    let calls = world.calls();
    let [(name, [hwnd, params, code, ..])] = calls[..] else {
        panic!("{calls:?}");
    };
    assert_eq!((name, hwnd, code), ("NtUserCallHwndParam", HWND, 26));
    // { flags, input, lparam }, then INPUT { type, { dx, dy, data, flags } }.
    let input = world.u64(params + 8);
    assert_eq!((world.u32(params), world.u64(params + 16)), (0, 0));
    assert_eq!(world.u32(input), 0);
    let mouse: Vec<_> = (2..6).map(|i| world.u32(input + 4 * i)).collect();
    assert_eq!(mouse, [102, 51, 0, 0x8001]);

    // With Mouse-in-Pointer enabled, ProcessEvents also posts WM_POINTER*.
    assert!(input::enable_mouse_in_pointer(&mut world.ext, true));
    input::post(&mut world.ext, input::Pointer::Frame, 0x201, 1, 1 << 16 | 2).unwrap();
    world.calls();
    assert_eq!(world.driver(table, "ProcessEvents", &[0x1cff]), 1);
    let calls = world.calls();
    let [
        (send_name, [send_hwnd, _, send_code, ..]),
        (post_name, [post_hwnd, msg, wp, lp, ..]),
    ] = calls[..]
    else {
        panic!("{calls:?}");
    };
    assert_eq!(
        (send_name, send_hwnd, send_code),
        ("NtUserCallHwndParam", HWND, 26)
    );
    assert_eq!(
        (post_name, post_hwnd, msg, wp, lp),
        ("PostMessageW", HWND, 0x0246, 0x6016_0001, (51 << 16) | 102)
    );

    // A window win32u drops gives its pixels back.
    assert_eq!(world.driver(table, "SurfaceDestroy", &[surface]), 0);
    assert!(world.guest.vm.memory.read(pixels, &mut [0]).is_err());
    assert_eq!(world.driver(table, "DestroyWindow", &[HWND]), 0);
    assert!(crate::user::window(&world.ext, HWND as u32).is_none());
}

// spec: WINE-GFX-10
#[test]
fn a_call_from_the_host_reaches_the_guests_user32() {
    let mut world = World::new();
    world.attach();
    let target = world.fake("SetWindowPos");
    let peb = world.u64(world.guest.state.gs_base + 0x60);
    world.ext.insert(CallFrame {
        peb,
        teb: world.guest.state.gs_base,
        ..Default::default()
    });
    let mut env = ServiceEnv {
        context: 0,
        vm: &mut world.guest.vm,
        services: &mut world.services,
        ext: &mut world.ext,
        thunk: 0,
    };
    let then: ServiceContinuation = Box::new(|_, resume| ServiceOutcome::Return(resume.value()));
    let outcome =
        crate::user::set_window_rect_service(&mut env, HWND as u32, [-10, 5, 30, 25], then);
    let ServiceOutcome::Call {
        target: call_target,
        abi,
        args,
        then,
    } = outcome
    else {
        panic!("no guest call");
    };
    // The jump to the trap lies in the mapped user32.dll.
    assert_ne!(GuestVa(call_target), target);
    assert_eq!(abi, Abi::Windows);
    let x = u64::from(-10i32 as u32);
    assert_eq!(args, [HWND, 0, x, 5, 40, 20, 0x4014]);
    let returned = match then(&mut env, Resume::Returned(7)) {
        ServiceOutcome::Return(value) => Some(value),
        _ => None,
    };
    assert_eq!(returned, Some(7));
}

// spec: WINE-GFX-10
#[test]
fn window_pixels_are_in_reach_directly_on_vm64() {
    let mut world = World::new();
    let at = world.data;
    let dst = world.data + 0x100;
    let bytes = with_pixels(&mut world.guest.vm, &mut world.ext, 0, |_, _, memory| {
        memory.writable_wide(at, 6)?;
        memory.write_wide(at, b"pixels")?;
        memory.copy_wide(at, dst, 6)?;
        Ok(memory.read_wide(dst, 6)?.into_owned())
    })
    .unwrap();
    assert_eq!(bytes, b"pixels");
    let mut check = [0; 6];
    world.guest.vm.memory.read(at, &mut check).unwrap();
    assert_eq!(&check, b"pixels");
}

// spec: WINE-UI-7 WINE-UI-9 WINE-UI-10
#[test]
fn an_amd64_dialog_and_menu_reach_the_host() {
    use crate::user::project;

    let mut world = World::new();
    let table = world.attach();
    let (dialog, list, picture) = (0x1_0030, 0x1_0032, 0x1_0034);
    world.windows[0].id = 0x77;
    for (hwnd, parent, class, style) in [
        (dialog, 0, "#32770", 0x90c8_0000),
        (list, dialog, "SysListView32", 0x5000_0001),
        (picture, dialog, "Static", 0x5000_000e),
    ] {
        world.windows.push(Peer {
            hwnd,
            parent,
            class,
            style,
            id: 0,
        });
    }
    let rects = world.data;
    world.write_words(rects, &[0, 0, 40, 20].repeat(3));
    for hwnd in [HWND, list, picture, dialog] {
        assert_eq!(world.driver(table, "CreateWindow", &[hwnd]), 1);
        let place = [hwnd, 0, 0, 0x40, rects, 0];
        assert_eq!(world.driver(table, "WindowPosChanged", &place), 0);
    }
    let ext = &mut world.ext;
    let set = project::dialogs(ext);
    let [shown] = &set.dialogs[..] else {
        panic!("{set:?}");
    };
    assert_eq!(u64::from(shown.target.hwnd), dialog);
    let [items, image] = &shown.controls[..] else {
        panic!("{shown:?}");
    };
    assert_eq!(items.items, ["First"]);
    let image = image.image.as_ref().unwrap();
    assert_eq!((image.width, image.height), (1, 2));
    assert_eq!(image.bgra, [1, 2, 3, 255, 4, 5, 6, 255]);

    input::prepare(ext, HWND as u32, (0, 0));
    input::presented(ext);
    let bar = project::menu_bar(ext);
    let [file] = &bar.items[..] else {
        panic!("{bar:?}");
    };
    assert_eq!(String::from_utf16_lossy(&file.text), "File");
    assert_eq!((file.submenu, file.command.id), (0x78, 0x99));
    assert_eq!(String::from_utf16_lossy(&file.children[0].text), "Open");
}

// spec: WINE-MEDIA-1
#[test]
fn amd64_media_tables_accept_parameters_above_four_gib() {
    let mut world = World::new();
    let args = world.data;
    let [(wg, parser), (dmo, demuxer)] = world.drivers.media_tables;
    assert_eq!((wg, dmo), ("winegstreamer.dll", "winedmo.dll"));
    let init = world.u64(parser.0);
    assert_eq!(world.call(Abi::Unix, init, &[args]), 0);
    let create = world.u64(parser.0 + 8);
    assert_eq!(world.call(Abi::Unix, create, &[args]), 0);
    assert_ne!(world.u64(args), 0);
    let destroy = world.u64(parser.0 + 16);
    assert_eq!(world.call(Abi::Unix, destroy, &[args]), 0);

    world.write(args, b"video/mp4\0");
    let check = world.u64(demuxer.0 + 8);
    assert_eq!(world.call(Abi::Unix, check, &[args]), 0);
}

impl World {
    /// Call entry `code` of the audio driver's Unix table with `args`.
    fn audio(&mut self, code: u64, args: u64) {
        let entry = self.u64(self.drivers.audio_table.0 + 8 * code);
        assert_eq!(self.call(Abi::Unix, entry, &[args]), 0, "entry {code}");
    }

    /// Write 64-bit fields at `args`, after clearing the structure.
    fn write_fields(&mut self, args: u64, fields: &[(u64, u64)]) {
        self.write(args, &[0; 128]);
        for &(offset, value) in fields {
            self.write_u64(args + offset, value);
        }
    }
}

// spec: WINE-AUD-1 WINE-AUD-2 WINE-AUD-3
#[test]
fn an_amd64_stream_plays_from_buffers_above_four_gib() {
    let mut world = World::new();
    let mixer = world.ext.get::<AudioControl>().clone();
    let mut reader = mixer.stream().device_reader(44100, 2).unwrap();
    let (args, out) = (world.data, world.data + 0x200);

    // get_endpoint_ids { flow, endpoints, size, result, num, default_idx }.
    world.write_fields(args, &[(8, out), (16, 4)]);
    world.audio(3, args);
    assert_eq!(world.u32(args + 20), 0x8007_007a);
    let needed = world.u32(args + 16);
    world.audio(3, args);
    let answer: Vec<_> = (5..8).map(|i| world.u32(args + 4 * i)).collect();
    assert_eq!((needed, answer), (43, vec![0, 1, 0]));
    // struct endpoint { name, device }, offsets of a string of each.
    let (name, device) = (world.u32(out), world.u32(out + 4));
    let mut text = [0; 9];
    let memory = &world.guest.vm.memory;
    memory.read(out + u64::from(device), &mut text).unwrap();
    assert_eq!(&text, b"advaudio\0");
    memory.read(out + u64::from(name), &mut text).unwrap();
    assert_eq!(&text, b"H\0i\0t\0o\0d");

    // A buffer of that size takes the answer, although nothing follows it.
    let page = reserve(&mut world.guest.vm, PAGE as u32, HIGH).unwrap();
    let exact = page + PAGE - u64::from(needed);
    assert!(world.guest.vm.memory.read(page + PAGE, &mut [0]).is_err());
    world.write_fields(args, &[(8, exact), (16, needed.into())]);
    world.audio(3, args);
    assert_eq!(world.u32(args + 20), 0);
    let last = page + PAGE - 9;
    world.guest.vm.memory.read(last, &mut text).unwrap();
    assert_eq!(&text, b"advaudio\0");

    // create_stream of stereo floats and of the mixer's own PCM16.
    for (tag, bits, sample) in [
        (3, 32, 0.25f32.to_le_bytes().to_vec()),
        (1, 16, 8192i16.to_le_bytes().to_vec()),
    ] {
        let align = bits / 4;
        let format = args + 0x100;
        let rates = [44100, 44100 * align, align | bits << 16, 0];
        world.write_words(format, &[tag | 2 << 16]);
        world.write_words(format + 4, &rates);
        world.write_fields(
            args,
            &[
                (32, 300_000),
                (40, 100_000),
                (48, format),
                (64, out),
                (72, out + 8),
            ],
        );
        world.audio(4, args);
        assert_eq!((world.u32(args + 56), world.u32(out)), (0, 2));
        let stream = world.u64(out + 8);

        // get_render_buffer { stream, frames, result, data }.
        world.write_fields(args, &[(0, stream), (8, 882), (16, out + 16)]);
        world.audio(10, args);
        assert_eq!(world.u32(args + 12), 0);
        let data = world.u64(out + 16);
        assert!(data >> 32 != 0);
        world.write(data, &sample.repeat(2 * 882));
        // release_render_buffer { stream, written_frames, flags, result }.
        world.write_fields(args, &[(0, stream), (8, 882)]);
        world.audio(11, args);
        assert_eq!(world.u32(args + 16), 0);

        world.audio(6, args);
        assert_eq!(world.u32(args + 8), 0);
        let mut heard = [0.0; 882];
        reader.read(&mut heard, 0);
        let close = |level: &&f32| (**level - 0.25).abs() < 0.005;
        assert!(heard.iter().filter(close).count() >= 800, "{tag}/{bits}");
        let now = world.services.clock.now_us();
        world.services.clock.advance_to(now + 10_000);
        // get_current_padding { stream, result, padding }.
        world.write_fields(args, &[(0, stream), (16, out + 24)]);
        world.audio(20, args);
        assert_eq!((world.u32(args + 8), world.u32(out + 24)), (0, 441));
        // set_volumes { stream, master, volumes, session_volumes }.
        world.write_words(out + 32, &[1f32.to_bits(); 2]);
        let volumes = [
            (0, stream),
            (8, u64::from(1f32.to_bits())),
            (16, out + 32),
            (24, out + 32),
        ];
        world.write_fields(args, &volumes);
        world.audio(24, args);

        world.write_fields(args, &[(0, stream), (8, 5)]);
        world.audio(7, args);
        assert_eq!(world.u32(args + 8), 0);
        // timer_loop keeps its thread waiting for the next period.
        let entry = world.u64(world.drivers.audio_table.0 + 8 * 9);
        let state = &mut world.guest.state;
        state.regs[7] = args;
        state.regs[RSP] = world.stack.top.0 - 0x208;
        state.rip = entry;
        state.abi = GuestAbi::SysV64;
        world.write_u64(world.stack.top.0 - 0x208, world.returned.0);
        assert_eq!(world.guest.run(10), Stop64::HostCall(TRAP));
        let now = world.services.clock.now_us();
        let flow = handle(&mut world.guest, &mut world.services, &mut world.ext, 0).unwrap();
        let until = |flow: Flow| match flow {
            Flow::Block { wait, .. } => wait,
            flow => panic!("{flow:?}"),
        };
        assert_eq!(until(flow.unwrap()), Wait::Until(now + 10_000));
        world.services.clock.advance_to(now + 10_000);
        let flow = resume(
            &mut world.guest,
            &mut world.services,
            &mut world.ext,
            0,
            WakeReason::Timeout,
        )
        .unwrap();
        assert_eq!(until(flow), Wait::Until(now + 20_000));

        // release_stream { stream, timer_thread, result }. The timer's thread
        // has ended meanwhile.
        abandon(&mut world.ext, 0);
        world.write_fields(args, &[(0, stream), (16, 5)]);
        world.audio(5, args);
        assert_eq!(world.u32(args + 16), 0);
        assert!(world.guest.vm.memory.read(data, &mut [0]).is_err());
    }
}

// spec: WINE-AUD-1 WINE-AUD-5
#[test]
fn amd64_winmm_messages_reach_the_synthesizer() {
    let mut world = World::new();
    let image = world.drivers.audio.bytes().to_vec();
    let base = world.map(&image);
    let exports = Pe64Image::parse(&image).unwrap().exports().unwrap();
    let mut names: Vec<_> = exports
        .iter()
        .map(|export| (export.ordinal, export.name.clone().unwrap()))
        .collect();
    names.sort();
    let expected = ["DriverProc", "auxMessage", "midMessage", "modMessage"];
    let expected: Vec<_> = (1..).zip(expected.map(String::from)).collect();
    assert_eq!(names, expected);
    let export = |name: &str| {
        let memory = &world.guest.vm.memory;
        module_export(memory, base, name).unwrap()
    };
    let [driver, aux, mid, out] =
        ["DriverProc", "auxMessage", "midMessage", "modMessage"].map(export);
    // DRV_LOAD, then the device counts of the classes without devices.
    assert_eq!(world.call(Abi::Windows, driver, &[0, 0, 1, 0, 0]), 1);
    assert_eq!(world.call(Abi::Windows, aux, &[0, 3, 0, 0, 0]), 0);
    assert_eq!(world.call(Abi::Windows, mid, &[0, 53, 0, 0, 0]), 0);
    assert_eq!(world.call(Abi::Windows, mid, &[0, 3, 0, 0, 0]), 8);
    assert_eq!(world.call(Abi::Windows, out, &[0, 1, 0, 0, 0]), 1);

    // MODM_OPEN with MIDIOPENDESC { hMidi, dwCallback, dwInstance }.
    let (args, notify) = (world.data, world.data + 0x100);
    let (desc, header) = (world.data + 0x200, world.data + 0x300);
    let (callback, instance) = (0x7ff6_0000_1234, 0x1_2345_6789);
    // winmm.dll's handles are pointers.
    let midi = 0x7ff5_0000_0024;
    world.write_fields(desc, &[(0, midi), (8, callback), (16, instance)]);
    let flags = 0x3_0000;
    assert_eq!(world.call(Abi::Windows, out, &[0, 3, 0, desc, flags]), 0);
    let calls = world.calls();
    let told = ("DriverCallback", [callback, 3, midi, 0x3c7, instance, 0, 0]);
    assert_eq!(calls, [told]);

    // midi_out_message { dev_id, msg, user, param_1, param_2, err, notify }
    // answers with struct notify_context.
    let sysex = world.data + 0x400;
    world.write(sysex, &[0xf0, 0x7e, 0x7f, 9, 1, 0xf7]);
    world.write_fields(header, &[(0, sysex), (8, 6)]);
    let mut message = |msg: u64, p1: u64, p2: u64| {
        let error = args + 0x80;
        let fields = [
            (0, msg << 32),
            (16, p1),
            (24, p2),
            (32, error),
            (40, notify),
        ];
        world.write_fields(args, &fields);
        world.write(notify, &[0xee; 56]);
        world.audio(33, args);
        let words: Vec<_> = (0..7).map(|i| world.u64(notify + 8 * i)).collect();
        (world.u32(error), words, world.u32(header + 24))
    };
    assert_eq!(message(7, 0x0064_3c90, 0), (0, vec![0; 7], 0));
    // MODM_PREPARE needs MIDIHDR up to dwOffset, and MODM_LONGDATA reports
    // MOM_DONE for the header.
    assert_eq!(message(5, header, 43).0, 11);
    assert_eq!(message(5, header, 112), (0, vec![0; 7], 2));
    let done = vec![1 | 0x3c9_0000 << 32, header, 0, callback, 3, midi, instance];
    assert_eq!(message(8, header, 112), (0, done, 3));
    let closed = vec![1 | 0x3c8_0000 << 32, 0, 0, callback, 3, midi, instance];
    assert_eq!(message(4, 0, 0), (0, closed, 3));
}

// spec: WINE-DLL-2
#[test]
fn a_guest_can_leave_a_drivers_call_without_returning() {
    let mut world = World::new();
    let table = world.attach();
    let manager = world.data;
    for (index, name) in MANAGER.into_iter().enumerate() {
        let entry = world.fake(name);
        world.write_u64(manager + 8 * index as u64, entry.0);
    }
    // An exception takes the thread out of add_gpu, called deeper down.
    let deep = world.stack.top.0 - 0x1008;
    let update = world.u64(table + 0x3a8);
    let state = &mut world.guest.state;
    (state.regs[7], state.regs[RSP], state.rip) = (manager, deep, update);
    state.abi = GuestAbi::SysV64;
    assert_eq!(world.guest.run(10), Stop64::HostCall(TRAP));
    let flow = handle(&mut world.guest, &mut world.services, &mut world.ext, 0);
    assert_eq!(flow, Ok(Some(Flow::Run)));
    let add_gpu = FAKE + WIN32U.len() as u32;
    assert_eq!(world.guest.run(10), Stop64::HostCall(add_gpu));
    // The thread's next driver call is not mistaken for the abandoned one.
    let args = [manager, 0];
    assert_eq!(world.driver(table, "UpdateDisplayDevices", &args), 0);
    assert_eq!(world.calls().len(), MANAGER.len());
    let wide = world.ext.get::<Wide>();
    assert!(wide.frames[&0].is_empty());
}
