use super::*;
use adv_abi::code_signature::ExecutableRange;
use adv_cpu::{
    JitCpu,
    backend::{Guest, Prot, asm::Asm},
};
use adv_machine::{
    Clock, HostFn, Machine, Outcome, Resolver, RunResult,
    layout::{PAGE, PARK_ADDR},
};

/// zlib 1.2.11's `inflate_fast` and a function that calls it, built from the
/// zlib sources by clang for 32-bit Windows with size optimization.
const LIBRARY: &[u8] = include_bytes!("../data/inflate-x86.bin");

fn recognize_file(file: &[u8]) -> Vec<(u32, u32, Build)> {
    let pe = adv_pe::Pe::parse(file).unwrap();
    let base = pe.image_base;
    let code: Vec<_> = pe
        .sections
        .iter()
        .filter(|section| section.is_executable())
        .map(|section| {
            let start = base + section.virtual_address;
            start..start + section.mem_size()
        })
        .collect();
    recognize(
        base..base + pe.size_of_image,
        &code,
        &mut |address, bytes| {
            let at = address.wrapping_sub(base) as usize;
            let Some(source) = pe.image.get(at..at.saturating_add(bytes.len())) else {
                return false;
            };
            bytes.copy_from_slice(source);
            true
        },
    )
}

fn patched(old: &[u8], new: &[u8]) -> Vec<u8> {
    let at = memchr::memmem::find(LIBRARY, old).unwrap();
    let mut file = LIBRARY.to_vec();
    file[at..at + old.len()].copy_from_slice(new);
    file
}

// spec: CODEC-CALL-4, CODEC-PROOF-1
#[test]
fn a_library_without_a_signature_is_recognized_by_what_it_does() {
    let found = recognize_file(LIBRARY);
    let [(_, _, build)] = found[..] else {
        panic!("{found:?}");
    };
    assert_eq!(build.places, [Place::Stack(0), Place::Stack(1)]);
    let layout = InflateLayout {
        shift: 0,
        end_of_block: 16191,
        bad_data: 16209,
        too_far: TooFar::Sane(7108),
    };
    assert_eq!(build.layout, layout);
    // Another version's mode is learned, not expected.
    let other = patched(&16191u32.to_le_bytes(), &11u32.to_le_bytes());
    let found = recognize_file(&other);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].2.layout.end_of_block, 11);
}

// spec: CODEC-PROOF-1
#[test]
fn a_function_that_differs_anywhere_stays_with_the_guest() {
    // It reads `sane` where no version keeps it.
    let sane = patched(&7108u32.to_le_bytes(), &7112u32.to_le_bytes());
    assert!(recognize_file(&sane).is_empty());
    // It reports the wrong message.
    let message = patched(b"invalid distance code\0", b"invalid distance cod3\0");
    assert!(recognize_file(&message).is_empty());
}

struct Platform;
impl Resolver for Platform {
    fn provides(&self, _: &str) -> bool {
        true
    }
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        if name == "done" {
            return Some(HostFn {
                conv: adv_machine::Conv::Cdecl { argc: 0 },
                handler: |_| Outcome::ExitProcess(0),
                data: 0,
                leaf: None,
                trace: false,
                guest: None,
            });
        }
        super::super::host_fn(module, name)
            .or_else(|| adv_nt::dispatch::Platform.host_fn(module, name))
    }
}

// spec: CODEC-CALL-4
#[test]
fn bound_batches_leave_what_the_guest_function_leaves() {
    const CALLER: u32 = 0x0200_0000;
    const BASE: u32 = 0x0300_0000;
    let pe = adv_pe::Pe::parse(LIBRARY).unwrap();
    let base = pe.image_base;
    let [(entry, _, build)] = recognize_file(LIBRARY)[..] else {
        panic!("one function");
    };
    for index in 0..8 {
        let case = case(Kind::Random, index, build.layout, BASE);
        let [guest, native] = [super::super::Mode::Guest, super::super::Mode::Native].map(|mode| {
            let mut m = Machine::new(
                JitCpu::new(PARK_ADDR, false).unwrap(),
                Platform,
                Clock::virtual_time(),
            )
            .unwrap();
            super::super::install(&mut m.ext, mode);
            let size = pe.size_of_image.next_multiple_of(PAGE);
            m.cpu.map(base, size, Prot::RWX).unwrap();
            let image = pe.image.get(..pe.size_of_image as usize).unwrap();
            m.cpu.write(base, image).unwrap();
            m.cpu.map(BASE, DATA as u32, Prot::RW).unwrap();
            m.cpu.write(BASE, &case.bytes).unwrap();
            m.cpu.map(CALLER, PAGE, Prot::RX).unwrap();
            let ranges: Vec<_> = pe
                .sections
                .iter()
                .filter(|section| section.is_executable())
                .map(|section| ExecutableRange {
                    start: base + section.virtual_address,
                    len: section.mem_size(),
                })
                .collect();
            m.visit_context(None, |e| {
                super::super::note_image(e, base, pe.size_of_image, &ranges, &[]);
            })
            .unwrap();
            let bound = m.sys.direct_bodies.contains_key(&entry);
            assert_eq!(bound, mode == super::super::Mode::Native);
            let done = m.resolve_import("test", "done").unwrap();
            let mut caller = Asm::new(CALLER);
            caller
                .push_imm(case.start)
                .push_imm(BASE + STREAM as u32)
                .call(entry)
                .add_esp(8)
                .call(done);
            m.cpu.write(CALLER, &caller.bytes).unwrap();
            m.spawn("zlib batch", CALLER, &[], 0x10000).unwrap();
            let result = m.run_virtual(10_000_000);
            assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
            let mut bytes = vec![0; DATA];
            m.cpu.read(BASE, &mut bytes).unwrap();
            bytes
        });
        assert!(
            guest == native
                || case.short && same_stream(&case.bytes, &guest, &native, build.layout),
            "case {index}"
        );
    }
}
