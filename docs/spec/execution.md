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

**Rule**: While its bytes are in place, a probe MUST publish one hit per committed execution, before the owner handles what that execution causes. A faulting attempt MUST publish nothing, and a REP string instruction MUST publish once, on completion, with its first element's inputs. A hit MUST read at most 256 bytes per span, only from readable, ready guest memory, without faulting the guest or starting file reads.
**Verification**: Test

A hit holds the general registers and each span its probe's recipe names. They are read before the instruction runs or after it commits, as the probe asks. A span at the instruction's memory operand uses the address the instruction used. Each span records why it ends: complete, at its terminator, truncated at the bound, unreadable, or at an unread file page.

A REP that faults or single-steps between elements keeps its attempt. A thread that leaves a started REP abandons it, and so does one that carries it across a new installation. When the bytes at a probe's address change, the probe reports once that it went stale and then records nothing.

Counts separate published, lost, failed, abandoned and stale hits, and bytes read. A terminated span counts every byte peeked, including those past the terminator. The interpreter ends cached blocks and first visits before each probed instruction, so the owner runs that instruction alone. An engine that cannot run probes on every path refuses to install them. Translated code publishes its own hits under A64-CTL-16.

### EXEC-PROBE-2 Learned probe dependencies

**Rule**: A learned probe MUST validate the executable bytes that justify its placement before binding. It MUST retire when those bytes lose their observed generation. A retired dependency MUST publish no further hits.
**Verification**: Test

The dependency includes upstream instructions, even when the probed instruction is unchanged. The CPU reuses its code observers and page versions. It sends a stale report on the first attempted use.
If the dependency names a guest backing, the CPU also checks its mapping generation. Tracking the mapping needs no store barrier on that backing.
A startup probe can arm a write witness when its store commits. If that changes native permissions, execution resumes at the next instruction with the new permissions.

## Write watches

### EXEC-WATCH-1 Write watches

**Rule**: Any engine's, host call's or body's first committed write to a watch's bytes MUST end it, with one event naming the bytes written. The write MUST complete and MUST NOT invalidate code its bytes do not hold. Engines MUST name the writing instruction before the owner handles what it causes, and unmapping the bytes first MUST end the watch.
**Verification**: Test

Only mapped, private, ordinary bytes can be watched. A watch shares the store barrier of code observations. Its page takes no direct stores, and translated stores check its 64-byte lines as they check code lines. Writes elsewhere on the page are ordinary, and leave no event. When the last watch on a page ends and the page holds no code, the barrier lifts at once, so later stores run unchecked again.

The code byte bitmap identifies pages that hold code. Rebuilding a page's barrier combines that bitmap's occupied lines with the live write watches.

Faults and checks on the watched page are counted as for code observations. The interpreter names the instruction whose store ended a watch, and so do translated stores, value helpers and locked updates. A write by a host call, or by a path that cannot name its instruction, names none. Shared storage cannot be watched.

The machine owner takes the events whenever it regains control from guest code, before a handler records anything, and keeps them as text records (WINE-UNIX-8).

### EXEC-WATCH-2 Learning windows

**Rule**: A learning window MUST survive a matching, proved irrelevant store from its admitted code generation. The first other intersecting commit MUST consume the window. An anonymous write MUST NOT match an exemption.
**Verification**: Test

Exemptions apply only to the specified window, writer, and footprint. The ordinary write watch ignores them. Consumption removes the window before the next guest store. Unmapping ends the window regardless of exemptions.

A caller-specific exemption also requires the return address at the named stack slot. The owner reads that slot from the paused instruction before replay.

A requested write stop reports the committed store and its input registers before the next guest instruction.

### EXEC-WATCH-3 Read observations

**Rule**: A read watch MUST notify the owner before a guest instruction reads an intersecting operand. Observation MUST leave the underlying read and its architectural effects intact.
**Verification**: Test

The owner can remove a watch while handling the observation. Unmapping removes intersecting watches. Host reads through the private alias do not notify the owner.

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
