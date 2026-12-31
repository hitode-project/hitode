//! Explorer's desktop thread in an AMD64 process, over stand-ins for the
//! ntdll.dll functions that start, wait for and end it.
use super::*;

/// The functions [`World::desktop`] answers.
pub(super) const NAMES: [&str; 14] = [
    "CreateWindowExW",
    "DispatchMessageW",
    "GetMessageW",
    "NtClose",
    "NtCreateEvent",
    "NtCreateThreadEx",
    "NtSetEvent",
    "NtTerminateThread",
    "NtUserCallTwoParam",
    "NtWaitForMultipleObjects",
    "RtlAllocateHeap",
    "RtlEnterCriticalSection",
    "RtlLeaveCriticalSection",
    "RtlSizeHeap",
];

const ASKER: u64 = 0x24;
const THREAD: u64 = 0x28;
const HEAP: u64 = 0x7fff_0010_0000;
const EVENT_HANDLE: u64 = 0x1_0000_0090;
const THREAD_HANDLE: u64 = 0x1_0000_0094;
const DESKTOP_HWND: u64 = 0x1_0010;
const TLS_SLOT: u32 = 40;
const TLS_DATA: [u8; 8] = *b"template";

#[derive(Default)]
pub(super) struct Desktop {
    lock: u64,
    /// The desktop thread's TEB.
    teb: u64,
    /// Whether the thread ends before it has shown the desktop.
    dies: bool,
    /// What RtlSizeHeap answers for the asker's TLS vector.
    vector_size: u64,
    messages: u32,
}

impl World {
    pub(super) fn desktop(&mut self, name: &str, args: [u64; 7]) -> u64 {
        let owner = self.u64(self.desktop.lock + 0x10);
        match name {
            "NtCreateEvent" => {
                self.write_u64(args[0], EVENT_HANDLE);
                0
            }
            "NtCreateThreadEx" => {
                self.write_u64(args[0], THREAD_HANDLE);
                0
            }
            "NtWaitForMultipleObjects" => {
                let handles = [self.u64(args[1]), self.u64(args[1] + 8)];
                assert_eq!(handles, [EVENT_HANDLE, THREAD_HANDLE]);
                // WaitAny, not alertable, without a timeout.
                assert_eq!((args[0], args[2], args[3], args[4]), (2, 1, 0, 0));
                if self.desktop.dies {
                    self.write_u64(self.desktop.lock + 0x10, THREAD);
                    return 1;
                }
                self.run_desktop_thread();
                0
            }
            "NtUserCallTwoParam" => {
                assert_eq!((args[1], args[2]), (0, 8));
                self.write_words(args[0], &[0, 0, 2560, 1440]);
                1
            }
            "CreateWindowExW" => {
                assert_eq!((self.context, owner), (1, THREAD));
                let vector = self.u64(self.desktop.teb + 0x58);
                let block = self.u64(vector + 8 * u64::from(TLS_SLOT));
                assert_eq!(self.u64(block), u64::from_le_bytes(TLS_DATA));
                assert_eq!(self.u64(block + 8), 0);
                if args[1] == 32769 {
                    return DESKTOP_HWND;
                }
                assert_eq!(self.u64(args[1]), u64::from_le_bytes(*b"M\0e\0s\0s\0"));
                DESKTOP_HWND + 2
            }
            "NtSetEvent" => {
                assert_eq!((args[0], owner), (EVENT_HANDLE, ASKER));
                0
            }
            "GetMessageW" => {
                self.desktop.messages += 1;
                u64::from(self.desktop.messages <= 2)
            }
            "RtlAllocateHeap" => {
                assert_eq!((args[0], args[1]), (HEAP, 8));
                reserve(&mut self.guest.vm, args[2] as u32, HIGH).unwrap()
            }
            "RtlSizeHeap" => self.desktop.vector_size,
            "RtlEnterCriticalSection" | "RtlLeaveCriticalSection" => {
                assert_eq!((args[0], owner), (self.desktop.lock, THREAD));
                0
            }
            _ => 0,
        }
    }

    /// Enter the thread NtCreateThreadEx asked for, and run it until it ends.
    fn run_desktop_thread(&mut self) {
        let created = self.calls.iter().find(|call| call.0 == "NtCreateThreadEx");
        let [_, _, _, _, entry, argument, _] = created.unwrap().1;
        let stack = Stack64::new(&mut self.guest.vm, 0x2_0000, 0x1_0000).unwrap();
        let mut state = Amd64State::new(entry);
        state.regs[1] = argument;
        state.regs[RSP] = stack.top.0 - 40;
        state.gs_base = self.desktop.teb;
        let asker = std::mem::replace(&mut self.guest.state, state);
        self.context = 1;
        self.finish();
        abandon(&mut self.ext, 1);
        self.context = 0;
        self.guest.state = asker;
    }

    /// Give the process a heap, a loader lock its first thread holds, and a
    /// module with static TLS.
    fn prepare_desktop(&mut self) {
        let teb = self.guest.state.gs_base;
        let peb = self.u64(teb + 0x60);
        let at = reserve(&mut self.guest.vm, 0x4000, HIGH).unwrap();
        self.desktop.lock = at;
        self.desktop.teb = at + 0x1000;
        self.write_u64(peb + 0x30, HEAP);
        self.write_u64(peb + 0x110, at);
        self.write_u64(at + 0x10, ASKER);
        for (teb, tid, vector) in [(teb, ASKER, at + 0x3000), (self.desktop.teb, THREAD, 0)] {
            self.write_u64(teb + 0x48, tid);
            self.write_u64(teb + 0x58, vector);
            self.write_u64(teb + 0x60, peb);
        }
        // The TLS directory lies in the last page of user32.dll's headers.
        let entry = modules(&self.guest.vm.memory, peb).nth(1).unwrap();
        let base = self.u64(entry + 0x30);
        let nt = base + u64::from(self.u32(base + 0x3c));
        let tls = base + 0x800;
        self.write(entry + 0x6e, &[0xff; 2]);
        self.write_words(entry + 0x40, &[0x1000]);
        self.write_words(nt + 0xd0, &[0x800, 40]);
        self.write_fields(
            tls,
            &[(0, tls + 64), (8, tls + 72), (16, tls + 80), (32, 8)],
        );
        self.write(tls + 64, &TLS_DATA);
        self.write_words(tls + 80, &[TLS_SLOT]);
    }

    /// Ask for the desktop from a system call stub, whose caller gets 77.
    fn ask_for_desktop(&mut self) {
        let rsp = self.stack.top.0 - 0x208;
        self.write_u64(rsp, self.returned.0);
        let state = &mut self.guest.state;
        (state.regs[RSP], state.regs[12]) = (rsp, 0x1212);
        state.abi = GuestAbi::MsX64;
        let then: ServiceDeferred = Box::new(|_| ServiceOutcome::Return(77));
        let flow = start_desktop(&mut self.guest, &mut self.services, &mut self.ext, 0, then);
        assert_eq!(flow, Ok(Flow::Run));
        self.finish();
        let state = &self.guest.state;
        assert_eq!((state.regs[0], state.regs[RSP]), (77, rsp + 8));
        assert_eq!(state.regs[12], 0x1212);
        // The asker holds the loader lock again.
        assert_eq!(self.u64(self.desktop.lock + 0x10), ASKER);
    }
}

fn names(calls: &[(&'static str, [u64; 7])]) -> Vec<&'static str> {
    calls.iter().map(|call| call.0).collect()
}

// spec: WINE-GFX-5
#[test]
fn an_amd64_desktop_runs_on_a_thread_of_its_own() {
    // The asker's TLS vector tells the capacity, unless the heap does not
    // know it.
    for (known, expected) in [(1024, 1024), (u64::MAX, 512)] {
        let mut world = World::new();
        world.prepare_desktop();
        world.desktop.vector_size = known;
        world.ask_for_desktop();
        let calls = world.calls();
        assert_eq!(
            names(&calls),
            [
                "NtCreateEvent",
                "NtCreateThreadEx",
                "NtWaitForMultipleObjects",
                "RtlEnterCriticalSection",
                "RtlSizeHeap",
                "RtlAllocateHeap",
                "RtlAllocateHeap",
                "RtlLeaveCriticalSection",
                "CreateWindowExW",
                "CreateWindowExW",
                "NtUserCallTwoParam",
                "SetWindowPos",
                "SetCursorPos",
                "NtSetEvent",
                "GetMessageW",
                "DispatchMessageW",
                "GetMessageW",
                "DispatchMessageW",
                "GetMessageW",
                "NtTerminateThread",
                "NtClose",
                "NtClose",
            ]
        );
        let args = |index: usize| calls[index].1;
        // NtCreateThreadEx(handle, access, attributes, process, start,
        // parameter, flags): no loader and no attach notifications.
        let [_, access, _, process, start, _, flags] = args(1);
        assert_eq!((access, process, flags), (0x1f_ffff, u64::MAX, 0x22));
        assert_eq!(start, world.drivers.desktop_thread.0);
        assert_eq!((args(5)[2], args(6)[2]), (expected, 16));
        // SetWindowPos(hwnd, after, x, y, width, height, SHOWWINDOW |
        // NOACTIVATE), then the pointer at the desktop's centre.
        assert_eq!(args(11), [DESKTOP_HWND, 0, 0, 0, 2560, 1440, 0x50]);
        assert_eq!(args(12)[..2], [1280, 720]);
        assert_eq!(args(14)[0], args(15)[0]);
        assert_eq!(args(19)[..2], [-2i64 as u64, 0]);
        assert_eq!((args(20)[0], args(21)[0]), (EVENT_HANDLE, THREAD_HANDLE));
    }
}

// spec: WINE-GFX-5
#[test]
fn an_asker_takes_the_loader_lock_back_from_a_dead_desktop_thread() {
    let mut world = World::new();
    world.prepare_desktop();
    world.desktop.dies = true;
    world.ask_for_desktop();
    let expected = [
        "NtCreateEvent",
        "NtCreateThreadEx",
        "NtWaitForMultipleObjects",
        "NtClose",
        "NtClose",
    ];
    assert_eq!(names(&world.calls()), expected);
}
