//! Host functions of media modules that other crates own. Their handlers run
//! on [`ServiceEnv`], for i386 and AMD64 processes alike, as this crate's own
//! drivers do.
use adv_cpu::{GuestMemExt, GuestVa};
use adv_machine::amd64::Vm64;
use adv_machine::{
    CallAbi, Env, Ext, Outcome, Resume, ServiceContinuation, ServiceEnv, ServiceOutcome,
};

use crate::win64::{self, Wide};
use crate::{CallFrame, ServiceHandler, guest};

/// Whether the process is an AMD64 one, once its drivers are installed.
pub fn is_64(ext: &Ext) -> bool {
    guest::wide(ext)
}

/// Make traps that an AMD64 process calls as Windows functions. A handler
/// reads its first eight arguments with [`arg`].
pub fn publish(
    vm: &mut Vm64,
    ext: &mut Ext,
    handlers: &[ServiceHandler],
) -> Result<Vec<GuestVa>, String> {
    ext.get_mut::<Wide>()
        .publish(vm, CallAbi::Windows, handlers)
}

/// Run `handler` for an i386 process, with `args` for [`arg`].
pub fn run(
    env: &mut Env<'_>,
    args: &[u64],
    handler: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome,
) -> Outcome {
    crate::run_service_with(env, |env| {
        env.ext.get_mut::<CallFrame>().args[..args.len()].copy_from_slice(args);
        handler(env)
    })
}

/// The `i`th integer argument of the current call. The upper half of a 32-bit
/// argument is undefined.
pub fn arg(env: &ServiceEnv<'_>, i: u32) -> u64 {
    guest::arg(env, i)
}

/// The whole result of the guest call that just returned.
pub fn returned(env: &ServiceEnv<'_>, resume: Resume) -> u64 {
    guest::returned(env, resume)
}

/// The export `name` of the loaded module `module`.
pub fn export(env: &ServiceEnv<'_>, module: &str, name: &str) -> Option<u64> {
    guest::export(env, module, name).map(|target| target.address)
}

/// The export `name` of the module loaded at `base`.
pub fn export_at(env: &ServiceEnv<'_>, base: u64, name: &str) -> Option<u64> {
    guest::export_at(env, base, name).map(|target| target.address)
}

/// The calling thread's TEB.
pub fn teb(env: &ServiceEnv<'_>) -> u64 {
    guest::teb(env)
}

/// Whether the module at `base` of an AMD64 process is one of Wine's own, by
/// the signature that its build puts after the DOS header, and its name ends
/// with `suffix`.
pub fn is_wine_module(env: &ServiceEnv<'_>, base: u64, suffix: &str) -> bool {
    const SIGNATURE: &[u8] = b"Wine builtin DLL";
    let mut signature = [0; SIGNATURE.len()];
    // LDR_DATA_TABLE_ENTRY: DllBase, then the UNICODE_STRING BaseDllName.
    let named = |entry: u64| {
        let mut len = [0; 2];
        env.mem().read(entry + 0x58, &mut len).ok()?;
        let mut name = vec![0; usize::from(u16::from_le_bytes(len))];
        let text = env.mem().read_ptr(entry + 0x60).ok()?;
        env.mem().read(text, &mut name).ok()?;
        let units = name.as_chunks::<2>().0.iter();
        let units: Vec<_> = units.map(|unit| u16::from_le_bytes(*unit)).collect();
        let name = String::from_utf16_lossy(&units).to_ascii_lowercase();
        Some(name.ends_with(suffix))
    };
    env.mem().read(base + 0x40, &mut signature).is_ok()
        && signature == SIGNATURE
        && win64::modules_mem(env.mem(), guest::peb(env))
            .find(|&entry| env.mem().read_ptr(entry + 0x30) == Ok(base))
            .and_then(named)
            == Some(true)
}

/// Call the export `name` of the loaded module `module`.
pub fn call_export(
    env: &mut ServiceEnv<'_>,
    module: &str,
    name: &str,
    args: Vec<u64>,
    then: ServiceContinuation,
) -> ServiceOutcome {
    match export(env, module, name) {
        Some(target) => ServiceOutcome::Call {
            target,
            abi: CallAbi::Windows,
            args,
            then,
        },
        None => ServiceOutcome::Fail(format!("{module}!{name} is not loaded")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::JitCpu;
    use adv_machine::layout::PARK_ADDR;
    use adv_machine::{Clock, Machine, Wait, WakeReason};

    // spec: WINE-AUD-9
    #[test]
    fn an_i386_call_continues_after_a_wait_that_returns_no_value() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            adv_abi::Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let Outcome::Block { then, .. } = run(&mut env, &[7], |env| {
            let first = arg(env, 0) as u32;
            ServiceOutcome::Block {
                wait: Wait::Until(0),
                then: Box::new(move |_, resume| {
                    assert!(matches!(resume, Resume::Woke(WakeReason::Timeout)));
                    ServiceOutcome::Return(first)
                }),
                allow_time_skip: false,
            }
        }) else {
            panic!("the call waits")
        };
        let resumed = then(&mut env, Resume::Woke(WakeReason::Timeout));
        assert!(matches!(resumed, Outcome::Return(7)));
    }
}
