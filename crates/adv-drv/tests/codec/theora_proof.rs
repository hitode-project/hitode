use super::super::{Mode, mode as codec_mode, theora};
use super::*;
use adv_abi::code_signature::ExecutableRange;
use adv_cpu::{
    JitCpu,
    backend::{Guest, GuestExt, Prot, asm::Asm},
};
use adv_machine::{
    Clock, Conv, Env, HostFn, Machine, Outcome, Resolver, RunResult,
    layout::{PAGE, PARK_ADDR},
};

/// libtheora 1.1.1's decoder, built from the Xiph sources by clang for 32-bit
/// Windows with size optimization and dynamic C runtime imports. No signature
/// describes it.
const LIBRARY: &[u8] = include_bytes!("../data/theora-x86.bin");

struct Library {
    pe: adv_pe::Pe,
    code: Vec<Range<u32>>,
    exports: Vec<u32>,
}

impl Library {
    fn new() -> Self {
        Self::parse(LIBRARY)
    }

    fn parse(file: &[u8]) -> Self {
        let pe = adv_pe::Pe::parse(file).unwrap();
        let base = pe.image_base;
        let executable = pe.sections.iter().filter(|section| section.is_executable());
        Self {
            code: executable
                .map(|section| {
                    let start = base + section.virtual_address;
                    start..start + section.mem_size()
                })
                .collect(),
            exports: super::super::exports(base, &pe),
            pe,
        }
    }

    fn range(&self) -> Range<u32> {
        self.pe.image_base..self.pe.image_base + self.pe.size_of_image
    }

    fn recognize(&self) -> Option<Build> {
        let base = self.pe.image_base;
        recognize(
            self.range(),
            &self.code,
            &self.exports,
            &mut |address, bytes| {
                let at = address.wrapping_sub(base) as usize;
                let source = self.pe.image.get(at..at.saturating_add(bytes.len()));
                source.is_some_and(|source| {
                    bytes.copy_from_slice(source);
                    true
                })
            },
        )
    }

    /// The image with `new` for every `old`.
    fn patched(old: &[u8], new: &[u8]) -> Self {
        let mut file = LIBRARY.to_vec();
        let places: Vec<_> = memchr::memmem::find_iter(LIBRARY, old).collect();
        assert!(!places.is_empty());
        for at in places {
            file[at..at + old.len()].copy_from_slice(new);
        }
        Self::parse(&file)
    }
}

// spec: CODEC-MAP-1, CODEC-PROOF-1
#[test]
fn a_library_without_a_signature_is_recognized_by_what_it_does() {
    let library = Library::new();
    let build = library.recognize().unwrap();
    let Creator::Alloc(alloc) = &build.create else {
        panic!("{:?}", build.create);
    };
    let exports = library.pe.exports().unwrap();
    let export = |name: &str| {
        let found = exports.iter().find(|e| e.name.as_deref() == Some(name));
        match found.unwrap().target {
            adv_pe::ExportTarget::Rva(rva) => library.pe.image_base + rva,
            adv_pe::ExportTarget::Forwarder(_) => unreachable!(),
        }
    };
    assert_eq!(alloc.entry, export("th_decode_alloc"));
    assert_eq!(build.packet.entry, export("th_decode_packetin"));
    assert_eq!(build.free.unwrap().entry, export("th_decode_free"));
    assert_eq!(build.packet.places, [0, 1, 2].map(Place::Stack));
    assert_eq!(build.trees, Trees::Nodes);
    assert!(build.counts_from_one && build.starts_gray && build.filters);
    // What this release does unlike the native decoder's.
    let legacy = Legacy {
        sharpening: true,
        whole_empty: true,
    };
    assert_eq!(build.legacy, legacy);
    // The fields' offsets in this version's 32-bit structure.
    assert_eq!(build.fields.counters, 768);
    assert_eq!(build.fields.output, 53976);
    let control = build.control.unwrap();
    assert_eq!((control.pp_level, control.stripe), (53444, 54024));
}

// spec: CODEC-PROOF-1
#[test]
fn a_decoder_that_differs_anywhere_stays_with_the_guest() {
    // The inverse transform's multiplier for cos(pi/16), 64277: one step less
    // changes few pixels by one.
    let multiplier = 64277u32.to_le_bytes();
    let different = Library::patched(&multiplier, &64276u32.to_le_bytes());
    assert_eq!(different.recognize(), None);
    // An allocator the sandbox does not know.
    let unknown = Library::patched(b"\0malloc\0", b"\0mallox\0");
    assert_eq!(unknown.recognize(), None);
    // The tables alone.
    let mut library = Library::new();
    library.exports.clear();
    library.code.clear();
    assert_eq!(library.recognize(), None);
}

struct Platform;
impl Resolver for Platform {
    fn provides(&self, _: &str) -> bool {
        true
    }
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        let (handler, argc) = match name {
            "malloc" | "calloc" | "free" | "abs" | "memset" | "memcpy" | "memmove" | "memcmp" => {
                (runtime as adv_machine::Handler, 3)
            }
            "check" => (check as adv_machine::Handler, 2),
            "done" => ((|_| Outcome::ExitProcess(0)) as adv_machine::Handler, 0),
            _ => return super::super::host_fn(module, name),
        };
        Some(HostFn {
            conv: Conv::Cdecl { argc },
            handler,
            data: 0,
            leaf: None,
            trace: false,
            guest: None,
        })
    }
}

/// The C runtime functions the library imports.
fn runtime(e: &mut Env<'_>) -> Outcome {
    let name = e.sys.thunks.get(e.thunk).name.clone();
    let [a, b, c] = [0, 1, 2].map(|n| e.arg(n));
    let read = |e: &Env<'_>, at: u32| {
        let mut bytes = vec![0; c as usize];
        e.cpu.read(at, &mut bytes).unwrap();
        bytes
    };
    Outcome::Return(match &*name {
        "malloc" | "calloc" => {
            let len = if &*name == "calloc" { a * b } else { a };
            let heap = e.ext.get_mut::<Heap>();
            let at = heap.next;
            heap.next = (at + len).next_multiple_of(16);
            heap.live += 1;
            assert!(heap.next < HEAP_END);
            at
        }
        "free" => {
            e.ext.get_mut::<Heap>().live -= i32::from(a != 0);
            0
        }
        "abs" => a.cast_signed().unsigned_abs(),
        "memset" => {
            e.cpu.write(a, &vec![b as u8; c as usize]).unwrap();
            a
        }
        "memcpy" | "memmove" => {
            let bytes = read(e, b);
            e.cpu.write(a, &bytes).unwrap();
            a
        }
        "memcmp" => read(e, a).cmp(&read(e, b)) as i32 as u32,
        other => panic!("{other}"),
    })
}

struct Heap {
    next: u32,
    live: i32,
}

/// What the guest sees after each packet.
#[derive(Default)]
struct Seen {
    output: u32,
    frames: Vec<(u32, i64, Vec<u8>)>,
}

fn check(e: &mut Env<'_>) -> Outcome {
    let (decoder, result) = (e.arg(0), e.arg(1));
    let mut position = [0; 8];
    e.cpu.read(BASE + POSITION, &mut position).unwrap();
    let mut descriptors = [0; 48];
    let output = e.ext.get::<Seen>().output;
    e.cpu.read(decoder + output, &mut descriptors).unwrap();
    let mut pixels = Vec::new();
    for plane in descriptors.chunks(16) {
        let [width, height, stride, data] = std::array::from_fn(|n| word(plane, n * 4));
        for row in 0..height {
            let mut bytes = vec![0; width as usize];
            let at = data.wrapping_add(row.wrapping_mul(stride));
            e.cpu.read(at, &mut bytes).unwrap();
            pixels.extend(bytes);
        }
    }
    let frame = (result, i64::from_le_bytes(position), pixels);
    e.ext.get_mut::<Seen>().frames.push(frame);
    Outcome::Return(0)
}

const BASE: u32 = 0x0100_0000;
const CALLER: u32 = 0x0200_0000;
const OPS: u32 = 0x0201_0000;
const HEAP: u32 = 0x0300_0000;
const HEAP_END: u32 = HEAP + 0x40_0000;

// spec: CODEC-CALL-2, CODEC-PROOF-1, DEV-VIDEO-1
#[test]
fn a_recognized_library_plays_the_same_in_every_mode() {
    let mut frames = Vec::new();
    let modes = [Mode::Guest, Mode::Verify, Mode::Native];
    for (script, mode) in [PLAIN, FILTERED]
        .into_iter()
        .flat_map(|script| modes.map(|mode| (script, mode)))
    {
        let library = Library::new();
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        super::super::install(&mut m.ext, mode);
        assert_eq!(codec_mode(&m.ext), mode);
        let image = library.range();
        let size = (image.end - image.start).next_multiple_of(PAGE);
        m.cpu.map(image.start, size, Prot::RWX).unwrap();
        let bytes = library.pe.image.get(..library.pe.size_of_image as usize);
        m.cpu.write(image.start, bytes.unwrap()).unwrap();
        m.cpu.map(BASE, 0x4_0000, Prot::RW).unwrap();
        m.cpu.map(CALLER, PAGE, Prot::RX).unwrap();
        m.cpu.map(OPS, 0x1_0000, Prot::RW).unwrap();
        m.cpu.map(HEAP, HEAP_END - HEAP, Prot::RW).unwrap();
        m.ext.insert(Heap {
            next: HEAP,
            live: 0,
        });
        let build = library.recognize().unwrap();
        m.ext.insert(Seen {
            output: build.fields.output,
            frames: Vec::new(),
        });
        let ranges: Vec<_> = library
            .code
            .iter()
            .map(|range| ExecutableRange {
                start: range.start,
                len: range.end - range.start,
            })
            .collect();
        m.visit_context(None, |e| {
            super::super::note_image(
                e,
                image.start,
                image.end - image.start,
                &ranges,
                &library.exports,
            );
        })
        .unwrap();
        for import in &library.pe.imports().unwrap()[0].imports {
            let name = import.name.to_string();
            let target = m.resolve_import("msvcrt.dll", &name).unwrap();
            let slot = image.start + import.iat_rva;
            m.cpu.write_u32(slot, target).unwrap();
        }

        let stream = Stream::new(0, script);
        for (address, bytes) in stream.tables(BASE, Trees::Nodes) {
            m.cpu.write(address, &bytes).unwrap();
        }
        let check = m.resolve_import("test", "check").unwrap();
        let done = m.resolve_import("test", "done").unwrap();
        let mut caller = Asm::new(CALLER);
        caller
            .push_imm(BASE + SETUP)
            .push_imm(BASE + INFO)
            .call(build.create.function().entry)
            .add_esp(8)
            .mov_mem_eax(OPS);
        for (n, step) in stream.steps.iter().enumerate() {
            let op = OPS + 0x1000 * (n as u32 + 1);
            let number = n as i64 + 3;
            let raw = operation(op + 32, step.bytes.len() as u32, number);
            m.cpu.write(op, &raw).unwrap();
            m.cpu.write(op + 32, &step.bytes).unwrap();
            // MOV [decoder + pp_level], level.
            caller.mov_eax_mem(OPS).bytes.extend([0xc7, 0x80]);
            for value in [build.control.unwrap().pp_level, step.pp_level] {
                caller.bytes.extend(value.to_le_bytes());
            }
            // The result for `check`, then the packet call.
            caller.push_imm(BASE + POSITION).push_imm(op);
            caller.mov_eax_mem(OPS).push_eax();
            caller.call(build.packet.entry).add_esp(12).push_eax();
            caller.mov_eax_mem(OPS).push_eax().call(check).add_esp(8);
        }
        caller.mov_eax_mem(OPS).push_eax();
        caller.call(build.free.unwrap().entry).add_esp(4).call(done);
        m.cpu.write(CALLER, &caller.bytes).unwrap();
        m.spawn("Theora library", CALLER, &[], 0x10000).unwrap();
        let result = m.run_virtual(1_000_000_000);
        assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
        // The guest's own release function freed everything.
        assert_eq!(m.ext.get::<Heap>().live, 0);
        let stats = theora::stats(&m.ext);
        let steps = stream.steps.len() as u64;
        let native = u64::from(mode == Mode::Native);
        assert!(stats.reason.is_none(), "{:?}", stats.reason);
        assert_eq!(stats.installed, u64::from(mode != Mode::Guest));
        assert_eq!(stats.native_frames, steps * native);
        assert_eq!((stats.different_bytes, stats.state_mismatches), (0, 0));
        if mode == Mode::Verify {
            assert_eq!(stats.compared_bytes, steps * 64 * 48 * 3 / 2);
        }
        frames.push(std::mem::take(&mut m.ext.get_mut::<Seen>().frames));
    }
    for (frames, script) in frames.chunks(3).zip([PLAIN, FILTERED]) {
        assert_eq!(frames[0].len(), script.len());
        assert!(frames[0] == frames[1] && frames[0] == frames[2]);
    }
}

// spec: CODEC-PROOF-1
#[test]
fn a_function_that_never_returns_uses_up_the_images_allowance_once() {
    // JMP to itself.
    let mut read = |_: u32, bytes: &mut [u8]| {
        bytes.fill(0x90);
        bytes[..2].copy_from_slice(&[0xeb, 0xfe]);
        true
    };
    let fuel = Fuel::new(1 << 16);
    let image = 0x40_0000..0x40_1000;
    let mut sandbox = Sandbox::new(image, 0x1000, 0, &[], &fuel, &mut read).unwrap();
    assert_eq!(sandbox.call(0x40_0000, &[], 1 << 15), None);
    assert!(fuel.left() > 0);
    assert_eq!(sandbox.call(0x40_0000, &[], u32::MAX), None);
    assert_eq!(fuel.left(), 0);
    let saved = sandbox.save().unwrap();
    assert!(sandbox.restore(&saved).is_err());
}

// spec: CODEC-PROOF-1
#[test]
fn the_heap_a_runtime_has_not_created_yet_is_found() {
    const CODE: u32 = 0x40_1000;
    const SLOT: u32 = 0x40_3000;
    let imports = [(SLOT, "HeapCreate"), (SLOT + 4, "HeapAlloc")];
    // CALL [HeapCreate]; TEST EAX, EAX; MOV [0x404010], EAX, then the same for
    // a function that creates no heap.
    let call = |slot: u32, handle: u32| {
        let mut code = vec![0xff, 0x15];
        code.extend(slot.to_le_bytes());
        code.extend([0x85, 0xc0, 0xa3]);
        code.extend(handle.to_le_bytes());
        code.extend([0xcc; 16]);
        code
    };
    let bytes = [call(SLOT, 0x40_4010), call(SLOT + 4, 0x40_4020)].concat();
    let end = CODE + bytes.len() as u32;
    let code = Code::read(std::iter::once(CODE..end), &mut |address, out| {
        let at = (address - CODE) as usize;
        out.copy_from_slice(&bytes[at..at + out.len()]);
        true
    });
    assert_eq!(heap_handles(&code, &imports), [0x40_4010]);
}
