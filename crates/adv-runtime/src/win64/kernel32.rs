//! Minimal builtin Win64 `kernel32.dll` host thunks for freestanding AMD64
//! console executables. Unsupported symbols are rejected at import binding.
//! Thread, wait and TLS state is per guest thread on this shared host.
//! Remaining console process thunks bind query, module, exception and
//! synchronization APIs from `kernel32`, `ntdll` and the CRT.

mod crt;
mod crt_extra;
mod crt_fd;
mod crt_fmt;
mod crt_math;
mod crt_sys;
mod fs;
mod fs_path;
mod memory;
mod process;
mod sync;
mod sys;

use super::{
    ALLOC_GRANULARITY, IMAGE_LIMIT, PAGE, allocate_module_base, runtime_error,
    seh::{FunctionTableRegistry, read_context, virtual_unwind, write_context},
};
use adv_cpu::amd64::{GuestAddressSpace, Permissions, ScalarState};
use adv_pe::Export;
use std::{
    collections::HashMap,
    fs::{self as stdfs, File},
    io,
    ops::Range,
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;
const R8: usize = 8;
const R9: usize = 9;

const PROCESS_HEAP_HANDLE: u64 = 0x0001_0000;
pub(super) const KERNEL32_HANDLE: u64 = 0x0000_7ff0_0001_0000;
pub(super) const NTDLL_HANDLE: u64 = 0x0000_7ff0_0002_0000;
pub(super) const UCRTBASE_HANDLE: u64 = 0x0000_7ff0_0003_0000;
pub(super) const VCRUNTIME140_HANDLE: u64 = 0x0000_7ff0_0004_0000;
const STD_INPUT_HANDLE: u32 = (-10_i32) as u32;
const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
const STD_ERROR_HANDLE: u32 = (-12_i32) as u32;
const HANDLE_STDIN: u64 = 0x10;
const HANDLE_STDOUT: u64 = 0x14;
const HANDLE_STDERR: u64 = 0x18;
const FIRST_FILE_HANDLE: u64 = 0x100;
const FIRST_FIND_HANDLE: u64 = 0x0002_0000;
const FIRST_EVENT_HANDLE: u64 = 0x0003_0000;
const FIRST_MAPPING_HANDLE: u64 = 0x0004_0000;
const FIRST_MUTEX_HANDLE: u64 = 0x0005_0000;
const FIRST_SEMAPHORE_HANDLE: u64 = 0x0006_0000;
const FIRST_THREAD_HANDLE: u64 = 0x0007_0000;
const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const STILL_ACTIVE: u32 = 259;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
pub(super) const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_FILE_EXISTS: u32 = 80;
pub(super) const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub(super) const ERROR_MOD_NOT_FOUND: u32 = 126;
pub(super) const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_NEGATIVE_SEEK: u32 = 131;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const ERROR_DIRECTORY: u32 = 267;
const ERROR_NO_UNICODE_TRANSLATION: u32 = 1113;
const POINTER_COOKIE: u64 = 0x5A3C_96E1_7B2D_48F5;
const FILETIME_UNIX_EPOCH_OFFSET: u64 = 116_444_736_000_000_000;
const FILE_TYPE_DISK: u64 = 1;
const FILE_TYPE_CHAR: u64 = 2;
const INVALID_FILE_ATTRIBUTES: u64 = u32::MAX as u64;
const FILE_ATTRIBUTE_READONLY: u64 = 0x01;
const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u64 = 0x20;
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const VOLUME_SERIAL: u32 = 0x4854_4431;
const WAIT_OBJECT_0: u64 = 0;
const WAIT_FAILED: u64 = u32::MAX as u64;
const ERROR_LOCK_VIOLATION: u32 = 33;
const ERROR_NOT_LOCKED: u32 = 158;
const ERROR_ENVVAR_NOT_FOUND: u32 = 203;
const ERROR_NOT_OWNER: u32 = 288;
const ERROR_TOO_MANY_POSTS: u32 = 298;
const ERROR_INVALID_FLAGS: u32 = 1004;
const FILE_MAP_COPY: u32 = 0x0001;
const FILE_MAP_WRITE: u32 = 0x0002;
const FILE_MAP_ALL_ACCESS: u32 = 0x000f_001f;
const DUPLICATE_CLOSE_SOURCE: u32 = 0x0001;
const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0002;
const DEFAULT_EXE_PATH: &str = "C:\\app.exe";

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const HEAP_ZERO_MEMORY: u32 = 0x8;
const MAX_WRITE_CHUNK: usize = 1 << 20;
const HEAP_CHUNK_SIZE: u64 = ALLOC_GRANULARITY;

pub(super) struct LoadedModule {
    pub(super) name: String,
    pub(super) base: u64,
    pub(super) size: u64,
    pub(super) entry_va: u64,
    pub(super) exports: Vec<Export>,
    pub(super) ref_count: u32,
    pub(super) pinned: bool,
    pub(super) thread_calls: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Thunk {
    ExitProcess,
    GetCurrentProcessId,
    GetCurrentThreadId,
    GetCurrentProcess,
    GetCurrentThread,
    GetLastError,
    SetLastError,
    GetStdHandle,
    WriteFile,
    GetModuleHandleA,
    GetModuleHandleW,
    LoadLibraryA,
    LoadLibraryW,
    LoadLibraryExA,
    LoadLibraryExW,
    GetProcAddress,
    FreeLibrary,
    GetProcessHeap,
    HeapAlloc,
    HeapReAlloc,
    HeapFree,
    HeapSize,
    VirtualAlloc,
    VirtualFree,
    VirtualProtect,
    TlsAlloc,
    TlsGetValue,
    TlsSetValue,
    TlsFree,
    FlsAlloc,
    FlsGetValue,
    FlsSetValue,
    FlsFree,
    InitializeCriticalSection,
    InitializeCriticalSectionAndSpinCount,
    InitializeCriticalSectionEx,
    EnterCriticalSection,
    TryEnterCriticalSection,
    LeaveCriticalSection,
    DeleteCriticalSection,
    GetCommandLineA,
    GetCommandLineW,
    GetEnvironmentStrings,
    GetEnvironmentStringsW,
    FreeEnvironmentStringsA,
    FreeEnvironmentStringsW,
    GetModuleFileNameA,
    GetModuleFileNameW,
    GetStartupInfoA,
    GetStartupInfoW,
    EncodePointer,
    DecodePointer,
    GetSystemTimeAsFileTime,
    GetTickCount,
    GetTickCount64,
    IsDebuggerPresent,
    GetACP,
    GetFileType,
    CloseHandle,
    SetStdHandle,
    GetConsoleMode,
    WriteConsoleA,
    WriteConsoleW,
    FlushFileBuffers,
    ReadFile,
    CreateFileA,
    CreateFileW,
    SetFilePointerEx,
    GetFileSizeEx,
    SetEndOfFile,
    DeleteFileA,
    DeleteFileW,
    GetFileAttributesA,
    GetFileAttributesW,
    CreateDirectoryA,
    CreateDirectoryW,
    GetCurrentDirectoryA,
    GetCurrentDirectoryW,
    SetCurrentDirectoryA,
    SetCurrentDirectoryW,
    GetFullPathNameA,
    GetFullPathNameW,
    FindFirstFileA,
    FindFirstFileW,
    FindNextFileA,
    FindNextFileW,
    FindClose,
    RemoveDirectoryA,
    RemoveDirectoryW,
    MoveFileA,
    MoveFileW,
    MoveFileExA,
    MoveFileExW,
    GetFileInformationByHandle,
    GetTempPathA,
    GetTempPathW,
    CopyFileA,
    CopyFileW,
    SetFileAttributesA,
    SetFileAttributesW,
    GetFileAttributesExA,
    GetFileAttributesExW,
    GetFileTime,
    SetFileTime,
    GetTempFileNameA,
    GetTempFileNameW,
    CreateEventA,
    CreateEventW,
    SetEvent,
    ResetEvent,
    WaitForSingleObject,
    Sleep,
    GetSystemTime,
    GetLocalTime,
    CreateFileMappingA,
    CreateFileMappingW,
    MapViewOfFile,
    UnmapViewOfFile,
    FlushViewOfFile,
    CreateMutexA,
    CreateMutexW,
    ReleaseMutex,
    CreateSemaphoreA,
    CreateSemaphoreW,
    ReleaseSemaphore,
    WaitForMultipleObjects,
    GetSystemInfo,
    GetNativeSystemInfo,
    GetEnvironmentVariableA,
    GetEnvironmentVariableW,
    SetEnvironmentVariableA,
    SetEnvironmentVariableW,
    ExpandEnvironmentStringsA,
    ExpandEnvironmentStringsW,
    GetVersionExA,
    GetVersionExW,
    GetUserDefaultLCID,
    GetLocaleInfoA,
    GetLocaleInfoW,
    DuplicateHandle,
    LockFile,
    UnlockFile,
    LockFileEx,
    UnlockFileEx,
    SetConsoleMode,
    GetCPInfo,
    MultiByteToWideChar,
    WideCharToMultiByte,
    GetStringTypeW,
    QueryPerformanceFrequency,
    QueryPerformanceCounter,
    IsProcessorFeaturePresent,
    RtlLookupFunctionEntry,
    RtlVirtualUnwind,
    RtlCaptureContext,
    RtlRestoreContext,
    RtlAddFunctionTable,
    RtlDeleteFunctionTable,
    RtlUnwindEx,
    RtlUnwind,
    SetUnhandledExceptionFilter,
    UnhandledExceptionFilter,
    RaiseException,
    CreateThread,
    CreateRemoteThread,
    ExitThread,
    TerminateThread,
    GetExitCodeThread,
    SuspendThread,
    ResumeThread,
    SwitchToThread,
    OpenThread,
    GetThreadId,
    TerminateProcess,
    GetExitCodeProcess,
    BeginThreadEx,
    EndThreadEx,
    VirtualQuery,
    GetModuleHandleExW,
    DisableThreadLibraryCalls,
    AddVectoredExceptionHandler,
    RemoveVectoredExceptionHandler,
    AddVectoredContinueHandler,
    RemoveVectoredContinueHandler,
    InitializeConditionVariable,
    SleepConditionVariableCS,
    SleepConditionVariableSRW,
    WakeConditionVariable,
    WakeAllConditionVariable,
    InitializeSRWLock,
    AcquireSRWLockExclusive,
    AcquireSRWLockShared,
    ReleaseSRWLockExclusive,
    ReleaseSRWLockShared,
    TryAcquireSRWLockExclusive,
    TryAcquireSRWLockShared,
    InitOnceExecuteOnce,
    CrtMalloc,
    CrtCalloc,
    CrtRealloc,
    CrtFree,
    CrtMsize,
    CrtMemcpy,
    CrtMemmove,
    CrtMemset,
    CrtMemcmp,
    CrtMemchr,
    CrtStrlen,
    CrtStrnlen,
    CrtStrcmp,
    CrtStrncmp,
    CrtStrchr,
    CrtStrrchr,
    CrtStrcpy,
    CrtStrncpy,
    CrtStrcat,
    CrtStrstr,
    CrtAtoi,
    CrtAtoll,
    CrtStrtol,
    CrtStrtoul,
    CrtStrtoll,
    CrtStrtoull,
    CrtWcslen,
    CrtWcscmp,
    CrtAcrtIobFunc,
    CrtIobFunc,
    CrtFopen,
    CrtFopenS,
    CrtFclose,
    CrtFread,
    CrtFwrite,
    CrtFputs,
    CrtFputc,
    CrtFgetc,
    CrtFgets,
    CrtUngetc,
    CrtFseek,
    CrtFseek64,
    CrtFtell,
    CrtFtell64,
    CrtRewind,
    CrtFeof,
    CrtFerror,
    CrtClearerr,
    CrtSetvbuf,
    CrtRemove,
    CrtRename,
    CrtPuts,
    CrtPutchar,
    CrtFflush,
    CrtStdioCommonVfprintf,
    CrtStdioCommonVsprintf,
    CrtPrintf,
    CrtFprintf,
    CrtSprintf,
    CrtSnprintf,
    CrtLegacySnprintf,
    CrtVprintf,
    CrtVfprintf,
    CrtVsprintf,
    CrtVsnprintf,
    CrtLegacyVsnprintf,
    CrtErrno,
    CrtConfigureNarrowArgv,
    CrtConfigureWideArgv,
    CrtInitializeNarrowEnvironment,
    CrtInitializeWideEnvironment,
    CrtGetInitialNarrowEnvironment,
    CrtGetInitialWideEnvironment,
    CrtPArgc,
    CrtPArgv,
    CrtPWargv,
    CrtSetAppType,
    CrtSetFmode,
    CrtGetFmode,
    CrtSetUserMathErr,
    CrtConfigThreadLocale,
    CrtSetNewMode,
    CrtAtexit,
    CrtInitOnexitTable,
    CrtRegisterOnexitFunction,
    CrtExecuteOnexitTable,
    CrtInitterm,
    CrtInittermE,
    CrtExit,
    CrtQuickExit,
    CrtAbort,
    CrtCexit,
    CrtCExit,
    CrtSscanf,
    CrtVsscanf,
    CrtStdioCommonVsscanf,
    CrtStrtod,
    CrtStrtof,
    CrtAtof,
    CrtQsort,
    CrtBsearch,
    CrtTime64,
    CrtTime32,
    CrtClock,
    CrtGmtime64S,
    CrtLocaltime64S,
    CrtGetenv,
    CrtPutenvS,
    CrtIsalpha,
    CrtIsdigit,
    CrtIsalnum,
    CrtIsspace,
    CrtIsupper,
    CrtIslower,
    CrtIsxdigit,
    CrtIsprint,
    CrtIscntrl,
    CrtIspunct,
    CrtIsgraph,
    CrtTolower,
    CrtToupper,
    CrtStricmp,
    CrtStrnicmp,
    CrtStrdup,
    CrtWcscpy,
    CrtWcsncpy,
    CrtWcscat,
    CrtWcschr,
    CrtWcsrchr,
    CrtWcsncmp,
    CrtWcsstr,
    CrtWcsdup,
    CrtSin,
    CrtCos,
    CrtTan,
    CrtAsin,
    CrtAcos,
    CrtAtan,
    CrtAtan2,
    CrtSinh,
    CrtCosh,
    CrtTanh,
    CrtSqrt,
    CrtPow,
    CrtExp,
    CrtLog,
    CrtLog10,
    CrtLog2,
    CrtFloor,
    CrtCeil,
    CrtRound,
    CrtTrunc,
    CrtFabs,
    CrtFmod,
    CrtHypot,
    CrtLdexp,
    CrtFrexp,
    CrtModf,
    CrtSinf,
    CrtCosf,
    CrtTanf,
    CrtSqrtf,
    CrtPowf,
    CrtExpf,
    CrtLogf,
    CrtLog10f,
    CrtFloorf,
    CrtCeilf,
    CrtFabsf,
    CrtFmodf,
    CrtAtan2f,
    CrtAbs,
    CrtLlabs,
    CrtDiv,
    CrtSrand,
    CrtRand,
    CrtStdioCommonVswprintf,
    CrtStdioCommonVfwprintf,
    CrtSwprintf,
    CrtSnwprintf,
    CrtVswprintf,
    CrtVsnwprintf,
    CrtWprintf,
    CrtFwprintf,
    CrtVwprintf,
    CrtVfwprintf,
    CrtWfopen,
    CrtWfopenS,
    CrtWremove,
    CrtWrename,
    CrtFputws,
    CrtFgetws,
    CrtFputwc,
    CrtPutwchar,
    CrtFgetwc,
    CrtFindfirst64,
    CrtFindnext64,
    CrtFindclose,
    CrtFindfirst64i32,
    CrtFindnext64i32,
    CrtSetjmp,
    CrtLongjmp,
    CrtStat64,
    CrtStat64i32,
    CrtWstat64,
    CrtWstat64i32,
    CrtFstat64,
    CrtFstat64i32,
    CrtFileno,
    CrtIsatty,
    CrtAccess,
    CrtWaccess,
    CrtMkdir,
    CrtWmkdir,
    CrtRmdir,
    CrtWrmdir,
    CrtChdir,
    CrtWchdir,
    CrtGetcwd,
    CrtWgetcwd,
    CrtUnlink,
    CrtWunlink,
    CrtFullpath,
    CrtWfullpath,
    CrtStrtok,
    CrtStrtokS,
    CrtWcstok,
    CrtStrerror,
    CrtStrerrorS,
    CrtUnderscoreStrerror,
    CrtPerror,
    CrtWtoi,
    CrtWtoll,
    CrtWcstol,
    CrtWcstoul,
    CrtWcstoll,
    CrtWcstoull,
    CrtWcstod,
    CrtWcstof,
    CrtWtof,
    CrtSwscanf,
    CrtVswscanf,
    CrtStdioCommonVswscanf,
    CrtOpen,
    CrtWopen,
    CrtSopenS,
    CrtWsopenS,
    CrtCreat,
    CrtWcreat,
    CrtRead,
    CrtWrite,
    CrtClose,
    CrtLseek,
    CrtLseek64,
    CrtTell,
    CrtTell64,
    CrtEof,
    CrtFilelength,
    CrtFilelength64,
    CrtChsize,
    CrtChsizeS,
    CrtCommit,
    CrtDup,
    CrtDup2,
    CrtSetmode,
    CrtGetOsfhandle,
    CrtOpenOsfhandle,
    CrtFdopen,
    CrtWfdopen,
    CrtMemcpyS,
    CrtStrcpyS,
    CrtStrncpyS,
    CrtStrcatS,
    CrtStrncatS,
    CrtWcscpyS,
    CrtWcsncpyS,
    CrtWcscatS,
    CrtWcsncatS,
    CrtStrncat,
    CrtWcsncat,
    CrtStrspn,
    CrtStrcspn,
    CrtStrpbrk,
    CrtWcsspn,
    CrtWcscspn,
    CrtWcspbrk,
    CrtWcsicmp,
    CrtWcsnicmp,
    CrtIswalpha,
    CrtIswdigit,
    CrtIswalnum,
    CrtIswspace,
    CrtIswupper,
    CrtIswlower,
    CrtIswxdigit,
    CrtIswprint,
    CrtIswcntrl,
    CrtIswpunct,
    CrtIswgraph,
    CrtTowlower,
    CrtTowupper,
    CrtMktime64,
    CrtDifftime64,
    CrtStrftime,
    CrtWcsftime,
}

pub(super) enum ThunkOutcome {
    Continue,
    Exit(u32),
    RaiseException {
        code: u32,
        flags: u32,
        address: u64,
        params: Vec<u64>,
    },
    UnwindEx {
        target_frame: u64,
        target_ip: u64,
        exception_record: u64,
        return_value: u64,
        context_record: u64,
    },
    LoadLibrary {
        name: String,
        flags: u32,
    },
    FreeLibrary {
        handle: u64,
    },
    CallFlsCallback {
        callback: u64,
        value: u64,
    },
    RunCallbacks {
        callbacks: Vec<u64>,
        stop_on_nonzero: bool,
        exit_after: Option<u32>,
    },
    Qsort {
        base: u64,
        nmemb: u64,
        size: u64,
        compar: u64,
    },
    Bsearch {
        key: u64,
        base: u64,
        nmemb: u64,
        size: u64,
        compar: u64,
    },
    CreateThread {
        start: u64,
        param: u64,
        flags: u32,
        stack_size: u64,
        thread_id_ptr: u64,
    },
    ExitThread(u32),
    Wait {
        handles: Vec<u64>,
        wait_all: bool,
        timeout_ms: u32,
    },
    Sleep {
        milliseconds: u32,
    },
    SwitchToThread,
    EnterCriticalSection {
        cs_ptr: u64,
    },
    SleepCond {
        cv: u64,
        lock: super::lifecycle::CondLock,
        timeout_ms: u32,
    },
    AcquireSrw {
        lock: u64,
        exclusive: bool,
    },
    InitOnce {
        once: u64,
        func: u64,
        param: u64,
        context: u64,
    },
    WakeCond {
        cv: u64,
        all: bool,
    },
}

impl Thunk {
    pub(super) fn is_builtin_dll(dll_lower: &str) -> bool {
        canonical_builtin_dll(dll_lower).is_some()
    }

    pub(super) fn resolve(dll_lower: &str, name: &str) -> Option<Self> {
        let canonical = canonical_builtin_dll(dll_lower)?;
        if canonical == "vcruntime140.dll" {
            return Some(match name {
                "memcpy" => Self::CrtMemcpy,
                "memmove" => Self::CrtMemmove,
                "memset" => Self::CrtMemset,
                "memcmp" => Self::CrtMemcmp,
                "memchr" => Self::CrtMemchr,
                "strchr" => Self::CrtStrchr,
                "strrchr" => Self::CrtStrrchr,
                "strstr" => Self::CrtStrstr,
                "wcschr" => Self::CrtWcschr,
                "wcsrchr" => Self::CrtWcsrchr,
                "wcsstr" => Self::CrtWcsstr,
                "_setjmp" | "setjmp" | "__intrinsic_setjmp" | "__intrinsic_setjmpex" => {
                    Self::CrtSetjmp
                }
                "longjmp" => Self::CrtLongjmp,
                _ => return None,
            });
        }
        if canonical == "ucrtbase.dll" {
            return Some(match name {
                "malloc" => Self::CrtMalloc,
                "calloc" => Self::CrtCalloc,
                "realloc" => Self::CrtRealloc,
                "free" => Self::CrtFree,
                "_msize" => Self::CrtMsize,
                "memcpy" => Self::CrtMemcpy,
                "memmove" => Self::CrtMemmove,
                "memset" => Self::CrtMemset,
                "memcmp" => Self::CrtMemcmp,
                "memchr" => Self::CrtMemchr,
                "strlen" => Self::CrtStrlen,
                "strnlen" => Self::CrtStrnlen,
                "strcmp" => Self::CrtStrcmp,
                "strncmp" => Self::CrtStrncmp,
                "strchr" => Self::CrtStrchr,
                "strrchr" => Self::CrtStrrchr,
                "strcpy" => Self::CrtStrcpy,
                "strncpy" => Self::CrtStrncpy,
                "strcat" => Self::CrtStrcat,
                "strstr" => Self::CrtStrstr,
                "atoi" | "atol" => Self::CrtAtoi,
                "atoll" | "_atoi64" => Self::CrtAtoll,
                "strtol" => Self::CrtStrtol,
                "strtoul" => Self::CrtStrtoul,
                "strtoll" | "_strtoi64" => Self::CrtStrtoll,
                "strtoull" | "_strtoui64" => Self::CrtStrtoull,
                "wcslen" => Self::CrtWcslen,
                "wcscmp" => Self::CrtWcscmp,
                "__acrt_iob_func" => Self::CrtAcrtIobFunc,
                "__iob_func" => Self::CrtIobFunc,
                "fopen" => Self::CrtFopen,
                "fopen_s" => Self::CrtFopenS,
                "fclose" => Self::CrtFclose,
                "fread" => Self::CrtFread,
                "fwrite" => Self::CrtFwrite,
                "fputs" => Self::CrtFputs,
                "fputc" | "putc" => Self::CrtFputc,
                "fgetc" | "getc" => Self::CrtFgetc,
                "fgets" => Self::CrtFgets,
                "ungetc" => Self::CrtUngetc,
                "fseek" => Self::CrtFseek,
                "_fseeki64" => Self::CrtFseek64,
                "ftell" => Self::CrtFtell,
                "_ftelli64" => Self::CrtFtell64,
                "rewind" => Self::CrtRewind,
                "feof" => Self::CrtFeof,
                "ferror" => Self::CrtFerror,
                "clearerr" => Self::CrtClearerr,
                "setvbuf" => Self::CrtSetvbuf,
                "remove" => Self::CrtRemove,
                "rename" => Self::CrtRename,
                "puts" => Self::CrtPuts,
                "putchar" => Self::CrtPutchar,
                "fflush" => Self::CrtFflush,
                "__stdio_common_vfprintf" => Self::CrtStdioCommonVfprintf,
                "__stdio_common_vsprintf" => Self::CrtStdioCommonVsprintf,
                "printf" => Self::CrtPrintf,
                "fprintf" => Self::CrtFprintf,
                "sprintf" => Self::CrtSprintf,
                "snprintf" => Self::CrtSnprintf,
                "_snprintf" => Self::CrtLegacySnprintf,
                "vprintf" => Self::CrtVprintf,
                "vfprintf" => Self::CrtVfprintf,
                "vsprintf" => Self::CrtVsprintf,
                "vsnprintf" => Self::CrtVsnprintf,
                "_vsnprintf" => Self::CrtLegacyVsnprintf,
                "_errno" => Self::CrtErrno,
                "_configure_narrow_argv" => Self::CrtConfigureNarrowArgv,
                "_configure_wide_argv" => Self::CrtConfigureWideArgv,
                "_initialize_narrow_environment" => Self::CrtInitializeNarrowEnvironment,
                "_initialize_wide_environment" => Self::CrtInitializeWideEnvironment,
                "_get_initial_narrow_environment" => Self::CrtGetInitialNarrowEnvironment,
                "_get_initial_wide_environment" => Self::CrtGetInitialWideEnvironment,
                "__p___argc" => Self::CrtPArgc,
                "__p___argv" => Self::CrtPArgv,
                "__p___wargv" => Self::CrtPWargv,
                "_set_app_type" => Self::CrtSetAppType,
                "_set_fmode" => Self::CrtSetFmode,
                "_get_fmode" => Self::CrtGetFmode,
                "__setusermatherr" => Self::CrtSetUserMathErr,
                "_configthreadlocale" => Self::CrtConfigThreadLocale,
                "_set_new_mode" => Self::CrtSetNewMode,
                "_crt_atexit" | "atexit" => Self::CrtAtexit,
                "_initialize_onexit_table" => Self::CrtInitOnexitTable,
                "_register_onexit_function" => Self::CrtRegisterOnexitFunction,
                "_execute_onexit_table" => Self::CrtExecuteOnexitTable,
                "_initterm" => Self::CrtInitterm,
                "_initterm_e" => Self::CrtInittermE,
                "exit" => Self::CrtExit,
                "_exit" | "_Exit" => Self::CrtQuickExit,
                "abort" => Self::CrtAbort,
                "_cexit" => Self::CrtCexit,
                "_c_exit" => Self::CrtCExit,
                "sscanf" => Self::CrtSscanf,
                "vsscanf" => Self::CrtVsscanf,
                "__stdio_common_vsscanf" => Self::CrtStdioCommonVsscanf,
                "strtod" => Self::CrtStrtod,
                "strtof" => Self::CrtStrtof,
                "atof" => Self::CrtAtof,
                "qsort" => Self::CrtQsort,
                "bsearch" => Self::CrtBsearch,
                "_time64" | "time" => Self::CrtTime64,
                "_time32" => Self::CrtTime32,
                "clock" => Self::CrtClock,
                "_gmtime64_s" => Self::CrtGmtime64S,
                "_localtime64_s" => Self::CrtLocaltime64S,
                "getenv" => Self::CrtGetenv,
                "_putenv_s" => Self::CrtPutenvS,
                "isalpha" => Self::CrtIsalpha,
                "isdigit" => Self::CrtIsdigit,
                "isalnum" => Self::CrtIsalnum,
                "isspace" => Self::CrtIsspace,
                "isupper" => Self::CrtIsupper,
                "islower" => Self::CrtIslower,
                "isxdigit" => Self::CrtIsxdigit,
                "isprint" => Self::CrtIsprint,
                "iscntrl" => Self::CrtIscntrl,
                "ispunct" => Self::CrtIspunct,
                "isgraph" => Self::CrtIsgraph,
                "tolower" => Self::CrtTolower,
                "toupper" => Self::CrtToupper,
                "_stricmp" | "strcasecmp" => Self::CrtStricmp,
                "_strnicmp" | "strncasecmp" => Self::CrtStrnicmp,
                "_strdup" | "strdup" => Self::CrtStrdup,
                "wcscpy" => Self::CrtWcscpy,
                "wcsncpy" => Self::CrtWcsncpy,
                "wcscat" => Self::CrtWcscat,
                "wcschr" => Self::CrtWcschr,
                "wcsrchr" => Self::CrtWcsrchr,
                "wcsncmp" => Self::CrtWcsncmp,
                "wcsstr" => Self::CrtWcsstr,
                "_wcsdup" | "wcsdup" => Self::CrtWcsdup,
                "sin" => Self::CrtSin,
                "cos" => Self::CrtCos,
                "tan" => Self::CrtTan,
                "asin" => Self::CrtAsin,
                "acos" => Self::CrtAcos,
                "atan" => Self::CrtAtan,
                "atan2" => Self::CrtAtan2,
                "sinh" => Self::CrtSinh,
                "cosh" => Self::CrtCosh,
                "tanh" => Self::CrtTanh,
                "sqrt" => Self::CrtSqrt,
                "pow" => Self::CrtPow,
                "exp" => Self::CrtExp,
                "log" => Self::CrtLog,
                "log10" => Self::CrtLog10,
                "log2" => Self::CrtLog2,
                "floor" => Self::CrtFloor,
                "ceil" => Self::CrtCeil,
                "round" => Self::CrtRound,
                "trunc" => Self::CrtTrunc,
                "fabs" => Self::CrtFabs,
                "fmod" => Self::CrtFmod,
                "hypot" | "_hypot" => Self::CrtHypot,
                "ldexp" => Self::CrtLdexp,
                "frexp" => Self::CrtFrexp,
                "modf" => Self::CrtModf,
                "sinf" => Self::CrtSinf,
                "cosf" => Self::CrtCosf,
                "tanf" => Self::CrtTanf,
                "sqrtf" => Self::CrtSqrtf,
                "powf" => Self::CrtPowf,
                "expf" => Self::CrtExpf,
                "logf" => Self::CrtLogf,
                "log10f" => Self::CrtLog10f,
                "floorf" => Self::CrtFloorf,
                "ceilf" => Self::CrtCeilf,
                "fabsf" => Self::CrtFabsf,
                "fmodf" => Self::CrtFmodf,
                "atan2f" => Self::CrtAtan2f,
                "abs" | "labs" => Self::CrtAbs,
                "llabs" | "_abs64" => Self::CrtLlabs,
                "div" | "ldiv" => Self::CrtDiv,
                "srand" => Self::CrtSrand,
                "rand" => Self::CrtRand,
                "__stdio_common_vswprintf" => Self::CrtStdioCommonVswprintf,
                "__stdio_common_vfwprintf" => Self::CrtStdioCommonVfwprintf,
                "swprintf" => Self::CrtSwprintf,
                "_snwprintf" => Self::CrtSnwprintf,
                "vswprintf" => Self::CrtVswprintf,
                "_vsnwprintf" => Self::CrtVsnwprintf,
                "wprintf" => Self::CrtWprintf,
                "fwprintf" => Self::CrtFwprintf,
                "vwprintf" => Self::CrtVwprintf,
                "vfwprintf" => Self::CrtVfwprintf,
                "_wfopen" => Self::CrtWfopen,
                "_wfopen_s" => Self::CrtWfopenS,
                "_wremove" => Self::CrtWremove,
                "_wrename" => Self::CrtWrename,
                "fputws" => Self::CrtFputws,
                "fgetws" => Self::CrtFgetws,
                "fputwc" | "putwc" => Self::CrtFputwc,
                "putwchar" => Self::CrtPutwchar,
                "fgetwc" | "getwc" => Self::CrtFgetwc,
                "_findfirst64" => Self::CrtFindfirst64,
                "_findnext64" => Self::CrtFindnext64,
                "_findclose" => Self::CrtFindclose,
                "_findfirst64i32" => Self::CrtFindfirst64i32,
                "_findnext64i32" => Self::CrtFindnext64i32,
                "_setjmp" | "setjmp" | "__intrinsic_setjmp" | "__intrinsic_setjmpex" => {
                    Self::CrtSetjmp
                }
                "longjmp" => Self::CrtLongjmp,
                "_stat64" => Self::CrtStat64,
                "_stat64i32" => Self::CrtStat64i32,
                "_wstat64" => Self::CrtWstat64,
                "_wstat64i32" => Self::CrtWstat64i32,
                "_fstat64" => Self::CrtFstat64,
                "_fstat64i32" => Self::CrtFstat64i32,
                "_fileno" | "fileno" => Self::CrtFileno,
                "_isatty" | "isatty" => Self::CrtIsatty,
                "_access" | "access" => Self::CrtAccess,
                "_waccess" => Self::CrtWaccess,
                "_mkdir" | "mkdir" => Self::CrtMkdir,
                "_wmkdir" => Self::CrtWmkdir,
                "_rmdir" | "rmdir" => Self::CrtRmdir,
                "_wrmdir" => Self::CrtWrmdir,
                "_chdir" | "chdir" => Self::CrtChdir,
                "_wchdir" => Self::CrtWchdir,
                "_getcwd" | "getcwd" => Self::CrtGetcwd,
                "_wgetcwd" => Self::CrtWgetcwd,
                "_unlink" | "unlink" => Self::CrtUnlink,
                "_wunlink" => Self::CrtWunlink,
                "_fullpath" => Self::CrtFullpath,
                "_wfullpath" => Self::CrtWfullpath,
                "strtok" => Self::CrtStrtok,
                "strtok_s" => Self::CrtStrtokS,
                "wcstok" | "wcstok_s" => Self::CrtWcstok,
                "strerror" => Self::CrtStrerror,
                "strerror_s" => Self::CrtStrerrorS,
                "_strerror" => Self::CrtUnderscoreStrerror,
                "perror" => Self::CrtPerror,
                "_wtoi" | "_wtol" => Self::CrtWtoi,
                "_wtoll" | "_wtoi64" => Self::CrtWtoll,
                "wcstol" => Self::CrtWcstol,
                "wcstoul" => Self::CrtWcstoul,
                "wcstoll" | "_wcstoi64" => Self::CrtWcstoll,
                "wcstoull" | "_wcstoui64" => Self::CrtWcstoull,
                "wcstod" => Self::CrtWcstod,
                "wcstof" => Self::CrtWcstof,
                "_wtof" => Self::CrtWtof,
                "swscanf" => Self::CrtSwscanf,
                "vswscanf" => Self::CrtVswscanf,
                "__stdio_common_vswscanf" => Self::CrtStdioCommonVswscanf,
                "_open" | "open" => Self::CrtOpen,
                "_wopen" => Self::CrtWopen,
                "_sopen_s" => Self::CrtSopenS,
                "_wsopen_s" => Self::CrtWsopenS,
                "_creat" | "creat" => Self::CrtCreat,
                "_wcreat" => Self::CrtWcreat,
                "_read" | "read" => Self::CrtRead,
                "_write" | "write" => Self::CrtWrite,
                "_close" | "close" => Self::CrtClose,
                "_lseek" | "lseek" => Self::CrtLseek,
                "_lseeki64" => Self::CrtLseek64,
                "_tell" => Self::CrtTell,
                "_telli64" => Self::CrtTell64,
                "_eof" => Self::CrtEof,
                "_filelength" => Self::CrtFilelength,
                "_filelengthi64" => Self::CrtFilelength64,
                "_chsize" => Self::CrtChsize,
                "_chsize_s" => Self::CrtChsizeS,
                "_commit" => Self::CrtCommit,
                "_dup" | "dup" => Self::CrtDup,
                "_dup2" | "dup2" => Self::CrtDup2,
                "_setmode" | "setmode" => Self::CrtSetmode,
                "_get_osfhandle" => Self::CrtGetOsfhandle,
                "_open_osfhandle" => Self::CrtOpenOsfhandle,
                "_fdopen" | "fdopen" => Self::CrtFdopen,
                "_wfdopen" => Self::CrtWfdopen,
                "memcpy_s" | "memmove_s" => Self::CrtMemcpyS,
                "strcpy_s" => Self::CrtStrcpyS,
                "strncpy_s" => Self::CrtStrncpyS,
                "strcat_s" => Self::CrtStrcatS,
                "strncat_s" => Self::CrtStrncatS,
                "wcscpy_s" => Self::CrtWcscpyS,
                "wcsncpy_s" => Self::CrtWcsncpyS,
                "wcscat_s" => Self::CrtWcscatS,
                "wcsncat_s" => Self::CrtWcsncatS,
                "strncat" => Self::CrtStrncat,
                "wcsncat" => Self::CrtWcsncat,
                "strspn" => Self::CrtStrspn,
                "strcspn" => Self::CrtStrcspn,
                "strpbrk" => Self::CrtStrpbrk,
                "wcsspn" => Self::CrtWcsspn,
                "wcscspn" => Self::CrtWcscspn,
                "wcspbrk" => Self::CrtWcspbrk,
                "_wcsicmp" | "wcscasecmp" => Self::CrtWcsicmp,
                "_wcsnicmp" | "wcsncasecmp" => Self::CrtWcsnicmp,
                "iswalpha" => Self::CrtIswalpha,
                "iswdigit" => Self::CrtIswdigit,
                "iswalnum" => Self::CrtIswalnum,
                "iswspace" => Self::CrtIswspace,
                "iswupper" => Self::CrtIswupper,
                "iswlower" => Self::CrtIswlower,
                "iswxdigit" => Self::CrtIswxdigit,
                "iswprint" => Self::CrtIswprint,
                "iswcntrl" => Self::CrtIswcntrl,
                "iswpunct" => Self::CrtIswpunct,
                "iswgraph" => Self::CrtIswgraph,
                "towlower" => Self::CrtTowlower,
                "towupper" => Self::CrtTowupper,
                "_mktime64" | "mktime" | "_mkgmtime64" => Self::CrtMktime64,
                "_difftime64" | "difftime" => Self::CrtDifftime64,
                "strftime" => Self::CrtStrftime,
                "wcsftime" => Self::CrtWcsftime,
                "_beginthreadex" => Self::BeginThreadEx,
                "_endthreadex" => Self::EndThreadEx,
                _ => return None,
            });
        }
        if let Some(rtl) = match name {
            "RtlLookupFunctionEntry" => Some(Self::RtlLookupFunctionEntry),
            "RtlVirtualUnwind" => Some(Self::RtlVirtualUnwind),
            "RtlCaptureContext" => Some(Self::RtlCaptureContext),
            "RtlRestoreContext" => Some(Self::RtlRestoreContext),
            "RtlAddFunctionTable" => Some(Self::RtlAddFunctionTable),
            "RtlDeleteFunctionTable" => Some(Self::RtlDeleteFunctionTable),
            "RtlUnwindEx" => Some(Self::RtlUnwindEx),
            "RtlUnwind" => Some(Self::RtlUnwind),
            "RtlAddVectoredExceptionHandler" => Some(Self::AddVectoredExceptionHandler),
            "RtlRemoveVectoredExceptionHandler" => Some(Self::RemoveVectoredExceptionHandler),
            "RtlAddVectoredContinueHandler" => Some(Self::AddVectoredContinueHandler),
            "RtlRemoveVectoredContinueHandler" => Some(Self::RemoveVectoredContinueHandler),
            "RtlInitializeConditionVariable" => Some(Self::InitializeConditionVariable),
            "RtlSleepConditionVariableCS" => Some(Self::SleepConditionVariableCS),
            "RtlSleepConditionVariableSRW" => Some(Self::SleepConditionVariableSRW),
            "RtlWakeConditionVariable" => Some(Self::WakeConditionVariable),
            "RtlWakeAllConditionVariable" => Some(Self::WakeAllConditionVariable),
            "RtlInitializeSRWLock" => Some(Self::InitializeSRWLock),
            "RtlAcquireSRWLockExclusive" => Some(Self::AcquireSRWLockExclusive),
            "RtlAcquireSRWLockShared" => Some(Self::AcquireSRWLockShared),
            "RtlReleaseSRWLockExclusive" => Some(Self::ReleaseSRWLockExclusive),
            "RtlReleaseSRWLockShared" => Some(Self::ReleaseSRWLockShared),
            "RtlTryAcquireSRWLockExclusive" => Some(Self::TryAcquireSRWLockExclusive),
            "RtlTryAcquireSRWLockShared" => Some(Self::TryAcquireSRWLockShared),
            "RtlInitOnceExecuteOnce" | "InitOnceExecuteOnce" => Some(Self::InitOnceExecuteOnce),
            _ => None,
        } {
            return Some(rtl);
        }
        if canonical != "kernel32.dll" {
            return None;
        }
        Some(match name {
            "ExitProcess" => Self::ExitProcess,
            "GetCurrentProcessId" => Self::GetCurrentProcessId,
            "GetCurrentThreadId" => Self::GetCurrentThreadId,
            "GetCurrentProcess" => Self::GetCurrentProcess,
            "GetCurrentThread" => Self::GetCurrentThread,
            "GetLastError" => Self::GetLastError,
            "SetLastError" => Self::SetLastError,
            "GetStdHandle" => Self::GetStdHandle,
            "WriteFile" => Self::WriteFile,
            "GetModuleHandleA" => Self::GetModuleHandleA,
            "GetModuleHandleW" => Self::GetModuleHandleW,
            "LoadLibraryA" => Self::LoadLibraryA,
            "LoadLibraryW" => Self::LoadLibraryW,
            "LoadLibraryExA" => Self::LoadLibraryExA,
            "LoadLibraryExW" => Self::LoadLibraryExW,
            "GetProcAddress" => Self::GetProcAddress,
            "FreeLibrary" => Self::FreeLibrary,
            "GetProcessHeap" => Self::GetProcessHeap,
            "HeapAlloc" => Self::HeapAlloc,
            "HeapReAlloc" => Self::HeapReAlloc,
            "HeapFree" => Self::HeapFree,
            "HeapSize" => Self::HeapSize,
            "VirtualAlloc" => Self::VirtualAlloc,
            "VirtualFree" => Self::VirtualFree,
            "VirtualProtect" => Self::VirtualProtect,
            "TlsAlloc" => Self::TlsAlloc,
            "TlsGetValue" => Self::TlsGetValue,
            "TlsSetValue" => Self::TlsSetValue,
            "TlsFree" => Self::TlsFree,
            "FlsAlloc" => Self::FlsAlloc,
            "FlsGetValue" => Self::FlsGetValue,
            "FlsSetValue" => Self::FlsSetValue,
            "FlsFree" => Self::FlsFree,
            "InitializeCriticalSection" => Self::InitializeCriticalSection,
            "InitializeCriticalSectionAndSpinCount" => Self::InitializeCriticalSectionAndSpinCount,
            "InitializeCriticalSectionEx" => Self::InitializeCriticalSectionEx,
            "EnterCriticalSection" => Self::EnterCriticalSection,
            "TryEnterCriticalSection" => Self::TryEnterCriticalSection,
            "LeaveCriticalSection" => Self::LeaveCriticalSection,
            "DeleteCriticalSection" => Self::DeleteCriticalSection,
            "GetCommandLineA" => Self::GetCommandLineA,
            "GetCommandLineW" => Self::GetCommandLineW,
            "GetEnvironmentStrings" | "GetEnvironmentStringsA" => Self::GetEnvironmentStrings,
            "GetEnvironmentStringsW" => Self::GetEnvironmentStringsW,
            "FreeEnvironmentStringsA" => Self::FreeEnvironmentStringsA,
            "FreeEnvironmentStringsW" => Self::FreeEnvironmentStringsW,
            "GetModuleFileNameA" => Self::GetModuleFileNameA,
            "GetModuleFileNameW" => Self::GetModuleFileNameW,
            "GetStartupInfoA" => Self::GetStartupInfoA,
            "GetStartupInfoW" => Self::GetStartupInfoW,
            "EncodePointer" => Self::EncodePointer,
            "DecodePointer" => Self::DecodePointer,
            "GetSystemTimeAsFileTime" => Self::GetSystemTimeAsFileTime,
            "GetTickCount" => Self::GetTickCount,
            "GetTickCount64" => Self::GetTickCount64,
            "IsDebuggerPresent" => Self::IsDebuggerPresent,
            "GetACP" => Self::GetACP,
            "GetFileType" => Self::GetFileType,
            "CloseHandle" => Self::CloseHandle,
            "SetStdHandle" => Self::SetStdHandle,
            "GetConsoleMode" => Self::GetConsoleMode,
            "WriteConsoleA" => Self::WriteConsoleA,
            "WriteConsoleW" => Self::WriteConsoleW,
            "FlushFileBuffers" => Self::FlushFileBuffers,
            "ReadFile" => Self::ReadFile,
            "CreateFileA" => Self::CreateFileA,
            "CreateFileW" => Self::CreateFileW,
            "SetFilePointerEx" => Self::SetFilePointerEx,
            "GetFileSizeEx" => Self::GetFileSizeEx,
            "SetEndOfFile" => Self::SetEndOfFile,
            "DeleteFileA" => Self::DeleteFileA,
            "DeleteFileW" => Self::DeleteFileW,
            "GetFileAttributesA" => Self::GetFileAttributesA,
            "GetFileAttributesW" => Self::GetFileAttributesW,
            "CreateDirectoryA" => Self::CreateDirectoryA,
            "CreateDirectoryW" => Self::CreateDirectoryW,
            "GetCurrentDirectoryA" => Self::GetCurrentDirectoryA,
            "GetCurrentDirectoryW" => Self::GetCurrentDirectoryW,
            "SetCurrentDirectoryA" => Self::SetCurrentDirectoryA,
            "SetCurrentDirectoryW" => Self::SetCurrentDirectoryW,
            "GetFullPathNameA" => Self::GetFullPathNameA,
            "GetFullPathNameW" => Self::GetFullPathNameW,
            "FindFirstFileA" => Self::FindFirstFileA,
            "FindFirstFileW" => Self::FindFirstFileW,
            "FindNextFileA" => Self::FindNextFileA,
            "FindNextFileW" => Self::FindNextFileW,
            "FindClose" => Self::FindClose,
            "RemoveDirectoryA" => Self::RemoveDirectoryA,
            "RemoveDirectoryW" => Self::RemoveDirectoryW,
            "MoveFileA" => Self::MoveFileA,
            "MoveFileW" => Self::MoveFileW,
            "MoveFileExA" => Self::MoveFileExA,
            "MoveFileExW" => Self::MoveFileExW,
            "GetFileInformationByHandle" => Self::GetFileInformationByHandle,
            "GetTempPathA" => Self::GetTempPathA,
            "GetTempPathW" => Self::GetTempPathW,
            "CopyFileA" => Self::CopyFileA,
            "CopyFileW" => Self::CopyFileW,
            "SetFileAttributesA" => Self::SetFileAttributesA,
            "SetFileAttributesW" => Self::SetFileAttributesW,
            "GetFileAttributesExA" => Self::GetFileAttributesExA,
            "GetFileAttributesExW" => Self::GetFileAttributesExW,
            "GetFileTime" => Self::GetFileTime,
            "SetFileTime" => Self::SetFileTime,
            "GetTempFileNameA" => Self::GetTempFileNameA,
            "GetTempFileNameW" => Self::GetTempFileNameW,
            "CreateEventA" => Self::CreateEventA,
            "CreateEventW" => Self::CreateEventW,
            "SetEvent" => Self::SetEvent,
            "ResetEvent" => Self::ResetEvent,
            "WaitForSingleObject" => Self::WaitForSingleObject,
            "Sleep" => Self::Sleep,
            "GetSystemTime" => Self::GetSystemTime,
            "GetLocalTime" => Self::GetLocalTime,
            "CreateFileMappingA" => Self::CreateFileMappingA,
            "CreateFileMappingW" => Self::CreateFileMappingW,
            "MapViewOfFile" => Self::MapViewOfFile,
            "UnmapViewOfFile" => Self::UnmapViewOfFile,
            "FlushViewOfFile" => Self::FlushViewOfFile,
            "CreateMutexA" => Self::CreateMutexA,
            "CreateMutexW" => Self::CreateMutexW,
            "ReleaseMutex" => Self::ReleaseMutex,
            "CreateSemaphoreA" => Self::CreateSemaphoreA,
            "CreateSemaphoreW" => Self::CreateSemaphoreW,
            "ReleaseSemaphore" => Self::ReleaseSemaphore,
            "WaitForMultipleObjects" => Self::WaitForMultipleObjects,
            "GetSystemInfo" => Self::GetSystemInfo,
            "GetNativeSystemInfo" => Self::GetNativeSystemInfo,
            "GetEnvironmentVariableA" => Self::GetEnvironmentVariableA,
            "GetEnvironmentVariableW" => Self::GetEnvironmentVariableW,
            "SetEnvironmentVariableA" => Self::SetEnvironmentVariableA,
            "SetEnvironmentVariableW" => Self::SetEnvironmentVariableW,
            "ExpandEnvironmentStringsA" => Self::ExpandEnvironmentStringsA,
            "ExpandEnvironmentStringsW" => Self::ExpandEnvironmentStringsW,
            "GetVersionExA" => Self::GetVersionExA,
            "GetVersionExW" => Self::GetVersionExW,
            "GetUserDefaultLCID" => Self::GetUserDefaultLCID,
            "GetLocaleInfoA" => Self::GetLocaleInfoA,
            "GetLocaleInfoW" => Self::GetLocaleInfoW,
            "DuplicateHandle" => Self::DuplicateHandle,
            "LockFile" => Self::LockFile,
            "UnlockFile" => Self::UnlockFile,
            "LockFileEx" => Self::LockFileEx,
            "UnlockFileEx" => Self::UnlockFileEx,
            "SetConsoleMode" => Self::SetConsoleMode,
            "GetCPInfo" => Self::GetCPInfo,
            "MultiByteToWideChar" => Self::MultiByteToWideChar,
            "WideCharToMultiByte" => Self::WideCharToMultiByte,
            "GetStringTypeW" => Self::GetStringTypeW,
            "QueryPerformanceFrequency" => Self::QueryPerformanceFrequency,
            "QueryPerformanceCounter" => Self::QueryPerformanceCounter,
            "IsProcessorFeaturePresent" => Self::IsProcessorFeaturePresent,
            "SetUnhandledExceptionFilter" => Self::SetUnhandledExceptionFilter,
            "UnhandledExceptionFilter" => Self::UnhandledExceptionFilter,
            "RaiseException" => Self::RaiseException,
            "CreateThread" => Self::CreateThread,
            "CreateRemoteThread" => Self::CreateRemoteThread,
            "ExitThread" => Self::ExitThread,
            "TerminateThread" => Self::TerminateThread,
            "GetExitCodeThread" => Self::GetExitCodeThread,
            "SuspendThread" => Self::SuspendThread,
            "ResumeThread" => Self::ResumeThread,
            "SwitchToThread" => Self::SwitchToThread,
            "OpenThread" => Self::OpenThread,
            "GetThreadId" => Self::GetThreadId,
            "TerminateProcess" => Self::TerminateProcess,
            "GetExitCodeProcess" => Self::GetExitCodeProcess,
            "VirtualQuery" => Self::VirtualQuery,
            "GetModuleHandleExW" => Self::GetModuleHandleExW,
            "DisableThreadLibraryCalls" => Self::DisableThreadLibraryCalls,
            "AddVectoredExceptionHandler" => Self::AddVectoredExceptionHandler,
            "RemoveVectoredExceptionHandler" => Self::RemoveVectoredExceptionHandler,
            "AddVectoredContinueHandler" => Self::AddVectoredContinueHandler,
            "RemoveVectoredContinueHandler" => Self::RemoveVectoredContinueHandler,
            "InitializeConditionVariable" => Self::InitializeConditionVariable,
            "SleepConditionVariableCS" => Self::SleepConditionVariableCS,
            "SleepConditionVariableSRW" => Self::SleepConditionVariableSRW,
            "WakeConditionVariable" => Self::WakeConditionVariable,
            "WakeAllConditionVariable" => Self::WakeAllConditionVariable,
            "InitializeSRWLock" => Self::InitializeSRWLock,
            "AcquireSRWLockExclusive" => Self::AcquireSRWLockExclusive,
            "AcquireSRWLockShared" => Self::AcquireSRWLockShared,
            "ReleaseSRWLockExclusive" => Self::ReleaseSRWLockExclusive,
            "ReleaseSRWLockShared" => Self::ReleaseSRWLockShared,
            "TryAcquireSRWLockExclusive" => Self::TryAcquireSRWLockExclusive,
            "TryAcquireSRWLockShared" => Self::TryAcquireSRWLockShared,
            "InitOnceExecuteOnce" => Self::InitOnceExecuteOnce,
            _ => return None,
        })
    }
}

pub(super) struct ThunkTable {
    base: u64,
    slots: Vec<Thunk>,
    by_thunk: HashMap<Thunk, u64>,
}

impl ThunkTable {
    pub(super) fn new(base: u64) -> Self {
        Self {
            base,
            slots: Vec::new(),
            by_thunk: HashMap::new(),
        }
    }

    pub(super) fn register(&mut self, thunk: Thunk) -> io::Result<u64> {
        if let Some(&va) = self.by_thunk.get(&thunk) {
            return Ok(va);
        }
        let index = self.slots.len() as u64;
        if index * 8 >= PAGE {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "AMD64 builtin thunk table exhausted",
            ));
        }
        let va = self.base + index * 8;
        self.slots.push(thunk);
        self.by_thunk.insert(thunk, va);
        Ok(va)
    }

    pub(super) fn lookup(&self, rip: u64) -> Option<Thunk> {
        let offset = rip.checked_sub(self.base)?;
        if offset >= PAGE || !offset.is_multiple_of(8) {
            return None;
        }
        self.slots.get((offset / 8) as usize).copied()
    }
}

struct OpenFile {
    file: File,
    readable: bool,
    writable: bool,
    append: bool,
    pos: u64,
    size: u64,
    ctime: u64,
    atime: u64,
    mtime: u64,
}

#[derive(Clone)]
struct FindEntry {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: u64,
}

struct FindState {
    entries: Vec<FindEntry>,
    cursor: usize,
}

#[derive(Clone)]
struct EventState {
    manual_reset: bool,
    signaled: bool,
    name: Option<String>,
}

#[derive(Clone)]
struct FileMapping {
    backing_file: Option<u64>,
    size: u64,
    writable: bool,
    name: Option<String>,
    anon_data: Vec<u8>,
}

#[derive(Clone, Copy)]
struct MappedView {
    mapping: u64,
    backing_file: Option<u64>,
    file_offset: u64,
    view_size: u64,
    mapped_size: u64,
    writable: bool,
}

#[derive(Clone)]
struct MutexState {
    lock_count: u32,
    owner: u32,
    name: Option<String>,
}

#[derive(Clone)]
pub(super) struct ThreadRec {
    pub(super) id: u32,
    pub(super) handle: u64,
    pub(super) exited: bool,
    pub(super) exit_code: u32,
    pub(super) suspend: u32,
}

#[derive(Clone)]
struct SemaphoreState {
    count: i32,
    max_count: i32,
    name: Option<String>,
}

struct FileLock {
    handle: u64,
    start: u64,
    end: u64,
    exclusive: bool,
}

pub(super) struct Kernel32Host {
    pub(super) exe_base: u64,
    pub(super) teb_base: u64,
    pub(super) current_thread_id: u32,
    pub(super) module_limit: u64,
    app_dir: Option<PathBuf>,
    cwd: Vec<String>,
    files: HashMap<u64, OpenFile>,
    next_file_handle: u64,
    finds: HashMap<u64, FindState>,
    next_find_handle: u64,
    events: HashMap<u64, EventState>,
    next_event_handle: u64,
    mappings: HashMap<u64, FileMapping>,
    next_mapping_handle: u64,
    mapped_views: HashMap<u64, MappedView>,
    mutexes: HashMap<u64, MutexState>,
    next_mutex_handle: u64,
    semaphores: HashMap<u64, SemaphoreState>,
    next_semaphore_handle: u64,
    threads: Vec<ThreadRec>,
    next_thread_id: u32,
    next_thread_handle: u64,
    tls_allocated: [bool; 64],
    thread_tls: HashMap<u32, [u64; 64]>,
    fls_callbacks: [Option<u64>; 128],
    thread_fls: HashMap<u32, [u64; 128]>,
    env_vars: HashMap<String, String>,
    file_locks: Vec<FileLock>,
    console_modes: [u32; 3],
    next_temp_id: u16,
    sleep_offset_ms: u64,
    pub(super) modules: Vec<LoadedModule>,
    pub(super) occupied: Vec<Range<u64>>,
    pub(super) total_mapped: u64,
    virtual_allocs: HashMap<u64, u64>,
    heap_allocs: HashMap<u64, u64>,
    heap_cursor: u64,
    heap_end: u64,
    std_handles: [u64; 3],
    crt_strings_page: u64,
    crt_state_page: u64,
    crt_fmode: u32,
    crt_rand_state: u32,
    crt_stdin_eof: bool,
    crt_streams: HashMap<u64, crt::CrtStream>,
    crt_fds: HashMap<i32, crt_fd::CrtFd>,
    crt_stdio_modes: [i32; 3],
    next_crt_fd: i32,
    crt_strtok_pos: u64,
    crt_strerror_cache: HashMap<i32, u64>,
    crt_env_cache: HashMap<String, (String, u64)>,
    atexit_handlers: Vec<u64>,
    onexit_tables: HashMap<u64, Vec<u64>>,
    started: Instant,
    pub(super) pdata: FunctionTableRegistry,
    pub(super) unhandled_filter: u64,
    pub(super) exception_scratch: u64,
    pub(super) exe_size: u64,
    pub(super) thunk_base: u64,
    veh: Vec<VectoredHandler>,
    next_veh_handle: u64,
    srw: HashMap<u64, SrwState>,
    once: HashMap<u64, OnceState>,
}

#[derive(Clone, Copy)]
struct VectoredHandler {
    handle: u64,
    func: u64,
    continue_handler: bool,
}

#[derive(Clone, Copy, Default)]
struct SrwState {
    exclusive: u32,
    shared: u32,
}

#[derive(Clone, Copy)]
enum OnceState {
    Running(u32),
    Done(u64),
}

impl Kernel32Host {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        exe_base: u64,
        teb_base: u64,
        module_limit: u64,
        app_dir: Option<PathBuf>,
        modules: Vec<LoadedModule>,
        occupied: Vec<Range<u64>>,
        total_mapped: u64,
        started: Instant,
        pdata: FunctionTableRegistry,
    ) -> Self {
        Self {
            exe_base,
            teb_base,
            current_thread_id: 1,
            module_limit,
            app_dir,
            cwd: Vec::new(),
            files: HashMap::new(),
            next_file_handle: FIRST_FILE_HANDLE,
            finds: HashMap::new(),
            next_find_handle: FIRST_FIND_HANDLE,
            events: HashMap::new(),
            next_event_handle: FIRST_EVENT_HANDLE,
            mappings: HashMap::new(),
            next_mapping_handle: FIRST_MAPPING_HANDLE,
            mapped_views: HashMap::new(),
            mutexes: HashMap::new(),
            next_mutex_handle: FIRST_MUTEX_HANDLE,
            semaphores: HashMap::new(),
            next_semaphore_handle: FIRST_SEMAPHORE_HANDLE,
            threads: vec![ThreadRec {
                id: 1,
                handle: u64::MAX - 1,
                exited: false,
                exit_code: STILL_ACTIVE,
                suspend: 0,
            }],
            next_thread_id: 2,
            next_thread_handle: FIRST_THREAD_HANDLE,
            tls_allocated: [false; 64],
            thread_tls: HashMap::from([(1, [0; 64])]),
            fls_callbacks: [None; 128],
            thread_fls: HashMap::from([(1, [0; 128])]),
            env_vars: sys::default_env_vars(),
            file_locks: Vec::new(),
            console_modes: [0x0007, 0x0003, 0x0003],
            next_temp_id: 1,
            sleep_offset_ms: 0,
            modules,
            occupied,
            total_mapped,
            virtual_allocs: HashMap::new(),
            heap_allocs: HashMap::new(),
            heap_cursor: 0,
            heap_end: 0,
            std_handles: [HANDLE_STDIN, HANDLE_STDOUT, HANDLE_STDERR],
            crt_strings_page: 0,
            crt_state_page: 0,
            crt_fmode: 0x4000,
            crt_rand_state: 1,
            crt_stdin_eof: false,
            crt_streams: HashMap::new(),
            crt_fds: HashMap::new(),
            crt_stdio_modes: [0x4000; 3],
            next_crt_fd: 3,
            crt_strtok_pos: 0,
            crt_strerror_cache: HashMap::new(),
            crt_env_cache: HashMap::new(),
            atexit_handlers: Vec::new(),
            onexit_tables: HashMap::new(),
            started,
            pdata,
            unhandled_filter: 0,
            exception_scratch: 0,
            exe_size: 0,
            thunk_base: 0,
            veh: Vec::new(),
            next_veh_handle: 0x0008_0000,
            srw: HashMap::new(),
            once: HashMap::new(),
        }
    }

    pub(super) fn set_last_error(
        &self,
        memory: &mut GuestAddressSpace,
        code: u32,
    ) -> io::Result<()> {
        write_u32(memory, self.teb_base + 0x68, code)
    }

    pub(super) fn dispatch(
        &mut self,
        thunk: Thunk,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        thunks: &mut ThunkTable,
    ) -> io::Result<ThunkOutcome> {
        let a1 = state.regs[RCX];
        if thunk == Thunk::ExitProcess {
            return Ok(ThunkOutcome::Exit(a1 as u32));
        }
        let old_rsp = state.regs[RSP];
        let ret_addr = read_u64(memory, old_rsp)?;
        if !is_canonical(ret_addr) {
            return Err(runtime_error("non-canonical thunk return address"));
        }
        let a2 = state.regs[RDX];
        let a3 = state.regs[R8];
        let a4 = state.regs[R9];

        let ret_val = match thunk {
            Thunk::ExitProcess => unreachable!(),
            Thunk::GetCurrentProcessId => 1,
            Thunk::GetCurrentThreadId => u64::from(self.current_thread_id),
            Thunk::GetCurrentProcess => u64::MAX,
            Thunk::GetCurrentThread => u64::MAX - 1,
            Thunk::GetLastError => u64::from(read_u32(memory, self.teb_base + 0x68)?),
            Thunk::SetLastError => {
                write_u32(memory, self.teb_base + 0x68, a1 as u32)?;
                0
            }
            Thunk::GetStdHandle => match a1 as u32 {
                STD_INPUT_HANDLE => self.std_handles[0],
                STD_OUTPUT_HANDLE => self.std_handles[1],
                STD_ERROR_HANDLE => self.std_handles[2],
                _ => {
                    write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_HANDLE)?;
                    INVALID_HANDLE_VALUE
                }
            },
            Thunk::WriteFile => {
                let overlapped = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.write_file(memory, a1, a2, a3 as u32, a4, overlapped)?
            }
            Thunk::GetModuleHandleA => self.get_module_handle(memory, a1, false)?,
            Thunk::GetModuleHandleW => self.get_module_handle(memory, a1, true)?,
            Thunk::LoadLibraryA | Thunk::LoadLibraryW => {
                if a1 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    let name = if thunk == Thunk::LoadLibraryW {
                        read_utf16_z(memory, a1, 260)?
                    } else {
                        read_ascii_z(memory, a1, 260)?
                    };
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::LoadLibrary { name, flags: 0 });
                }
            }
            Thunk::LoadLibraryExA | Thunk::LoadLibraryExW => {
                if a1 == 0 || a2 != 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    let name = if thunk == Thunk::LoadLibraryExW {
                        read_utf16_z(memory, a1, 260)?
                    } else {
                        read_ascii_z(memory, a1, 260)?
                    };
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::LoadLibrary {
                        name,
                        flags: a3 as u32,
                    });
                }
            }
            Thunk::GetProcAddress => self.get_proc_address(memory, thunks, a1, a2)?,
            Thunk::FreeLibrary => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::FreeLibrary { handle: a1 });
            }
            Thunk::GetProcessHeap => PROCESS_HEAP_HANDLE,
            Thunk::HeapAlloc => self.heap_alloc(memory, a1, a2 as u32, a3)?,
            Thunk::HeapReAlloc => self.heap_realloc(memory, a1, a2 as u32, a3, a4)?,
            Thunk::HeapFree => self.heap_free(memory, a1, a3)?,
            Thunk::HeapSize => self.heap_size(a1, a3),
            Thunk::VirtualAlloc => self.virtual_alloc(memory, a1, a2, a3 as u32, a4 as u32)?,
            Thunk::VirtualFree => self.virtual_free(memory, a1, a2, a3 as u32)?,
            Thunk::VirtualProtect => self.virtual_protect(memory, a1, a2, a3 as u32, a4)?,
            Thunk::TlsAlloc => self.tls_alloc(memory)?,
            Thunk::TlsGetValue => self.tls_get(memory, a1 as u32)?,
            Thunk::TlsSetValue => self.tls_set(memory, a1 as u32, a2)?,
            Thunk::TlsFree => self.tls_free(memory, a1 as u32)?,
            Thunk::FlsAlloc => self.fls_alloc(memory, a1)?,
            Thunk::FlsGetValue => self.fls_get(memory, a1 as u32)?,
            Thunk::FlsSetValue => self.fls_set(memory, a1 as u32, a2)?,
            Thunk::FlsFree => {
                if let Some((callback, value)) = self.fls_free(memory, a1 as u32)? {
                    if callback != 0 && value != 0 {
                        state.regs[RSP] = old_rsp.wrapping_add(8);
                        state.rip = ret_addr;
                        return Ok(ThunkOutcome::CallFlsCallback { callback, value });
                    }
                    1
                } else {
                    0
                }
            }
            Thunk::InitializeCriticalSection => {
                self.init_critical_section(memory, a1, 0)?;
                0
            }
            Thunk::InitializeCriticalSectionAndSpinCount | Thunk::InitializeCriticalSectionEx => {
                self.init_critical_section(memory, a1, a2 as u32)?
            }
            Thunk::EnterCriticalSection => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::EnterCriticalSection { cs_ptr: a1 });
            }
            Thunk::TryEnterCriticalSection => self.try_enter_critical_section(memory, a1)?,
            Thunk::LeaveCriticalSection => {
                self.leave_critical_section(memory, a1)?;
                0
            }
            Thunk::DeleteCriticalSection => {
                self.delete_critical_section(memory, a1)?;
                0
            }
            Thunk::GetCommandLineA => self.ensure_crt_strings(memory)?,
            Thunk::GetCommandLineW => self.ensure_crt_strings(memory)? + 0x100,
            Thunk::GetEnvironmentStrings => self.ensure_crt_strings(memory)? + 0x300,
            Thunk::GetEnvironmentStringsW => self.ensure_crt_strings(memory)? + 0x310,
            Thunk::FreeEnvironmentStringsA | Thunk::FreeEnvironmentStringsW => {
                if a1 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    1
                }
            }
            Thunk::GetModuleFileNameA => {
                self.get_module_file_name(memory, a1, a2, a3 as u32, false)?
            }
            Thunk::GetModuleFileNameW => {
                self.get_module_file_name(memory, a1, a2, a3 as u32, true)?
            }
            Thunk::GetStartupInfoA | Thunk::GetStartupInfoW => {
                if a1 != 0 {
                    let mut buf = [0u8; 104];
                    buf[..4].copy_from_slice(&104u32.to_le_bytes());
                    memory.write(a1, &buf).map_err(runtime_error)?;
                }
                0
            }
            Thunk::EncodePointer | Thunk::DecodePointer => a1 ^ POINTER_COOKIE,
            Thunk::GetSystemTimeAsFileTime => {
                if a1 != 0 {
                    let nanos = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos();
                    let filetime = FILETIME_UNIX_EPOCH_OFFSET.saturating_add((nanos / 100) as u64);
                    write_u64(memory, a1, filetime)?;
                }
                0
            }
            Thunk::GetTickCount => {
                let ms = (self.started.elapsed().as_millis() as u64)
                    .saturating_add(self.sleep_offset_ms);
                u64::from(ms as u32)
            }
            Thunk::GetTickCount64 => {
                (self.started.elapsed().as_millis() as u64).saturating_add(self.sleep_offset_ms)
            }
            Thunk::IsDebuggerPresent => 0,
            Thunk::GetACP => 65001,
            Thunk::GetFileType => {
                if matches!(a1, HANDLE_STDIN | HANDLE_STDOUT | HANDLE_STDERR) {
                    FILE_TYPE_CHAR
                } else if self.files.contains_key(&a1) {
                    FILE_TYPE_DISK
                } else {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    0
                }
            }
            Thunk::CloseHandle => {
                if self.files.remove(&a1).is_some() {
                    self.file_locks.retain(|l| l.handle != a1);
                    1
                } else if matches!(a1, HANDLE_STDIN | HANDLE_STDOUT | HANDLE_STDERR)
                    || self.events.remove(&a1).is_some()
                    || self.mappings.remove(&a1).is_some()
                    || self.mutexes.remove(&a1).is_some()
                    || self.semaphores.remove(&a1).is_some()
                    || self.threads.iter().any(|thread| thread.handle == a1)
                {
                    1
                } else {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    0
                }
            }
            Thunk::SetStdHandle => match a1 as u32 {
                STD_INPUT_HANDLE => {
                    self.std_handles[0] = a2;
                    1
                }
                STD_OUTPUT_HANDLE => {
                    self.std_handles[1] = a2;
                    1
                }
                STD_ERROR_HANDLE => {
                    self.std_handles[2] = a2;
                    1
                }
                _ => {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    0
                }
            },
            Thunk::GetConsoleMode => self.get_console_mode(memory, a1, a2)?,
            Thunk::WriteConsoleA => {
                let reserved = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.write_file(memory, a1, a2, a3 as u32, a4, reserved)?
            }
            Thunk::WriteConsoleW => {
                let reserved = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.write_console_w(memory, a1, a2, a3 as u32, a4, reserved)?
            }
            Thunk::FlushFileBuffers => self.flush_file_buffers(memory, a1)?,
            Thunk::ReadFile => {
                let overlapped = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.read_file(memory, a1, a2, a3 as u32, a4, overlapped)?
            }
            Thunk::CreateFileA | Thunk::CreateFileW => {
                let disposition = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let _flags = read_u64(memory, old_rsp.wrapping_add(0x30))? as u32;
                let _template = read_u64(memory, old_rsp.wrapping_add(0x38))?;
                self.create_file(
                    memory,
                    a1,
                    a2 as u32,
                    disposition,
                    thunk == Thunk::CreateFileW,
                )?
            }
            Thunk::SetFilePointerEx => {
                self.set_file_pointer_ex(memory, a1, a2 as i64, a3, a4 as u32)?
            }
            Thunk::GetFileSizeEx => self.get_file_size_ex(memory, a1, a2)?,
            Thunk::SetEndOfFile => self.set_end_of_file(memory, a1)?,
            Thunk::DeleteFileA => self.delete_file(memory, a1, false)?,
            Thunk::DeleteFileW => self.delete_file(memory, a1, true)?,
            Thunk::GetFileAttributesA => self.get_file_attributes(memory, a1, false)?,
            Thunk::GetFileAttributesW => self.get_file_attributes(memory, a1, true)?,
            Thunk::CreateDirectoryA => self.create_directory(memory, a1, false)?,
            Thunk::CreateDirectoryW => self.create_directory(memory, a1, true)?,
            Thunk::GetCurrentDirectoryA => {
                self.get_current_directory(memory, a1 as u32, a2, false)?
            }
            Thunk::GetCurrentDirectoryW => {
                self.get_current_directory(memory, a1 as u32, a2, true)?
            }
            Thunk::SetCurrentDirectoryA => self.set_current_directory(memory, a1, false)?,
            Thunk::SetCurrentDirectoryW => self.set_current_directory(memory, a1, true)?,
            Thunk::GetFullPathNameA => {
                self.get_full_path_name(memory, a1, a2 as u32, a3, a4, false)?
            }
            Thunk::GetFullPathNameW => {
                self.get_full_path_name(memory, a1, a2 as u32, a3, a4, true)?
            }
            Thunk::FindFirstFileA => self.find_first_file(memory, a1, a2, false)?,
            Thunk::FindFirstFileW => self.find_first_file(memory, a1, a2, true)?,
            Thunk::FindNextFileA => self.find_next_file(memory, a1, a2, false)?,
            Thunk::FindNextFileW => self.find_next_file(memory, a1, a2, true)?,
            Thunk::FindClose => self.find_close(memory, a1)?,
            Thunk::RemoveDirectoryA => self.remove_directory(memory, a1, false)?,
            Thunk::RemoveDirectoryW => self.remove_directory(memory, a1, true)?,
            Thunk::MoveFileA => self.move_file(memory, a1, a2, 0, false)?,
            Thunk::MoveFileW => self.move_file(memory, a1, a2, 0, true)?,
            Thunk::MoveFileExA => self.move_file(memory, a1, a2, a3 as u32, false)?,
            Thunk::MoveFileExW => self.move_file(memory, a1, a2, a3 as u32, true)?,
            Thunk::GetFileInformationByHandle => {
                self.get_file_information_by_handle(memory, a1, a2)?
            }
            Thunk::GetTempPathA => self.get_temp_path(memory, a1 as u32, a2, false)?,
            Thunk::GetTempPathW => self.get_temp_path(memory, a1 as u32, a2, true)?,
            Thunk::CopyFileA => self.copy_file(memory, a1, a2, a3 != 0, false)?,
            Thunk::CopyFileW => self.copy_file(memory, a1, a2, a3 != 0, true)?,
            Thunk::SetFileAttributesA => self.set_file_attributes(memory, a1, a2 as u32, false)?,
            Thunk::SetFileAttributesW => self.set_file_attributes(memory, a1, a2 as u32, true)?,
            Thunk::GetFileAttributesExA => {
                self.get_file_attributes_ex(memory, a1, a2 as u32, a3, false)?
            }
            Thunk::GetFileAttributesExW => {
                self.get_file_attributes_ex(memory, a1, a2 as u32, a3, true)?
            }
            Thunk::GetFileTime => self.get_file_time(memory, a1, a2, a3, a4)?,
            Thunk::SetFileTime => self.set_file_time(memory, a1, a2, a3, a4)?,
            Thunk::GetTempFileNameA => {
                self.get_temp_file_name(memory, a1, a2, a3 as u32, a4, false)?
            }
            Thunk::GetTempFileNameW => {
                self.get_temp_file_name(memory, a1, a2, a3 as u32, a4, true)?
            }
            Thunk::CreateEventA => self.create_event(memory, a2 != 0, a3 != 0, a4, false)?,
            Thunk::CreateEventW => self.create_event(memory, a2 != 0, a3 != 0, a4, true)?,
            Thunk::SetEvent => self.set_event(memory, a1, true)?,
            Thunk::ResetEvent => self.set_event(memory, a1, false)?,
            Thunk::WaitForSingleObject => {
                if !self.is_waitable_handle(a1) {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    WAIT_FAILED
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::Wait {
                        handles: vec![a1],
                        wait_all: false,
                        timeout_ms: a2 as u32,
                    });
                }
            }
            Thunk::Sleep => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::Sleep {
                    milliseconds: a1 as u32,
                });
            }
            Thunk::GetSystemTime | Thunk::GetLocalTime => self.get_system_time(memory, a1)?,
            Thunk::CreateFileMappingA => {
                let max_low = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let name_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.create_file_mapping(
                    memory, a1, a3 as u32, a4 as u32, max_low, name_ptr, false,
                )?
            }
            Thunk::CreateFileMappingW => {
                let max_low = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let name_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.create_file_mapping(memory, a1, a3 as u32, a4 as u32, max_low, name_ptr, true)?
            }
            Thunk::MapViewOfFile => {
                let bytes = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.map_view_of_file(memory, a1, a2 as u32, a3 as u32, a4 as u32, bytes)?
            }
            Thunk::UnmapViewOfFile => self.unmap_view_of_file(memory, a1)?,
            Thunk::FlushViewOfFile => self.flush_view_of_file(memory, a1, a2)?,
            Thunk::CreateMutexA => self.create_mutex(memory, a2 != 0, a3, false)?,
            Thunk::CreateMutexW => self.create_mutex(memory, a2 != 0, a3, true)?,
            Thunk::ReleaseMutex => self.release_mutex(memory, a1)?,
            Thunk::CreateSemaphoreA => {
                self.create_semaphore(memory, a2 as i32, a3 as i32, a4, false)?
            }
            Thunk::CreateSemaphoreW => {
                self.create_semaphore(memory, a2 as i32, a3 as i32, a4, true)?
            }
            Thunk::ReleaseSemaphore => self.release_semaphore(memory, a1, a2 as i32, a3)?,
            Thunk::WaitForMultipleObjects => {
                match self.collect_wait_handles(memory, a1 as u32, a2)? {
                    Some(handles) => {
                        state.regs[RSP] = old_rsp.wrapping_add(8);
                        state.rip = ret_addr;
                        return Ok(ThunkOutcome::Wait {
                            handles,
                            wait_all: a3 != 0,
                            timeout_ms: read_u32(memory, old_rsp.wrapping_add(0x28))?,
                        });
                    }
                    None => WAIT_FAILED,
                }
            }
            Thunk::GetSystemInfo | Thunk::GetNativeSystemInfo => {
                self.get_system_info(memory, a1)?
            }
            Thunk::GetEnvironmentVariableA => {
                self.get_environment_variable(memory, a1, a2, a3 as u32, false)?
            }
            Thunk::GetEnvironmentVariableW => {
                self.get_environment_variable(memory, a1, a2, a3 as u32, true)?
            }
            Thunk::SetEnvironmentVariableA => {
                self.set_environment_variable(memory, a1, a2, false)?
            }
            Thunk::SetEnvironmentVariableW => {
                self.set_environment_variable(memory, a1, a2, true)?
            }
            Thunk::ExpandEnvironmentStringsA => {
                self.expand_environment_strings(memory, a1, a2, a3 as u32, false)?
            }
            Thunk::ExpandEnvironmentStringsW => {
                self.expand_environment_strings(memory, a1, a2, a3 as u32, true)?
            }
            Thunk::GetVersionExA => self.get_version_ex(memory, a1, false)?,
            Thunk::GetVersionExW => self.get_version_ex(memory, a1, true)?,
            Thunk::GetUserDefaultLCID => 0x0409,
            Thunk::GetLocaleInfoA => {
                self.get_locale_info(memory, a2 as u32, a3, a4 as i32, false)?
            }
            Thunk::GetLocaleInfoW => {
                self.get_locale_info(memory, a2 as u32, a3, a4 as i32, true)?
            }
            Thunk::DuplicateHandle => {
                let options = read_u64(memory, old_rsp.wrapping_add(0x38))? as u32;
                self.duplicate_handle(memory, a1, a2, a3, a4, options)?
            }
            Thunk::LockFile => {
                let len_hi = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let off = (u64::from(a3 as u32) << 32) | u64::from(a2 as u32);
                let len = (u64::from(len_hi) << 32) | u64::from(a4 as u32);
                self.lock_file_range(memory, a1, off, len, true)?
            }
            Thunk::UnlockFile => {
                let len_hi = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let off = (u64::from(a3 as u32) << 32) | u64::from(a2 as u32);
                let len = (u64::from(len_hi) << 32) | u64::from(a4 as u32);
                self.unlock_file_range(memory, a1, off, len)?
            }
            Thunk::LockFileEx => {
                let len_hi = read_u64(memory, old_rsp.wrapping_add(0x28))? as u32;
                let ov_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                let len = (u64::from(len_hi) << 32) | u64::from(a4 as u32);
                self.lock_file_ex(memory, a1, a2 as u32, len, ov_ptr)?
            }
            Thunk::UnlockFileEx => {
                let ov_ptr = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                let len = (u64::from(a4 as u32) << 32) | u64::from(a3 as u32);
                self.unlock_file_ex(memory, a1, len, ov_ptr)?
            }
            Thunk::SetConsoleMode => self.set_console_mode(memory, a1, a2 as u32)?,
            Thunk::GetCPInfo => self.get_cp_info(memory, a1 as u32, a2)?,
            Thunk::MultiByteToWideChar => {
                let wide_ptr = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                let wide_cap = read_u64(memory, old_rsp.wrapping_add(0x30))? as i32;
                self.multi_byte_to_wide_char(
                    memory, a1 as u32, a2 as u32, a3, a4 as i32, wide_ptr, wide_cap,
                )?
            }
            Thunk::WideCharToMultiByte => {
                let mb_ptr = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                let mb_cap = read_u64(memory, old_rsp.wrapping_add(0x30))? as i32;
                let default_ptr = read_u64(memory, old_rsp.wrapping_add(0x38))?;
                let used_default_ptr = read_u64(memory, old_rsp.wrapping_add(0x40))?;
                self.wide_char_to_multi_byte(
                    memory,
                    a1 as u32,
                    a2 as u32,
                    a3,
                    a4 as i32,
                    mb_ptr,
                    mb_cap,
                    default_ptr,
                    used_default_ptr,
                )?
            }
            Thunk::GetStringTypeW => {
                self.get_string_type_w(memory, a1 as u32, a2, a3 as i32, a4)?
            }
            Thunk::QueryPerformanceFrequency => {
                if a1 == 0 {
                    write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    write_u64(memory, a1, 10_000_000)?;
                    1
                }
            }
            Thunk::QueryPerformanceCounter => {
                if a1 == 0 {
                    write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    let ticks = (self.started.elapsed().as_nanos() / 100) as u64;
                    write_u64(memory, a1, ticks)?;
                    1
                }
            }
            Thunk::IsProcessorFeaturePresent => {
                // Report only SSE (6), SSE2 (10), and NX (12).
                u64::from(matches!(a1 as u32, 6 | 10 | 12))
            }
            Thunk::RtlLookupFunctionEntry => {
                if let Some((base, va, _)) = self.pdata.lookup(memory, a1)? {
                    if a2 != 0 {
                        write_u64(memory, a2, base)?;
                    }
                    va
                } else {
                    if a2 != 0 {
                        write_u64(memory, a2, 0)?;
                    }
                    0
                }
            }
            Thunk::RtlVirtualUnwind => {
                let context_va = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                let handler_data_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                let establisher_ptr = read_u64(memory, old_rsp.wrapping_add(0x38))?;
                let res = virtual_unwind(memory, a1 as u32, a2, a3, a4, context_va)?;
                if handler_data_ptr != 0 {
                    write_u64(memory, handler_data_ptr, res.handler_data_va)?;
                }
                if establisher_ptr != 0 {
                    write_u64(memory, establisher_ptr, res.establisher_frame)?;
                }
                res.handler_va
            }
            Thunk::RtlCaptureContext => {
                if a1 != 0 {
                    let mut captured = state.clone();
                    captured.regs[RSP] = old_rsp.wrapping_add(8);
                    captured.rip = ret_addr;
                    write_context(memory, a1, &captured)?;
                }
                0
            }
            Thunk::RtlRestoreContext => {
                if a1 == 0 {
                    return Err(runtime_error("RtlRestoreContext called with null CONTEXT"));
                }
                read_context(memory, a1, state)?;
                if !is_canonical(state.rip) {
                    return Err(runtime_error("non-canonical RtlRestoreContext RIP"));
                }
                return Ok(ThunkOutcome::Continue);
            }
            Thunk::RtlAddFunctionTable => {
                if a1 == 0 || a2 == 0 {
                    0
                } else {
                    self.pdata.add_dynamic(a1, a2 as u32, a3);
                    1
                }
            }
            Thunk::RtlDeleteFunctionTable => u64::from(self.pdata.delete_dynamic(a1)),
            Thunk::RtlUnwindEx => {
                let context_record = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::UnwindEx {
                    target_frame: a1,
                    target_ip: a2,
                    exception_record: a3,
                    return_value: a4,
                    context_record,
                });
            }
            Thunk::RtlUnwind => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::UnwindEx {
                    target_frame: a1,
                    target_ip: a2,
                    exception_record: a3,
                    return_value: a4,
                    context_record: 0,
                });
            }
            Thunk::SetUnhandledExceptionFilter => {
                let prev = self.unhandled_filter;
                self.unhandled_filter = a1;
                prev
            }
            Thunk::UnhandledExceptionFilter => 0,
            Thunk::RaiseException => {
                let count = (a3 as usize).min(15);
                let mut params = Vec::with_capacity(count);
                if count > 0 && a4 != 0 {
                    for i in 0..count {
                        params.push(read_u64(memory, a4 + (i as u64) * 8)?);
                    }
                }
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RaiseException {
                    code: a1 as u32,
                    flags: a2 as u32,
                    address: ret_addr,
                    params,
                });
            }
            Thunk::CreateThread | Thunk::CreateRemoteThread => {
                let (start, param, flags, stack_size, thread_id_ptr) =
                    if thunk == Thunk::CreateRemoteThread {
                        let start = a4;
                        let param = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                        let flags = read_u32(memory, old_rsp.wrapping_add(0x30))?;
                        let thread_id_ptr = read_u64(memory, old_rsp.wrapping_add(0x38))?;
                        (start, param, flags, a3, thread_id_ptr)
                    } else {
                        let flags = read_u32(memory, old_rsp.wrapping_add(0x28))?;
                        let thread_id_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                        (a3, a4, flags, a2, thread_id_ptr)
                    };
                if thunk == Thunk::CreateRemoteThread && a1 != u64::MAX && a1 != 1 {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    0
                } else if start == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::CreateThread {
                        start,
                        param,
                        flags,
                        stack_size,
                        thread_id_ptr,
                    });
                }
            }
            Thunk::ExitThread => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::ExitThread(a1 as u32));
            }
            Thunk::TerminateThread => self.terminate_thread(memory, a1, a2 as u32)?,
            Thunk::GetExitCodeThread => self.get_exit_code_thread(memory, a1, a2)?,
            Thunk::SuspendThread => self.suspend_thread(memory, a1)?,
            Thunk::ResumeThread => self.resume_thread(memory, a1)?,
            Thunk::SwitchToThread => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::SwitchToThread);
            }
            Thunk::OpenThread => self.open_thread(memory, a3 as u32)?,
            Thunk::GetThreadId => self.get_thread_id(memory, a1)?,
            Thunk::TerminateProcess => {
                if a1 != u64::MAX && a1 != 1 {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    0
                } else {
                    return Ok(ThunkOutcome::Exit(a2 as u32));
                }
            }
            Thunk::GetExitCodeProcess => {
                if a2 != 0 {
                    write_u32(memory, a2, STILL_ACTIVE)?;
                }
                1
            }
            Thunk::BeginThreadEx => {
                let initflag = read_u32(memory, old_rsp.wrapping_add(0x28))?;
                let thread_id_ptr = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                if a3 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::CreateThread {
                        start: a3,
                        param: a4,
                        flags: initflag,
                        stack_size: a2,
                        thread_id_ptr,
                    });
                }
            }
            Thunk::EndThreadEx => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::ExitThread(a1 as u32));
            }
            Thunk::VirtualQuery => self.virtual_query(memory, a1, a2, a3)?,
            Thunk::GetModuleHandleExW => self.get_module_handle_ex_w(memory, a1 as u32, a2, a3)?,
            Thunk::DisableThreadLibraryCalls => self.disable_thread_library_calls(memory, a1)?,
            Thunk::AddVectoredExceptionHandler => {
                self.add_vectored_handler(a1 as u32 != 0, a2, false)
            }
            Thunk::RemoveVectoredExceptionHandler => {
                u64::from(self.remove_vectored_handler(a1, false))
            }
            Thunk::AddVectoredContinueHandler => {
                self.add_vectored_handler(a1 as u32 != 0, a2, true)
            }
            Thunk::RemoveVectoredContinueHandler => {
                u64::from(self.remove_vectored_handler(a1, true))
            }
            Thunk::InitializeConditionVariable => self.init_sync_object(memory, a1)?,
            Thunk::SleepConditionVariableCS => {
                if a1 == 0 || a2 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::SleepCond {
                        cv: a1,
                        lock: super::lifecycle::CondLock::CriticalSection(a2),
                        timeout_ms: a3 as u32,
                    });
                }
            }
            Thunk::SleepConditionVariableSRW => {
                let flags = read_u32(memory, old_rsp.wrapping_add(0x28))?;
                if a1 == 0 || a2 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::SleepCond {
                        cv: a1,
                        lock: super::lifecycle::CondLock::Srw {
                            lock: a2,
                            exclusive: flags & 1 == 0,
                        },
                        timeout_ms: a3 as u32,
                    });
                }
            }
            Thunk::WakeConditionVariable | Thunk::WakeAllConditionVariable => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::WakeCond {
                    cv: a1,
                    all: thunk == Thunk::WakeAllConditionVariable,
                });
            }
            Thunk::InitializeSRWLock => self.init_sync_object(memory, a1)?,
            Thunk::AcquireSRWLockExclusive => {
                if a1 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else if self.try_acquire_srw(a1, true) {
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::AcquireSrw {
                        lock: a1,
                        exclusive: true,
                    });
                }
            }
            Thunk::AcquireSRWLockShared => {
                if a1 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else if self.try_acquire_srw(a1, false) {
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::AcquireSrw {
                        lock: a1,
                        exclusive: false,
                    });
                }
            }
            Thunk::ReleaseSRWLockExclusive => self.release_srw(a1, true),
            Thunk::ReleaseSRWLockShared => self.release_srw(a1, false),
            Thunk::TryAcquireSRWLockExclusive => u64::from(self.try_acquire_srw(a1, true)),
            Thunk::TryAcquireSRWLockShared => u64::from(self.try_acquire_srw(a1, false)),
            Thunk::InitOnceExecuteOnce => {
                if a1 == 0 || a2 == 0 {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    0
                } else {
                    state.regs[RSP] = old_rsp.wrapping_add(8);
                    state.rip = ret_addr;
                    return Ok(ThunkOutcome::InitOnce {
                        once: a1,
                        func: a2,
                        param: a3,
                        context: a4,
                    });
                }
            }
            Thunk::CrtMalloc => self.crt_malloc(memory, a1)?,
            Thunk::CrtCalloc => self.crt_calloc(memory, a1, a2)?,
            Thunk::CrtRealloc => self.crt_realloc(memory, a1, a2)?,
            Thunk::CrtFree => self.crt_free(memory, a1)?,
            Thunk::CrtMsize => self.heap_size(PROCESS_HEAP_HANDLE, a1),
            Thunk::CrtMemcpy | Thunk::CrtMemmove => self.crt_memcpy(memory, a1, a2, a3)?,
            Thunk::CrtMemset => self.crt_memset(memory, a1, a2 as u32, a3)?,
            Thunk::CrtMemcmp => self.crt_memcmp(memory, a1, a2, a3)?,
            Thunk::CrtMemchr => self.crt_memchr(memory, a1, a2 as u32, a3)?,
            Thunk::CrtStrlen => self.crt_strlen(memory, a1, usize::MAX)?,
            Thunk::CrtStrnlen => self.crt_strlen(memory, a1, a2 as usize)?,
            Thunk::CrtStrcmp => self.crt_strcmp(memory, a1, a2, usize::MAX)?,
            Thunk::CrtStrncmp => self.crt_strcmp(memory, a1, a2, a3 as usize)?,
            Thunk::CrtStrchr => self.crt_strchr(memory, a1, a2 as u32, false)?,
            Thunk::CrtStrrchr => self.crt_strchr(memory, a1, a2 as u32, true)?,
            Thunk::CrtStrcpy => self.crt_strcpy(memory, a1, a2)?,
            Thunk::CrtStrncpy => self.crt_strncpy(memory, a1, a2, a3)?,
            Thunk::CrtStrcat => self.crt_strcat(memory, a1, a2)?,
            Thunk::CrtStrstr => self.crt_strstr(memory, a1, a2)?,
            Thunk::CrtAtoi => self.crt_atoi(memory, a1, false)?,
            Thunk::CrtAtoll => self.crt_atoi(memory, a1, true)?,
            Thunk::CrtStrtol => self.crt_strtol(memory, a1, a2, a3 as i32, false)?,
            Thunk::CrtStrtoul => self.crt_strtoul(memory, a1, a2, a3 as i32, false)?,
            Thunk::CrtStrtoll => self.crt_strtol(memory, a1, a2, a3 as i32, true)?,
            Thunk::CrtStrtoull => self.crt_strtoul(memory, a1, a2, a3 as i32, true)?,
            Thunk::CrtWcslen => self.crt_wcslen(memory, a1)?,
            Thunk::CrtWcscmp => self.crt_wcscmp(memory, a1, a2)?,
            Thunk::CrtAcrtIobFunc => self.crt_iob_func(memory, a1 as u32)?,
            Thunk::CrtIobFunc => self.crt_iob_func(memory, 0)?,
            Thunk::CrtFopen => self.crt_fopen(memory, a1, a2, false)?,
            Thunk::CrtFopenS => self.crt_fopen_s(memory, a1, a2, a3, false)?,
            Thunk::CrtFclose => self.crt_fclose(memory, a1)?,
            Thunk::CrtFread => self.crt_fread(memory, a1, a2, a3, a4)?,
            Thunk::CrtFwrite => self.crt_fwrite(memory, a1, a2, a3, a4)?,
            Thunk::CrtFputs => self.crt_fputs(memory, a1, a2)?,
            Thunk::CrtFputc => self.crt_fputc(memory, a1 as u32, a2)?,
            Thunk::CrtFgetc => self.crt_fgetc(memory, a1)?,
            Thunk::CrtFgets => self.crt_fgets(memory, a1, a2 as i32, a3)?,
            Thunk::CrtUngetc => self.crt_ungetc(a1 as u32, a2),
            Thunk::CrtFseek => self.crt_fseek(memory, a1, i64::from(a2 as i32), a3 as i32)?,
            Thunk::CrtFseek64 => self.crt_fseek(memory, a1, a2 as i64, a3 as i32)?,
            Thunk::CrtFtell => self.crt_ftell(memory, a1, false)?,
            Thunk::CrtFtell64 => self.crt_ftell(memory, a1, true)?,
            Thunk::CrtRewind => self.crt_rewind(a1),
            Thunk::CrtFeof => self.crt_feof(a1),
            Thunk::CrtFerror => self.crt_ferror(a1),
            Thunk::CrtClearerr => self.crt_clearerr(a1),
            Thunk::CrtSetvbuf => self.crt_setvbuf(a1),
            Thunk::CrtRemove => self.crt_remove(memory, a1, false)?,
            Thunk::CrtRename => self.crt_rename(memory, a1, a2, false)?,
            Thunk::CrtPuts => self.crt_puts(memory, a1)?,
            Thunk::CrtPutchar => self.crt_putchar(a1 as u32),
            Thunk::CrtFflush => self.crt_fflush(a1),
            Thunk::CrtStdioCommonVfprintf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.crt_stdio_common_vfprintf(memory, a2, a3, va_list)?
            }
            Thunk::CrtStdioCommonVsprintf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.crt_stdio_common_vsprintf(memory, a1, a2, a3, a4, va_list)?
            }
            Thunk::CrtPrintf => {
                let stdout = self.crt_iob_func(memory, 1)?;
                self.crt_printf_stream(
                    memory,
                    stdout,
                    a1,
                    crt_fmt::ArgSource::inline([a1, a2, a3, a4], 1, old_rsp),
                )?
            }
            Thunk::CrtFprintf => self.crt_printf_stream(
                memory,
                a1,
                a2,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 2, old_rsp),
            )?,
            Thunk::CrtSprintf => self.crt_printf_buf(
                memory,
                a1,
                u64::MAX,
                a2,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 2, old_rsp),
                true,
            )?,
            Thunk::CrtSnprintf => self.crt_printf_buf(
                memory,
                a1,
                a2,
                a3,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 3, old_rsp),
                true,
            )?,
            Thunk::CrtLegacySnprintf => self.crt_printf_buf(
                memory,
                a1,
                a2,
                a3,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 3, old_rsp),
                false,
            )?,
            Thunk::CrtVprintf => {
                let stdout = self.crt_iob_func(memory, 1)?;
                self.crt_printf_stream(memory, stdout, a1, crt_fmt::ArgSource::va_list(a2))?
            }
            Thunk::CrtVfprintf => {
                self.crt_printf_stream(memory, a1, a2, crt_fmt::ArgSource::va_list(a3))?
            }
            Thunk::CrtVsprintf => self.crt_printf_buf(
                memory,
                a1,
                u64::MAX,
                a2,
                crt_fmt::ArgSource::va_list(a3),
                true,
            )?,
            Thunk::CrtVsnprintf => {
                self.crt_printf_buf(memory, a1, a2, a3, crt_fmt::ArgSource::va_list(a4), true)?
            }
            Thunk::CrtLegacyVsnprintf => {
                self.crt_printf_buf(memory, a1, a2, a3, crt_fmt::ArgSource::va_list(a4), false)?
            }
            Thunk::CrtErrno => self.crt_errno_ptr(memory)?,
            Thunk::CrtConfigureNarrowArgv | Thunk::CrtConfigureWideArgv => {
                self.ensure_crt_state(memory)?;
                0
            }
            Thunk::CrtInitializeNarrowEnvironment | Thunk::CrtInitializeWideEnvironment => 0,
            Thunk::CrtGetInitialNarrowEnvironment | Thunk::CrtGetInitialWideEnvironment => {
                self.crt_initial_env(memory)?
            }
            Thunk::CrtPArgc => self.crt_p_argc(memory)?,
            Thunk::CrtPArgv => self.crt_p_argv(memory)?,
            Thunk::CrtPWargv => self.crt_p_wargv(memory)?,
            Thunk::CrtSetAppType
            | Thunk::CrtSetUserMathErr
            | Thunk::CrtConfigThreadLocale
            | Thunk::CrtSetNewMode
            | Thunk::CrtCExit => 0,
            Thunk::CrtSetFmode => {
                self.crt_fmode = a1 as u32;
                0
            }
            Thunk::CrtGetFmode => {
                if a1 != 0 {
                    write_u32(memory, a1, self.crt_fmode)?;
                    0
                } else {
                    22
                }
            }
            Thunk::CrtAtexit => self.crt_register_atexit(a1),
            Thunk::CrtInitOnexitTable => self.crt_init_onexit_table(memory, a1)?,
            Thunk::CrtRegisterOnexitFunction => self.crt_register_onexit_function(a1, a2),
            Thunk::CrtExecuteOnexitTable => {
                let callbacks = self.crt_take_onexit_table(a1);
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RunCallbacks {
                    callbacks,
                    stop_on_nonzero: false,
                    exit_after: None,
                });
            }
            Thunk::CrtInitterm => {
                let callbacks = self.crt_read_initterm_callbacks(memory, a1, a2)?;
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RunCallbacks {
                    callbacks,
                    stop_on_nonzero: false,
                    exit_after: None,
                });
            }
            Thunk::CrtInittermE => {
                let callbacks = self.crt_read_initterm_callbacks(memory, a1, a2)?;
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RunCallbacks {
                    callbacks,
                    stop_on_nonzero: true,
                    exit_after: None,
                });
            }
            Thunk::CrtExit => {
                let callbacks = self.crt_take_atexit();
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RunCallbacks {
                    callbacks,
                    stop_on_nonzero: false,
                    exit_after: Some(a1 as u32),
                });
            }
            Thunk::CrtQuickExit => return Ok(ThunkOutcome::Exit(a1 as u32)),
            Thunk::CrtAbort => return Ok(ThunkOutcome::Exit(3)),
            Thunk::CrtCexit => {
                let callbacks = self.crt_take_atexit();
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::RunCallbacks {
                    callbacks,
                    stop_on_nonzero: false,
                    exit_after: None,
                });
            }
            Thunk::CrtSscanf => self.crt_sscanf(
                memory,
                a1,
                a2,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 2, old_rsp),
            )?,
            Thunk::CrtVsscanf => {
                self.crt_sscanf(memory, a1, a2, crt_fmt::ArgSource::va_list(a3))?
            }
            Thunk::CrtStdioCommonVsscanf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.crt_stdio_common_vsscanf(memory, a2, a3, a4, va_list)?
            }
            Thunk::CrtStrtod => {
                let val = self.crt_strtod(memory, a1, a2)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..8].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtAtof => {
                let val = self.crt_strtod(memory, a1, 0)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..8].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtStrtof => {
                let val = self.crt_strtof(memory, a1, a2)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..4].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtQsort => {
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::Qsort {
                    base: a1,
                    nmemb: a2,
                    size: a3,
                    compar: a4,
                });
            }
            Thunk::CrtBsearch => {
                let compar = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                state.regs[RSP] = old_rsp.wrapping_add(8);
                state.rip = ret_addr;
                return Ok(ThunkOutcome::Bsearch {
                    key: a1,
                    base: a2,
                    nmemb: a3,
                    size: a4,
                    compar,
                });
            }
            Thunk::CrtTime64 => self.crt_time64(memory, a1, false)?,
            Thunk::CrtTime32 => self.crt_time64(memory, a1, true)?,
            Thunk::CrtClock => self.crt_clock(),
            Thunk::CrtGmtime64S | Thunk::CrtLocaltime64S => self.crt_gmtime64_s(memory, a1, a2)?,
            Thunk::CrtGetenv => self.crt_getenv(memory, a1)?,
            Thunk::CrtPutenvS => self.crt_putenv_s(memory, a1, a2)?,
            Thunk::CrtIsalpha
            | Thunk::CrtIsdigit
            | Thunk::CrtIsalnum
            | Thunk::CrtIsspace
            | Thunk::CrtIsupper
            | Thunk::CrtIslower
            | Thunk::CrtIsxdigit
            | Thunk::CrtIsprint
            | Thunk::CrtIscntrl
            | Thunk::CrtIspunct
            | Thunk::CrtIsgraph
            | Thunk::CrtTolower
            | Thunk::CrtToupper => crt_extra::crt_ctype(thunk, a1 as i32),
            Thunk::CrtStricmp => self.crt_stricmp(memory, a1, a2, usize::MAX)?,
            Thunk::CrtStrnicmp => self.crt_stricmp(memory, a1, a2, a3 as usize)?,
            Thunk::CrtStrdup => self.crt_strdup(memory, a1)?,
            Thunk::CrtWcscpy => self.crt_wcscpy(memory, a1, a2)?,
            Thunk::CrtWcsncpy => self.crt_wcsncpy(memory, a1, a2, a3)?,
            Thunk::CrtWcscat => self.crt_wcscat(memory, a1, a2)?,
            Thunk::CrtWcschr => self.crt_wcschr(memory, a1, a2 as u32, false)?,
            Thunk::CrtWcsrchr => self.crt_wcschr(memory, a1, a2 as u32, true)?,
            Thunk::CrtWcsncmp => self.crt_wcsncmp(memory, a1, a2, a3 as usize)?,
            Thunk::CrtWcsstr => self.crt_wcsstr(memory, a1, a2)?,
            Thunk::CrtWcsdup => self.crt_wcsdup(memory, a1)?,
            Thunk::CrtSin
            | Thunk::CrtCos
            | Thunk::CrtTan
            | Thunk::CrtAsin
            | Thunk::CrtAcos
            | Thunk::CrtAtan
            | Thunk::CrtAtan2
            | Thunk::CrtSinh
            | Thunk::CrtCosh
            | Thunk::CrtTanh
            | Thunk::CrtSqrt
            | Thunk::CrtPow
            | Thunk::CrtExp
            | Thunk::CrtLog
            | Thunk::CrtLog10
            | Thunk::CrtLog2
            | Thunk::CrtFloor
            | Thunk::CrtCeil
            | Thunk::CrtRound
            | Thunk::CrtTrunc
            | Thunk::CrtFabs
            | Thunk::CrtFmod
            | Thunk::CrtHypot
            | Thunk::CrtLdexp
            | Thunk::CrtFrexp
            | Thunk::CrtModf
            | Thunk::CrtSinf
            | Thunk::CrtCosf
            | Thunk::CrtTanf
            | Thunk::CrtSqrtf
            | Thunk::CrtPowf
            | Thunk::CrtExpf
            | Thunk::CrtLogf
            | Thunk::CrtLog10f
            | Thunk::CrtFloorf
            | Thunk::CrtCeilf
            | Thunk::CrtFabsf
            | Thunk::CrtFmodf
            | Thunk::CrtAtan2f
            | Thunk::CrtAbs
            | Thunk::CrtLlabs
            | Thunk::CrtDiv
            | Thunk::CrtSrand
            | Thunk::CrtRand => self.dispatch_crt_math(thunk, state, memory, a1, a2)?,
            Thunk::CrtStdioCommonVfwprintf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x28))?;
                self.crt_stdio_common_vfwprintf(memory, a2, a3, va_list)?
            }
            Thunk::CrtStdioCommonVswprintf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.crt_stdio_common_vswprintf(memory, a1, a2, a3, a4, va_list)?
            }
            Thunk::CrtSwprintf => self.crt_wprintf_buf(
                memory,
                a1,
                a2,
                a3,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 3, old_rsp),
                true,
            )?,
            Thunk::CrtSnwprintf => self.crt_wprintf_buf(
                memory,
                a1,
                a2,
                a3,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 3, old_rsp),
                false,
            )?,
            Thunk::CrtVswprintf => {
                self.crt_wprintf_buf(memory, a1, a2, a3, crt_fmt::ArgSource::va_list(a4), true)?
            }
            Thunk::CrtVsnwprintf => {
                self.crt_wprintf_buf(memory, a1, a2, a3, crt_fmt::ArgSource::va_list(a4), false)?
            }
            Thunk::CrtWprintf => {
                let stdout = self.crt_iob_func(memory, 1)?;
                self.crt_wprintf_stream(
                    memory,
                    stdout,
                    a1,
                    crt_fmt::ArgSource::inline([a1, a2, a3, a4], 1, old_rsp),
                )?
            }
            Thunk::CrtFwprintf => self.crt_wprintf_stream(
                memory,
                a1,
                a2,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 2, old_rsp),
            )?,
            Thunk::CrtVwprintf => {
                let stdout = self.crt_iob_func(memory, 1)?;
                self.crt_wprintf_stream(memory, stdout, a1, crt_fmt::ArgSource::va_list(a2))?
            }
            Thunk::CrtVfwprintf => {
                self.crt_wprintf_stream(memory, a1, a2, crt_fmt::ArgSource::va_list(a3))?
            }
            Thunk::CrtWfopen => self.crt_fopen(memory, a1, a2, true)?,
            Thunk::CrtWfopenS => self.crt_fopen_s(memory, a1, a2, a3, true)?,
            Thunk::CrtWremove => self.crt_remove(memory, a1, true)?,
            Thunk::CrtWrename => self.crt_rename(memory, a1, a2, true)?,
            Thunk::CrtFputws => self.crt_fputws(memory, a1, a2)?,
            Thunk::CrtFgetws => self.crt_fgetws(memory, a1, a2 as i32, a3)?,
            Thunk::CrtFputwc => self.crt_fputwc(memory, a1 as u32, a2)?,
            Thunk::CrtPutwchar => {
                let stdout = self.crt_iob_func(memory, 1)?;
                self.crt_fputwc(memory, a1 as u32, stdout)?
            }
            Thunk::CrtFgetwc => self.crt_fgetwc(memory, a1)?,
            Thunk::CrtFindfirst64 => self.crt_findfirst(memory, a1, a2, true)?,
            Thunk::CrtFindnext64 => self.crt_findnext(memory, a1, a2, true)?,
            Thunk::CrtFindclose => self.crt_findclose(memory, a1)?,
            Thunk::CrtFindfirst64i32 => self.crt_findfirst(memory, a1, a2, false)?,
            Thunk::CrtFindnext64i32 => self.crt_findnext(memory, a1, a2, false)?,
            Thunk::CrtSetjmp => {
                self.crt_setjmp(state, memory, a1, a2, old_rsp.wrapping_add(8), ret_addr)?
            }
            Thunk::CrtLongjmp => {
                self.crt_longjmp(state, memory, a1, a2 as i32)?;
                return Ok(ThunkOutcome::Continue);
            }
            Thunk::CrtStat64 => self.crt_stat(memory, a1, a2, false, true)?,
            Thunk::CrtStat64i32 => self.crt_stat(memory, a1, a2, false, false)?,
            Thunk::CrtWstat64 => self.crt_stat(memory, a1, a2, true, true)?,
            Thunk::CrtWstat64i32 => self.crt_stat(memory, a1, a2, true, false)?,
            Thunk::CrtFstat64 => self.crt_fstat(memory, a1 as i32, a2, true)?,
            Thunk::CrtFstat64i32 => self.crt_fstat(memory, a1 as i32, a2, false)?,
            Thunk::CrtFileno => self.crt_fileno(memory, a1)?,
            Thunk::CrtIsatty => self.crt_isatty(a1 as i32),
            Thunk::CrtAccess => self.crt_access(memory, a1, a2 as i32, false)?,
            Thunk::CrtWaccess => self.crt_access(memory, a1, a2 as i32, true)?,
            Thunk::CrtMkdir => self.crt_mkdir(memory, a1, false)?,
            Thunk::CrtWmkdir => self.crt_mkdir(memory, a1, true)?,
            Thunk::CrtRmdir => self.crt_rmdir(memory, a1, false)?,
            Thunk::CrtWrmdir => self.crt_rmdir(memory, a1, true)?,
            Thunk::CrtChdir => self.crt_chdir(memory, a1, false)?,
            Thunk::CrtWchdir => self.crt_chdir(memory, a1, true)?,
            Thunk::CrtGetcwd => self.crt_getcwd(memory, a1, a2 as i32, false)?,
            Thunk::CrtWgetcwd => self.crt_getcwd(memory, a1, a2 as i32, true)?,
            Thunk::CrtUnlink => self.crt_remove(memory, a1, false)?,
            Thunk::CrtWunlink => self.crt_remove(memory, a1, true)?,
            Thunk::CrtFullpath => self.crt_fullpath(memory, a1, a2, a3, false)?,
            Thunk::CrtWfullpath => self.crt_fullpath(memory, a1, a2, a3, true)?,
            Thunk::CrtStrtok => self.crt_strtok(memory, a1, a2, None)?,
            Thunk::CrtStrtokS => self.crt_strtok(memory, a1, a2, Some(a3))?,
            Thunk::CrtWcstok => self.crt_wcstok(memory, a1, a2, a3)?,
            Thunk::CrtStrerror => self.crt_strerror(memory, a1 as i32)?,
            Thunk::CrtStrerrorS => self.crt_strerror_s(memory, a1, a2, a3 as i32)?,
            Thunk::CrtUnderscoreStrerror => {
                let err_ptr = self.crt_errno_ptr(memory)?;
                let err = read_u32(memory, err_ptr)? as i32;
                self.crt_strerror(memory, err)?
            }
            Thunk::CrtPerror => self.crt_perror(memory, a1)?,
            Thunk::CrtWtoi => self.crt_wtoi(memory, a1, false)?,
            Thunk::CrtWtoll => self.crt_wtoi(memory, a1, true)?,
            Thunk::CrtWcstol => self.crt_wcstol(memory, a1, a2, a3 as i32, false)?,
            Thunk::CrtWcstoul => self.crt_wcstoul(memory, a1, a2, a3 as i32, false)?,
            Thunk::CrtWcstoll => self.crt_wcstol(memory, a1, a2, a3 as i32, true)?,
            Thunk::CrtWcstoull => self.crt_wcstoul(memory, a1, a2, a3 as i32, true)?,
            Thunk::CrtWcstod => {
                let val = self.crt_wcstod(memory, a1, a2)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..8].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtWtof => {
                let val = self.crt_wcstod(memory, a1, 0)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..8].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtWcstof => {
                let val = self.crt_wcstof(memory, a1, a2)?;
                state.xmm[0] = [0; 16];
                state.xmm[0][..4].copy_from_slice(&val.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtSwscanf => self.crt_swscanf(
                memory,
                a1,
                a2,
                crt_fmt::ArgSource::inline([a1, a2, a3, a4], 2, old_rsp),
            )?,
            Thunk::CrtVswscanf => {
                self.crt_swscanf(memory, a1, a2, crt_fmt::ArgSource::va_list(a3))?
            }
            Thunk::CrtStdioCommonVswscanf => {
                let va_list = read_u64(memory, old_rsp.wrapping_add(0x30))?;
                self.crt_stdio_common_vswscanf(memory, a2, a3, a4, va_list)?
            }
            Thunk::CrtOpen => self.crt_open(memory, a1, a2 as i32, false)?,
            Thunk::CrtWopen => self.crt_open(memory, a1, a2 as i32, true)?,
            Thunk::CrtSopenS => self.crt_sopen_s(memory, a1, a2, a3 as i32, false)?,
            Thunk::CrtWsopenS => self.crt_sopen_s(memory, a1, a2, a3 as i32, true)?,
            Thunk::CrtCreat => self.crt_open(memory, a1, 0x0302, false)?,
            Thunk::CrtWcreat => self.crt_open(memory, a1, 0x0302, true)?,
            Thunk::CrtRead => self.crt_read(memory, a1 as i32, a2, a3 as u32)?,
            Thunk::CrtWrite => self.crt_write(memory, a1 as i32, a2, a3 as u32)?,
            Thunk::CrtClose => self.crt_close(memory, a1 as i32)?,
            Thunk::CrtLseek => {
                self.crt_lseek(memory, a1 as i32, i64::from(a2 as i32), a3 as i32, false)?
            }
            Thunk::CrtLseek64 => self.crt_lseek(memory, a1 as i32, a2 as i64, a3 as i32, true)?,
            Thunk::CrtTell => self.crt_lseek(memory, a1 as i32, 0, 1, false)?,
            Thunk::CrtTell64 => self.crt_lseek(memory, a1 as i32, 0, 1, true)?,
            Thunk::CrtEof => self.crt_eof(memory, a1 as i32)?,
            Thunk::CrtFilelength => self.crt_filelength(memory, a1 as i32, false)?,
            Thunk::CrtFilelength64 => self.crt_filelength(memory, a1 as i32, true)?,
            Thunk::CrtChsize => self.crt_chsize(memory, a1 as i32, i64::from(a2 as i32), false)?,
            Thunk::CrtChsizeS => self.crt_chsize(memory, a1 as i32, a2 as i64, true)?,
            Thunk::CrtCommit => self.crt_commit(memory, a1 as i32)?,
            Thunk::CrtDup => self.crt_dup(memory, a1 as i32)?,
            Thunk::CrtDup2 => self.crt_dup2(memory, a1 as i32, a2 as i32)?,
            Thunk::CrtSetmode => self.crt_setmode(memory, a1 as i32, a2 as i32)?,
            Thunk::CrtGetOsfhandle => self.crt_get_osfhandle(memory, a1 as i32)?,
            Thunk::CrtOpenOsfhandle => self.crt_open_osfhandle(memory, a1, a2 as i32)?,
            Thunk::CrtFdopen => self.crt_fdopen(memory, a1 as i32, a2, false)?,
            Thunk::CrtWfdopen => self.crt_fdopen(memory, a1 as i32, a2, true)?,
            Thunk::CrtMemcpyS => self.crt_memcpy_s(memory, a1, a2, a3, a4)?,
            Thunk::CrtStrcpyS => self.crt_strcpy_s(memory, a1, a2, a3)?,
            Thunk::CrtStrncpyS => self.crt_strncpy_s(memory, a1, a2, a3, a4)?,
            Thunk::CrtStrcatS => self.crt_strcat_s(memory, a1, a2, a3)?,
            Thunk::CrtStrncatS => self.crt_strncat_s(memory, a1, a2, a3, a4)?,
            Thunk::CrtWcscpyS => self.crt_wcscpy_s(memory, a1, a2, a3)?,
            Thunk::CrtWcsncpyS => self.crt_wcsncpy_s(memory, a1, a2, a3, a4)?,
            Thunk::CrtWcscatS => self.crt_wcscat_s(memory, a1, a2, a3)?,
            Thunk::CrtWcsncatS => self.crt_wcsncat_s(memory, a1, a2, a3, a4)?,
            Thunk::CrtStrncat => self.crt_strncat(memory, a1, a2, a3)?,
            Thunk::CrtWcsncat => self.crt_wcsncat(memory, a1, a2, a3)?,
            Thunk::CrtStrspn => self.crt_strspn(memory, a1, a2, false)?,
            Thunk::CrtStrcspn => self.crt_strspn(memory, a1, a2, true)?,
            Thunk::CrtStrpbrk => self.crt_strpbrk(memory, a1, a2)?,
            Thunk::CrtWcsspn => self.crt_wcsspn(memory, a1, a2, false)?,
            Thunk::CrtWcscspn => self.crt_wcsspn(memory, a1, a2, true)?,
            Thunk::CrtWcspbrk => self.crt_wcspbrk(memory, a1, a2)?,
            Thunk::CrtWcsicmp => self.crt_wcsicmp(memory, a1, a2, usize::MAX)?,
            Thunk::CrtWcsnicmp => self.crt_wcsicmp(memory, a1, a2, a3 as usize)?,
            Thunk::CrtIswalpha
            | Thunk::CrtIswdigit
            | Thunk::CrtIswalnum
            | Thunk::CrtIswspace
            | Thunk::CrtIswupper
            | Thunk::CrtIswlower
            | Thunk::CrtIswxdigit
            | Thunk::CrtIswprint
            | Thunk::CrtIswcntrl
            | Thunk::CrtIswpunct
            | Thunk::CrtIswgraph
            | Thunk::CrtTowlower
            | Thunk::CrtTowupper => crt_fd::crt_wctype(thunk, a1 as u32),
            Thunk::CrtMktime64 => self.crt_mktime64(memory, a1)?,
            Thunk::CrtDifftime64 => {
                let diff = (a1 as i64 - a2 as i64) as f64;
                state.xmm[0] = [0; 16];
                state.xmm[0][..8].copy_from_slice(&diff.to_bits().to_le_bytes());
                0
            }
            Thunk::CrtStrftime => self.crt_strftime(memory, a1, a2, a3, a4, false)?,
            Thunk::CrtWcsftime => self.crt_strftime(memory, a1, a2, a3, a4, true)?,
        };

        state.regs[0] = ret_val;
        state.regs[RSP] = old_rsp.wrapping_add(8);
        state.rip = ret_addr;
        Ok(ThunkOutcome::Continue)
    }
}

fn metadata_mtime_filetime(meta: &stdfs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| FILETIME_UNIX_EPOCH_OFFSET.saturating_add((d.as_nanos() / 100) as u64))
        .unwrap_or(FILETIME_UNIX_EPOCH_OFFSET)
}

fn io_err_to_win32(err: &io::Error) -> u32 {
    match err.kind() {
        io::ErrorKind::NotFound => ERROR_FILE_NOT_FOUND,
        io::ErrorKind::PermissionDenied => ERROR_ACCESS_DENIED,
        io::ErrorKind::AlreadyExists => ERROR_ALREADY_EXISTS,
        io::ErrorKind::DirectoryNotEmpty => ERROR_DIR_NOT_EMPTY,
        _ => ERROR_INVALID_PARAMETER,
    }
}

fn is_canonical(addr: u64) -> bool {
    !((1 << 47)..0xffff_8000_0000_0000).contains(&addr)
}

fn read_u32(memory: &GuestAddressSpace, addr: u64) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    memory.read(addr, &mut buf).map_err(runtime_error)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64(memory: &GuestAddressSpace, addr: u64) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    memory.read(addr, &mut buf).map_err(runtime_error)?;
    Ok(u64::from_le_bytes(buf))
}

fn write_u32(memory: &mut GuestAddressSpace, addr: u64, val: u32) -> io::Result<()> {
    memory
        .write(addr, &val.to_le_bytes())
        .map_err(runtime_error)
}

fn write_u64(memory: &mut GuestAddressSpace, addr: u64, val: u64) -> io::Result<()> {
    memory
        .write(addr, &val.to_le_bytes())
        .map_err(runtime_error)
}

fn read_ascii_z(memory: &GuestAddressSpace, addr: u64, max_len: usize) -> io::Result<String> {
    let mut out = Vec::new();
    for i in 0..max_len {
        let mut b = [0u8; 1];
        memory
            .read(addr + i as u64, &mut b)
            .map_err(runtime_error)?;
        if b[0] == 0 {
            break;
        }
        out.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn read_utf16_z(memory: &GuestAddressSpace, addr: u64, max_chars: usize) -> io::Result<String> {
    let mut units = Vec::new();
    for i in 0..max_chars {
        let mut b = [0u8; 2];
        memory
            .read(addr + (i as u64) * 2, &mut b)
            .map_err(runtime_error)?;
        let u = u16::from_le_bytes(b);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    Ok(String::from_utf16_lossy(&units))
}

pub(super) fn canonical_builtin_dll(dll_lower: &str) -> Option<&'static str> {
    let stem = dll_lower.strip_suffix(".dll").unwrap_or(dll_lower);
    match stem {
        "kernel32" | "kernelbase" => Some("kernel32.dll"),
        "ntdll" => Some("ntdll.dll"),
        "ucrtbase" | "msvcrt" => Some("ucrtbase.dll"),
        "vcruntime140" | "vcruntime140_1" => Some("vcruntime140.dll"),
        _ if stem.starts_with("api-ms-win-core-") => Some("kernel32.dll"),
        _ if stem.starts_with("api-ms-win-crt-") => Some("ucrtbase.dll"),
        _ => None,
    }
}

pub(super) fn builtin_module_handle(dll_lower_with_ext: &str) -> Option<u64> {
    match canonical_builtin_dll(dll_lower_with_ext)? {
        "kernel32.dll" => Some(KERNEL32_HANDLE),
        "ntdll.dll" => Some(NTDLL_HANDLE),
        "ucrtbase.dll" => Some(UCRTBASE_HANDLE),
        "vcruntime140.dll" => Some(VCRUNTIME140_HANDLE),
        _ => None,
    }
}

pub(super) fn builtin_dll_for_handle(handle: u64) -> Option<&'static str> {
    match handle {
        KERNEL32_HANDLE => Some("kernel32.dll"),
        NTDLL_HANDLE => Some("ntdll.dll"),
        UCRTBASE_HANDLE => Some("ucrtbase.dll"),
        VCRUNTIME140_HANDLE => Some("vcruntime140.dll"),
        _ => None,
    }
}
