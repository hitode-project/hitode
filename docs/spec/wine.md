# Wine userland

ID prefix: WINE

This spec covers the Wine userland stack. `adv-wineserver` runs Wine's server inside the host process. `adv-nt` takes the place of Wine's `ntdll.so` under Wine's own Windows DLLs. `adv-unix` runs Wine's other Unix libraries, such as `win32u.so`, as guest code. [README.md](README.md) explains the format. The server's channels, event loop and object waits are in [wine-server.md](wine-server.md), and the NT services in [wine-nt.md](wine-nt.md). Native bodies and static codec kernels are in [wine-native.md](wine-native.md).

## Sources

### WINE-SRC-1 Unmodified Wine

**Rule**: `vendor/wine` MUST stay byte-identical to the Wine release it vendors. Host adaptation MUST live in `adv-wineserver`'s shim, host and main sources, or in `adv-nt`.
**Verification**: Review — no check compares the tree with the release archive.

### WINE-SRC-2 Generated protocol

**Rule**: Every server request layout `adv-nt` sends MUST come from the vendored protocol headers through `tools/wine/protocol.py`. Hand-written request structures MUST NOT exist.
**Verification**: Check — `tools/check.py` runs `tools/wine/protocol.py --check`.

### WINE-SRC-3 System call numbers

**Rule**: System call numbers MUST come from the vendored `ntsyscalls.h` through `tools/wine/syscalls.py`.
**Verification**: Check — `tools/check.py` runs `tools/wine/syscalls.py --check`.

### WINE-SRC-4 Userland patches

**Rule**: The Wine distribution MUST build from the pinned release source with only `tools/wine/patches` applied. kernel32's `VirtualProtect`, `VirtualQuery`, `FlushInstructionCache` and exception-filter thunks MUST NOT share a page with its other import thunks.
At i386 startup, TLS slot zero MUST hold the main image's static template if present, otherwise kernelbase's CRT template with initial epoch `INT32_MIN`.
**Verification**: Test

### WINE-SRC-5 Hot-patch prologue

**Rule**: Every `WINAPI` and `WINAPIV` function of the i386 PE modules MUST start with `mov edi,edi; push ebp; mov ebp,esp`. A hook that copies an export's first five bytes MUST therefore copy whole instructions.
**Verification**: Test

### WINE-SRC-6 Hot-patch slack

**Rule**: Wine builtin DLLs MUST keep the five `0xcc` bytes before an exported `mov edi,edi` unless the game needs `0x90` there. A process that crashes with slack it read still untouched MUST start a copy of itself with the same parameters before it ends. The copy, its family and later runs of the game MUST map `0x90` slack for those exports.
**Verification**: Test

Current Windows, like Clang-built Wine, fills the slack with `0xcc`. Older Windows filled it with `0x90`. Some old hooks accept nothing else: they read the slack, refuse it, and the game crashes later. A hook that accepts `0xcc` patches the slack it reads, so a crash after it starts no copy. Nor does a crash that read no slack. The first data read of a page holding untouched slack notes what it reads. A crash is an unhandled exception, or a process ending itself with an error status, and the session continues with the copy. The prefix's `.hitode-hotpatch` keeps the choice ([`hotpatch`](../../crates/adv-nt/src/hotpatch.rs)).

### WINE-SRC-7 Static TLS vectors

**Rule**: The i386 TLS vector MUST report its slot capacity two words before slot zero. A thread skipping loader initialization MUST start with a null TLS pointer. The desktop MUST allocate a private vector on the process heap with the caller's capacity before calling user32.
**Verification**: Test

### WINE-SRC-8 Module indexes

**Rule**: The i386 module base address tree MUST reside in ntdll's `.data` section. The inverted function table in `.mrdata` MUST stay read-only between updates and list ntdll first, then other images by base address. The loader MUST register each image's exception metadata on load and remove it on unload or failed import resolution.
**Verification**: Test

For a nonempty load configuration directory, the structure's own size determines whether it contains the SafeSEH fields. The directory size can be 64 bytes.

### WINE-SRC-9 Host code or a Wine patch

**Rule**: A Wine module's difference from Windows MUST be fixed in host code, including native bodies (NAT-ID-1), when that is practical. Otherwise a patch in `tools/wine/patches` MAY fix it, or absorb a program error that also crashes on Windows. The patch header MUST state the behavior or error, how it was established and why host code is not practical.
**Verification**: Review — whether host code is practical needs judgment.

Host code is not practical when:

1. Programs read the module's own bytes or layout.
2. A native body would have to rewrite much of the module or depend on its private structures.

A patch carries a test that fails without it, and adds no private interface between Wine and the host.

## Server

### WINE-SRV-1 In-process server

**Rule**: The server MUST run inside the host process and MUST return to the runtime whenever it would wait. Its clock MUST be the clock the runtime gives it.
**Verification**: Test

### WINE-SRV-2 No host-global effects

**Rule**: Starting or stepping the server MUST NOT change the host process's working directory. The server MUST NOT create files outside the prefix and `Config::server_dir`.
**Verification**: Test

### WINE-SRV-3 Socket path length

**Rule**: A guest process MUST connect to the server when the server directory path is longer than `sun_path` holds.
**Verification**: Test

### WINE-SRV-4 No executable host mappings

**Rule**: The server MUST NOT map host memory executable. A mapping it requests with execute access MUST be granted readable without it.
**Verification**: Test

## System calls

### WINE-SYS-1 No invented success

**Rule**: A system call case `adv-nt` does not handle MUST stop the machine with a message naming it. It MUST NOT return a success status for work it did not do.
**Verification**: Review — the rule concerns every unhandled branch, which no test enumerates.

### WINE-SYS-2 Standard handles

**Rule**: Each host descriptor the caller gives for standard input, output or error MUST become a server handle in the process parameters. A missing descriptor MUST leave that handle zero.
**Verification**: Test

### WINE-SYS-3 Section views

**Rule**: A read-only or read-write view of a data section MUST share the file's pages with every other mapping, the server's included. A view MUST start at the requested offset, which MUST be a multiple of 64 KiB.
Writable shared PE sections MUST retain shared backing across image views and report read-write protection with their original execute permission.
A view of an image without dynamic relocation MUST preserve the file's preferred base and unrelocated contents for the loader.
A further view of an image at its server-assigned dynamic base MUST retain that base in its headers and fixups.
The native loader MUST receive IL-only PE32 assembly views with their original headers and the machine-type warning it uses to widen them.
An image that other memory displaces from that base MUST be relocated to its view's address before its code is bound.
**Verification**: Test

### WINE-SYS-4 One process per machine

**Rule**: `NtCreateUserProcess` MUST start supported children in separate machines on the family's Wine server and return `STATUS_NOT_SUPPORTED` for unsupported architectures.
Server startup MUST preserve command lines, working directories, environments and inherited handles, and process waits MUST expose the exact exit code.
The server MUST know the main image of each process so both NT and Win32 image name queries can retrieve it.
Calls on the current process MUST accept its server handles as well as its pseudo-handle.
**Verification**: Test

A unified distribution supports i386 and AMD64 children from either kind of parent. The executable selects the child's machine type. The driver starts the desktop thread in the requesting process when win32u asks to start explorer for the desktop.

### WINE-SYS-6 Display driver

**Rule**: Process start MUST set `GraphicsDriver` of the null-GUID display device to the driver the embedder names, as explorer would. With `null`, windows MUST be created and draw, showing nowhere.
**Verification**: Test

### WINE-SYS-5 Host names and listings

**Rule**: `\??\unix` MUST name the host's root as a drive names its link. Directory queries MUST list matching entries in name order, preceded by `.` and `..`, and resume until restarted. Listings MUST expose Wine's hashed DOS aliases for names that need them.
Search expressions MUST recognize the NT DOS wildcard tokens `<`, `>` and `"` alongside `*` and `?`.
A mask without wildcards MUST name at most one entry, found as an indexed lookup (WINE-SYS-12) on every volume. A listing MUST check the type of matching entries only, without a host lookup unless the entry is a link.
Directory query `BOOLEAN` arguments MUST use only the low byte of their stack slot.
**Verification**: Test

Win32 file searches (`FindFirstFileExW`, `FindNextFileW`) query the directory
record Windows queries, `FileBothDirectoryInformation`, through the current
guest import, and convert it to the record Wine reads. Inline hooks written
against Windows answer only that record; Wine's extended record gets an empty
success from them.

### WINE-SYS-7 Instruction coherence

**Rule**: For the current process, `NtFlushInstructionCache` MUST return success after prior guest writes become visible to instruction execution.
**Verification**: Test

### WINE-SYS-8 Same mapped files

**Rule**: `NtAreMappedFilesTheSame` MUST succeed for two addresses in one view, and otherwise MUST ask the server whether two image views map one file. A private allocation MUST give `STATUS_CONFLICTING_ADDRESSES`.
**Verification**: Test

### WINE-SYS-9 Unix stack alignment

**Rule**: A call from the host into Unix-side ELF code MUST start its arguments on a 16-byte boundary, as Wine's system call dispatcher does. Calls into Windows code MUST keep their exact stack.
**Verification**: Test

### WINE-SYS-10 Main thread stack

**Rule**: The main thread's stack MUST be as large as the stack reserve of the process's image, and no smaller than 1 MiB.
**Verification**: Test

### WINE-SYS-11 NT file names

**Rule**: NT file names MUST reject dot components and duplicate separators inside paths. A relative file name MUST resolve through its directory handle.
DOS device paths without a host drive MUST resolve through the server's symbolic links.
**Verification**: Test

### WINE-SYS-12 Indexed path lookups

**Rule**: Local case-insensitive directory misses without possible hashed aliases MUST avoid listings, while non-local Apple volumes MUST use indexed lookups. Indexed lookups MUST preserve case folding, alias rules, and entry precedence. Indexes MUST revalidate directory inode and nanosecond modification time, evict least recently used directories beyond 256, and invalidate directories for NT mutations.
After case-insensitive names and DOS aliases, indexed lookups MUST match canonically equivalent Unicode spellings and return the original directory entry.
A name whose directory exists as written MUST resolve by looking up its last component alone.
**Verification**: Test
**Basis**: Wine 11.0 `find_file_in_dir` and `get_dir_case_sensitivity`.

### WINE-SYS-13 Registry value cache

**Rule**: Cached registry reads MUST preserve information classes, buffer negotiation and value contents. Registry mutations and handle retirement MUST invalidate caches across the process family. Caches MUST retain at most 256 complete values per process, each at most 4096 bytes.
**Verification**: Test

### WINE-SYS-14 Name probe cache

**Rule**: Attribute queries by name MUST repeat their last result until invalidated, which opening and closing alone MUST NOT do. Name mutations, flushes, mappings and information changes MUST end the revision, while regular file writes MUST invalidate matching file identities. Unrelated cached probes MAY survive a regular file write, and a probe overtaken by any invalidation MUST NOT be kept.
**Verification**: Test

Caches hold at most 16384 names per process. File-identity invalidations apply across the process family. Host changes made outside the process family may stay unseen until the revision ends.

### WINE-SYS-15 Directory listings for absent names

**Rule**: Path lookups MUST remember known directories, and list a directory once after 32 absent-name lookups. An ASCII name without `~` that matches no listed name MUST then resolve as missing without a host lookup. Server name changes, NT mutations of a directory and links the runtime changes in the prefix MUST end what is remembered.
**Verification**: Test

Listed names include every name the host may fold to an ASCII one. Directories over 65536 names, or unreadable ones, keep host lookups. File writes and metadata changes leave listings intact. Lookups remember a drive by its link, so relinking the game drive for the next session ends them.

### WINE-SYS-16 Heap blocks shrink in place

**Rule**: A heap reallocation that does not grow a block MUST return the same block, as Windows 7 did. This includes blocks the low-fragmentation heap serves.
**Verification**: Test

> Note: Windows 10's low-fragmentation heap moves a block shrunk into another size class. Engines of the Windows 7 era keep using the pointer they shrank, and crash there.

### WINE-SYS-17 Counted loader names

**Rule**: `LdrLoadDll`, `LdrGetDllHandle`, `LdrGetDllHandleEx`, `LdrGetProcedureAddress` and `LdrAddDllDirectory` MUST bound their names by `Length` and MUST NOT read past it, so a name needs no terminator. Odd lengths, empty names, nulls within `Length` and procedures not found MUST fail or resolve with the statuses Windows 11 returns.
**Verification**: Test

> Note: Localization launchers write a module name into the game process without its terminator and load it with `LdrLoadDll`.

### WINE-SYS-18 Static imports in double-byte code pages

**Rule**: The loader MUST search for the byte-widened static import first. After a miss, it MUST retry a different losslessly decoded basename for double-byte ANSI code pages. A failed retry MUST preserve the original error, and single-byte code pages are outside the scope of this retry.
**Verification**: Test

### WINE-SYS-19 Short heap overruns

**Rule**: `HeapSize` MUST return the requested size. Writes up to 16 bytes past a block over 16 bytes MUST leave the heap and other blocks intact. Consecutive 16-byte blocks of a fresh 32-bit heap MUST be 24 bytes apart.
**Verification**: Test

> Note: Translation patches replace a line in the game's buffer with a longer one. Windows places small blocks at random, so such a game crashes there in some runs. Wine's packed blocks made it crash in every run. Another patch writes a font name into the second next 16-byte block, which needs the spacing of Windows.

### WINE-SYS-20 AMD64 system calls

**Rule**: AMD64 system calls MUST read arguments from and write results to the caller's own memory, at full pointer width and without an i386 machine. A store into a file view MUST reach the file's other views.
A file call whose status block cannot be written MUST fail with `STATUS_ACCESS_VIOLATION` before it has any effect. A request still pending when its thread ends MUST NOT write to that thread's buffers.
**Verification**: Test

Most calls have one body for both architectures. It takes the caller's memory and pointer width from `adv_nt::host::Host`.

## Unix libraries

### WINE-UNIX-1 Guest ELF libraries

**Rule**: Except for host libraries, a builtin module's Unix library MUST load as guest code when the module first asks for its function table. It MUST be relocated and initialized before the table is returned, and load at most once.
**Verification**: Test

### WINE-UNIX-2 Binding

**Rule**: An undefined symbol MUST bind to another loaded library first, then to `ntdll.dll`'s export, then to a host function. System call imports from `ntdll.so` MUST bind directly to the host dispatcher instead of `ntdll.dll`. Unix libraries call every function as cdecl, so a stdcall export MUST bind through a trampoline.
**Verification**: Test

An AMD64 import of `NtCurrentTeb` binds to guest code if no loaded library exports the function. One body serves every thread. It reads the TEB address saved in the thread's ELF TLS. An ntdll.dll export with no known convention stops the load. A weak symbol nothing provides binds to zero. Direct binding keeps user-mode PE hooks on `ntdll.dll` from intercepting Unix libraries, matching Wine's `ntdll.so` and Windows's kernel calls.

### WINE-UNIX-3 win32k calls and callbacks

**Rule**: System calls from 0x1000 MUST run the function win32u registered with its arguments. `KeUserModeCallback` MUST run `KiUserCallbackDispatcher` on the same stack, and `NtCallbackReturn` MUST end that call with its result. It MUST restore the exception list the callback found.
**Verification**: Test

### WINE-UNIX-4 Shared libraries and files

**Rule**: Except for host libraries, `dlopen` of a bare name MUST look next to the Unix libraries already loaded. A Unix library MUST open host files only for reading, and map them as shared read-only views. `ntdll_get_data_dir` MUST name `share/wine` of that installation.
**Verification**: Test

The host owns text services under WINE-UNIX-6.

### WINE-UNIX-5 Fixed-point formatting

**Rule**: Unix library printf-family functions MUST consume `%f` and `%F` arguments as i386 doubles, preserving flags, width, precision and following arguments. Bounded output MUST retain the full formatted length and terminate any nonempty buffer.
**Verification**: Test

### WINE-UNIX-6 Host font frontend

**Rule**: Host font services MUST own font data, text layout, text composition, and DirectWrite glyphs. Wine's font module and FreeType paths MUST remain dormant. Every face MUST appear as TrueType to the guest.
DirectWrite MUST render a face that fits the font resource budget even when its collection exceeds the budget.
Native text drawing MUST accumulate clipped damage into the DIB driver's tracked bounds.
Win64 `NtGdiEnumFonts` MUST enumerate the session's fonts by face and charset, report the required byte count and let Wine's GDI invoke the caller's callbacks.
Win64 `NtGdiGetGlyphOutline` MUST use the selected font and the same glyph metrics, bitmap formats and transforms as Win32.
Win64 `NtGdiExtTextOutW` MUST draw Unicode runs with default spacing into the memory DC's selected DIB. It MUST respect row order, palette, opaque fill and text clipping (WIN32-GDI-16).
**Verification**: Test

Native font initialization fills win32u's ANSI, OEM and UTF-8 code page tables from the PEB, as Wine's does. It also updates `FontAssoc\Associated Charset` for the ANSI code page so DC font code pages match Windows. The host raises caption and menu heights to what their fonts need, from the metrics it keeps. Wine creates and measures three fonts for each query of one.

### WINE-UNIX-7 DirectWrite glyph bitmaps

**Rule**: DirectWrite MUST keep glyph bitmaps of different rendering modes separate. DirectWrite MUST round glyph bitmap origins vertically to the nearest pixel, with half pixels rounded toward positive infinity.
**Verification**: Test

The pinned Wine source carries both through `tools/wine/patches`.

### WINE-UNIX-8 Text records

**Rule**: Full recording MUST keep the font, DIB, DirectX and probe records listed below in one sequence. Live subtitle recording MUST keep only drawn lines without target DIBs and the probe records, in that same order. The host MUST count dropped records beyond capacity and MUST NOT keep any records while recording is off.
**Verification**: Test

- Each drawn line, before composition: its thread, DC, font, clip, target DIB, and each glyph's code and device origin. The target is also found beneath a forwarding driver, such as a window's. Glyph-index text keeps its indices.
- Each GetGlyphOutline or DirectWrite glyph bitmap that writes glyph bytes: its character or glyph index, font and written guest range.
- Each completed copy_rect, blend_rects or convert_to whose source holds text: both DIBs, the destination rectangle and the source map. Its destination then holds text too.
- Each Direct3D 9 or 11 upload, draw, device copy, present or readback whose source holds text. It names both stores, the destination rectangle and any affine source map. Its destination then holds text too.
- Each DirectDraw blit, Direct3D 7 draw and primary present whose source holds text. DirectDraw surfaces are guest memory, so they are named as memory, and the screen as the window that shows the primary.
- Each text probe installation with its bindings and generation, each hit of a bound probe, and each probe that went stale (EXEC-PROBE-1). A hit keeps its thread, registers, copied spans and any associated guest reader result.

A DIB is identified by its bits, stride, depth and rectangle origin, so every record locates its pixels in guest memory; a source holds text when its bytes overlap bytes that do. A device resource is identified by its frontend's content key and a window by its handle. Each record's font is a session key, and `glyph_characters` maps a glyph index in that font back to its characters. Measurement keeps no record, and neither does a copy between DIBs that never held text. Text extraction reads these where characters lose their identity; the session takes them through `take_text_records` and maps window surfaces through `window_planes`. The queue keeps at most 4,096 records and 2 MiB of probe payloads in total. Longer strings share that budget.

`set_text_probes` matches the image name, RVA and expected bytes on executable pages within the image. It skips replaced code and host trampolines. An explicit entry observer can bind at a redirect's start. Wine instructions remain observable in sections that also carry thunks. The session rebinds after image changes before the next slice and removes probes when recording stops. The guest loader loads the provider of the foreground process’s width. The i386 provider ships with Wine and the AMD64 provider with the Win64 component. Attach returns a registration table. The owner uses guest-width addresses for registrations, pointer chains, return contexts and split values. A Win64 reader receives all sixteen general registers in encoding order followed by RFLAGS. Attach and revision-changing reader callbacks return control to the execution owner before the guest resumes. Calls preserve the interrupted thread's last error. Only direct memory sources request periodic samples, which run in normal guest slices without a new thread.

### WINE-UNIX-9 Host cryptography

**Rule**: The host MUST answer the Unix calls of `bcrypt.dll` in i386 and AMD64 processes, without loading `bcrypt.so`. `BCryptSignHash` and `BCryptVerifySignature` MUST take the caller's digest as it is, and exchange ECDSA signatures as big-endian `r || s`. Destroying a key MUST free its host state and leave its duplicates usable.
**Verification**: Test

A signature that does not match returns `STATUS_INVALID_SIGNATURE`.

The Wine distribution has no GnuTLS, so its `bcrypt.so` exports no call table and `bcrypt.dll` alone offers only hashes. Host Rust covers the following on every platform.

| Algorithm | Operations |
|---|---|
| ECDSA P-256, P-384 and P-521 | Generate, import, export, sign and verify |
| ECDH P-256, P-384 and P-521 | Generate, import, export and derive |
| RSA | Generate, import, export, PKCS #1 and PSS signatures, PKCS #1 and OAEP encryption |
| AES | ECB, CBC, CFB with 8 bits of feedback, and GCM |
| RC4 | Encrypt and decrypt |

Triple DES, AES-CCM, DSA and finite-field Diffie-Hellman return `STATUS_NOT_SUPPORTED`. ECDSA nonces follow RFC 6979.

## Threads

### WINE-THR-1 One scheduling authority

**Rule**: Every guest thread MUST be a machine context, and every guest wait MUST block in the machine. The host thread MUST NOT block on a server pipe.
**Verification**: Test

### WINE-THR-2 Wakeups and APCs

**Rule**: A server wakeup MUST reach a waiting thread's context after every server run. A user APC queued to an alertable waiter MUST run on that thread before its wait returns.
**Verification**: Test

A `redraw_window` wake queues painting without forcing a context switch
(PROC-MACH-5). This lets win32u request synchronous painting while the update
region is still pending. Invalidation alone does not wait for painting.

### WINE-THR-3 Suspension

**Rule**: Suspending a thread MUST stop its context before the caller next runs. Resuming it to a zero count MUST let it run. A suspend wait MUST NOT consume or lose a concurrent server select wake-up.
**Verification**: Test

A suspended thread MUST NOT acquire objects through a pending in-process wait. On resume the wait MUST check the objects again with its original deadline.

### WINE-THR-4 Termination

**Rule**: Terminating another thread, or a process's other threads before it exits, MUST end their contexts where they stand, with no detach work. Waiters MUST see each thread signaled with the given exit code. Termination MUST remove pending suspension and saved signal state before host polling.
**Verification**: Test

### WINE-THR-5 Debug register contexts

**Rule**: NT thread contexts MUST retain and return x86 debug registers. Enabled `DR0`–`DR3` execution breakpoints MUST raise `STATUS_SINGLE_STEP` (`0x8000_0004`) with `DR6` updated and `EFLAGS.RF` clear. A set `RF` MUST hold them off until the instruction completes, which for a repeated string is after its last element.
**Verification**: Test

### WINE-THR-6 Data breakpoints

**Rule**: Enabled `DR0`–`DR3` data breakpoints MUST raise `STATUS_SINGLE_STEP` after an instruction of their thread accesses a watched byte. The exception MUST report the next instruction with `EFLAGS.RF` clear. Between the elements of a repeated string, it MUST report that instruction with `RF` set.
**Verification**: Test — the scenario's checks also pass on Windows 11 x86.

Data breakpoints stay enabled until the thread changes `DR7`. Accesses by the host, in system calls and in functions it runs for the guest, do not trap.

## Time

### WINE-TIME-1 Shared clock page

**Rule**: The clocks in KUSER_SHARED_DATA MUST be refreshed as each system call enters and before each context runs. A guest that polls the page without a system call MUST see time pass.
**Verification**: Test

## Host DLL images

### WINE-DLL-1 Loader-owned entries

**Rule**: Installed host DLL exports MUST point inside an image that Wine's loader maps: i386 PE32, or AMD64 PE32+ in a 64-bit process. Entries MUST use their registered calling conventions and machine bindings without storing host addresses, at any load base.
**Verification**: Test

### WINE-DLL-4 Replaced module resources

**Rule**: A host DLL that takes the place of a Wine module's file MUST carry that module's resources, such as type libraries and version information, unchanged.
**Verification**: Test

### WINE-DLL-2 Ordinary import calls

**Rule**: Host DLL import calls MUST read the image's IAT slot at call time and enter its target through `Outcome::call` and a continuation. Guest changes to the slot or target entry MUST intercept the call. Host code that a COM method or another path outside the image's entries enters MUST bind imports with the loader's image base.
**Verification**: Test

### WINE-DLL-3 Prefix installation

**Rule**: Host DLL installation MUST replace the prefix's system32 entry with a PE file carrying Wine's builtin signature. Installation MUST NOT modify the Wine distribution or follow an existing file symlink when writing.
**Verification**: Test

### WINE-DLL-5 Version handle queries

**Rule**: `version.dll` MUST export `GetFileVersionInfoByHandle` alongside Wine 11's exports and retained resources. `GetFileVersionInfoByHandle` MUST resolve the handle's path and return version data allocated with `LocalAlloc`, or fail cleanly on invalid arguments.
**Verification**: Test
**Basis**: Win32 `GetFileVersionInfoByHandle`; Wine 11 `dlls/version/version.spec`.

## Graphics

### WINE-GFX-1 Surface memory DCs

**Rule**: On the Wine userland, a DirectDraw surface's DC MUST come from `D3DKMTCreateDCFromMemory` over the surface's own pixels, size, pitch and format. Win32 MUST call through the DirectDraw image's IAT. ReleaseDC MUST call `GdiFlush` and then `D3DKMTDestroyDCFromMemory`.
**Verification**: Test

Win64 DirectDraw, Direct3D 9 and DXGI surface DCs MUST use the guest process's GDI exports, including their forwarders. GDI MUST see the surface pixels until release, and the surface MUST retain GDI writes after release. A thread exiting during `GetDC` MUST leave the surface available to another caller.

### WINE-GFX-2 Presented GDI drawing

**Rule**: What Wine's GDI draws into a DirectDraw surface MUST reach the presenter when the surface is blitted to the primary surface.
**Verification**: Test

### WINE-GFX-3 Window association

**Rule**: Wine MUST load our user driver by the display device's `GraphicsDriver` name. Its DllMain MUST hand win32u a function table, leaving the rest to Wine's null driver. Window geometry that DirectDraw uses MUST come from the window rectangles win32u reports to the driver.
**Verification**: Test

### WINE-GFX-4 Window surfaces

**Rule**: The driver MUST give each window except the desktop a window surface over pixels it owns, wrapped by `NtGdiDdDDICreateDCFromMemory`. Bound base flushes MUST present without copying, and binding a drawn replacement MUST present the whole base. When redraw is enabled, replacing a bound surface MUST invalidate the window and its children.
**Verification**: Test

A replacement surface for a non-layered window other than the desktop MUST start black. This keeps unpainted regions black during partial redraws. Other windows follow WINE-GFX-10.

### WINE-GFX-5 In-process desktop

**Rule**: When win32u starts explorer for its desktop, the process MUST NOT start. A new thread that skips the loader MUST instead create the desktop and message windows as explorer's desktop thread does, then dispatch their messages. The caller MUST return once the desktop is shown over the virtual screen, and showing it MUST NOT activate it.
**Verification**: Test

Explorer's desktop thread enters the driver directly, outside the game's `RtlUserThreadStart` hooks. Before calling user32, the desktop thread MUST receive private static TLS blocks with template data and zero fill. DLLs receive no thread attach callbacks. The desktop answers sent messages whatever the process's own threads do. A caller often asks from a DllMain, holding the loader lock; it lends the lock to the thread until the desktop is shown, so the thread's DLL loads do not wait for it. If the thread ends first, the caller takes the lock back. The first window the process activates receives `WM_ACTIVATEAPP`.

### WINE-GFX-6 Direct3D 9 on Wine

**Rule**: Our Direct3D 9 MUST load as a PE image in place of Wine's and export `DebugSetMute` as a no-op with no arguments. Its surface DCs MUST use memory DCs as in WINE-GFX-1, with Win32 GDI calls through Direct3D 9's own IAT. A presented back buffer MUST reach the presenter.
Child processes MUST defer native GPU presentation to the session's consumer before drawing.
**Verification**: Test

A swap chain supplying the presented base retains its presentation pacing even
when its guest device window is hidden.

### WINE-GFX-7 Frames published on waits

**Rule**: When a thread that drew a software frame waits, the frame MUST be published. A frame deferred to a UI's mailbox MUST NOT wait for a readback.
**Verification**: Test

### WINE-GFX-8 Disabled N-patches

**Rule**: Direct3D 9 MUST accept `SetNPatchMode(0)` without changing rendering state. Enabling N-patches MUST remain unavailable.
**Verification**: Test

### WINE-GFX-9 Display geometry

**Rule**: The driver MUST report one 2560x1440 monitor, so win32u never clamps a framed 1920x1080 game window. The mode list MUST include it. Its work area MUST leave out a 40-pixel taskbar at the bottom.
**Verification**: Test

`EnumDisplayMonitors` MUST report the full monitor through the first screen DC returned by `GetDC(NULL)` after desktop creation.

### WINE-GFX-10 Window planes

**Rule**: The largest shown top-level window MUST be the base, whose frames come from its front while one presents it, else from its surface. Other shown windows in front of it MUST show over it in z-order, each its own layer at a whole scale near native windows'. A plane that appears, moves, changes or goes away MUST show the base beneath again without a guest draw.
**Verification**: Test

Owners and show order do not choose the base. Toolkits own every window by one hidden application window, and a startup window may show first. The current base wins ties between different content rectangles. Among coincident non-layered windows, the frontmost MUST be the base even when the previous base disappears. A windowed DirectDraw primary already presenting the base keeps it and carries the covering windows as planes across repaints. Coincident content rectangles MUST stay aligned even when the window borders extend beyond them. A window becomes the base once it has been drawn; hiding or minimizing the base hands it to the next largest window at once. A modal window disables the windows it stands over, as `DialogBox` and toolkit modal forms do. While a shown window is disabled, only a disabled window can be the base. A settings form larger than its main window thus stays a plane. A front is a Direct3D 9 device or a DirectDraw object. It owns the base from the moment it submits a frame for that window; geometry queries leave ownership unchanged. Direct3D 9 retains its frame across window surface flushes. DirectDraw shares window content with GDI as defined by WINE-GFX-11. A successful native present supersedes older software work still waiting to publish. A repeated present publishes when it carries a change to the planes. Moving, resizing or promoting a GPU plane uses its last submitted pixels, even while the next frame is being drawn. A child front uses the drawing area's screen coordinates and inherited visibility. Input targets the child within its top-level window's z-order. Natively projected and minimized windows are neither base nor planes. A reparented layered child window stays a plane directly above its root ancestor. Its position is parent-relative, and its premultiplied alpha blends transparently. A plane is a window's whole surface at its screen position relative to the base window's content. Frames carry the planes beside the base, never inside it. The host centers each on the game point it covers, at the whole scale nearest its own, with nearest sampling. Resizing the host moves a plane without scaling it. Captures draw the planes at their guest positions. A frame carrying only changed planes presents again while the guest presents nothing. A plane outside the base window's content is moved into it with `SetWindowPos`, as a window manager keeps windows on screen.

### WINE-GFX-11 DirectDraw and GDI content handoff

**Rule**: A fresh base-window GDI flush overlapping window content MUST replace a shared DirectDraw frame. Geometry-only recomposition, empty dirt, noncontent dirt and other windows MUST NOT transfer that ownership. A subsequent DirectDraw frame MUST reclaim shared content without changing Direct3D 9 ownership rules.
**Verification**: Test
**Basis**: DirectDraw and GDI interoperability on the display surface.

In exclusive fullscreen mode, a successful DirectDraw `SetDisplayMode` MUST place the device window at the monitor origin with the requested dimensions. This applies even without a primary surface. With `DDSCL_NOWINDOWCHANGES`, the window MUST keep its position and size. If a mode change publishes a pending software frame, its completion MUST be reported before window placement.

Exclusive-mode DirectDraw frames retain non-shared base ownership and display mode geometry across window surface flushes until the device leaves exclusive mode.

## Input

### WINE-IN-1 Presented window coordinates

**Rule**: A host point on a plane's layer MUST reach that plane's window at the pixel shown, even when the base window is disabled. A press MUST keep its window until release. Other host points MUST reach the enabled base window, and scripted points the window under them, through the last presented content's origin (WINE-GFX-10).
Direct3D 9 MUST map points from the presented buffer to the drawing area of the guest window. Direct3D 9 MUST place the fullscreen window's content at the monitor origin with the back buffer's size. A new or windowed device entering exclusive fullscreen MUST show its device window. It MUST also make its focus window foreground, active and focused, even when hidden. Each entry into exclusive fullscreen MUST undo the first size the guest then gives the window, once its thread handles messages; later sizes MUST stay. Frames, points and planes MUST cover the whole screen at either size. A windowed reset MUST restore the previous window rectangle if the guest has left the fullscreen rectangle in place.
**Verification**: Test

Every presenter's frames carry only that content, while the host shows caption, frame and menu bar natively.

### WINE-IN-2 Hardware input

**Rule**: The user driver's `ProcessEvents` MUST deliver queued mouse and keyboard events through win32u as hardware input on the guest thread. Keyboard input MUST carry its virtual key, scan code, extended flag and release flag.
`EnableMouseInPointer` MUST lock the process's Mouse-in-Pointer state on its first call, fail conflicting later calls with `ERROR_ACCESS_DENIED`, and report the active state through `IsMouseInPointerEnabled`. While enabled, `ProcessEvents` MUST also post the corresponding `WM_POINTERUPDATE`, `WM_POINTERDOWN`, `WM_POINTERUP`, `WM_POINTERWHEEL` and `WM_POINTERHWHEEL` messages in screen coordinates with mouse button and contact flags.
**Verification**: Test

### WINE-IN-3 Input wakes message waits

**Rule**: Each input thread MUST register its event pipe as Wine's queue fd. Queuing host input MUST run the server and deliver wake-ups even when every guest context waits. Input waits MUST NOT use periodic polling.
**Verification**: Test

### WINE-IN-4 DirectInput action map device filtering

**Rule**: `IDirectInputDevice8::SetActionMap` MUST assign each device object's application data only from actions mapped to that device without `DIA_APPNOMAP`. Actions mapped to another device or left unmapped MUST NOT overwrite matching object IDs on the target device.
**Verification**: Test

The pinned Wine source carries this through `tools/wine/patches`.

## Native UI and control

### WINE-UI-1 Native popup presentation

**Rule**: Shown `#32768` windows MUST project their `MN_GETHMENU` items natively over their owner's plane layer (WINE-GFX-10) or the presented content, without presenting frames. Text dropdown lists MUST project natively without replacing the owner's frame. Completion tokens MUST become inactive when tracking ends.
**Verification**: Test

### WINE-UI-2 Popup input

**Rule**: Host popup choices MUST deliver consumed mouse releases before clicking Wine's item rectangles in ancestor order. Cancellation MUST deliver consumed mouse releases and end Wine's menu loop. Wine MUST retain `TPM_RETURNCMD`, `TPM_NONOTIFY`, and menu notification behavior.
**Verification**: Test

### WINE-UI-3 Frame control

**Rule**: Headless Wine control MUST support `await-frame` and `resume` through the shared frame gate. A matched or failed gate MUST freeze guest execution before acknowledgment.
**Verification**: Test

### WINE-UI-4 Memory inspection

**Rule**: Wine control `memory` MUST read the presented process's guest memory and report read failures.
**Verification**: Test

### WINE-UI-5 Metrics and reports

**Rule**: Wine control MUST support `reset-metrics` and `report`. Reset MUST restart frame observations, first-frame timing, and supported wait statistics. Reports MUST include actual stop reasons, full guest exit codes, and failures, omitting sections requiring unavailable stack data.
**Verification**: Test

### WINE-UI-6 Live debugger

**Rule**: Wine sessions MUST serve the shared debugger when requested, including while paused or frame-frozen. Boundary reads MUST inspect the presented process without running guest code. Unsupported API diagnostics MUST be explicit.
**Verification**: Test

### WINE-UI-8 Effective guest speed

**Rule**: Diagnostic retirement MUST distinguish translated code, operation helpers, interpret calls, and interpreter execution, with interpreted REP elements counted separately. The debugger MUST join matching counter intervals and execution-thread samples into per-form shares, retirement, nanoseconds per instruction, effective MIPS, and hottest guest units. Busy-gap analysis MUST include this report, separating checked accesses, host calls, memory slow paths, and waiting.
**Verification**: Test

### WINE-UI-7 Native dialog presentation

**Rule**: A shown top-level window MUST be read before its first flush. A dialog the host projects, such as a message box, MUST NOT present frames. Its icon MUST NOT show as an unavailable control.
**Verification**: Test

While a child process shows an activatable native dialog, it MUST receive input even when another process continues to present frames. When the last such dialog closes or hides, input MUST return to the last presenter without waiting for a new frame or process exit.

### WINE-UI-10 Native dialog controls

**Rule**: A top-level dialog MUST show natively only while every shown control in it has a native kind from the list below. Otherwise the whole dialog MUST stay its own painting as a plane (WINE-GFX-10). A control MUST show only while its parents show.
**Verification**: Test

The host reads parents and styles first. It skips layout, font and control queries under a hidden top-level window identified in the same thread's snapshot. It still reads the window's identity, title, drawing area size and detached menu (WINE-UI-9). It reads the controls again when the window shows (WINE-UI-7).

- Buttons, labels, frames, edits, combo boxes, list boxes, trackbars, status bars and progress bars.
- Read-only text of many lines, read whole up to 65536 UTF-16 units.
- List views that keep their strings. For list boxes, combo boxes and list views, the host skips item queries if the control or an ancestor is hidden in the snapshot. It reads current items on the first visible snapshot.
- Picture statics, shown by their bitmap's pixels in the snapshot that first shows them.
- Child dialogs, which show their controls and nothing themselves.

> Note: Setup wizards are property sheets. Their pages are child dialogs, a license is a read-only rich edit, and banners are picture statics. A tree, a tab strip or an owner-drawn control has no native kind, so its dialog keeps Wine's painting.

### WINE-UI-11 Panic reports

**Rule**: A panic on any thread of a session MUST leave a report in the session's debug folder, whether or not the debugger runs. The report MUST name the thread, the panic and the guest unit being translated, if any. Reporting MUST cost nothing until a panic.
**Verification**: Test

> Note: A worker that recovers from a panic, such as a failed compile, leaves the game running. Without the report, only stderr shows it.

### WINE-UI-9 Detached menu bars

**Rule**: A menu bar moved from the presented window MUST follow its root or submenu handles to its new window. The new window MUST remain the command target when hidden. A detached bar with at most one row of content MUST NOT present a window plane.
**Verification**: Test

## Audio

### WINE-AUD-1 Builtin render driver

**Rule**: `wineadvaudio.drv` MUST expose one render endpoint, one software MIDI output, and no capture, MIDI input or aux devices. Its Unix functions MUST use the ordinary Unix-call dispatcher.
**Verification**: Test

### WINE-AUD-2 Shared mixer

**Rule**: Wine render streams MUST play guest ring buffers through `adv-device`'s mixer. Padding and position MUST follow the mixer's consumed source frontier, including resampler lookahead, rather than trailing downstream playback delay. Past the frames the guest has written, the mixer MUST play silence and hold the position, never replaying an earlier turn of the ring.
**Verification**: Test

### WINE-AUD-3 Period waits

**Rule**: A stream's timer loop MUST wait on the machine clock and signal its event each period. Releasing the stream MUST end its timer thread. The default device period MUST be 20 ms, so clients that queue three periods hold 60 ms across host callback bursts.
**Verification**: Test

### WINE-AUD-4 Session output

**Rule**: A session MUST own its audio control and expose its mixed PCM stream. Windowed shells MUST open host audio output. Headless shells MUST NOT open host audio output.
**Verification**: Test

### WINE-AUD-5 MIDI output messages

**Rule**: MIDI output MUST support capability queries, open/close, prepared long messages, short messages, reset and stereo volume. Successful open, close and long-message submission MUST deliver the corresponding WinMM callbacks. Failed requests MUST NOT create an output handle or deliver a completion callback, and unpreparing an unprepared header MUST succeed.
**Verification**: Test

### WINE-AUD-6 MIDI synthesis

**Rule**: MIDI notes and controllers MUST produce PCM through the shared mixer with a bundled General MIDI bank, or the player's SoundFont when it loads. Wine MUST retain stream timing, pause/resume and MCI sequencing. Closing MIDI output MUST remove its queued PCM, and while a device plays, a stalled execution thread MUST NOT cut synthesized notes short.
midiStream MUST hand sounding events to the synthesizer up to a lead before they are due. Pause, stop and tempo changes MUST take back those still ahead of their due time.
**Verification**: Test

### WINE-AUD-7 Native DirectSound

**Rule**: `dsound.dll` MUST be the built-in stack's DirectSound front, with Wine's export names and ordinals. It MUST mix on the host through the session's audio control, and capture MUST report no driver. Position notifications MUST be signalled on device time, bounding the session's idle wait.
**Verification**: Test

## Media

### WINE-MEDIA-1 Host media seam

**Rule**: Wine's unchanged PE media modules MUST use host tables implementing Wine 11's winegstreamer and winedmo Unix interfaces over `adv-device::media`. Muxer creation MUST fail when no encoder exists.
**Verification**: Test

### WINE-MEDIA-2 Decoder waits

**Rule**: Media input and sample waits MUST block guest contexts through machine objects. Host decoder notifications MUST wake the session without execution-thread blocking or timer polling.
**Verification**: Test

### WINE-MEDIA-3 Demand-driven decoding

**Rule**: Decoding MUST run on host workers with at most a few decoded frames queued per stream. Disabled, paused and unread streams MUST NOT drive decoding.
**Verification**: Test

### WINE-MEDIA-4 Hardware decoding

**Rule**: Apple hosts MUST use VideoToolbox for supported streams and fall back to software per stream. Apple FFmpeg profiles MUST include the matching hardware accelerators. Android MAY decode in software.
**Verification**: Review — hardware availability and fallback require platform runs.

### WINE-MEDIA-5 Guest frame writes

**Rule**: Each delivered frame MUST be written once into guest memory. Conversion and scaling MUST write directly into the requested guest buffer at its negotiated format and stride.
**Verification**: Review — memory ownership and conversion destinations require source inspection.

### WINE-MEDIA-6 Native pixel negotiation

**Rule**: Parser negotiation MUST report native YUV before RGB wherever Wine lets the consumer choose. Guest code MUST NOT perform per-pixel conversion.
**Verification**: Test

### WINE-MEDIA-7 Reproducible media distribution

**Rule**: The Wine recipe MUST build winegstreamer's PE module with the distribution's flags, install it, strip debug information, and register its classes. Adding the module MUST NOT change other distribution binaries.
**Verification**: Review — distribution checksums and prefix regeneration are packaging checks.

The recipe installs patched `mciwave.dll` and XAudio2 modules for the MCI position and the reserve engine's stream. It also installs the patched `msadp32.acm` driver. At the same sample rate, it can decode mono Microsoft ADPCM into 16-bit stereo PCM with identical left and right samples.

## Sessions

### WINE-SES-10 Sequential sessions

**Rule**: Sequential sessions on one host MUST share their prefix server while owning separate guest machines and mount sources. Ending a session MUST release every guest process and save registry changes before another session starts. Failed startup and forced stops MUST leave the host reusable.
The next session MAY run on another installation. Its modules and registry keys MUST be in place before that session starts, without a restart of the server or changes to what programs wrote. Links to modules that the installation lacks MUST go.
**Verification**: Test

An installation comes in two kinds: the i386 half of Wine alone, or both halves. The server keeps using the NLS files of the first one, so that folder stays in place.

### WINE-SES-1 Shared prefix

**Rule**: Every game MUST run on the player's one prefix, kept between runs, with drive C: inside it or where the embedder places it. A host MUST provision system32 and syswow64, the template's module links and its own host modules on the drive C: a session uses. The program directory MUST keep its path on drive C: and support writes in place.
The command line MUST quote a program name that contains a space.
External game directories MUST appear under `Games` on the first free drive from D: onward. File handles MUST report that same path. The temporary drive root MUST reject writes.
Process startup MUST register the prefix's drive letters in the server namespace.
**Verification**: Test

The prefix is a Win64 one on either kind of installation (WINE-SES-3, WINE-SES-10).
Wine modules whose graphics backend Hitode does not serve (such as `dxgi.dll`) stay omitted from both system folders; refreshing an older prefix removes stale symlinks while leaving regular files intact.
Each launch refreshes the links to Wine's original i386 Media Foundation and XAudio2 modules, even after host DLLs take their public names.

### WINE-SES-2 Host wakes

**Rule**: While every guest context waits, a session MUST serve finished host work before it blocks. A host wake MUST end the block. The run loop MUST take the wake's interrupt before it drains host work.
A guest wait that served host work released, such as for an audio callback or notification, MUST run before the session blocks again.
UI projection refreshes MUST wake execution only when they queue new guest work.
A front end input wake MUST return control to the front end at the next session loop boundary.
**Verification**: Test

### WINE-SES-3 Provisioned prefix

**Rule**: A host MUST provision a new prefix, always a Win64 one, from the installation's template, `share/hitode/prefix`, before starting its server. On drive C, prefix preparation MUST create missing `users/Player/AppData/Local/Temp` and `users/Player/Documents` directories without replacing files or following profile symlinks.
A win32 prefix from an earlier version MUST become a Win64 one before its server starts, on either kind of installation. It MUST keep its files, registry values and a backup of the registry, and an interrupted conversion MUST finish at the next start.
A host MUST run `wineboot.exe --restart` successfully once on its server before discovering game fonts and starting games. A process MUST start with its own variables, then those Wine's `add_registry_environment` adds.
**Verification**: Test

`tools/wine/prefix-template.sh` makes the template with standard Wine's `wineboot --init`. The restart creates the volatile keys and known DLLs for the server's lifetime. RunOnce and pending rename operations run at that boot boundary. The template is a distribution artifact, made where standard Wine runs, and not part of the repository.

What a win32 prefix holds becomes the 32-bit view of the Win64 one: `system32` moves to `syswow64`, and `HKLM\Software` keys to `Wow6432Node`. Files that programs own, `C:\Program Files` included, stay where they are. The backup is the folder `<prefix>.win32`. It holds the whole prefix where files can be cloned.

The Documents directory lets `CSIDL_PERSONAL` resolve without a create request.
The transient boot machine uses Tier-1 translation. Its policy is independent of the application's resident optimization and computation policy.

### WINE-SES-4 Fixed identity

**Rule**: What a guest learns about its user and machine MUST NOT come from the host: the user MUST be `Player` and the computer `HITODE`. The firmware tables MUST name the virtual machine and the emulated processor, with no serial numbers or UUID. Name resolution through `getaddrinfo` and `res_query` MUST fail, and the resolver MUST name only the loopback server.
Processor counts and affinity MUST describe eight guest cores in one group, independently of the execution owner's host CPU. A Windows version, date offset or variable the player sets MUST reach every process of the session. It MUST NOT outlast the session.
**Verification**: Test

### WINE-SES-5 Regional environment and text

**Rule**: Session locales MUST follow the ANSI code page: ja-JP for 932, zh-CN for 936, zh-TW for 950, with matching regional state. Text MUST use portable matching and regional replacements without overriding installed families. Font discovery MUST be shared across sessions and scan each host directory once per process.
A region with its interface language, or a time zone, that the player chooses MUST replace the followed one without changing the ANSI code page. A session MUST read its installed font files at start, and MUST read a changed file again. DirectWrite MUST see the session's font files and family replacements in its system collection. Those registrations MUST be restored when the session ends.

Installed font files come in this priority order:

- the player's imported files; a missing one is left out and counted as a diagnostic warning
- font files in the game's directory and in its subdirectories whose names contain "font"
- the files in `C:\windows\Fonts`, and those the machine and user `Fonts` registry keys name, where the session's mounts keep them
**Verification**: Test

- Unless chosen, time zones and `KUSER_SHARED_DATA` bias follow the region (`Tokyo Standard Time`, `China Standard Time`, `Taipei Standard Time`).
- NLS language, locale, code page, `TimeZoneInformation`, geographic identity, and keyboard layout match the active session and its children across reused prefixes.

### WINE-SES-6 Installed system subdirectories

**Rule**: The prefix template MUST retain Wine-installed subdirectories of `system32`, including their data and module links.
**Verification**: Test

### WINE-SES-7 Execution settings

**Rule**: Both shells MUST apply the same engine policy and diagnostic settings. Wine MUST honor frame limits, shader capabilities, shader cache location, and physical audio enablement.
**Verification**: Test

### WINE-SES-8 Host font choices

**Rule**: Explicit host font choices MUST override matching font-creation requests without changing caller buffers, including when the requested family is installed. Font files, substitutions, and smoothing MUST apply before rendering, follow child processes, and leave later sessions unaffected. DirectWrite MUST replace a chosen family it lacks with the target GDI uses.
Host font files exposed to DirectWrite outside the guest drives MUST have stable, read-only DOS names across the family.
A choice MUST apply once, so its target is never replaced again. A choice MUST NOT apply when an installed file holding its target also holds the requested family.
**Verification**: Test

### WINE-SES-9 Mounted file ownership

**Rule**: Wine sessions MUST apply disc image mounts and installation-directory mappings before process startup. Files, directories, sections, children, and volume queries MUST retain the same mounted backing. Reused prefixes MUST NOT retain removed host mappings.
Both loaders MUST see the same read-only Wine Mono runtime at `C:\windows\mono\mono-2.0`. It is the one the host chose, else the one installed there, else the newest under `share/wine/mono` in the distribution. The session MUST NOT copy the runtime into the prefix or require it for native programs.
**Verification**: Test

### WINE-SES-11 Registry restoration

**Rule**: Registry restoration MUST persist `.reg` imports and `.bat` scripts on the shared prefix with the game's drive layout and code page. For a 32-bit game, plain machine keys and `WOW6432Node` ones MUST both reach what 32-bit programs read. A script MUST run as a guest program (WINE-SES-12), as the list below requires.
**Verification**: Test

- `cmd.exe` runs it from its own path, reading a copy without its elevation and pauses.
- Its console MAY be piped: it then reads the host's lines and writes its output, both in the game's code page.
- What it wrote is settled once the session ends.

### WINE-SES-12 Guest programs

**Rule**: A session MUST be able to start a guest program in place of its game, as the list below requires. What the program installs on drive C:, and the registry and shell links it writes, MUST hold in the next session. Children it stages and waits for MUST run to their end.
IL-only PE32+ executables without a native entry point MUST start through Wine's loader and mscoree, including when launched as children. An absent native entry point on an unmanaged executable MUST still fail startup.
**Verification**: Test

- It runs on the game's prefix, discs and program folder, or with no program folder, as a disc's setup does.
- It starts in its image's directory unless another is given.
- With both halves of Wine its image can be a 64-bit one on any drive, a disc included.
- A host image in the program folder or on drive C: keeps that path; any other takes the next free drive letter.
- Asked for output, it receives standard output and error, with empty input.

> Note: Explorer starts a program in its own directory, where setups expect their files. A game installed on drive C: keeps the path its setup wrote into the registry and its shortcuts.

> Note: The launcher installs from a disc image this way. A library entry stands for the install, and its first run starts the disc's setup with `C:\Program Files` in the chosen folder. The program the player then picks there becomes the game and keeps that `C:\Program Files`.

### WINE-SES-13 Disc changes

**Rule**: A running session MUST be able to put another disc image in a mounted drive. Paths opened afterwards, and volume queries on the drive, MUST reach the new disc. Files opened before MUST keep reading the disc they were opened on.
**Verification**: Test

> Note: Setups on several discs ask for the next one in the same drive and check its label.

### WINE-SES-14 Installed programs

**Rule**: A host MUST list the programs whose uninstall entries on the prefix name a folder on drive C:, with that folder on the host. The folder MUST come from `InstallLocation`, else `DisplayIcon`, else `UninstallString`. Drive C: itself, its Windows folder and its `Program Files` folders MUST NOT be listed as a program's folder.
**Verification**: Test

> Note: A setup told to install outside the chosen folder leaves its game elsewhere on drive C:, and its uninstall entry says where.

### WINE-SES-15 Root folders in the chosen folder

**Rule**: With a chosen install folder, a new folder at the root of drive C: MUST lie in that folder. It MUST keep its `C:\` path in later sessions, for opens and for the names handles report. Wine's folders and names the prefix already holds at that root MUST stay in the prefix.
**Verification**: Test

The chosen folder itself is `C:\Program Files`. 32-bit setups install to `C:\Program Files (x86)`, which is the folder of that name inside the chosen one.

> Note: Some setups install to a fixed folder at the root of the Windows drive instead of Program Files.

### WINE-SES-16 Save path settlement

**Rule**: Wine sessions MUST settle recorded guest writes into portable NFC-normalized anchor paths, prioritizing `GameDir` over prefix roots. Short-lived temporaries, untouched writable mappings and system noise MUST be excluded. Directories containing executables or large unwritten assets MUST remain individual file entries rather than directory rules.
**Verification**: Test

### WINE-SES-17 Automatic postmortem debugger

**Rule**: Wine's automatic postmortem request for the current process MUST NOT launch winedbg. A terminal exception MUST retain its status and available dispatch context for reporting. The WINE-SRC-6 restart MUST still run.
**Verification**: Test

## Conformance

### WINE-TEST-1 Wine's own tests

**Rule**: Listed Wine conformance tests that pass on standard Wine MUST pass here with no failures. Each runs as its own program without arguments.
**Verification**: Test

## Native video

### WINE-MEDIA-8 Native DirectShow graphs

**Rule**: Wine's `quartz.dll` MUST activate DirectShow classes, including VMR-7, through `adv_dx::dshow`, with the DMO wrapper via `qasf.dll` and EVR via `evr.dll`. Native file graphs MUST decode through `adv_device` and mix audio through the session's native DirectSound service. Host video renderers MUST accept pushed uncompressed frames over `IMemInputPin`.
**Verification**: Test

Windowless VMR-7 (`CLSID_VideoMixingRenderer`) converts pushed uncompressed frames to presentation frames.

### WINE-MEDIA-9 Native synchronous reader

**Rule**: Wine's `WMCreateSyncReader` MUST use `adv_dx::wmvcore` for filename opening, compressed samples and decoded outputs. File reads and decoding MUST NOT block the execution owner.
**Verification**: Test

### WINE-MEDIA-10 Wine video geometry

**Rule**: Native video layers MUST use the driver's Wine HWND geometry and inherited visibility. Presented pixels MUST occupy the owner's position within the presented canvas. When video supplies the first frame, the canvas is the drawing area of the owner's top-level window.
**Verification**: Test

### WINE-MEDIA-11 Host playback service

**Rule**: Native renderer graphs MUST progress on host time without a guest streaming thread. The session MUST service video deadlines while guest threads wait. Completion MUST follow decoded EOF and queued audio playback.
**Verification**: Test

### WINE-MEDIA-12 Wine media fallback

**Rule**: Native media images MUST preserve Wine's export names and ordinals. Unimplemented exports and quartz classes MUST delegate to Wine's retained original modules. External audio-renderer activation MUST retain Wine's push-sample support.
**Verification**: Test

Each retained media module MUST match the active Wine distribution and MUST only be rewritten when its contents differ.

## Native WinMM

### WINE-AUD-8 Native wave output

**Rule**: Native PCM and float wave output MUST play every queued header whole and in order, on device time through the session mixer. Pausing, restarting and resetting MUST keep Wine 11's header flags, ordering, positions, and a loop break MUST end its group after the current pass. The wave mapper's preferred device MUST be the one device counted.
After the queue ran dry, the position MUST count from when the next header was written, as Windows counts frames its engine took. A header MUST complete once the position passes its end, and a pause MUST hold the position it reported.
An in-place rewrite of a queued header MUST sound from 30 ms past where the mixer reads, as winmm reads headers while playing.
MCI waveaudio MUST report the position its wave output has played, and a stopped play MUST resume there.
AMD64 processes MUST use the same queues with the 64-bit `WAVEHDR`. There a guest worker, started with the first device, completes and refreshes headers.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/waveform.c`.

### WINE-AUD-9 Callback delivery

**Rule**: Header completion MUST progress while all guest threads wait. Function completions MUST run on a guest worker. Window, thread and event callbacks MUST retain Wine's arguments and delivery order.
**Verification**: Test
**Basis**: Wine 11 `DriverCallback` and `WINMM_NotifyClient`.

### WINE-AUD-10 Named sounds

**Rule**: Memory, resource, file and alias sounds MUST play through native wave output. Synchronous calls MUST wait through the machine. Asynchronous looping and stopping MUST run on host time.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/playsound.c`.

### WINE-AUD-11 Remaining Wine exports

**Rule**: The WinMM images MUST retain Wine 11 export names and ordinals. The time, mme and misc API-set contracts MUST resolve to `winmmbase.dll` for application-local WinMM imports. A contract's last version number MUST NOT affect that resolution.
Native forwarding MUST bind imports through the entering image, and callbacks MUST retain that image across guest-thread dispatch. `winmmbase.dll!OpenDriver` MUST delegate to the original Wine module.
The AMD64 `winmm.dll` MUST answer wave output, `timeGetTime`, `OpenDriver` and mixer calls about native wave handles. Its other exports MUST be forwarders to the original module.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/winmm.spec`.

### WINE-AUD-14 WinMM fallback and clock

**Rule**: Other unimplemented exports MUST call the original Wine module under a second name. Wine MCI wave playback MUST reach native wave output. `timeGetTime` MUST use the machine clock and shared clock-poll admission.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/winmm.spec`.

### WINE-AUD-15 WinMM driver residency

**Rule**: After successful `OpenDriver`, WinMM MUST pin each verified distribution `.acm` module for the process lifetime. Wine MUST open and close each driver instance and stream.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/winmm.spec`.

### WINE-AUD-12 Native MIDI streams

**Rule**: MIDI streams MUST sequence short, long, tempo and callback events on host time through the Wine stack's synthesizer. Pause, restart, stop and properties MUST retain Wine 11's results, and position MUST report SMPTE time under an SMPTE division. Session idle deadlines MUST include native audio work.
**Verification**: Test
**Basis**: Wine 11 `dlls/winmm/winmm.c`; Wine winmm `midi` test, which passes on Windows.

### WINE-AUD-13 Native DirectMusic synthesizer

**Rule**: DirectMusic software synthesis MUST run through `adv-device::midi::Synth` and the session mixer on host time. Prefixes MUST install a default General MIDI collection when absent without replacing an existing file. Structured MIDI messages, SysEx messages and volume properties MUST control synthesized PCM output.
**Verification**: Test
**Basis**: Wine 11.0 `dmsynth.dll`, `dmusic.dll` and `dmloader.dll`.
The Wine build patches `dmime.dll`. A wave segment whose RIFF size ends inside its data chunk loads, and one without a format or data fails to load. DirectMusic creates a DirectSound 8 device when the game passes none, and audio paths create effect buffers of at least 150 ms. Windows 11 gives the same results.

## Native XAudio2

### WINE-XAUDIO-1 Native XAudio2 graph

**Rule**: XAudio2 2.7, 2.8 and 2.9 voices MUST mix through the session's `AudioControl` on device time. Source sends through submix voices MUST apply voice volumes, channel volumes and output matrices. Send filters MUST process samples before accumulation into destination voices.
This applies to i386 and AMD64 processes, which share the graph.
**Verification**: Test
**Basis**: Wine 11.0 `xaudio2_7` and FAudio.

### WINE-XAUDIO-2 Versioned activation

**Rule**: XAudio2 2.7 MUST activate through its normal and debug COM classes. XAudio2 2.8 and 2.9 MUST activate through `XAudio2Create`. Earlier XAudio2 modules MUST remain Wine's.
The debug class MUST be registered in the view of the process, which for AMD64 is the one without `Wow6432Node`. Exports of the AMD64 modules that the host does not serve MUST forward to Wine's module.
**Verification**: Test

### WINE-XAUDIO-3 Callback delivery

**Rule**: Engine and voice callbacks MUST execute on one guest worker in Wine's order, with submitted buffer contexts. Voice processing-pass starts MUST report nonzero required source bytes below streaming headroom. Callbacks MUST reach the worker as the device reaches them, without fixed polling, and late ones MUST NOT stall device consumption.
At an exact unit-rate mixing pass boundary, Wine's end callback MUST allow flushing the next buffer before it starts.
**Verification**: Test

### WINE-XAUDIO-4 Native volume meter

**Rule**: A volume meter attached to a native voice MUST report that voice's played peak and RMS levels.
**Verification**: Test

### WINE-XAUDIO-5 Foreign effect compatibility

**Rule**: An unsupported effect chain MUST select Wine's original engine before audio flows. Forwarded voices MUST preserve the engine's graph and submitted buffers.
Wine's engine MUST run its host stream only while it runs, so an engine left in reserve keeps the device idle.
**Verification**: Test

### WINE-XAUDIO-6 Source sequencing

**Rule**: Native sources MUST honor play ranges, loops, frequency ratios, start, stop, flush, discontinuity and loop exit. Operation sets MUST apply together when committed.
Looping PCM sources MUST consume guest refills of their submitted sample storage as playback advances. The mixer MUST ask for a refresh when half the refreshed lead is left, instead of the session refreshing on a fixed period.
In an AMD64 process, the callback worker reads the refills.
A real-time source state query of an i386 process MAY wait until the next millisecond after a burst of consecutive identical reads by one caller. A parked query MUST read the live state again on resumption.
**Verification**: Test

### WINE-XAUDIO-7 Native reverb

**Rule**: Supported audio reverb MUST process on the host using Wine 11.0's FAudio DSP and parameters. Effects MUST precede voice gain. Unsupported reverb layouts MUST NOT enter the native DSP.
**Verification**: Test

### WINE-XAUDIO-8 Source formats

**Rule**: Native sources MUST accept PCM, IEEE float, Microsoft ADPCM and xWMA buffers. Compressed decoding MUST use host code.
**Verification**: Test

Withdrawn: WINE-TEST-2
