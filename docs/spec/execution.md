# Execution

ID prefix: EXEC

This spec covers the contract that Tier 0 and the AArch64 translator share. The a64 engine has its own spec, [a64.md](a64.md); [README.md](README.md) explains the format. Source code and layout tests define layouts, so offsets are not repeated here. The module docs of `adv-cpu-core::execution_abi` explain the design.

## Shared

### EXEC-CORE-1 Authoritative state

**Rule**: `CpuState` is the authoritative guest state that Tier 0 and a64 share. `ExecutionContext` MAY hold restartable REP progress. `ExecutionContext` MUST NOT hold a live host continuation that belongs to another owner.
**Verification**: Review — no single test can observe the ownership constraint.

### EXEC-CORE-3 BSWAP with an operand-size prefix

**Rule**: `BSWAP` with an operand-size prefix MUST clear the low 16 bits of the destination and keep the high 16 bits and EFLAGS. The 32-bit form MUST reverse all four bytes. Every engine MUST match the interpreter and MUST NOT emit an undefined host form.
**Verification**: Test
**Basis**: [Intel SDM Volume 2, BSWAP](https://cdrdv2-public.intel.com/774492/325383-sdm-vol-2abcd.pdf) leaves the 16-bit result undefined.

> Note: this is a compatibility choice of the guest CPU, not a claim about every physical processor.

### EXEC-CORE-4 Audio call marks

**Rule**: Thunks MUST classify audio bindings at registration, and dispatch MUST record their latest call using the guest wait-deadline clock. Thread queries MUST report whether that timestamp is strictly after the supplied time, without affecting scheduling.
**Verification**: Test

| Binding | Audio classification |
|---|---|
| dsound.dll | All functions and COM methods |
| quartz.dll | All functions and COM methods, including interfaces registered by dshow |
| wmvcore.dll | All functions and COM methods |
| winmm.dll | Names starting with waveOut, waveIn, midiOut, mci, mixer, aux, PlaySound, or sndPlaySound |
| Other bindings | Not audio; winmm timer functions are excluded |
| Never called audio / unknown thread | No timestamp; query returns false |

For GFX-PACE-1, the machine MUST also track audio service time per context.
DirectSound buffer `GetStatus` MUST update the call timestamp without renewing
service time. Other audio traps and observed guest audio references MUST update
both timestamps. An unsampled reference MUST count as audio activity until
the execution owner observes it under PROC-MACH-8.

### EXEC-CORE-5 Tier 0 baseline accounting

**Rule**: Diagnostic reports MUST count completed Tier 0 instructions separately from instruction/REP-element work units. Throughput MUST divide retired instructions by elapsed host wall seconds, including waits. Disabled counting MUST report null, without adding default hot-path timing.
**Verification**: Test

Exact retirement is enabled by `--profile`, `--frame-budget`, or the live debugger. The synthetic `tier0_baseline` example exercises integer loops, REP strings, x87, MMX mixed with integer operations and indirect calls, asserting completed-instruction counts.

### EXEC-CORE-6 Tier 0 decode cache validity

**Rule**: Tier 0 MAY skip private and coherent shared view validation only when the block's last validated owner generation matches. Page-version, mapping and permission changes MUST advance that generation, and generations MUST distinguish memory owners. Changed generations and non-coherent SHARED code MUST trigger validation on each entry, retaining decoded blocks only when permissions, mappings and bytes match.
**Verification**: Test

Cached successors MUST match entry EIP and block-cache generation. They MUST pass the same memory and native-publication revision checks as a lookup. Clearing either decode cache MUST advance the cache generation before any entry is reused. Successor hits MUST preserve entry stops, budgets and observation boundaries.

### EXEC-CORE-7 Observed data write barriers

**Rule**: `Memory::direct` MUST refuse writes intersecting observed bytes, including on non-executable pages. Checked stores intersecting observed bytes MUST advance the corresponding dependency versions. On non-executable pages, stores outside observed bytes MUST NOT invalidate dependencies.
**Verification**: Test

With software-checked memory, executable permission alone MUST NOT prevent `Memory::direct` writes to ordinary writable bytes outside observed dependencies.
Native host protection MUST retain its executable-page write barrier.

### EXEC-CORE-8 x87 data pointer

**Rule**: The x87 data pointer and data selector MUST change only when an x87 instruction with a memory operand records an unmasked exception. FLDENV, FRSTOR and FXRSTOR still load them.
**Verification**: Test

This is the behavior of processors that report FDP_EXCPTN_ONLY. Translated forms then need not store the operand address of every x87 memory access.

### EXEC-CORE-9 Underflow tininess

**Rule**: Every engine MUST detect tininess after rounding, for x87 and SSE alike. A result is tiny when its exact value, rounded to the destination precision with an unbounded exponent, lies below the smallest normal number.
**Verification**: Test
**Basis**: Berkeley SoftFloat's 8086 and 8086-SSE specializations and QEMU's x86 targets detect tininess after rounding; A64 detects it before rounding.

A product that rounds up to the smallest normal number therefore raises underflow only when it is tiny by that measure.

## AMD64 scalar step

### EXEC-AMD64-1 Move and effective address

**Rule**: AMD64 scalar MOV and LEA MUST preserve flags and unaffected register bits. A 32-bit destination MUST zero its upper half. RIP-relative LEA MUST use the full next RIP under 64-bit addressing.
**Verification**: Test

### EXEC-AMD64-2 Uncommitted steps

**Rule**: An incomplete, invalid or unsupported AMD64 scalar instruction MUST leave registers, flags and RIP unchanged.
**Verification**: Test

### EXEC-AMD64-3 Sparse guest pages

**Rule**: AMD64 page operations MUST check the complete aligned canonical range before changing mappings or permissions. Mappings MUST respect page limits and reject overlap, and failed reads or writes MUST preserve the destination. In-place updates MUST require read and write permissions and exclude every watched page.
**Verification**: Test

### EXEC-AMD64-4 Short executable fetch

**Rule**: The AMD64 step MUST fetch only from executable pages. A complete instruction MUST NOT fault for bytes after its end. An inaccessible required byte MUST leave all scalar state unchanged.
**Verification**: Test

### EXEC-AMD64-5 Scalar data operands

**Rule**: AMD64 scalar memory instructions MUST use checked guest data permissions. An inaccessible operand MUST NOT change the guest destination, flags or RIP. The AMD64 scalar step MUST reject invalid or unsupported LOCK-prefixed operations before accessing operands.
**Verification**: Test

### EXEC-AMD64-6 Scalar arithmetic flags

**Rule**: AMD64 ADD, SUB, AND, XOR, CMP and 64-bit ROL MUST set defined flags at the operand width. Two-register IMUL MUST truncate the product and set CF and OF when the signed product cannot fit the destination. Undefined flags MUST retain their previous values.
**Verification**: Test

### EXEC-AMD64-7 Near scalar transfers

**Rule**: AMD64 near CALL and RET MUST store or load a full 64-bit return address. A failed stack access or noncanonical taken target MUST preserve RIP and RSP. A reported return MUST distinguish a committed RET from a branch.
**Verification**: Test

### EXEC-AMD64-8 Scalar 64-bit stack frames

**Rule**: AMD64 register PUSH and POP and LEAVE MUST use checked 64-bit stack accesses before committing state. PUSH RSP MUST store the original RSP, and POP RSP MUST retain the popped value.
**Verification**: Test

### EXEC-AMD64-9 Indirect near transfers

**Rule**: AMD64 indirect CALL and JMP MUST read a full-width guest target before changing RIP or RSP. A CALL target read MUST use the pre-push registers. A committed transfer MUST check execute permission only when fetching the target.
**Verification**: Test

### EXEC-AMD64-10 Legacy SSE moves

**Rule**: Legacy AMD64 MOVAPS MUST use 16-byte aligned guest memory operands. MOVQ to an XMM register MUST clear its upper 64 bits. A failed move MUST leave the destination and RIP unchanged.
**Verification**: Test

### EXEC-AMD64-11 Scalar double arithmetic

**Rule**: AMD64 scalar double arithmetic MUST preserve the upper 64 bits of its register destination. Rounding and exceptions MUST use MXCSR. An unmasked arithmetic exception MUST commit only its MXCSR flags, not the destination or RIP.
**Verification**: Test

### EXEC-AMD64-12 Signed dword promotion

**Rule**: MOVSXD r64 MUST sign-extend the low 32 register bits or the addressed dword into its 64-bit destination. MOVSXD r64 MUST preserve guest flags.
**Verification**: Test

### EXEC-AMD64-13 Register less-than results

**Rule**: Register SETL MUST write 1 when SF and OF differ and 0 otherwise. Register SETB MUST write 1 when CF is set and 0 otherwise. Both forms MUST preserve flags and unaffected register bits.
**Verification**: Test

### EXEC-AMD64-14 Register bit test

**Rule**: Register TEST MUST set defined flags from the operand-width bitwise AND. Register TEST MUST preserve both operands and undefined flags.
**Verification**: Test

### EXEC-AMD64-15 Multibyte alignment NOPs

**Rule**: AMD64 NOP r/m16 and r/m32 MUST advance RIP by their decoded length. These forms MUST NOT access the encoded operand or change other guest state. `ENDBR64` and `ENDBR32` MUST likewise advance RIP and leave other guest state unchanged.
**Verification**: Test

### EXEC-AMD64-16 Register dword conditional selection

**Rule**: Register dword CMOVLE MUST select its source when ZF is set or SF differs from OF. Register dword CMOVNS MUST select its source when SF is clear. Both MUST preserve flags and clear the upper destination half even when retaining the destination dword.
**Verification**: Test

### EXEC-AMD64-17 Freestanding console limits

**Rule**: The console report MUST distinguish wall-time exhaustion from instruction exhaustion. A limit report MUST carry the number of retired guest instructions and no guest exit code. The command MUST exit nonzero on either limit.
**Verification**: Test

### EXEC-AMD64-18 Adjacent reserved stack page

**Rule**: A completed step moving RSP from the committed stack into the adjacent lower reserved page MUST commit only that page. The new page MUST be zeroed, readable, writable and nonexecutable. A failed step MUST NOT grow the stack.
**Verification**: Test

### EXEC-AMD64-19 App-local AMD64 DLL binding

**Rule**: The AMD64 console loader MUST resolve single-file app-local DLL imports by name and ordinal and apply DIR64 relocations when rebasing. Path-traversal names and unresolved or cyclic forwarded exports MUST be rejected. Final section permissions MUST apply only after relocations and IAT writes complete.
**Verification**: Test

### EXEC-AMD64-20 Extended AMD64 integer and condition set

**Rule**: Extended AMD64 integer arithmetic, unary, shift, rotate, extension, `BSWAP` and `XCHG` instructions MUST match architectural width and flag rules. Full `Jcc`, `SETcc`, `CMOVcc`, `TEST` and `IMUL` forms MUST check memory operands, and `INC` and `DEC` MUST preserve CF. `RCL`, `RCR`, `SHLD` and `SHRD` MUST apply the architectural count mask and defined flags.
**Verification**: Test

### EXEC-AMD64-21 Extended AMD64 SSE moves, arithmetic, comparisons and conversions

**Rule**: AMD64 `MOVUPS`, `MOVUPD`, `MOVDQU`, `MOVAPD`, `MOVDQA`, `MOVD`, `MOVSS`, `MOVSD` and 128-bit bitwise SSE ops MUST obey alignment and zeroing rules. Scalar `CVT` MUST honor MXCSR rounding and preserve upper lanes. Narrowing packed `CVT` MUST clear the high 64 bits, `LDMXCSR` MUST reject reserved bits above 15, and `STMXCSR` MUST store MXCSR.

`MASKMOVDQU` MUST write only the bytes selected by the high bits of the mask to the implicit destination, leaving the index unchanged.
**Verification**: Test

### EXEC-AMD64-77 Legacy SSE comparison masks

**Rule**: `CMPPS`, `CMPPD`, `CMPSS` and `CMPSD` MUST write all-ones or all-zero masks according to the low three predicate bits. Scalar forms MUST preserve the upper lanes. Signaling NaNs MUST raise invalid for every predicate, and quiet NaNs MUST raise invalid for predicates 1, 2, 5 and 6.
**Verification**: Test

### EXEC-AMD64-22 GS segment base and minimal Win64 TEB/PEB

**Rule**: AMD64 `GS`-prefixed memory accesses MUST add `gs_base` when nonzero and reject `GS` when zero, while `LEA` MUST ignore segment bases. The console loader MUST map a Win64 TEB and PEB, bind `gs_base` to the TEB, and update TEB StackLimit on stack growth.
**Verification**: Test

### EXEC-AMD64-23 Stack immediates, divide/multiply, bit ops and string ops

**Rule**: AMD64 immediate/memory `PUSH`, memory `POP`, `RET imm16`, single-operand `MUL`/`IMUL`/`DIV`/`IDIV`, `BT`/`BTS`/`BTR`/`BTC`, `BSF`/`BSR`, flag control and `MOVS`/`STOS`/`CMPS`/`SCAS` MUST match architectural width and flag rules. `DIV` and `IDIV` MUST report divide errors without committing state, and repeated string ops MUST advance one element per step. `PUSHFQ`, `POPFQ`, `LAHF`, `SAHF` and `LODS` MUST match architectural rules, with user-mode `POPFQ` leaving `IF` unchanged and writing `AC` and `ID`.
**Verification**: Test

### EXEC-AMD64-24 Packed SSE2 integer, shuffle, mask, shift and float ops

**Rule**: AMD64 packed SSE2 integer arithmetic, comparisons, bitmasks, shuffles, unpacks, shifts, half-lane moves and packed float ops MUST require 16-byte alignment on 128-bit memory operands. Packed float ops MUST honor MXCSR across all lanes and MUST NOT commit destination bytes on unmasked exceptions. `PEXTRW`, `PINSRW` and `PMINSW` MUST extract, insert and take signed word minima.

`PAVGB` and `PAVGW` MUST round unsigned lane averages upward without overflow.
**Verification**: Test

### EXEC-AMD64-25 Builtin Win64 kernel32 console thunks

**Rule**: Without an app-local `kernel32.dll`, the AMD64 console loader MUST bind supported `kernel32.dll` imports to unmapped host thunk slots. Unsupported symbols MUST be rejected at load time. Dispatched thunks MUST honor the Win64 calling convention, sync `LastError` in TEB, and terminate on `ExitProcess`.
**Verification**: Test

### EXEC-AMD64-26 Explicit native console

**Rule**: The AMD64 native console MUST share the interpreter loader and executor, require an explicit backend, bind imports, and run TLS callbacks. An admitted instruction MUST execute natively from executable guest bytes, while a declined instruction or unsupported call MUST run one interpreter step. It MUST separately count native register, vector, control, `CPUID` and `RDTSC` steps, plus checked guest reads and writes, excluding a checked plain root return.
**Verification**: Test

### EXEC-AMD64-27 Win64 static TLS and DllMain initialization

**Rule**: The AMD64 console loader MUST allocate static TLS blocks, publish the TLS array at `TEB+0x58`, and run TLS callbacks before entry. App-local DLLs with executable entry points MUST run `DllMain` in dependency order with `DLL_PROCESS_ATTACH`. A `FALSE` return from `DllMain` MUST abort startup before the executable entry runs.
**Verification**: Test

### EXEC-AMD64-28 Win64 .pdata unwinding and SEH dispatch

**Rule**: The AMD64 console loader MUST index static `.pdata` tables and expose `RtlLookupFunctionEntry`, `RtlVirtualUnwind`, `RtlCaptureContext`, `RtlRestoreContext` and dynamic function table thunks. `RaiseException` MUST unwind frames via `UNWIND_INFO`, invoke language handlers or `SetUnhandledExceptionFilter`, and exit with the exception code when unhandled.
**Verification**: Test

### EXEC-AMD64-29 Win64 RtlUnwindEx and hardware fault SEH routing

**Rule**: Builtin `RtlUnwindEx` and `RtlUnwind` MUST unwind frames via `UNWIND_INFO`, invoke `UNW_FLAG_UHANDLER` handlers with `EXCEPTION_UNWINDING`, and resume at the target IP with the return value. Architectural divide, access-violation, misaligned-SIMD and SIMD faults MUST route through SEH dispatch and return a host error when unhandled.
**Verification**: Test

### EXEC-AMD64-30 Win64 dynamic DLL loading and GetProcAddress

**Rule**: Builtin `LoadLibraryA`, `LoadLibraryW`, `LoadLibraryExA` and `LoadLibraryExW` MUST load app-local DLLs, apply relocations, bind imports, and run `DllMain` with `DLL_PROCESS_ATTACH`. `GetModuleHandleA`, `GetModuleHandleW`, `LoadLibraryA`, `LoadLibraryW` and `GetProcAddress` MUST resolve builtin `kernel32.dll` and `ntdll.dll` thunks and loaded DLL exports. `FreeLibrary` MUST decrement dynamic reference counts and run `DllMain` with `DLL_PROCESS_DETACH` on zero.
**Verification**: Test

### EXEC-AMD64-31 Win64 CRT startup, environment and synchronization thunks

**Rule**: Builtin `kernel32.dll` thunks MUST expose command-line, environment, startup-info, module-filename, pointer-encoding and time queries for Win64 CRT startup. Critical-section thunks MUST track lock, owner and recursion counts in `RTL_CRITICAL_SECTION`. `FlsAlloc`, `FlsGetValue`, `FlsSetValue` and `FlsFree` MUST manage FLS slots and invoke non-null callbacks with non-null values on free.
**Verification**: Test

### EXEC-AMD64-32 Win64 console I/O and character-encoding thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `SetStdHandle`, `GetConsoleMode`, `WriteConsoleA`, `WriteConsoleW`, `FlushFileBuffers` and non-blocking `ReadFile` on standard handles. `MultiByteToWideChar`, `WideCharToMultiByte`, `GetCPInfo` and `GetStringTypeW` MUST support UTF-8 and ASCII/Latin-1 codepages, size queries, and `ERROR_INSUFFICIENT_BUFFER` reporting.
**Verification**: Test

### EXEC-AMD64-33 AMD64 LOCK-prefixed atomics and memory fences

**Rule**: AMD64 `LOCK`-prefixed memory ALU, unary, bit-modify, `XCHG`, `XADD`, `CMPXCHG`, `CMPXCHG8B` and `CMPXCHG16B` instructions MUST check read and write permissions before committing state. `CMPXCHG16B` MUST require 16-byte alignment, and `PAUSE`, `MFENCE`, `LFENCE` and `SFENCE` MUST advance RIP without modifying operands or flags.
**Verification**: Test

### EXEC-AMD64-34 Win64 app-local file and path thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `CreateFileA`, `CreateFileW`, `SetFilePointerEx`, `GetFileSizeEx`, `SetEndOfFile`, `DeleteFileA`, `DeleteFileW` and `GetFileAttributesA`, `GetFileAttributesW` scoped to the app directory. `ReadFile`, `WriteFile`, `FlushFileBuffers`, `GetFileType` and `CloseHandle` MUST support open disk handles. `GetCurrentDirectoryA`, `GetCurrentDirectoryW`, `SetCurrentDirectoryA`, `SetCurrentDirectoryW`, `CreateDirectoryA`, `CreateDirectoryW`, `GetFullPathNameA` and `GetFullPathNameW` MUST normalize paths within `C:\` and reject traversal outside it.
**Verification**: Test

### EXEC-AMD64-35 Win64 directory enumeration, metadata and temp-path thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `FindFirstFileA`, `FindFirstFileW`, `FindNextFileA`, `FindNextFileW` and `FindClose` scoped to the app directory with wildcard matching. `RemoveDirectoryA`, `RemoveDirectoryW`, `MoveFileA`, `MoveFileW`, `MoveFileExA` and `MoveFileExW` MUST enforce `C:\` sandbox confinement. `GetFileInformationByHandle`, `GetTempPathA` and `GetTempPathW` MUST report handle metadata and an app-local temp directory.
**Verification**: Test

### EXEC-AMD64-36 Win64 file copy, attributes, timestamps and temp-file thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `CopyFileA`, `CopyFileW`, `SetFileAttributesA`, `SetFileAttributesW`, `GetFileAttributesExA`, `GetFileAttributesExW`, `GetTempFileNameA` and `GetTempFileNameW` confined to the app directory under `C:\`. `GetFileTime` and `SetFileTime` MUST read and update open-handle `FILETIME` timestamps.
**Verification**: Test

### EXEC-AMD64-37 Win64 event synchronization, wait, sleep and calendar time thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `CreateEventA`, `CreateEventW`, `SetEvent`, `ResetEvent`, `WaitForSingleObject`, `Sleep`, `GetSystemTime` and `GetLocalTime`, with `CloseHandle` releasing event handles. Auto-reset events MUST clear on a satisfied wait, unsignaled single-threaded waits MUST return `WAIT_TIMEOUT`, and `Sleep` MUST advance monotonic tick queries without blocking the host.
**Verification**: Test

### EXEC-AMD64-38 Win64 file mapping and view thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `CreateFileMappingA`, `CreateFileMappingW`, `MapViewOfFile`, `UnmapViewOfFile` and `FlushViewOfFile` for open files and `INVALID_HANDLE_VALUE` mappings. Views MUST enforce mapping protection, flush writable changes on flush or unmap, and release mapping handles via `CloseHandle`.
**Verification**: Test

### EXEC-AMD64-39 Win64 mutex, semaphore, multi-object wait and system info thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `CreateMutexA`, `CreateMutexW`, `ReleaseMutex`, `CreateSemaphoreA`, `CreateSemaphoreW`, `ReleaseSemaphore`, `WaitForMultipleObjects`, `GetSystemInfo` and `GetNativeSystemInfo`. `CloseHandle` MUST release mutex and semaphore handles. `WaitForMultipleObjects` MUST check all handles atomically for `bWaitAll` and return `WAIT_OBJECT_0 + index` otherwise.
**Verification**: Test

### EXEC-AMD64-40 Win64 environment variable, version and locale thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `GetEnvironmentVariableA`, `GetEnvironmentVariableW`, `SetEnvironmentVariableA`, `SetEnvironmentVariableW`, `ExpandEnvironmentStringsA`, `ExpandEnvironmentStringsW`, `GetVersionExA`, `GetVersionExW`, `GetUserDefaultLCID`, `GetLocaleInfoA` and `GetLocaleInfoW`. Environment lookups MUST be case-insensitive, and `SetEnvironmentVariable` with a null value MUST delete the entry.
**Verification**: Test

### EXEC-AMD64-41 Win64 handle duplication, file locking and console mode thunks

**Rule**: Builtin `kernel32.dll` thunks MUST implement `DuplicateHandle`, `LockFile`, `UnlockFile`, `LockFileEx`, `UnlockFileEx` and `SetConsoleMode`. `DuplicateHandle` MUST reject non-current process handles and honor `DUPLICATE_CLOSE_SOURCE`. Overlapping exclusive file locks MUST fail with `ERROR_LOCK_VIOLATION` until unlocked.
**Verification**: Test

### EXEC-AMD64-42 Win64 PE export forwarders and API-set redirection

**Rule**: The AMD64 console loader and `GetProcAddress` MUST resolve PE export forwarder strings (`DLL.Symbol` and `DLL.#Ordinal`) across app-local and builtin modules. Forwarder traversal MUST enforce single-file DLL names and reject missing targets, traversal names, and chains exceeding 16 hops. Builtin `api-ms-win-core-*`, `kernelbase.dll`, and `api-ms-win-crt-*` names MUST redirect to their canonical builtin modules.
**Verification**: Test

### EXEC-AMD64-43 Win64 builtin dynamic CRT compatibility thunks

**Rule**: Without app-local CRT DLLs, the AMD64 console loader MUST bind supported `ucrtbase.dll`, `vcruntime140.dll`, `msvcrt.dll`, and `api-ms-win-crt-*` imports to builtin thunks. Builtin CRT thunks MUST support heap, memory, string, standard-stream stdio, `errno`, `argv`, `_initterm`, `_initterm_e`, onexit tables, `atexit`, `exit`, `_exit`, and `abort`. `_execute_onexit_table`, `_cexit`, and `exit` MUST invoke registered callbacks in LIFO order before returning or exiting.
**Verification**: Test

### EXEC-AMD64-44 Win64 CRT formatted output thunks

**Rule**: Builtin CRT thunks MUST implement `__stdio_common_vfprintf`, `__stdio_common_vsprintf`, `printf`, `fprintf`, `sprintf`, `snprintf`, `_snprintf`, `vprintf`, `vfprintf`, `vsprintf`, `vsnprintf`, and `_vsnprintf`. Format parsing MUST support flags, literal or `*` width and precision, length modifiers, and integer, pointer, string, character, and float specifiers. `snprintf` and `vsnprintf` MUST return the full untruncated length, while legacy `_snprintf` and `_vsnprintf` MUST return `-1` on truncation.
**Verification**: Test

### EXEC-AMD64-45 Win64 CRT file streams and string conversion thunks

**Rule**: Builtin CRT thunks MUST implement app-local `FILE*` streams for `fopen`, `fopen_s`, `fclose`, `fread`, `fwrite`, `fputs`, `fputc`, `fgetc`, `fgets`, `ungetc`, `fseek`, `ftell`, and `rewind`. Stream operations MUST enforce `C:\` sandbox confinement, track EOF and error flags for `feof`, `ferror`, and `clearerr`, and support `fflush`, `remove`, and `rename`. Builtin CRT string and conversion thunks MUST implement `strcpy`, `strncpy`, `strcat`, `strstr`, `atoi`, `atol`, `atoll`, `strtol`, `strtoul`, `strtoll`, and `strtoull`.
**Verification**: Test

### EXEC-AMD64-46 Win64 CRT scanning, float conversion and sort/search thunks

**Rule**: Builtin CRT thunks MUST implement `sscanf`, `vsscanf`, and `__stdio_common_vsscanf` with width, assignment suppression, length modifiers, and scansets. `strtod`, `strtof`, and `atof` MUST return floating-point results in `XMM0`, update `endptr`, and set `ERANGE` on overflow or underflow. `qsort` and `bsearch` MUST invoke guest comparator callbacks using the Win64 calling convention.
**Verification**: Test

### EXEC-AMD64-47 Win64 CRT time, environment, ctype and wide-string thunks

**Rule**: Builtin CRT thunks MUST implement `_time64`, `time`, `_time32`, `clock`, `_gmtime64_s`, `_localtime64_s`, `getenv`, and `_putenv_s` with case-insensitive environment lookups. Builtin CRT thunks MUST implement ASCII `ctype` classification and case conversion functions. Builtin CRT thunks MUST implement `_stricmp`, `_strnicmp`, `_strdup`, `wcscpy`, `wcsncpy`, `wcscat`, `wcschr`, `wcsrchr`, `wcsncmp`, `wcsstr`, and `_wcsdup`.
**Verification**: Test

### EXEC-AMD64-48 Win64 CRT math, PRNG and integer helper thunks

**Rule**: Builtin CRT thunks MUST implement double- and single-precision transcendental, power, rounding, remainder, and decomposition math functions using `XMM0`/`XMM1` per the Win64 ABI. Builtin CRT thunks MUST implement `abs`, `labs`, `llabs`, `_abs64`, `div`, `ldiv`, `srand`, and MSVC-compatible `rand`.
**Verification**: Test

### EXEC-AMD64-49 Win64 CRT wide stdio, wide file path and findfirst64 thunks

**Rule**: Builtin CRT thunks MUST implement wide formatted output (`__stdio_common_vswprintf`, `__stdio_common_vfwprintf`, `swprintf`, `vswprintf`, `wprintf`, `fwprintf`, and `_snwprintf` variants). Builtin CRT thunks MUST implement wide file/stream operations (`_wfopen`, `_wfopen_s`, `_wremove`, `_wrename`, `fputws`, `fgetws`, `fputwc`, `fgetwc`) confined to the `C:\` app sandbox. Builtin CRT thunks MUST implement `_findfirst64`, `_findnext64`, `_findclose`, `_findfirst64i32`, and `_findnext64i32` over app-local wildcard matches.
**Verification**: Test

### EXEC-AMD64-50 Win64 CRT setjmp/longjmp, POSIX filesystem and stat thunks

**Rule**: Builtin CRT thunks MUST implement `_setjmp`, `setjmp`, `__intrinsic_setjmp`, and `longjmp`, saving and restoring Win64 nonvolatile GPRs, `XMM6`-`XMM15`, `MXCSR`, `RSP`, and `RIP`. Builtin CRT thunks MUST implement `_stat64`, `_stat64i32`, `_wstat64`, `_wstat64i32`, `_fstat64`, `_fstat64i32`, `_fileno`, and `_isatty`. Builtin CRT thunks MUST implement `_access`, `_mkdir`, `_rmdir`, `_chdir`, `_getcwd`, `_unlink`, `_fullpath`, and their wide variants confined to `C:\`.
**Verification**: Test

### EXEC-AMD64-51 Win64 CRT strtok, strerror, wide number and swscanf thunks

**Rule**: Builtin CRT thunks MUST implement `strtok`, `strtok_s`, `wcstok`, `wcstok_s`, `strerror`, `strerror_s`, `_strerror`, and `perror`. Builtin CRT thunks MUST implement `_wtoi`, `_wtol`, `_wtoll`, `wcstol`, `wcstoul`, `wcstoll`, `wcstoull`, `wcstod`, `wcstof`, and `_wtof`. Builtin CRT thunks MUST implement `swscanf`, `vswscanf`, and `__stdio_common_vswscanf` with width, suppression, length modifiers, and wide scansets.
**Verification**: Test

### EXEC-AMD64-52 Win64 CRT low-level file descriptor and handle interop thunks

**Rule**: Builtin CRT thunks MUST implement `_open`, `_wopen`, `_sopen_s`, `_wsopen_s`, `_creat`, `_read`, `_write`, `_close`, `_lseek`, `_lseeki64`, `_tell`, `_telli64`, `_eof`, `_filelength`, `_chsize`, and `_commit`. Builtin CRT thunks MUST implement `_dup`, `_dup2`, `_setmode`, `_get_osfhandle`, `_open_osfhandle`, `_fdopen`, and `_wfdopen` with `C:\` sandbox confinement.
**Verification**: Test

### EXEC-AMD64-53 Win64 CRT secure string, wide ctype and calendar formatting thunks

**Rule**: Builtin CRT thunks MUST implement `memcpy_s`, `memmove_s`, `strcpy_s`, `strncpy_s`, `strcat_s`, `strncat_s`, `strncat`, `strspn`, `strcspn`, `strpbrk`, and their wide variants, plus `_wcsicmp` and `_wcsnicmp`. Builtin CRT thunks MUST implement ASCII wide `ctype` classification and case conversion functions (`iswalpha` through `towupper`). Builtin CRT thunks MUST implement `_mktime64`, `mktime`, `_mkgmtime64`, `_difftime64`, `difftime`, `strftime`, and `wcsftime`.
**Verification**: Test

### EXEC-AMD64-54 AMD64 CPUID and RDTSC

**Rule**: AMD64 `CPUID` MUST write the virtual long-mode profile into `EAX`, `EBX`, `ECX` and `EDX` and MUST clear the upper 32 bits of those registers. The profile MUST advertise only complete AMD64 sets and MUST NOT report MMX, SSE3, AVX, XSAVE, `SYSCALL` or `RDTSCP`. AMD64 `RDTSC` MUST report monotonic 1 GHz elapsed real time in `EDX:EAX`, zero-extend those registers, and leave flags unchanged.
**Verification**: Test

### EXEC-AMD64-79 AMD64 SSSE3, SSE4 and bit-count forms

**Rule**: AMD64 MUST execute complete SSSE3, the listed SSE4.1/SSE4.2 packed forms, `CRC32`, and `POPCNT`/`LZCNT` with Intel SDM lane and flag semantics. Declined AArch64 JIT forms MUST fall back to the interpreter. Win32 Tier-1 results MUST stay unchanged.
**Verification**: Test

### EXEC-AMD64-55 Console failure diagnostics

**Rule**: A console failure report MUST name `unsupported_instruction`, `memory_fault` or `load_failure` when that cause applies. A budget stop MUST keep `time_limit` or `instruction_limit`. A failed start MUST NOT use `guest_exit`.
**Verification**: Test

### EXEC-AMD64-56 Win64 thread create, wait and process exit

**Rule**: Builtin `kernel32.dll` thunks MUST implement thread create, wait, suspend, resume, identity and process-exit APIs. `CreateThread` MUST give the new thread its own TEB, and `CREATE_SUSPENDED` MUST keep it from running until `ResumeThread`. Returning from the primary entry MUST end the process, while primary `ExitThread` MUST keep other live threads running.
**Verification**: Test

### EXEC-AMD64-57 Win64 per-thread TLS and scheduled waits

**Rule**: `TlsGetValue` and `TlsSetValue` MUST use the current thread slots. A wait with a nonzero timeout MUST run other ready guest threads before `WAIT_TIMEOUT`. A mutex owned by one thread MUST stay unsignaled for a different thread, and an unhandled worker exception MUST exit with that code.
**Verification**: Test

### EXEC-AMD64-58 Relocatable EXE load and 64-bit console addresses

**Rule**: The console loader MUST relocate a relocatable AMD64 executable when its preferred range cannot be used. Relocations MUST finish before imports and TLS resolve, and the PEB and layout entry MUST use that loaded base. An unrebased image MUST fail that load, and equal low 32-bit console addresses MUST stay distinct.
**Verification**: Test

### EXEC-AMD64-59 Win64 console process query, sync and CRT threads

**Rule**: Builtin console thunks MUST implement `_beginthreadex`, `_endthreadex`, `VirtualQuery`, `GetModuleHandleExW` and `DisableThreadLibraryCalls`. Vectored exception handlers MUST run before frame handlers, and continue handlers MUST run after those frames. Condition variables, SRW locks and `InitOnceExecuteOnce` MUST schedule other ready guest threads while waiting.
**Verification**: Test

### EXEC-AMD64-60 Win64 Wine session start

**Rule**: An AMD64 image MUST start through the normal CLI when `--wine` resolves a ready Wine64 tree at `DIST` or under `DIST/win64`. Missing trees, partial roots that shadow a ready subtree, and command lines over 1024 UTF-16 units MUST fail the start. Explicit `--backend jit` MUST use the block engine with interpreter fallback where supported, and reports MUST name the actual backend.
**Verification**: Test

### EXEC-AMD64-71 Local Wine64 package manifest

**Rule**: A Wine64 package check MUST require the core AMD64 PE32+ modules and x86_64 ELF64 shared objects. An external wineserver binary, when present, MUST be an executable Linux x86_64 ELF64 program. The runtime server MUST run in-process, MUST NOT require that binary, and verification MUST reject inventory, header and link mismatches without executing contents.
**Verification**: Test

### EXEC-AMD64-61 Win64 device fronts on the shared store

**Rule**: Win64 GDI, DirectDraw, Direct3D, DirectSound, DirectShow and input fronts MUST draw, mix and read input through the shared surface store and mixer. They MUST NOT add a second device stack. A bitmap selected into a memory DC MUST receive its drawing operations, and ordinary pixel copies MUST preserve the source-to-destination offset when clipped.
The Win64 virtual desktop, work area, GDI device caps and DXGI output MUST agree on monitor dimensions independently of window resizing. A visible Win64 window with a window procedure MUST receive `WM_SIZE` with the dimensions returned by `GetClientRect` on first display and when those dimensions change. Moving the window alone MUST NOT repeat the notification. Raw keyboard make codes MUST exclude key message flags.
`GetDeviceCaps` on a live display DC MUST report the current display mode's refresh rate for `VREFRESH`.
On Win64, a successful DXGI `ResizeTarget` MUST update the dimensions used by `GetClientRect` and mouse input without resizing the back buffers.
On x64, both WNDCLASS and WNDCLASSEX MUST associate their window procedure with the class name at offset 64. Registration and creation MUST use the character encoding of the called API and support class atoms.

New and existing Win64 prefixes MUST register the audio resampler COM class through `resampledmo.dll` when the registration is missing.
The Win64 file playback front MUST use the shared DirectShow interface slots and scoped guest file lookup. A failed open MUST return an error. With media enabled, completion MUST wake guest waits without blocking the scheduler. Reading the queued event MUST leave the completion result available to WaitForCompletion.
**Verification**: Test

### EXEC-AMD64-62 AMD64 x87 stack, control word and FXSAVE

**Rule**: AMD64 `FNSTCW`, `FSTCW`, `FLDCW`, `FNCLEX` and `FNINIT` MUST save, load or reset the x87 control and status words. `FXSAVE` and `FXRSTOR` MUST keep MXCSR and XMM registers in the 512-byte image. `FNINIT` MUST set the control word to `0x037F`.

Supported x87 arithmetic and memory forms MUST use the full AMD64 effective address and preserve the stack on a failed store. The FXSAVE image MUST preserve register values and the abridged tag word.
Supported MMX moves, packed arithmetic, shifts and interleaves MUST alias physical x87 registers, clear TOP and mark all tags valid only on success. MMX register writes MUST set the high 16 bits to all ones. `EMMS` MUST mark all tags empty.
**Verification**: Test

### EXEC-AMD64-63 AMD64 segment selector moves

**Rule**: AMD64 `MOV` to or from `CS`, `DS`, `ES`, `FS`, `GS` or `SS` MUST transfer the 16-bit selector. A 32-bit or 64-bit destination MUST zero-extend that selector. Win64 state MUST start with `CS` `0x33`, `FS` `0x53` and `DS`, `ES`, `SS` and `GS` `0x2B`.
**Verification**: Test

### EXEC-AMD64-64 Wine64 builtin relocation and Unix function tables

**Rule**: A Wine64 session MUST relocate a builtin whose preferred base is occupied by a different image. `NtQueryVirtualMemory` class `MemoryWineUnixFuncs` MUST return that module's Unix function table.
**Verification**: Test

### EXEC-AMD64-65 Win64 win32k syscalls

**Rule**: A Wine64 session MUST serve win32k system calls through the shared GDI, user and input fronts. `NtUserGetSystemDpiForProcess` MUST return 96. `NtUserInitializeClientPfnArrays` MUST succeed.
**Verification**: Test

### EXEC-AMD64-66 Wine64 elapsed clocks

**Rule**: While a Wine64 session executes, the shared tick counts MUST reflect elapsed monotonic session time in milliseconds. The low 32-bit count MUST wrap without resetting the 64-bit count, and interrupt time MUST use 100 ns units. Waiting or polling MUST NOT freeze the published clock indefinitely.

`NtQueryPerformanceCounter` MUST use the same monotonic origin and report 10,000,000 ticks per second, matching Wine's `RtlQueryPerformanceFrequency`.

When time skip is enabled, an idle Wine64 session MAY advance that same
monotonic origin to the next wait deadline while Ctrl is held, or before
the first presented frame when every live thread waits on a clock
deadline (PROC-CLOCK-1). Once a child process handle exists, time skip
MUST stay disabled (PROC-CLOCK-2). `--no-time-skip` MUST disable both
paths.
**Verification**: Test

### EXEC-AMD64-70 Win64 scoped file name lookup

**Rule**: Wine64 MUST retain case-sensitive host spelling while matching Windows file names within the existing prefix and read-only distribution. Guest path components MUST NOT follow symbolic links or traverse outside the selected roots, including on relative opens through an existing directory handle. Unmapped drives and ambiguous case matches MUST fail rather than address unrelated host files.
Synchronous directory queries MUST return bounded, filtered records from the same scoped descriptor. They MUST require listing access and preserve the cursor on failed output validation. Restart MUST rewind the listing while retaining the first mask. Only ordinary children are listed; dot entries, links and 8.3 aliases are excluded. Async callbacks and extended enumeration flags are unsupported.
Basic and standard file information MUST come from the descriptor, not a new path lookup. Position information MUST report the live regular-file cursor. Name information MUST preserve the scoped name captured at open. Status blocks MUST report the actual bytes returned. Unsupported classes MUST NOT report success.
Network-open, attribute-tag and stat queries on existing scoped handles MUST require read-attributes access. Their fixed records MUST use descriptor metadata. Ordinary files and directories have no reparse tag. FileStatInformation MUST return a 72-byte record with the directory listing's file ID and only the read rights supported on the handle.
Named attribute queries MUST use the same scoped resolution and return the complete fixed record from descriptor metadata. They MUST validate output before opening a path.
Volume queries MUST use a scoped file or directory handle. Device and file-system attribute queries MUST reflect the virtual disk and its enforced read-only scope. They MUST NOT expose host labels, serial numbers or capacity.
Setting the file position MUST require an authorized buffered synchronous regular-file handle with data access. Invalid offsets or buffers MUST leave the cursor and outputs untouched. A seek MUST NOT alter file contents or extent.
Buffered synchronous resource reads MUST validate inputs and outputs before advancing the file cursor. They MUST return the actual byte count or EOF. This subset covers .arc, .dat, .ini, .txt and .g00 resources in the non-system C: namespace. Execution-capable opens, distribution handles and other modes retain the existing path.
Buffered synchronous writes to non-system C: .ini, .log, .sav and .dat files MUST validate access, offset, payload and status output before seeking or writing. They MUST report the actual written count. Append-only handles, atomic append requests and writes creating holes are outside this subset.
Explicit flushes in this save-data subset MUST check write or append access and the status block before syncing the existing regular-file descriptor. They MUST return the host sync result without changing the cursor or contents. Extended flushes are unsupported.
End-of-file updates to non-system C: .ini, .log, .sav and .dat files MUST validate write access, size and status output before trimming. End-of-file updates MUST NOT move the cursor, change other handles or extend a file. Other set information classes MUST NOT report success.
Deleting a non-system C: .ini, .log, .sav or .dat file MUST resolve through the scoped prefix or an existing directory handle without following links. Deletion MUST NOT remove distribution files, directories or links, and MUST NOT change anything on a failed request. Other deletion targets MUST NOT report success.
Renaming a non-system C: regular file MUST validate source access, scope, identity and complete input before moving. Renaming MUST NOT move distribution files, system files, directories, links or invalid targets, and MUST report a collision unless replacing is allowed. Other rename flags MUST NOT report success.
Delete-on-close requests through set information MUST validate delete access, non-system prefix scope and a sole open handle. A create option requesting delete-on-close MUST require delete access and a prefix regular file without the directory option. Closing a marked handle MUST remove only the still-identical captured file or empty directory and MUST NOT remove a replaced path. Unsupported disposition flags MUST NOT report success.
Basic-information updates on non-system C: .ini, .log, .sav and .dat files MUST validate write-attributes access, scope, supported attributes and timestamps before changing the descriptor. Updates MUST apply only access and write timestamps and the read-only attribute, and MUST NOT report creation or change timestamp updates. Unsupported attributes and timestamps MUST NOT change the file.
Directory creation MUST resolve within the scoped prefix or an existing directory handle without following links. Directory creation MUST create an absent path only when the directory option and create disposition request it, and MUST reject existing files and exclusive conflicts. Directory handles MUST report directory metadata without changing read-only scopes.
An unmapped C: read request MAY fall back to the executable's directory as a read-only game root when the prefix has no entry. The game root MUST NOT serve Windows system paths, direct writes, renames, deletions or attribute changes. Entry handles rooted in the game root MUST remain read-only. A mutation of an existing game-root file MUST copy it into the prefix before writing and MUST leave the game-root file unchanged. Exclusive creation and directory mutation requests MUST NOT report success against the game root.
**Verification**: Test

### EXEC-AMD64-69 Win64 server synchronization objects

**Rule**: Wine64 mutexes, semaphores and timers MUST retain real server object identity and report the server status for supported waits. A non-alertable immediate wait MUST NOT invent a signal for an unsignaled object. Unsupported synchronization, including timer queries with an unknown clock basis, MUST NOT report success.

A worker MUST be able to wait on a timer opened by another thread in the same process.
**Verification**: Test

### EXEC-AMD64-68 Win64 private data reservations

**Rule**: A null-base Wine64 private reservation MUST occupy a disjoint range and commit backing pages only on demand. Commits and protection changes MUST preserve bytes, roll back failures, and accept standard read, write, and execute protections. Release and decommit MUST free only owned pages, with decommit keeping the reservation and recommit returning zeroed bytes.
`ProcessThreadStackAllocation` for the current process with zero ZeroBits MUST return a disjoint private stack reservation in the 24-byte Win64 record. Invalid output buffers MUST NOT consume a reservation.
**Verification**: Test

### EXEC-AMD64-67 Wine64 global atoms

**Rule**: Wine64 global string atom calls MUST use the Wine server's shared table. They MUST preserve counted UTF-16 names, case-insensitive identity, reference counts and server errors. An invalid result buffer MUST NOT acquire an atom reference.
**Verification**: Test

### EXEC-AMD64-72 Continuous AMD64 block JIT and shared SSA tier

**Rule**: AMD64 JIT MUST run validated blocks natively and promote hot blocks via `translate::opt`. Writes, permission changes, and `FreeLibrary` MUST invalidate affected blocks. Instruction budgets and per-instruction fallback MUST preserve `EXEC-AMD64-26`, `ScalarState`, and `RegisterJit`.

Budget and fault exits MUST expose the last retired flags, including carry preserved by INC and DEC. Conditional exits sharing a publication sequence MUST keep independently patchable targets. Branches reusing host flags MUST match interpreter decisions and guest flags, including parity and carry. A memory conditional move MUST preserve the condition for later consumers. Borrowed register saves and restores MUST address the same slots beyond the pair displacement limit.

Prefetch hints MUST NOT fault on the hinted address. Non-temporal stores MUST preserve write checks and the alignment requirements of their scalar or vector forms.
**Verification**: Test — `adv-cpu-a64 --test amd64_differential`, `adv-runtime --lib -- win64::tests::jit_`

The console `--instruction-limit` flag defaults to `1000000` and rejects `0`. Declined instructions fall back individually without disabling compiled execution.

### EXEC-AMD64-83 Persistent AMD64 disk code cache

**Rule**: The AMD64 block engine MAY reload unlinked translated blocks from `{data_dir}/artifacts/amd64-code/v3`. A disk key MUST include the entry RIP, guest span bytes, and a codegen fingerprint. That fingerprint MUST cover `Amd64Runtime` layout, the AMD64 CPUID feature mask, format version, and codegen epoch.

A load MUST verify a payload SHA-256 over words and metadata. It MUST rewrite each stored `block_id` before install. It MUST delete the artifact when fingerprint, checksum, span, or rewrite checks fail. A load MUST reject span bytes that differ from guest memory. `--no-code-cache` MUST skip disk load and store.

Host trampoline addresses, address-space IDs, page versions, and Tier-2 blend summaries MUST NOT be persisted. Disk-cached blocks install with `blend: None` and re-qualify for Tier-2 blending on hot re-execution.
**Applies to**: AArch64
**Verification**: Test

### EXEC-AMD64-73 Wine64 cooperative guest threads and sleep

**Rule**: Wine64 MUST create, suspend, resume, query, and exit guest threads independently. Threads MUST schedule cooperatively with true sleep, keyed events, and alert-by-id waits. Waiting on a thread handle MUST wake upon exit.

Keyed and alert-by-ID waits MUST interpret positive deadlines against the system FILETIME clock and negative delays as relative intervals. An expired deadline MUST allow an immediate timeout.

The process and thread IDs in each TEB MUST match the server IDs used for wakeups.

Exited worker threads MUST keep waitable state and exit information while any guest handle remains open. Once all handles close, the scheduler MUST reclaim their slot, TEB, stack, and server handle. Alerting a parked thread by ID MUST yield cooperatively so a woken waiter avoids lock starvation. Presenting a frame MUST yield cooperatively so host input, audio, and waiting worker threads run every frame.
**Verification**: Test — `adv-runtime --lib -- win64::wine::threads::tests`

### EXEC-AMD64-74 Wine64 events, handle duplication, and Win32k calls

**Rule**: Wine64 events MUST support manual-reset, auto-reset, pulse, query, and cooperative multi-object waits. `NtDuplicateObject` MUST duplicate thread, event, server sync, file, and section handles, and bootstrap images MUST record file provenance. Win32k MUST serve pattern brushes, display monitor callbacks, system parameters, window positioning, and `NtUserCallTwoParam`.

Unsupported display configuration queries MUST NOT report success with untouched counts.
**Verification**: Test — `adv-runtime --lib -- win64::wine::tests::events_dup_and_win32k`

### EXEC-AMD64-75 Wine64 memory headroom, ApiSetMap, and game paths

**Rule**: Wine64 MUST allow up to 4 GiB of sparse committed guest pages and a 52 GiB private reservation arena. General allocations MUST support `NtAllocateVirtualMemoryEx`, `MEM_RESERVE | MEM_COMMIT`, and real page release on `NtFreeVirtualMemory`. Wine64 MUST map the v6 `.apiset` section into `PEB + 0x68`, run from `C:\`, and resolve sibling plugin DLLs from the game root.
**Verification**: Test — `adv-runtime --lib -- win64::wine::tests::memory_apiset_and_paths`

### EXEC-AMD64-76 Wine64 SEH unwinding, WndProc dispatch, and cooperative GetMessage

**Rule**: Wine64 MUST unwind `.pdata` tables on hardware faults and `NtRaiseException`, invoking registered language handlers and honoring `ExceptionContinueExecution`. Window classes MUST retain `lpfnWndProc` so `DispatchMessage` and `SendMessage` invoke guest window procedures. `GetMessage` MUST park cooperatively in multi-thread sessions until a matching message or `WM_QUIT` arrives.
**Verification**: Test — `adv-runtime --lib -- win64::wine::tests::seh_and_wndproc`

### EXEC-AMD64-78 Wine64 Raw Input devices

**Rule**: Registered Raw Input devices MUST receive host mouse and keyboard transitions as `WM_INPUT` messages at their target windows. `NtUserGetRawInputData` MUST return the queued record for the handled message. Devicelist and deviceinfo queries MUST report the virtual mouse and keyboard.
**Verification**: Test

### EXEC-AMD64-80 Wine64 unixlib honesty and report gaps

**Rule**: Unserved Wine64 unixlib entries other than documented `process_attach` and `process_detach` stubs MUST record a missing diagnostic and return `STATUS_NOT_IMPLEMENTED`. Network unixlibs MUST keep that policy for every entry. Wine64 `--report` JSON MUST include categorized `missing` entries for win32k names, unixlib calls, and NT syscalls when any gap was recorded.
**Verification**: Test — `adv-runtime --lib -- wine_nt::tests::read_write_virtual_memory_and_network_unixlib_guards`, `adv-shell --lib -- win64::tests::zero_native_telemetry_is_not_invented_for_wine_or_an_unstarted_console`

### EXEC-AMD64-81 Wine64 D3D9 shader capability honesty

**Rule**: Wine64 D3D9 device caps MUST report zero vertex and pixel shader versions while programmable shaders are not executed. `CreateVertexShader` and `CreatePixelShader` MUST fail with `D3DERR_INVALIDCALL` and MUST NOT invent dummy shader objects.
**Verification**: Test — `adv-runtime --lib -- wine_fronts::tests::d3d9_caps_write_the_shared_abi_layout_without_unimplemented_features`

### EXEC-AMD64-82 Wine64 host audio paths

**Rule**: Wine64 MUST serve WASAPI mmdevapi unix calls, `winmm` waveOut exports, and XAudio2 creation through the session `AudioControl`. Device enumeration, stream creation, PCM submission, and teardown MUST reach the shared mixer. Unserved audio unixlib entries MUST NOT report success with empty outputs.
**Verification**: Test — `adv-runtime --lib -- win64::wine_audio::tests`, `adv-runtime --lib -- win64::wine_fronts::winmm_wave::tests`, `adv-runtime --lib -- win64::wine_fronts::xaudio2::tests`

## Host calls

### EXEC-CALL-1 Host call bookkeeping

**Rule**: With diagnostics off, host calls MUST NOT read clocks (except active deadline checks), read guest stacks, record recent calls or count memory work. Each MUST look up its thunk once. Toggling diagnostics MUST discard translated units, so generated code carries no diagnostic branches.
**Verification**: Test

### EXEC-CALL-2 Host call entry checks

**Rule**: `native::call` MUST classify alias snapshots only after the memory epoch changes. Interrupt, stop and pending-work checks before a handler MUST read one pending word.
**Verification**: Test

### EXEC-CALL-3 Work proportional to the operation

**Rule**: Host work for mapping, protection and watch changes MUST be proportional to the changed pages. Tables and snapshots MUST NOT be copied or rebuilt whole for a partial change. Handle closes and file position or size queries MUST NOT issue host system calls when the host state already holds the answer.
**Verification**: Test

## Probes

### EXEC-PROBE-1 Probed instructions

**Rule**: While its bytes are in place, a probe MUST publish one hit per committed execution, before the owner handles what that execution causes. A faulting attempt MUST publish nothing, and a REP string instruction MUST publish once, on completion, with its first element's inputs. A probe MUST stay within its read limits and use only readable, ready guest memory, without faulting the guest or starting file reads.
**Verification**: Test

Each span may first follow up to two 32-bit pointers, adding the corresponding displacement after each read. A word-pair span copies two 32-bit words in order without reading the gap between them. The payload limit is 256 bytes unless a zero-terminated or counted span explicitly sets a larger byte limit (at most 65,535). A counted span reads a signed 32-bit count from the stack. A value of -1 requests a terminated span. Other nonpositive counts give no bytes. A positive count gives that many code units up to the byte limit.

An entry observer at an intact redirect commits when the executor takes the redirect, before the host handles the call. A guest reader can run as a separate continuation before an entry. The reader returns to the same PC with the guest architecture restored. The attempt takes the result when it begins and publishes it only at commit. Even an empty callback result takes precedence over a new recipe installed by that callback. The ready-memory rule applies to the probe's spans. The loader, binding of executable image bytes and guest code run under their ordinary memory rules.

A hit holds the general registers and each span its probe's recipe names. They are read before the instruction runs or after it commits, as the probe asks. A span at the instruction's memory operand uses the address the instruction used. Each span records why it ends: complete, at its terminator, truncated at the bound, unreadable, or at an unread file page.

A REP that faults or single-steps between elements keeps its attempt. A thread that leaves a started REP abandons it, and so does one that carries it across a new installation. When the bytes at a probe's address change, the probe reports once that it went stale and then records nothing.

Counts separate published, lost, failed, abandoned and stale hits, and the bytes copied. The interpreter ends cached blocks and first visits before each probed instruction, so the owner runs that instruction alone. An engine that cannot run probes on every path refuses to install them. Translated code publishes its own hits under A64-CTL-16.

## Native computation admission

### EXEC-NATIVE-1 Verified bindings

**Rule**: `VerifiedBinding` MUST be constructed only by `adv_abi::native::verify`. Admission MUST bind complete code dependencies, the reference contract version and the verification rule version. Recognition and sample comparisons MUST NOT issue verified bindings.
**Verification**: Test

### EXEC-NATIVE-2 Forward byte recurrence proofs

**Rule**: Admission MUST check each decoded instruction, the byte recurrence, all register and flag effects, and the decreasing byte count's complete control flow. Unsupported instructions or recurrences MUST return Unsupported, and exhausted proof budgets MUST return Timeout. Counterexamples MUST remain distinct from both results.
**Verification**: Test

The single-byte rule checks a positive-count loop body with one conditional
backedge and one fall-through exit. Entry conditions exclude instruction
observers, including single stepping, and require nonwrapping,
ordinary readable source and writable destination ranges. Destination writes
exclude all code and constant dependencies. PNG Up requires
disjoint rows; PNG Sub and LZ77 require a positive backward distance and retain
ordered reads of newly written history. A zero counter declines at this body;
the enclosing guest function owns its zero-iteration path. State-view offsets
are part of the checked address expressions, independent of register allocation.
The count may be an explicit down-counter or a bound minus an advancing index.
Affine address/count relations are checked modulo 2^32; entry conditions rule
out wrapping buffer spans.
Average admission checks a widened predictor sum before shifting and byte
truncation. Its left prefix follows the same ordered recurrence as Sub; the
previous-row input remains disjoint from all output writes.

### EXEC-NATIVE-3 Typed state and shared integer semantics

**Rule**: Integer admission MUST use CPU-core operand decoding and arithmetic flag semantics. Expressions MUST retain their bit widths and memory versions. Every proved exit MUST identify its PC, registers, flags and memory version.
**Verification**: Test

### EXEC-NATIVE-4 Fixed private frame effects

**Rule**: Fixed-frame admission MUST account for every dword read and write. A non-faulting scalar tail MUST restore all temporary slot values. Condition flags read by the body MUST have local definitions.
**Verification**: Test

- Invariant slots match entry registers that remain unchanged across the backedge.
- Temporary slots have complete dword stores before reads of their current values; partial overlaps are unsupported.
- The frame base remains unchanged, and its bounded span is ordinary and disjoint from all remaining input and output spans.
- Writable frames exclude code dependencies and observed writes; a declined bridge has no guest effects.
- Conditional moves retain their false destination and read memory sources even when false.
- Preserved flags, including CF across INC/DEC, are not local definitions.

### EXEC-NATIVE-5 Bounded Paeth integer identities

**Rule**: Paeth admission MUST check signedness, widths, absolute-value identities and strict predictor comparisons. Normalization MUST stay within signed 32-bit arithmetic and a finite node budget.
**Verification**: Test

The straight-line rule uses three symbolic byte inputs. Exact normalized
identities establish the predictor; sample agreement does not admit code.
Unrecognized identities and internal branches remain unsupported.

Withdrawn: EXEC-CORE-2, EXEC-X64-1, EXEC-X64-2, EXEC-X64-3, EXEC-X64-4, EXEC-X64-5, EXEC-X64-6, EXEC-X64-7, EXEC-X64-8, EXEC-X64-9, EXEC-X64-10, EXEC-X64-11, EXEC-X64-12, EXEC-X64-13, EXEC-X64-14, EXEC-X64-15, EXEC-X64-16, EXEC-GIR-1, EXEC-GIR-2, EXEC-GIR-3, EXEC-GIR-4, EXEC-GIR-5, EXEC-GIR-6
