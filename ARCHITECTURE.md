# Architecture

Hitode runs x86-32 and AMD64 Windows games on AArch64 macOS, iOS/iPadOS and Android.
Wine supplies Windows userland. Hitode runs guest code, provides the NT
platform and connects devices to the host. Windows is the reference for
compatibility. OpenGL is out of scope.

## Code map

Start with the layer that owns the behavior. For individual files, see
[front ends](#front-ends), [the frame path](#a-frame-from-start-to-screen),
[native calls](#a-call-from-guest-to-body) or [core modules](#core-crates-by-module).
[Layer checks](tools/layering/check_layers.py) enforce crate dependencies.

| Layer | Crates | Responsibility |
|---|---|---|
| Host | `adv-shell`, `adv-run`, `adv-launcher`, `adv-jit-helper` | Platform lifecycle, windows, input, audio output and reports |
| Assembly | `adv-runtime` | Wire Wine sessions to native API fronts and devices |
| Graphics and audio fronts | `adv-dx` | DirectX objects, Win64 Vulkan handles, parameters and API behavior |
| System | `adv-os`, `adv-codepage` | Heaps, files, COM activation, NLS, code pages and key mapping |
| ABI | `adv-abi`, `adv-abi-macros` | Signatures, stubs, COM identities, vtables and native binding contracts |
| NT | `adv-nt` | Image mapping, startup, system calls, server client and native body admission |
| Wine | `adv-wineserver` | In-process handles, namespace, registry and timers driven by the caller |
| Wine drivers | `adv-drv`, `adv-unix` | Window placement and surfaces, guest ELF loading and Unix library support |
| Machine | `adv-machine` | Guest contexts, scheduling, virtual time, waits, callbacks, exceptions and traps |
| Execution | `adv-cpu`, `adv-cpu-core`, `adv-cpu-a64` | x86 state, address space, interpretation, translation and code validity |
| Devices | `adv-device` | Surfaces, drawing, fonts, mixing and decoding |
| Display | `adv-gpu`, `adv-display` | GPU backends, composition and presentation |
| Shared | `adv-sync`, `adv-pe`, `adv-report`, `adv-saves` | Channels and wakeups, PE images, compatibility report format and save classification rules |
| Test only | `adv-unicorn`, `adv-samples` | Reference CPU and local sample discovery |

Platform ports share the same engine and compatibility code. Keep platform
adaptation in the shell and test references out of the shipped runtime.

## Front ends

`adv-run` is the command-line runner. The Tauri launcher shares its Svelte UI
across platforms. Android layers the webview over a SurfaceView. On iOS,
`adv-jit-helper` runs in the player's embedded extension.

| Launcher task | Entry points |
|---|---|
| Library and appearance | [GalleryLibrary.svelte](apps/adv-launcher/src/pages/GalleryLibrary.svelte), [`src/lib/skins.ts`](apps/adv-launcher/src/lib/skins.ts), [`messages.ts`](apps/adv-launcher/src/lib/messages.ts), [`themes.css`](apps/adv-launcher/src/themes.css), [`motion.ts`](apps/adv-launcher/src/lib/motion.ts) |
| Metadata | [`metadata.rs`](apps/adv-launcher/src-tauri/src/metadata.rs) and [`metadata/vndb.rs`](apps/adv-launcher/src-tauri/src/metadata/vndb.rs) feed [`metadata.ts`](apps/adv-launcher/src/lib/metadata.ts) and [`metadata-link.svelte.ts`](apps/adv-launcher/src/lib/metadata-link.svelte.ts) |
| Saves and sync | [`save_sets.rs`](apps/adv-launcher/src-tauri/src/save_sets.rs), [`save_sync.rs`](apps/adv-launcher/src-tauri/src/save_sync.rs), [`sync_lan.rs`](apps/adv-launcher/src-tauri/src/sync_lan.rs), [`sync_cloud.rs`](apps/adv-launcher/src-tauri/src/sync_cloud.rs) |
| Network games | [`network.rs`](apps/adv-launcher/src-tauri/src/network.rs) supplies the NT [`Store`](crates/adv-nt/src/file/network.rs) with remote blocks |
| Text capture | [guest text reader](tools/text_reader/guest.cpp), [Wine session](crates/adv-runtime/src/wine/session/probes.rs), [provider](crates/adv-shell/src/subtitles/provider.rs) and [subtitle reader](crates/adv-shell/src/subtitles.rs) |
| Subtitle display | [reader](apps/adv-launcher/src/lib/subtitle-reader.svelte.ts) and [subtitle overlay](apps/adv-launcher/src/components/SubtitleHud.svelte) |
| Translation | [launcher](apps/adv-launcher/src-tauri/src/translation.rs), [profile store](apps/adv-launcher/src-tauri/src/translation/profiles.rs) and [translation client](apps/adv-launcher/src-tauri/src/translation/api.rs) |
| Word lookup | [dictionary module](apps/adv-launcher/src-tauri/src/dictionary.rs), [deinflection rules](apps/adv-launcher/src-tauri/src/dictionary/deinflect.rs) and [lookup UI](apps/adv-launcher/src/components/WordLookup.svelte) |
| Flashcards | [Anki module](apps/adv-launcher/src-tauri/src/anki.rs) and [`AnkiDroid.kt`](apps/adv-launcher/src-tauri/gen/android/app/src/main/java/org/hitode/launcher/AnkiDroid.kt) |

## A frame, from start to screen

1. **Launch.** `adv-shell::Execution` owns the execution thread.
   The [Wine host](crates/adv-runtime/src/wine/session.rs) keeps the prefix
   server between games. Each game runs in place with its own machines,
   devices, fonts and mounts.
2. **Execute.** `adv-nt` and Wine load PE modules. `adv-machine` schedules
   guest threads on one owner. `adv-cpu` interprets first visits and translates
   hot code. Waits and callbacks resume in the calling guest context.
3. **Draw.** GDI, [DirectDraw](crates/adv-dx/src/ddraw.rs) and Direct3D
   use [device surfaces](crates/adv-device/src/surface.rs). D3D8 shares the
   [D3D9 front](crates/adv-dx/src/d3d9.rs). D3D10 and 10.1 share the
   [D3D11 core](crates/adv-dx/src/d3d11.rs) with
   [DXGI](crates/adv-dx/src/dxgi.rs) swap chains.
   The [Win64 Vulkan front](crates/adv-dx/src/vulkan/mod.rs) exposes a PE32+
   loader, imports SPIR-V into Naga and submits command lists through the same
   GPU worker. Its swap chains publish native images through the surface store.
4. **Present.** The shell maps [frames](crates/adv-device/src/frame.rs)
   to the [display planner](crates/adv-display/src/display.rs). The GPU owner
   submits through Metal on Apple and Vulkan elsewhere. Dropping a host frame
   preserves guest-visible draws, locks and readbacks.

DirectSound and waveOut share a [mixer](crates/adv-device/src/mixer.rs).
The host callback reads mixed PCM. [Video](crates/adv-runtime/src/wine/video.rs)
uses FFmpeg with the `media` feature. Input returns through guest USER queues.

## A call, from guest to body

Wine implements Windows behavior above the NT and Unix boundaries. Native
fronts register signatures generated from `data/abi/` by `tools/abi/`.
Guest patches can change import slots, function entries and vtables, so a
fast path must check that its binding still holds.

| Step | Entry points |
|---|---|
| Bind imports and verify code identity | [`ThunkTable`](crates/adv-machine/src/thunk.rs), [`bind`](crates/adv-nt/src/native.rs), [`bind_one`](crates/adv-nt/src/native.rs), [`intact`](crates/adv-nt/src/identity.rs), [`Sys::direct_bodies`](crates/adv-machine/src/lib.rs), [`Sys::bind_thunk_body`](crates/adv-machine/src/lib.rs), [`section::bind_builtin_bodies`](crates/adv-nt/src/section.rs), [`linked::bind`](crates/adv-nt/src/native/linked.rs) |
| Resolve a call and watch its target | [`Trace::build`](crates/adv-cpu-a64/src/translate/front/trace.rs), [`Redirect`](crates/adv-cpu-a64/src/translate/front/trace.rs), [`Bound`](crates/adv-cpu-a64/src/translate/front/trace.rs), [`Op::Body`](crates/adv-cpu-a64/src/translate/front/decode.rs), [`TrapHandler::direct_body`](crates/adv-cpu-core/src/backend/mod.rs) |
| Emit the direct call | [`Translator::body`](crates/adv-cpu-a64/src/translate/jit/ops.rs), [`Translator::inline_body`](crates/adv-cpu-a64/src/translate/jit/body.rs), [`body`](crates/adv-cpu-core/src/body.rs) (the macro), [`BodyContext`](crates/adv-cpu-core/src/body.rs), [`DirectBody`](crates/adv-cpu-core/src/body.rs), [`Window`](crates/adv-cpu-core/src/body.rs) |
| Stop on blocked access | [`Stop`](crates/adv-cpu-core/src/body.rs), [`Translator::body`](crates/adv-cpu-a64/src/translate/jit/ops.rs) |
| Dispatch through the full path | [`run_inner`](crates/adv-cpu-a64/src/executor.rs), [`Dispatch::on_host_call`](crates/adv-machine/src/lib.rs), [`run`](crates/adv-nt/src/native.rs), [`run_body`](crates/adv-nt/src/native.rs), [`run_full`](crates/adv-nt/src/native.rs), [`GuestMem`](crates/adv-cpu-core/src/body.rs) |
| Return, raise or resume guest code | [`Outcome::Raise`](crates/adv-machine/src/outcome.rs), [`apply`](crates/adv-machine/src/lib.rs), [`exception`](crates/adv-machine/src/lib.rs), [`resume_original`](crates/adv-nt/src/native.rs), [`trampoline`](crates/adv-nt/src/native.rs) |
| Access host services | [`Services`](crates/adv-cpu-core/src/body.rs), [`TrapHandler::body_services`](crates/adv-cpu-core/src/backend/mod.rs), [`Services::add_body_services`](crates/adv-machine/src/services.rs), [`services::bodies`](crates/adv-nt/src/native/services.rs), [`body_services`](crates/adv-dx/src/d3d9/direct.rs) |
| Dispatch a call without a body | [`call`](crates/adv-cpu-a64/src/native.rs), [`Dispatch::on_host_call`](crates/adv-machine/src/lib.rs) |

## Core crates, by module

[Documentation checks](tools/docs/check_docs.py) require a row for each top-level module in these four crates.

### adv-cpu-a64

| Modules | Responsible for | Not responsible for |
|---|---|---|
| [`translate` module](crates/adv-cpu-a64/src/translate/mod.rs) | Translation modules and public exports | |
| [`translate::front` module](crates/adv-cpu-a64/src/translate/front/mod.rs) | Decodes guest code and prepares immutable units with traces, switch tables and instruction access summaries (A64A-ROLE-2) | Host code emission |
| [`translate::lower` module](crates/adv-cpu-a64/src/translate/lower/mod.rs) | Shared AArch64 emission for checked access, direct body calls, entry and exit, link slots, and fault sites (A64A-ROLE-4) | Register allocation |
| [`translate::jit` module](crates/adv-cpu-a64/src/translate/jit/mod.rs) | Tier-1 lowering (A64-TR-3) | Executable memory |
| `translate::opt` in [`opt`](crates/adv-cpu-a64/src/translate/opt/mod.rs) | Resident and worker lowering | Executable memory |
| [`facts`](crates/adv-cpu-a64/src/facts.rs) | Tier-1 and resident entry keys, key guards and page range guards (A64A-ROLE-3) | Code placement |
| [`native::store` module](crates/adv-cpu-a64/src/native/store.rs) | Native code placement and fault sites, shared resident and Tier-1 version chains, links and page watches | Guest semantics |
| [`native::compile` module](crates/adv-cpu-a64/src/native/compile.rs) | Reusable Tier-1 build buffers and the optimized compile pool. Both modes share [worker sizing and result delivery](crates/adv-cpu-a64/src/native/compile/workers.rs). | Code placement |
| [`policy`](crates/adv-cpu-a64/src/policy.rs) | Translation limits, sampling budgets and static prices by evidence gate | Runtime state and code emission |
| [`native::plan` module](crates/adv-cpu-a64/src/native/plan.rs) | Site plans and tier, version, configuration and offload decisions on plan events (A64A-ROLE-6) | Host code emission |
| [`native::offload` module](crates/adv-cpu-a64/src/native/offload.rs) | Admission and execution of placed worker jobs using core CPU state and the runtime handoff | Tier selection |
| [`native::run` module](crates/adv-cpu-a64/src/native/run.rs) and [`native`](crates/adv-cpu-a64/src/native.rs) | Native entry, host calls and fault recovery | Choosing guest instructions |
| [`executor::amd64::plan` module](crates/adv-cpu-a64/src/executor/amd64/plan.rs) | Loop promotion, relinking, backoff and parallel work sizing | Guest state, code emission and placement |
| [`executor::amd64::compile` module](crates/adv-cpu-a64/src/executor/amd64/compile.rs) | Background builds of immutable long-mode units | Code placement |
| [`executor::amd64::store` module](crates/adv-cpu-a64/src/executor/amd64/store.rs) | Long-mode entry placement, links, invalidation and dispatch of installed forms | Instruction selection |
| [`executor`](crates/adv-cpu-a64/src/executor.rs) | The engine's execution owner: core interpreter runs, exits, traps, fuel and deadlines. The arbiter selects first visits (A64-TR-2). | Code generation |
| [`cpu`](crates/adv-cpu-a64/src/cpu.rs) | `Backend` and `Engine` over the executor, as the machine layer drives them | Scheduling |
| [`runtime`](crates/adv-cpu-a64/src/runtime.rs) | The execution thread's runtime context and generated-code ABI (A64-REG-1). Native entries return the reason, remaining countdown, shadow pointer and recall deferrals in registers. Plan events arrive in stub arguments or exit payloads (A64A-ROLE-8). |  |
| [`cache`](crates/adv-cpu-a64/src/cache.rs) | Executable storage leased from the process code pool, never writable and executable through one mapping (A64-CTL-1, A64-CTL-2) | What code goes into it |
| [`asm`](crates/adv-cpu-a64/src/asm.rs), [`encode`](crates/adv-cpu-a64/src/encode.rs) | An instruction buffer with labels; `const fn` AArch64 encoders checked against clang vectors | Instruction selection |
| [`jit_map`](crates/adv-cpu-a64/src/jit_map.rs) | Opt-in maps of placed units for samplers | Changing translation |

### adv-cpu-core

| Modules | Responsible for | Not responsible for |
|---|---|---|
| [`backend`](crates/adv-cpu-core/src/backend/mod.rs) | The guest CPU interface the machine drives: `Backend::run`, `TrapHandler` and its body and service hooks | Scheduling; anything about Win32 |
| [`quick`](crates/adv-cpu-core/src/quick.rs) | Common instruction decoding and the fetch window used by first visits and the AArch64 front end | Executing decoded instructions |
| [`interpreter`](crates/adv-cpu-core/src/interpreter.rs) | Tier 0: predecoded integer execution with restartable faults, also the oracle for differential tests | x87 and SSE arithmetic |
| [`spin`](crates/adv-cpu-core/src/spin.rs) | Proof of spin backedges shared by Tier 0 and a64 | Scheduling |
| [`poll_witness`](crates/adv-cpu-core/src/poll_witness.rs) | Tracks the original values of words written during a polling round (PROC-CLOCK-6) | Deciding when to wait, which `adv-machine` owns |
| [`floating`](crates/adv-cpu-core/src/floating.rs), [`state`](crates/adv-cpu-core/src/state.rs) | Exact, transactional x87, SSE and packed-integer execution; executor-independent floating state |  |
| [`integer`](crates/adv-cpu-core/src/integer.rs), [`strings`](crates/adv-cpu-core/src/strings.rs) | Integer operand and flag semantics shared by execution and preparation-time analysis; guarded REP copies, fills, comparisons and scans |  |
| [`architecture`](crates/adv-cpu-core/src/architecture.rs) | Guest architectural state | OS context layouts, which `adv-nt::context` owns |
| [`memory`](crates/adv-cpu-core/src/memory.rs), [`memory_access`](crates/adv-cpu-core/src/memory_access.rs) | The guest window: page permissions and classes, watched code, dirty ranges and host ranges; architecture-neutral 64-bit `GuestMem` adapters | Address-space policy, which `adv-machine::vm` owns |
| [`virtual_memory`](crates/adv-cpu-core/src/virtual_memory.rs), [`dual_view`](crates/adv-cpu-core/src/dual_view.rs), [`shared_memory`](crates/adv-cpu-core/src/shared_memory.rs) | Stable host reservations and coherent aliased views for code, devices and shared guest storage |  |
| [`data_breakpoint`](crates/adv-cpu-core/src/data_breakpoint.rs) | The pages that armed data breakpoints watch, and the breakpoints an instruction hits (A64-MEM-15) | Trapping the pages, which `memory` does |
| [`body`](crates/adv-cpu-core/src/body.rs) | Direct bodies: the `body!` macro, `BodyContext`, and the `Window` and `GuestMem` accesses shared by both paths (A64-CALL-2, NAT-BODY-17) | Which functions have bodies, which `adv-nt::native` decides |
| [`probe`](crates/adv-cpu-core/src/probe.rs) | Probes at known instructions: their recipes, the hit each committed execution publishes to the run's sink, and REP attempts carried with the thread (EXEC-PROBE-1) | Choosing what to probe, which text extraction learns |
| [`trap`](crates/adv-cpu-core/src/trap.rs), [`file_memory`](crates/adv-cpu-core/src/file_memory.rs) | The raw trap boundary shared by native and interpreted code; native accesses to file-backed and lazy pages |  |
| [`fault_recovery`](crates/adv-cpu-core/src/fault_recovery.rs), [`fault_recipe`](crates/adv-cpu-core/src/fault_recipe.rs), [`execution_abi`](crates/adv-cpu-core/src/execution_abi.rs) | Exact scalar recovery from host faults in native code, and the state contract it restores |  |
| [`code_pool`](crates/adv-cpu-core/src/code_pool.rs), [`code_image`](crates/adv-cpu-core/src/code_image.rs) | Leases in the prepared executable pool; the image metadata the loader hands to the engine | Code generation |
| [`native_region`](crates/adv-cpu-core/src/native_region.rs) | Lowering data for an admitted byte region | Proving the region, which `adv-abi::native` does |
| [`engine`](crates/adv-cpu-core/src/engine.rs), [`host_features`](crates/adv-cpu-core/src/host_features.rs), [`cpu_profile`](crates/adv-cpu-core/src/cpu_profile.rs) | Engine options and reports for shells; the host's ARM64 features; the fixed virtual processor identity that guests see | Exposing host features to guests |
| [`timestamp`](crates/adv-cpu-core/src/timestamp.rs) | A 1 GHz guest reference counter | The guest clock, which `adv-machine::clock` owns |
| [`cliffs`](crates/adv-cpu-core/src/cliffs.rs), [`frame_counters`](crates/adv-cpu-core/src/frame_counters.rs), [`instruction_trace`](crates/adv-cpu-core/src/instruction_trace.rs), [`perf_map`](crates/adv-cpu-core/src/perf_map.rs), [`tier_verify`](crates/adv-cpu-core/src/tier_verify.rs) | Diagnostics: slow-path counters, frame snapshots, interpreter traces, sampler maps and opt-in tier verification against the interpreter | Changing execution |

### adv-machine

| Modules | Responsible for | Not responsible for |
|---|---|---|
| [`Machine`](crates/adv-machine/src/lib.rs), [`Sys`](crates/adv-machine/src/lib.rs) | The crate root: host-call dispatch, direct-body binding and the delivery of a handler's outcome |  |
| [`thunk`](crates/adv-machine/src/thunk.rs), [`patch`](crates/adv-machine/src/patch.rs) | Host function binding, the hookable thunk page, and detours of guest functions | Signatures, which `adv-abi` owns |
| [`outcome`](crates/adv-machine/src/outcome.rs), [`invocation`](crates/adv-machine/src/invocation.rs), [`leaf`](crates/adv-machine/src/leaf.rs), [`service`](crates/adv-machine/src/service.rs) | What a handler asks for next, as continuations that never block the host; invoking existing bindings; memory-only handlers; work that bodies record for the machine |  |
| [`sched`](crates/adv-machine/src/sched.rs), [`scheduling`](crates/adv-machine/src/scheduling.rs), [`wake_queue`](crates/adv-machine/src/wake_queue.rs) | Guest contexts and the cooperative scheduler, host-side allowances and wake preference |  |
| [`computation`](crates/adv-machine/src/computation.rs), [`frame_load`](crates/adv-machine/src/frame_load.rs) | Bounded collection of prepared contexts, owner and worker dispatch, and the drain before ordinary execution; the share of a frame's splittable loop work handed to workers | Translation proofs and memory admission |
| [`clock`](crates/adv-machine/src/clock.rs), [`frame_spin`](crates/adv-machine/src/frame_spin.rs), [`poll_progress`](crates/adv-machine/src/poll_progress.rs) | The single guest time source; frame spin and productive polling (PROC-CLOCK-4, PROC-CLOCK-5) | Host presentation timing |
| [`exception`](crates/adv-machine/src/exception.rs) | Delivery of precise CPU stops through the continuation stack | Exception records and handler search, which `adv-nt::exception` owns |
| [`vm`](crates/adv-machine/src/vm.rs), [`guest_vm`](crates/adv-machine/src/guest_vm.rs), [`layout`](crates/adv-machine/src/layout.rs), [`guest_words`](crates/adv-machine/src/guest_words.rs) | Guest address-space bookkeeping, architecture-neutral `GuestVm` storage and shared mappings, and words shared with authored guest code | Mapping pages, which `adv-cpu-core::memory` does |
| [`process`](crates/adv-machine/src/process.rs), [`services`](crates/adv-machine/src/services.rs), [`objects`](crates/adv-machine/src/objects.rs), [`ext`](crates/adv-machine/src/ext.rs) | The process facts and architecture-independent `Services`/`ServiceEnv` the machine shares across Win32 and Win64, owned payloads and alias namespaces, and per-subsystem state by type | Image loading; API handle semantics |
| [`trace`](crates/adv-machine/src/trace.rs), [`stats`](crates/adv-machine/src/stats.rs), [`frame_budget`](crates/adv-machine/src/frame_budget.rs), [`schedule_trace`](crates/adv-machine/src/schedule_trace.rs), [`wait_diagnostics`](crates/adv-machine/src/wait_diagnostics.rs) | Diagnostics: the host-call trace, cost accounting, frame budgets, and scheduler and wait observations |  |
| [`text_records`](crates/adv-machine/src/text_records.rs) | Text records (WINE-UNIX-8): where host fonts draw text, where host devices move its pixels, and probe hits, shared with direct bodies | Finding text that guest code draws; turning records into extracted text |
| [`probes`](crates/adv-machine/src/probes.rs) | Binding probes named by image instance and RVA to guest instructions, and installing them in the CPU with their hits going to the text records (EXEC-PROBE-1) | Naming images, which the OS layer does; choosing what to probe |

### adv-nt

| Modules | Responsible for | Not responsible for |
|---|---|---|
| [`dispatch`](crates/adv-nt/src/dispatch.rs), [`syscalls`](crates/adv-nt/src/syscalls.rs), [`unix`](crates/adv-nt/src/unix.rs), [`unixlib`](crates/adv-nt/src/unixlib.rs), [`win32k`](crates/adv-nt/src/win32k.rs) | Where ntdll.dll leaves the guest: system calls, Unix calls, builtin Unix libraries, win32k calls and user-mode callbacks | What `win32u.so` does with its calls |
| [`host`](crates/adv-nt/src/host.rs) | What a system call body needs of its caller, so that one body serves i386 and AMD64 processes | Guest memory, which the caller's machine holds |
| [`native`](crates/adv-nt/src/native.rs), [`identity`](crates/adv-nt/src/identity.rs) | Native bodies of distribution functions, and the code identity that admits them | Guest memory access inside bodies, which `adv-cpu-core::body` owns |
| [`process`](crates/adv-nt/src/process.rs), [`thread`](crates/adv-nt/src/thread.rs), [`params`](crates/adv-nt/src/params.rs), [`environment`](crates/adv-nt/src/environment.rs), [`apc`](crates/adv-nt/src/apc.rs) | Process startup and exit, threads, the parameters block, the initial environment and system APCs |  |
| [`memory`](crates/adv-nt/src/memory.rs), [`section`](crates/adv-nt/src/section.rs), [`image`](crates/adv-nt/src/image.rs) | Virtual memory services, sections and image views |  |
| [`hotpatch`](crates/adv-nt/src/hotpatch.rs) | The hot-patch slack of Wine builtin exports: reads of it, and the copy a process starts when a hook refused it |  |
| [`exception`](crates/adv-nt/src/exception.rs), [`context`](crates/adv-nt/src/context.rs) | CPU exceptions, delivered as Wine's i386 signal handler delivers them, and the i386 CONTEXT record |  |
| [`server`](crates/adv-nt/src/server.rs), [`protocol`](crates/adv-nt/src/protocol.rs) | The wineserver client and its generated request layouts | The server, which `adv-wineserver` is |
| [`file`](crates/adv-nt/src/file.rs), [`directory`](crates/adv-nt/src/directory.rs), [`path`](crates/adv-nt/src/path.rs), [`object`](crates/adv-nt/src/object.rs), [`journal`](crates/adv-nt/src/journal.rs) | File system calls, directory listings, NT names to host paths, object attributes and passive session write journaling (NT-FILE-6) | Save-path classification, which `adv-runtime` owns |
| [`sync`](crates/adv-nt/src/sync.rs), [`ntsync`](crates/adv-nt/src/ntsync.rs) | Waits and synchronization objects, over an in-process ntsync device | Parking, which the machine does |
| [`registry`](crates/adv-nt/src/registry.rs), [`token`](crates/adv-nt/src/token.rs), [`atom`](crates/adv-nt/src/atom.rs) | Calls on the registry, tokens and atoms that the server holds |  |
| [`information`](crates/adv-nt/src/information.rs), [`system`](crates/adv-nt/src/system.rs), [`kuser`](crates/adv-nt/src/kuser.rs), [`timezone`](crates/adv-nt/src/timezone.rs), [`nls`](crates/adv-nt/src/nls.rs), [`profile`](crates/adv-nt/src/profile.rs), [`debug`](crates/adv-nt/src/debug.rs) | Process, thread and system information, KUSER_SHARED_DATA, the time zone, NLS sections, the Windows a player chooses for a session and Wine's debug channels |  |
| [`status`](crates/adv-nt/src/status.rs), [`counters`](crates/adv-nt/src/counters.rs) | NTSTATUS values and boundary counters |  |

## Where to look next

| To find | Look in |
|---|---|
| Rules a subsystem must follow | [Spec index](docs/spec/README.md#spec-index) |
| Why something is the way it is | The module docs (`//!`) and crate READMEs, then the commit history |
| Environment variables, command-line options and features | [docs/configuration.md](docs/configuration.md) |
| Which checks to run | [Verifying a change](CONTRIBUTING.md#verifying-a-change) |
| Build, test and packaging commands | [docs/building.md](docs/building.md) |
| Tools for debugging a game | [docs/investigation.md](docs/investigation.md) |
