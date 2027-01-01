# Machine and guest processes

ID prefix: PROC

This spec covers `adv-machine`, which schedules guest threads, owns time and dispatches callbacks, and the guest processes of a Wine session that `adv-runtime` runs. [README.md](README.md) explains the format.

## Machine

### PROC-MACH-1 One execution owner

**Rule**: The execution owner MUST admit only proved computations with nonconflicting ranges to concurrent guest execution. Before ordinary execution, host services or unproved guest memory access, it MUST recall and collect all active computations. Row helpers and background compile threads MUST keep their own bounded budgets.
Completed contexts MAY receive fresh admission within the same scope while other computations remain active.
**Verification**: Test

A context that reaches a proved computation offers it only beside a ready peer
that reached one in the same frame or the one before. Otherwise the owner runs
it in place in its optimized form (A64-OPT-1). A peer doing other work holds the
owner too briefly to repay the job layer's round trip.

An offered context waits until each other ready context has had a turn to join
its round. A context that wakes meanwhile runs first, once a round, and the
offers stay held.
A timer, a host delivery or owner work closes a running round. The offers it had
not started wait for the next one; only a refused offer runs in place.

A single context may offer a loop whose blocks split (A64-TR-9). The owner
decides when it reaches the loop. Owner work is the time since the last frame
outside host sleeps with no ready context, with split loops at their serial cost,
so splitting does not change it. The frame's expected work is the larger of the
last frame's and the work so far plus the loop's last cost. Splitting SHOULD save
the part past 60% of the frame period that earlier splits in the frame did not.
The period is 1/60 s, or the median interval of three frames in a row that each
slept 2 ms to a timeout of the context that completes them and ran a tenth longer
than that. Timeout slices of a pure sleep count together even when a peer
timer divides that sleep. A game that limits its own frames and the owner's limit on spinning
frames thus both set it, and any other frame restores 1/60 s, as one that waits
for the GPU while another context's timer expires. A held key or button removes the deadline. A helper
is worth waking only for four wake latencies of work, and a split wakes the
fewest helpers that save what it needs.

### PROC-MACH-2 Waits and wakeups

**Rule**: Each context MUST have one owner at a time. Only the execution owner MAY register waits, consume signals, expire deadlines or cancel waits. A host with no events MUST sleep on `WakeEvent`, which keeps pending notifications so wakeups are not lost.
**Verification**: Test

### PROC-MACH-10 Signal-driven waits

**Rule**: Signaling MUST release satisfiable waiters in wait order per object. A wake pass MUST evaluate only changed objects and expired wait deadlines. Before the host idles, a full scan MUST release any wait an unsignaled state change satisfied.
Recorded guest signalers MUST come from the operation that satisfied the blocked acquisition.
**Verification**: Test

### PROC-MACH-3 Continuations

**Rule**: An API that needs a guest callback or a wait MUST save a continuation and resume it in the original thread context. Host object locks MUST NOT be held across guest execution or waits. Nonlocal unwinding MUST NOT be handled by relaxing continuation checks.
**Verification**: Test

### PROC-MACH-11 Checked stack unwind

**Rule**: Stack-directed checkpoints MUST target the current thread's stack without crossing non-unwindable callbacks. Capture and restoration MUST retain and revalidate ancestor identity, retiring only explicitly unwindable descendants at restoration. Rejected targets MUST preserve registers and continuation ownership.
**Verification**: Test

### PROC-MACH-12 Ending a guest call early

**Rule**: A host call that ends the innermost guest call without its return MUST resume that call's continuation with the given result. EBX, EBP, ESI and EDI MUST then hold their values from when that call began, as a returning callee leaves them.
**Verification**: Test

### PROC-MACH-13 Published offer gate

**Rule**: A stale offer gate or a due split gate MUST send the arrival to the execution owner's Rust decision. A clear gate MUST imply that the Rust decision runs the computation in place without changing state.
**Verification**: Test

### PROC-MACH-4 Direct host services

**Rule**: `Env::invoke_host_u32` MUST pass a validated argument snapshot to a registered implementation without running rewritable private thunks. Ordinary API front ends MUST NOT use it to bypass guest hooks.
**Verification**: Review — the rule concerns which callers use the interface.

### PROC-MACH-5 Urgent wakeups

**Rule**: Urgent wakeups such as audio and input MAY run before the normal turn. They MUST NOT starve normal workers or change the completion semantics of guest locks and calls.
CPU spin handoffs and contended thread-alert wakeups MUST return to the owner's ordinary wake and context selection without marking the caller as polling.
An external delivery or a due deadline MUST close computation admission, including for a single offer, and recall active jobs before normal dispatch.
**Verification**: Test

When a queued notification wakes the first competing context, the owner arms
normal preemption without handing off the notifier's turn. The waiter keeps its
wake preference. Explicit lock handoffs still take precedence.
Thread alerts pending before a waiter resumes coalesce. When an alert with
a null wait address wakes the first competitor, the notifier may finish
one more host call before returning to normal selection. An earlier
deadline, block or explicit handoff still ends the turn (`NT-PROC-2`).

### PROC-MACH-14 First turn of a new thread

**Rule**: A thread that guest code creates or resumes MUST become ready before the call returns, without waiting for the host slice to end. It MUST NOT run before its creator blocks, yields or has run on for 100 µs. It MUST then start before threads that were already ready, while those keep their turns.
**Verification**: Test

On Windows a new thread starts on another processor, about 50 µs after `CreateThread` returned to its creator.
Games depend on both sides of that delay.
After the call they store the handle and the thread's arguments.
A few milliseconds later they reuse or free what the thread reads at its start.
Kernelbase creates every thread suspended, so its first turn follows `NtResumeThread`.

The head start counts only the creator's own execution, so a deadline that ends its turn early does not shorten it.
Translating the creator's code can take all of it.
The creator therefore also completes the instructions Windows would leave it, within ten such parts.
Lock handoffs and urgent wakes still go first (PROC-MACH-5).

### PROC-MACH-6 Audio callbacks

**Rule**: The host audio callback MUST NOT run guest code, take blocking locks, allocate or perform I/O. UI and execution MUST exchange data only through bounded channels and the frame mailbox.
**Verification**: Test — no heap allocation inside device reads; locks, I/O and what platform callbacks call also require review.

### PROC-MACH-7 Context wait boundary

**Rule**: Before parking, each initial or resumed `Outcome::Block` MUST invoke the installed personality hook with its context, CPU, system and extension state. The hook MAY replace the wait with a terminal outcome while preserving ordinary wait and continuation semantics.
**Verification**: Test

## Virtual clock

### PROC-CLOCK-1 Time skip

**Rule**: The machine MUST own the virtual clock. Ctrl time skip MAY advance to a deadline only when no context can run and the wait allows it. It MUST NOT complete external I/O early, and the audio play cursor MUST follow device consumption.
Before the first completed frame, automatic time skip MAY advance time only when every live context is waiting for its next clock poll.
Held or executing computations MUST prevent idle and time skip.
**Verification**: Test

### PROC-CLOCK-2 Time skip in a family

**Rule**: A waiting process MUST NOT skip the runnable time or deadline of another process.
In a family with an AMD64 process, only the foreground process MAY advance the clock under PROC-CLOCK-1. Every other live process MUST be idle without a deadline. The foreground MUST inherit the host's time skip and held input policy.
An i386-only family MUST disable Ctrl time skip once a child process exists.
**Verification**: Test

### PROC-CLOCK-3 Clock polling

**Rule**: Clock-only polling MAY wait for the next millisecond after a streak exceeding bounded per-item loops, including two 256-key scans.
The built-in and Wine stacks MUST share clock-poll admission and preserve their clock API results.
Clock leaves MUST preserve guest polling observations and decline required waits before clock or poll changes.
After a late idle wake, clock polls MAY advance the shared machine clock through elapsed ticks without sleeping again.
A resumed poll MUST NOT report a time earlier than another context already observed on the machine clock.
**Verification**: Test

### PROC-CLOCK-4 Frame spin

**Rule**: With a host frame clock, a real-time polling round MAY wait for the first vsync after a frame, at most once per frame. Every ready context MUST have completed that frame, passed one ordinary round since, and run under 0.5 ms since its last round. Held keys or mouse buttons MUST keep 1 ms rounds, and events MUST still wake the host at once.
**Verification**: Test

### PROC-CLOCK-5 Productive polling

**Rule**: A real-time polling round MAY wait only after every ready context repeated earlier yield intervals 64 times running. An interval is its host calls, completed guest instructions and yield site. A context doing new work between yields MUST run again without a host wait.
An interval that read no clock, saw no event and made no host call besides its yield changes only through guest memory. Once it retires more instructions than a memory spin's lap, it is computing and MUST NOT count as a repeat.
CPU spin handoffs MUST leave the context ready and MUST NOT qualify as a polling or idle proof.
Completed computations MUST contribute their retired instructions to the same accounting as owner execution.
Direct bodies that read the clock or find the message queue empty MUST record those observations like host calls.
I386 contexts and AMD64 threads MUST share this proof. AMD64 code MAY count a trace or strip that it leaves early in full.
**Verification**: Test

### PROC-CLOCK-6 Timer ticks

**Rule**: In real time, timed waits and waitable timers MUST expire on the first whole guest millisecond at or after their deadline. Display-paced waits MUST keep exact deadlines. Polling rounds MUST end on the next whole millisecond unless they are timeless.
A round is timeless when its polls were quiet, read no clock, and returned every ready context to an earlier state. It MUST wait only for a delivery or the next deadline.
Repeated calls alone MUST NOT prove that return, because a loop that bounds its tries repeats them too. Work or a clock read since the earlier state MUST void it.
Clock reads are clock system calls and services, RDTSC, and loads from the constant addresses of the shared clock fields.
Both I386 and AMD64 MUST compare the architectural state of every ready context and witness every stored byte before a round is timeless.
RDTSC or access to memory with another owner MUST void that proof. Such memory includes the shared clock fields, shared sections and device mappings.
After a timeless round, every ready context MUST poll again before the next one. Host work since its last poll MUST do the same.
In a process family, a slice that may have changed what another timeless member polls MUST make that member poll again.
**Verification**: Test

Both engines run the witnessed lap in Tier 0. Work, a spent instruction allowance or a failed proof returns the thread to translated code. Failed proofs are retried after 16 rounds on I386 and 16 to 1024 rounds on AMD64.
A failed try of an NT object is a quiet observation only under a witness.

### PROC-CLOCK-7 Quiet observation rounds

**Rule**: As an alternative to PROC-CLOCK-5, repeated intervals containing only clock reads, empty message peeks and yields MAY wait before 64 repetitions. Every ready context MUST run during the round, with unchanged execution-delivery and object generations. New work or wake-source changes MUST invalidate this proof, preserving clock-tick deadlines and retained wakeups.
While time skipping is requested, ready polling contexts MUST retain PROC-CLOCK-5's full repeated-interval proof.
**Verification**: Test

I386 and AMD64 test that every ready context yielded before consulting interval histories. New work breaks the quiet proof. Object changes and deliveries also restart the round. Each scheduler chooses its own deadline under PROC-CLOCK-6.

### PROC-CLOCK-8 Unpaced musica frames

**Rule**: In musica sessions, the first yield after a DirectDraw frame MUST wait for its next refresh, even when pixels match.
It MUST NOT wait for a missed refresh, without a display clock, or with input held.
Between frames, when all ready contexts yield in empty peeks, the session MAY rest until refresh or earlier delivery.
**Verification**: Test

The engine has `scr.paz` and `sys.paz` beside its program. Child processes inherit the choice.
The submitting thread yields through `NtYieldExecution` or a zero delay.
Between frames the peek wait keeps contexts ready and respects earlier deadlines and wakeups.
Held input disables pacing. Time skipping retains the full repeated-interval requirement.

## Isolation

### PROC-ISO-1 Separate processes

**Rule**: Each guest process MUST have its own `Machine`, address space, heap, module table, PEB, TEB, handle table and threads. The same virtual address MAY hold different bytes in different processes.
**Verification**: Test

### PROC-ISO-2 No host processes

**Rule**: The runtime MUST NOT start host Windows child processes. APIs MUST NOT recognize game names or injected DLL names.
**Verification**: Review — this limits how the runtime is built.

### PROC-ISO-3 Cross-process requests

**Rule**: Cross-process operations MUST run only after the execution lease returns. A trap MUST NOT reenter another guest.
**Verification**: Review — the request queue of `adv-os` enforces the order.

## Creation

### PROC-CREATE-2 Startup parameters

**Rule**: `CreateProcessA/W` MUST copy the command line, ANSI or Unicode environment block, working directory and code page. The PEB parameters, `GetCommandLine` and CRT startup MUST read the same content.
**Verification**: Test

### PROC-CREATE-4 Suspend counts and thread context

**Rule**: `CREATE_SUSPENDED`, `SuspendThread` and `ResumeThread` MUST keep real counts. `GetThreadContext` and `SetThreadContext` MUST act on the saved state of a suspended thread. The first real schedule MUST run initialization, then apply the latest requested integer and control state.
**Verification**: Test

### PROC-CREATE-5 Startup frame faults

**Rule**: When a resumed thread's `Esp` leaves its startup frame unwritable, its whole process MUST end with `STATUS_ACCESS_VIOLATION`, as on Windows. This holds for the main thread and for any other thread. The rest of the session MUST keep running.
**Verification**: Test

### PROC-CREATE-6 64-bit programs without the Win64 layer

**Rule**: On a distribution without `x86_64-windows` modules, starting a PE32+ executable MUST fail with an error that starts with `missing_component:wine-x64`. A 32-bit program that starts one there MUST see `CreateProcess` fail and MUST keep running. Its session MUST end with that same error when it stops within 300 presented frames.
**Verification**: Test

The first sentence includes a guest path, such as a disc's setup.

> Note: A launcher shows an error box or ends at once when its game cannot start. A game that starts an optional 64-bit helper, such as a crash handler, plays on.

## Memory and handles

### PROC-MEM-1 Remote memory

**Rule**: `VirtualAllocEx`, `VirtualFreeEx`, `VirtualProtectEx`, `VirtualQueryEx`, `ReadProcessMemory` and `WriteProcessMemory` MUST act on the target process. Outputs MUST be validated in the caller's address space. Writes MUST trigger the existing code invalidation.
**Verification**: Test

### PROC-HANDLE-1 Process and thread handles

**Rule**: Process and thread handles MUST reference a completion signal and a stable identity, and closing one MUST NOT end the process. Process exit MUST publish the exit code, wake waiters and release the address space. Handles MUST keep the final state queryable.
**Verification**: Test

### PROC-HANDLE-2 Handle attributes

**Rule**: `HANDLE_FLAG_INHERIT` and `HANDLE_FLAG_PROTECT_FROM_CLOSE` MUST belong to each alias separately.
**Verification**: Test

### PROC-HANDLE-4 Wait rights

**Rule**: A wait on a process or thread handle MUST check the `SYNCHRONIZE` right.
**Verification**: Review — no test waits on a handle without `SYNCHRONIZE`.

### PROC-HANDLE-3 Handle types without cross-process sharing

**Rule**: Process and thread handles MAY be inherited and duplicated across processes. Creation MUST fail when an inheritable handle has a type that is not shared across processes, and MUST NOT drop it silently.
**Verification**: Review — no test marks a file or event handle inheritable.

## Devices

### PROC-DEV-1 Foreground frames

**Rule**: A foreground switch MUST move the single frame mailbox producer to the new process, including when the former foreground process exits. Frame sequence numbers MUST keep increasing across the switch.
**Verification**: Test

### PROC-DEV-2 Shared devices

**Rule**: Processes MUST share the host GPU device and queue, and each process MUST own its API front-end resources and caches. Audio source IDs MUST be partitioned by PID, and an exiting process MUST revoke only its own sources.
**Verification**: Review — no single test runs GPU and audio work in two processes.

## Limits and scope

### PROC-LIMIT-2 Real-time scheduler only

**Rule**: Several processes MUST run only through the real-time scheduler of `Runtime`. Single-machine tools on virtual time MUST return not supported when the guest creates a child.
**Verification**: Review — the tools are outside the runtime tests.

### PROC-SCOPE-1 Unsupported creation features

**Rule**: Debug launches, extended startup attributes, non-null security descriptors, explicit standard handle redirection and debug registers MUST fail explicitly. 64-bit guests and cross-bitness helpers are not supported.
**Verification**: Review — each is a refusal path without a fixture.

Withdrawn: none

### PROC-MACH-8 Guest reference calls

**Rule**: DirectX reference calls MAY execute in guest vtables using shared words confined to the execution owner. Public and internal references MUST share one lifetime while preserving original edge handlers and the following conditions.
**Verification**: Test

| Aspect | Requirement |
|---|---|
| Storage | Shared words MUST survive guest unmapping. |
| Admission | Enrollment MUST require one public reference and the default reference limit. Allocation failure MUST preserve ordinary handlers. |
| Internal owners | A zero-public-reference object MUST retain internal bindings until their final release. |
| Audio | Guest audio references MUST mark the calling context through the private TEB extension at 0xffc. Only the execution owner MAY consume the mark. It MUST record the observation on the guest wait clock and allow later references to set the mark again (EXEC-CORE-4, GFX-PACE-1). |
| Unsupported backends | Backends without shared-word support MUST retain ordinary handlers. |

### PROC-MACH-9 Host boundary accounting

**Rule**: Reports MUST expose totals and completed guest fractions per API. Diagnostics MUST distinguish entries, same-binding fallbacks and linked fallbacks while preserving registers, flags and guest patches. Disabled guest bodies and fallback transfers MUST execute no diagnostic counter instructions.
**Verification**: Test
