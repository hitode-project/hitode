//! Wine's Unix libraries, such as `win32u.so`, as guest ELF code on the NT
//! platform.
//!
//! Wine builds the Unix side of a builtin module as an ELF shared object
//! that links against ntdll.so and the C library. Here the loader maps the
//! object into the guest like the PE images around it. NT system calls
//! imported from ntdll.so bind directly to the host dispatcher; other
//! shared symbols of ntdll.so bind to ntdll.dll's exports of the same name,
//! and the rest of ntdll.so and the C library are host functions. Text
//! services are supplied by the runtime font frontend.
#![cfg(unix)]

pub mod builtin;
pub mod elf;
pub mod elf64;
pub mod elf64_image;
pub mod elf64_session;
pub use elf64_session::Elf64Session;
mod file;
mod libc;
pub mod loader;
mod ntdll;
mod pthread;
mod stdcall;
pub mod sysv64;
pub use pthread::mutex_locked;

use adv_cpu::backend::Backend;
use adv_machine::{Conv, Env, HostFn, Machine, Outcome, Resolver};

/// A host function of a Unix library's import.
type Function = (Conv, fn(&mut Env<'_>) -> Outcome);

const NTDLL: &str = "ntdll.so";
const LIBC: &str = "libc.so.6";
const LIBM: &str = "libm.so.6";

/// The host functions of the NT platform and of the libraries Wine's Unix
/// libraries link against.
pub struct Platform;

impl Resolver for Platform {
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        if let Some(function) = adv_nt::dispatch::Platform.host_fn(module, name) {
            return Some(function);
        }
        let (conv, handler) = match module {
            NTDLL => ntdll::function(name)?,
            LIBC | LIBM => libc::function(name)
                .or_else(|| file::function(name))
                .or_else(|| pthread::function(name))?,
            _ => return None,
        };
        Some(HostFn {
            leaf: None,
            conv,
            handler,
            data: 0,
            trace: false,
            guest: None,
        })
    }

    fn provides(&self, module: &str) -> bool {
        matches!(module, NTDLL | LIBC | LIBM)
    }
}

/// Lets builtin modules load their Unix libraries. `machine` uses
/// [`Platform`].
pub fn install<B: Backend>(machine: &mut Machine<B>) {
    machine
        .ext
        .insert(adv_nt::unixlib::Loader(loader::load_unixlib));
}
