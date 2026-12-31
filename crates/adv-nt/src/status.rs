//! The NTSTATUS values the platform returns.

pub type Status = u32;

pub const SUCCESS: Status = 0;
pub const PENDING: Status = 0x0000_0103;
pub const OBJECT_NAME_EXISTS: Status = 0x4000_0000;
pub const NOT_IMPLEMENTED: Status = 0xc000_0002;
pub const NOT_SUPPORTED: Status = 0xc000_00bb;
pub const INVALID_INFO_CLASS: Status = 0xc000_0003;
pub const INFO_LENGTH_MISMATCH: Status = 0xc000_0004;
pub const ACCESS_VIOLATION: Status = 0xc000_0005;
pub const INVALID_HANDLE: Status = 0xc000_0008;
pub const INVALID_PARAMETER: Status = 0xc000_000d;
pub const INVALID_PARAMETER_4: Status = 0xc000_00f2;
pub const NO_MEMORY: Status = 0xc000_0017;
pub const TOO_MANY_OPENED_FILES: Status = 0xc000_011f;
pub const BUFFER_TOO_SMALL: Status = 0xc000_0023;
pub const CONFLICTING_ADDRESSES: Status = 0xc000_0018;
pub const INVALID_ADDRESS: Status = 0xc000_0141;
pub const NOT_MAPPED_VIEW: Status = 0xc000_0019;
pub const UNABLE_TO_FREE_VM: Status = 0xc000_001a;
pub const NOT_COMMITTED: Status = 0xc000_002d;
pub const INVALID_VIEW_SIZE: Status = 0xc000_001f;
pub const INVALID_PAGE_PROTECTION: Status = 0xc000_0045;
pub const FREE_VM_NOT_AT_BASE: Status = 0xc000_009f;
pub const MEMORY_NOT_ALLOCATED: Status = 0xc000_00a0;
pub const NO_SUCH_FILE: Status = 0xc000_000f;
pub const OBJECT_TYPE_MISMATCH: Status = 0xc000_0024;
pub const OBJECT_NAME_INVALID: Status = 0xc000_0033;
pub const OBJECT_NAME_NOT_FOUND: Status = 0xc000_0034;
pub const OBJECT_PATH_NOT_FOUND: Status = 0xc000_003a;
pub const NO_SUCH_LOGON_SESSION: Status = 0xc000_005f;
pub const INVALID_IMAGE_FORMAT: Status = 0xc000_007b;
/// What Windows without a 64-bit side answers for a PE32+ image.
pub const INVALID_IMAGE_WIN_64: Status = 0xc000_035a;
pub const BAD_DEVICE_TYPE: Status = 0xc000_00cb;
pub const STACK_OVERFLOW: Status = 0xc000_00fd;

/// Why a system call did not complete: a status for the guest, or a case
/// the platform does not handle yet, which stops the machine.
#[derive(Debug)]
pub enum Error {
    Status(Status),
    Unsupported(String),
}

impl From<Status> for Error {
    fn from(status: Status) -> Self {
        Error::Status(status)
    }
}

/// Fails with `status` unless it reports success.
pub fn check(status: Status) -> Result<(), Error> {
    if status == SUCCESS {
        Ok(())
    } else {
        Err(Error::Status(status))
    }
}

/// The outcome of a system call body.
pub fn finish<R: crate::host::Answer>(result: Result<(), Error>) -> R {
    match result {
        Ok(()) => R::status(SUCCESS),
        Err(Error::Status(status)) => R::status(status),
        Err(Error::Unsupported(what)) => R::fail(what),
    }
}

/// The outcome of a system call that ends with `code`.
pub fn done<R: crate::host::Answer>(code: Status) -> R {
    R::status(code)
}

/// The outcome of a system call the platform does not handle.
pub fn fail<R: crate::host::Answer>(reason: String) -> R {
    R::fail(reason)
}
