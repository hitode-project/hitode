use super::super::{install, stats};
use super::*;
use adv_cpu::{
    JitCpu,
    backend::{Guest, Prot, Reg, asm::Asm},
};
use adv_machine::{
    Clock, Resolver, RunResult,
    layout::{PAGE, PARK_ADDR, thunk_addr},
};

/// The library `theora_proof` describes.
const LIBRARY: &[u8] = include_bytes!("../data/theora-x86.bin");

struct Platform;
impl Resolver for Platform {
    fn provides(&self, _: &str) -> bool {
        true
    }
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        if module == "test" {
            let handler: adv_machine::Handler = match name {
                "done" => |e| {
                    e.ext.get_mut::<Calls>().guest = e.cpu.reg(Reg::Edi);
                    Outcome::ExitProcess(0)
                },
                "toggle" => toggle,
                _ => |e| {
                    e.ext.get_mut::<Calls>().host += 1;
                    Outcome::Return(0)
                },
            };
            return Some(HostFn {
                conv: Conv::Cdecl { argc: 0 },
                handler,
                data: 0,
                leaf: None,
                trace: false,
                guest: None,
            });
        }
        super::super::host_fn(module, name)
    }
}

/// A machine that has just mapped the library, or a program linked with it.
fn mapped(library: bool) -> (Machine<JitCpu>, u32) {
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, false).unwrap(),
        Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    install(&mut m.ext, Mode::Native);
    let base = map(&mut m, library);
    (m, base)
}

fn map(m: &mut Machine<JitCpu>, library: bool) -> u32 {
    let mut pe = adv_pe::Pe::parse(LIBRARY).unwrap();
    if !library {
        pe.characteristics &= !adv_pe::file_flags::DLL;
    }
    let base = pe.image_base;
    let size = pe.size_of_image.next_multiple_of(PAGE);
    m.cpu.map(base, size, Prot::RX).unwrap();
    let bytes = pe.image.get(..pe.size_of_image as usize).unwrap();
    m.cpu.write(base, bytes).unwrap();
    m.visit_context(None, |e| {
        let binding = *e.ext.get::<adv_nt::section::ImageBinding>();
        (binding.mapped)(e, base, pe, None);
    })
    .unwrap();
    base
}

fn pending(m: &Machine<JitCpu>) -> bool {
    !m.ext.get::<Recognition>().pending.is_empty()
}

// spec: CODEC-MAP-1, CODEC-PROOF-1
#[test]
fn the_owner_binds_a_library_once_its_proof_ends() {
    let (mut m, _) = mapped(false);
    assert!(m.sys.redirects.is_empty());
    while pending(&m) {
        pump(&mut m).unwrap();
        std::thread::yield_now();
    }
    let stats = stats(&m.ext).unwrap();
    assert_eq!(stats.theora.installed, 1);
    assert!(stats.last_rejection.is_none());
    // The decoder's three functions, and none that still waits.
    assert_eq!(m.sys.redirects.len(), 3);
    assert!(m.sys.redirects.values().all(|&(thunk, _)| {
        let index = (thunk - thunk_addr(0)) / (thunk_addr(1) - thunk_addr(0));
        let handler = m.sys.thunks.get(index).f.handler;
        !std::ptr::fn_addr_eq(handler, wait as adv_machine::Handler)
    }));
}

// spec: CODEC-MAP-1, CODEC-PROOF-1
#[test]
fn code_that_changes_during_its_proof_stays_with_the_guest() {
    // A DLL's function that creates a decoder waits from the start.
    let (mut m, _) = mapped(true);
    let held: Vec<_> = m.sys.redirects.keys().copied().collect();
    assert_eq!(held.len(), 1);
    let mut byte = [0];
    m.cpu.read(held[0] + 1, &mut byte).unwrap();
    m.cpu.write(held[0] + 1, &[!byte[0]]).unwrap();
    m.visit_context(None, settle).unwrap();
    assert!(m.sys.redirects.is_empty());
    let stats = stats(&m.ext).unwrap();
    assert_eq!(stats.theora.installed, 0);
    assert!(stats.last_rejection.is_some());
}

// spec: CODEC-MAP-1, CODEC-PROOF-1
#[test]
fn unmapping_cancels_a_proof_and_the_next_image_gets_its_own() {
    let (mut m, base) = mapped(false);
    m.visit_context(None, |e| hold_creator(e, base)).unwrap();
    assert_eq!(m.sys.redirects.len(), 1);
    let image = m.ext.get::<Recognition>().pending[&base].image.clone();
    m.visit_context(None, |e| super::super::forget_image(e, base))
        .unwrap();
    assert!(image.cancelled.load(Ordering::Relaxed));
    assert!(!pending(&m) && m.sys.redirects.is_empty());
    assert!(theora_proof::recognize(&image, &mut |_| {}).is_none());
    pump(&mut m).unwrap();
    assert!(m.sys.redirects.is_empty());
    let size = (image.range.end - base).next_multiple_of(PAGE);
    m.cpu.unmap(base, size).unwrap();
    map(&mut m, true);
    m.visit_context(None, settle).unwrap();
    assert_eq!(stats(&m.ext).unwrap().theora.installed, 1);
    assert_eq!(m.sys.redirects.len(), 3);
}

// spec: CODEC-PROOF-1
#[test]
fn a_lost_worker_leaves_guest_code() {
    let (mut m, base) = mapped(true);
    assert_eq!(m.sys.redirects.len(), 1);
    let recognition = m.ext.get_mut::<Recognition>();
    let results = &mut recognition.pending.get_mut(&base).unwrap().theora;
    *results = Some(mpsc::channel().1);
    pump(&mut m).unwrap();
    assert!(m.sys.redirects.is_empty());
}

const CODE: u32 = 0x0200_0000;
const FUNCTION: u32 = CODE + 0x1000;
/// INC EDI; RET.
const COUNT: [u8; 2] = [0x47, 0xc3];

/// Calls that reached the host, and those the guest ran.
#[derive(Default)]
struct Calls {
    host: u32,
    guest: u32,
}

const COUNTER: u32 = CODE + 0x1_0000;

fn count_natively<M: adv_cpu::body::Mem>(
    mem: &mut M,
    [at, ..]: [u32; 7],
) -> Result<adv_cpu::body::Ret, adv_cpu::body::Stop> {
    let count = mem.u32(at)? + 1;
    let out = mem.output(at, 4)?;
    // SAFETY: `output` returned four writable bytes.
    unsafe { out.cast::<[u8; 4]>().write(count.to_le_bytes()) };
    Ok(adv_cpu::body::Ret::from(0u32))
}
adv_cpu::body!(
    NATIVE = count_natively,
    inputs: &[adv_cpu::body::Input::Const(COUNTER)],
    outputs: adv_cpu::body::EAX,
    pop: 0
);

/// Redirects `FUNCTION` and, on every second time, binds a direct body.
fn toggle(e: &mut Env<'_>) -> Outcome {
    if e.sys.redirects.remove(&FUNCTION).is_none() {
        let thunk = e.sys.thunks.publish(e.cpu, "test", "count").unwrap();
        e.sys.redirects.insert(FUNCTION, (thunk, COUNT.into()));
        if e.ext.get::<Calls>().host != 0 {
            e.sys.direct_bodies.insert(FUNCTION, NATIVE.direct);
        }
    } else {
        e.sys.direct_bodies.remove(&FUNCTION);
    }
    retranslate(e.cpu, FUNCTION).unwrap();
    Outcome::Return(0)
}

fn machine() -> Machine<JitCpu> {
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, true).unwrap(),
        Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    m.ext.insert(Calls::default());
    m.cpu.map(CODE, 2 * PAGE, Prot::RX).unwrap();
    m.cpu.map(COUNTER, PAGE, Prot::RW).unwrap();
    m.cpu.write(FUNCTION, &COUNT).unwrap();
    m
}

fn run(m: &mut Machine<JitCpu>, code: &Asm) {
    m.cpu.write(CODE, &code.bytes).unwrap();
    m.spawn("late binding", CODE, &[], 0x10000).unwrap();
    let result = m.run_virtual(100_000_000);
    assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
}

// spec: A64-CTL-10, A64-CTL-14, A64-CALL-2, CODEC-MAP-1
#[test]
fn a_function_translated_before_its_binding_reaches_it() {
    const CALLS: u32 = 5000;
    let mut m = machine();
    let toggle = m.resolve_import("test", "toggle").unwrap();
    let done = m.resolve_import("test", "done").unwrap();
    let mut code = Asm::new(CODE);
    // XOR EDI, EDI; MOV EBX, 5.
    code.bytes.extend([0x31, 0xff, 0xbb, 5, 0, 0, 0]);
    let round = code.here();
    // MOV ESI, CALLS.
    code.bytes.push(0xbe);
    code.bytes.extend(CALLS.to_le_bytes());
    let call = code.here();
    // DEC ESI, then DEC EBX.
    code.call(FUNCTION).bytes.push(0x4e);
    code.jnz(call).call(toggle).bytes.push(0x4b);
    code.jnz(round).call(done);
    run(&mut m, &code);
    // Every other round ran the redirect, and all of it. Interpreted calls of
    // a direct body take the thunk.
    let mut native = [0; 4];
    m.cpu.read(COUNTER, &mut native).unwrap();
    let native = u32::from_le_bytes(native);
    let calls = m.ext.get::<Calls>();
    assert_eq!((calls.guest, calls.host + native), (3 * CALLS, 2 * CALLS));
    assert!(native > CALLS / 2, "{native}");
}

// spec: CODEC-PROOF-1
#[test]
fn a_thread_that_reaches_the_wait_after_the_proof_runs_the_function() {
    let mut m = machine();
    m.ext.insert(Recognition::default());
    let name = format!("wait_{FUNCTION:08x}");
    let wait = m.resolve_import(MODULE, &name).unwrap();
    let done = m.resolve_import("test", "done").unwrap();
    let mut code = Asm::new(CODE);
    // XOR EDI, EDI.
    code.bytes.extend([0x31, 0xff]);
    code.call(wait).call(done);
    run(&mut m, &code);
    assert_eq!(m.ext.get::<Calls>().guest, 1);
}
