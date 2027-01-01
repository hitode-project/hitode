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

fn mapped() -> (Machine<JitCpu>, u32) {
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, false).unwrap(),
        Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    install(&mut m.ext, Mode::Native);
    let pe = adv_pe::Pe::parse(LIBRARY).unwrap();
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
    (m, base)
}

fn pending(m: &Machine<JitCpu>) -> bool {
    !m.ext.get::<Recognition>().pending.is_empty()
}

// spec: CODEC-MAP-1, CODEC-PROOF-1
#[test]
fn the_owner_binds_a_library_once_its_proof_ends() {
    let (mut m, _) = mapped();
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
    let (mut m, base) = mapped();
    m.visit_context(None, |e| hold_creator(e, base)).unwrap();
    let held: Vec<_> = m.sys.redirects.keys().copied().collect();
    assert!(!held.is_empty());
    let mut byte = [0];
    m.cpu.read(held[0] + 1, &mut byte).unwrap();
    m.cpu.write(held[0] + 1, &[!byte[0]]).unwrap();
    m.visit_context(None, settle).unwrap();
    assert!(m.sys.redirects.is_empty());
    let stats = stats(&m.ext).unwrap();
    assert_eq!(stats.theora.installed, 0);
    assert!(stats.last_rejection.is_some());
}

// spec: CODEC-MAP-1
#[test]
fn unmapping_drops_a_proof_that_has_not_ended() {
    let (mut m, base) = mapped();
    m.visit_context(None, |e| {
        hold_creator(e, base);
        super::super::forget_image(e, base);
    })
    .unwrap();
    assert!(!pending(&m));
    assert!(m.sys.redirects.is_empty());
    pump(&mut m).unwrap();
    assert!(m.sys.redirects.is_empty());
}

const CODE: u32 = 0x0200_0000;
const FUNCTION: u32 = CODE + 0x1000;
/// INC EDI; RET.
const COUNT: [u8; 2] = [0x47, 0xc3];

/// Counts calls that reach the host, then the rounds the guest ran.
#[derive(Default)]
struct Calls {
    host: u32,
    guest: u32,
}

fn toggle(e: &mut Env<'_>) -> Outcome {
    if e.sys.redirects.remove(&FUNCTION).is_none() {
        let thunk = e.sys.thunks.publish(e.cpu, "test", "count").unwrap();
        e.sys.redirects.insert(FUNCTION, (thunk, COUNT.into()));
    }
    retranslate(e.cpu, FUNCTION).unwrap();
    Outcome::Return(0)
}

// spec: A64-CTL-10, A64-CTL-14, CODEC-MAP-1
#[test]
fn a_function_translated_before_its_binding_reaches_it() {
    const CALLS: u32 = 5000;
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, true).unwrap(),
        Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    m.ext.insert(Calls::default());
    m.cpu.map(CODE, 2 * PAGE, Prot::RX).unwrap();
    m.cpu.write(FUNCTION, &COUNT).unwrap();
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
    m.cpu.write(CODE, &code.bytes).unwrap();
    m.spawn("late binding", CODE, &[], 0x10000).unwrap();
    let result = m.run_virtual(100_000_000);
    assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
    // Every other round ran the redirect, and all of it.
    let calls = m.ext.get::<Calls>();
    assert_eq!((calls.guest, calls.host), (3 * CALLS, 2 * CALLS));
}
