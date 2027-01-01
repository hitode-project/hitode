# Wine NT services

ID prefix: NT

This spec covers the NT services `adv-nt` provides to Wine's Windows DLLs. [wine.md](wine.md) covers the rest of the stack, including the system call rules under WINE-SYS. [README.md](README.md) explains the format.

## NT sockets

### NT-SOCK-1 Wine socket I/O

**Rule**: The NT platform MUST transfer Winsock stream and datagram payloads between guest buffers and server-owned sockets. It MUST preserve receive addresses, byte counts, readiness and asynchronous completion.
**Verification**: Test
**Basis**: Wine 11 `dlls/ntdll/unix/socket.c`.

The NT platform serves the Wine AFD send, receive and available-byte queries. The
server retains ownership of the sockets, readiness queues and completion state.

## Network configuration

### NT-NSI-1 Network configuration device

**Rule**: `\??\Nsi` MUST answer Wine's enumeration and parameter requests for interfaces, addresses, neighbors and routes. Other tables and requests MUST fail with `STATUS_NOT_SUPPORTED`. A change notification MUST stay pending until it is cancelled.
**Verification**: Test
**Basis**: Wine 11 `dlls/nsiproxy.sys`.

Wine serves this device from a driver process, and a machine holds one process.
The platform registers the device with the server on its first open instead.
Each process has a device of its own, since the processes of a session share the
server's namespace and each answers only its own requests.

### NT-NSI-2 Fixed network identity

**Rule**: The device MUST show the loopback interface and one disconnected Ethernet adapter. The adapter's hardware address MUST be locally administered and the same on every host.
**Verification**: Test

## NT files

NT services follow Wine 11.0's argument checks, server requests and status codes.

### NT-FILE-1 File descriptor operations

**Rule**: File flushing, deletion, mailslot creation and queries, and scatter/gather I/O MUST follow Wine 11's checks, statuses, server requests, and side effects.
**Verification**: Test

For sequential buffered reads on a synchronous read-only handle, the AMD64 file worker can read ahead by up to 128 KiB. The extra bytes do not advance the file position. A later read can consume them only at the expected offset on the same open file with unchanged size, timestamps and file revision. A live writable view of the file suspends read-ahead, because its stores do not change the revision.

A context without a user APC names a completion packet, which only an asynchronous handle posts. `ReadFile` and `WriteFile` pass their `OVERLAPPED` there, so a synchronous handle accepts and ignores it.

### NT-FILE-2 File waits and cancellation

**Rule**: File locks, directory notifications, and I/O cancellation MUST follow Wine 11. Their waits MUST use the machine's scheduler.
**Verification**: Test

### NT-FILE-3 Device controls

**Rule**: Disk-family device controls MUST return Wine's results without host disk devices. Other device controls MUST reach the server. Wine's built-in mouse and keyboard interfaces MUST return the same raw input handles that the server puts in `WM_INPUT`.
**Verification**: Test

### NT-FILE-4 File stubs

**Rule**: `NtQueryEaFile`, `NtSetEaFile`, and `NtSetVolumeInformationFile` MUST preserve Wine 11's stub checks, statuses, and side effects.
**Verification**: Review — the probe omits Wine's stubs.

### NT-FILE-5 Replaced files

**Rule**: A name that resolves to a replaced file's host identity MUST open its replacement, whatever path reaches it. Names reported to the guest MUST remain the original's.
**Verification**: Test

### NT-FILE-6 Passive write journal

**Rule**: When attached to a session, `adv_nt::journal` MUST passively record file writes, creations, renames, deletions, writable section mappings and persistent registry updates. Recording MUST NOT alter guest I/O semantics, status codes or file positions. Path retention MUST remain bounded by collapsing overflow writes to their parent directories.
**Verification**: Test

## NT security

### NT-SEC-1 Tokens and privileges

**Rule**: Token creation, opening, filtering, privilege adjustment, privilege checks, and default DACL updates MUST match Wine 11.0's server requests and results. Token users MUST remain guest identities independent of host names and users.
**Verification**: Test

### NT-SEC-2 Security descriptors and access

**Rule**: Access checks and object security queries and updates MUST preserve Wine 11.0's descriptor conversion, length checks, statuses, and server effects.
**Verification**: Test

### NT-SEC-3 Object identity and lifetime

**Rule**: Object comparison and reserve allocation MUST use Wine 11.0's server requests. Permanent and temporary objects MUST send `set_object_permanence` and retain the server's lifetime behavior.
**Verification**: Test

### NT-SEC-4 Security stubs

**Rule**: Security calls stubbed by Wine 11.0 MUST preserve its fixed statuses and output writes.
**Verification**: Test

The token integrity query returns Wine's fixed high mandatory label.

## NT registry, processes and jobs

### NT-PROC-1 Registry hive operations

**Rule**: Registry rename, change notifications, transacted opens, and hive operations MUST follow Wine's argument checks and server requests. Hive files MUST use the guest's file handles.
**Verification**: Test

### NT-PROC-2 Process and thread operations

**Rule**: Process enumeration, session queries, `ThreadAmILastThread`, `ThreadZeroTlsCell`, suspension, thread alerts, continuation, and APC calls MUST follow Wine's behavior within `WINE-SYS-4`. Suspension MUST update machine contexts. An ended thread's stack MUST leave the process's allocations, so that later allocations of its range succeed.
**Verification**: Test

`ThreadZeroTlsCell` (class 10) on the current thread clears the selected TLS slot in every live thread of the process.
For the current process, `ProcessVmCounters` MUST report reserved and committed guest bytes in the caller's native `VM_COUNTERS` or `VM_COUNTERS_EX` layout. Wine's `GlobalMemoryStatusEx` uses these counters to compute available virtual memory.
When importing extended x86 context registers, reserved x87 control-word bits are ignored. The supported fields restore without changing the current reserved bits.

### NT-PROC-5 Static TLS replacement

**Rule**: `ProcessTlsInformation` MUST replace a slot or vector for each initialized thread of the current process with a supplied record. Completed records MUST return flag 2 and the old pointer. Vector replacement MUST copy the requested number of existing slots and return the thread ID.
**Verification**: Test

A caller-supplied vector can have a zero capacity field. The copied slots remain valid and the caller retains its header.

### NT-PROC-4 Thread creation at capacity

**Rule**: Live thread slots MUST fit inside the concurrent context limit, using the reserved TEB area first and guest arena blocks beyond it. Exhausting the limit MUST return `STATUS_NO_MEMORY` without creating a server thread. Failed thread creation MUST release any thread resources it acquired.
**Verification**: Test

> Note: The macOS (windowed and headless), iOS and Android launchers raise their soft descriptor limit to cover the server's thread pipes. The target is 8192, capped by the inherited hard limit.

### NT-PROC-3 Jobs and completions

**Rule**: Job membership, information, termination, and completion calls MUST use Wine's checks and server requests. Terminating the current process's job MUST end the machine process.
**Verification**: Test

## NT system, memory and debugging

### NT-SYS-1 Extended section views

**Rule**: Extended section calls MUST follow Wine 11.0 parameter checks, shared mappings and placeholder replacement. Preserving an unmapped placeholder MUST retain its reservation.
**Verification**: Test

### NT-SYS-2 Memory services

**Rule**: Memory flush, lock, prefetch and WoW64 services MUST follow Wine 11.0 statuses, lengths and server requests. Process write barriers MUST order prior guest writes.
An unconstrained private allocation MUST be able to use free user addresses outside the dynamic arena.
An allocation without a base MUST be placed first-fit bottom-up from the lowest user granule (0x10000), as on Windows; the main image's preferred range MUST be held from process creation until the image is mapped there, so early allocations fill around it. Thread stacks are placed bottom-up as well; the host's own reservations fill the dynamic range top-down, as Windows places system memory, so they never take the low addresses the guest expects.
Control-flow-guard protection bits MUST follow Windows. Allocation accepts `PAGE_TARGETS_INVALID` with an executable protection; with any other protection the status is `STATUS_INVALID_PARAMETER`. A protection change accepts `PAGE_TARGETS_NO_UPDATE` and `0x20000000` with an executable protection; with any other protection the status is `STATUS_INVALID_PARAMETER_4`. Accepted bits MUST NOT be stored in the page protection.
`PAGE_EXECUTE` pages MUST be readable, as x86 page tables cannot deny reads. Queries MUST report `PAGE_EXECUTE`, and writes MUST fault.
**Verification**: Test

`NtSetLdtEntries` MUST publish Wine's i386 selector bases and packed limits and flags through `PEB.SpareUlongs[0]`. A selector above 0xffff MUST reject both updates with `STATUS_INVALID_LDT_DESCRIPTOR`. A zero selector leaves the table unchanged.

When Wine requests its DOS area at address 1 with a rounded extent of 0x110000, the allocation MUST relocate around existing low mappings.

### NT-SYS-3 Guest system state

**Rule**: Locale and execution-state updates MUST affect only guest state. License queries MUST read `\Registry\Machine\Software\Wine\LicenseInformation` with Wine's type and length reporting.
**Verification**: Test

### NT-SYS-4 Debug services

**Rule**: Debug attachment, continuation, object information and event waits MUST use Wine's server requests. Debug waits MUST block through machine scheduling.
**Verification**: Test

### NT-SYS-5 System stubs

**Rule**: Fixed system stubs MUST retain Wine 11.0 statuses and output writes. Syscall-table stubs MUST raise Wine's noncontinuable stub exception.
**Verification**: Review — the implementations are compared with Wine's Unix sources and syscall stub table.

### NT-SYS-6 Exception stack exhaustion

**Rule**: Exception delivery MUST stop with a terminal guest stack overflow when its frame would cross the guard at the bottom of the thread stack. The failure MUST identify the exception that required the frame.
**Verification**: Review — the frame boundary is checked before any guest stack write.
**Basis**: Wine 11.0 `virtual_setup_exception` aborts when the exception frame reaches the last stack page.

### NT-SYS-7 CPU exception records

**Rule**: A CPU exception MUST reach the guest with the code, address, saved EIP and parameters that Windows x86 delivers.
**Verification**: Test — the probe's output is compared with its output on Windows 11 x86, on both engines.

BOUND out of range raises `STATUS_ARRAY_BOUNDS_EXCEEDED` at the instruction. User mode may use the gates for vectors 3, 4, 0x29, 0x2c, 0x2d and 0x2e. `INT n` through any other gate raises an access violation at the instruction, with parameters 0 and 0xffffffff. `INT 1` is therefore not a single step. `INT 4` raises `STATUS_INTEGER_OVERFLOW` one byte before the next instruction, where EIP stays. `INT 0x2c` raises `STATUS_ASSERTION_FAILURE` with the address and EIP at the instruction.
