//! Notices when a program on a Win32 prefix starts a 64-bit one, which needs
//! the Win64 Wine layer.
use std::cell::Cell;
use std::rc::Rc;
use std::sync::LazyLock;

use adv_cpu::backend::Reg;
use adv_machine::{Env, HostFn, Outcome, Resolver as _};
use adv_nt::dispatch::{MODULE, SYSCALL};

/// What a Win32 prefix's server answers for a PE32+ image.
const STATUS_INVALID_IMAGE_WIN_64: u32 = 0xc000_035a;

static CREATE_USER_PROCESS: LazyLock<u32> = LazyLock::new(|| {
    adv_nt::syscalls::SYSCALLS
        .iter()
        .position(|&(name, _)| name == "NtCreateUserProcess")
        .expect("NtCreateUserProcess is a system call") as u32
});

static DISPATCHER: LazyLock<HostFn> = LazyLock::new(|| {
    adv_nt::dispatch::Platform
        .host_fn(MODULE, SYSCALL)
        .expect("the NT platform has a system call dispatcher")
});

/// Whether starting a session failed because its program is a 64-bit image on
/// a Win32 prefix.
pub fn is_wide_image_error(error: &str) -> bool {
    error.ends_with(&format!("status {STATUS_INVALID_IMAGE_WIN_64:#x}"))
}

/// Set for the whole family once one of its programs was refused.
#[derive(Clone, Default)]
pub(super) struct Refused(Rc<Cell<bool>>);

impl Refused {
    pub(super) fn get(&self) -> bool {
        self.0.get()
    }

    fn observe(&self, number: u32, outcome: &Outcome) {
        if number == *CREATE_USER_PROCESS
            && matches!(outcome, Outcome::Return(STATUS_INVALID_IMAGE_WIN_64))
        {
            self.0.set(true);
        }
    }
}

/// The system call dispatcher, watched; None for every other function.
pub(super) fn host_fn(module: &str, name: &str) -> Option<HostFn> {
    (module == MODULE && name == SYSCALL).then(|| HostFn {
        handler: syscall,
        ..*DISPATCHER
    })
}

fn syscall(env: &mut Env<'_>) -> Outcome {
    let number = env.cpu.reg(Reg::Eax);
    let outcome = (DISPATCHER.handler)(env);
    if let Some(refused) = env.ext.try_get::<Refused>() {
        refused.observe(number, &outcome);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: PROC-CREATE-6
    #[test]
    fn only_a_refused_64_bit_image_counts() {
        let refused = Refused::default();
        let family = refused.clone();
        for (number, outcome) in [
            (*CREATE_USER_PROCESS, Outcome::Return(0)),
            // STATUS_OBJECT_NAME_NOT_FOUND, STATUS_INVALID_IMAGE_FORMAT
            (*CREATE_USER_PROCESS, Outcome::Return(0xc000_0034)),
            (*CREATE_USER_PROCESS, Outcome::Return(0xc000_007b)),
            (
                *CREATE_USER_PROCESS + 1,
                Outcome::Return(STATUS_INVALID_IMAGE_WIN_64),
            ),
        ] {
            refused.observe(number, &outcome);
        }
        assert!(!family.get());
        refused.observe(
            *CREATE_USER_PROCESS,
            &Outcome::Return(STATUS_INVALID_IMAGE_WIN_64),
        );
        assert!(family.get());
    }
}
