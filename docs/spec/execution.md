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

### EXEC-AMD64-18 Adjacent reserved stack page

**Rule**: A completed step moving RSP from the committed stack into the adjacent lower reserved page MUST commit only that page. The new page MUST be zeroed, readable, writable and nonexecutable. A failed step MUST NOT grow the stack.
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

### EXEC-AMD64-26 Explicit native console

**Rule**: The AMD64 native console MUST share the interpreter loader and executor, require an explicit backend, bind imports, and run TLS callbacks. An admitted instruction MUST execute natively from executable guest bytes, while a declined instruction or unsupported call MUST run one interpreter step. It MUST separately count native register, vector, control, `CPUID` and `RDTSC` steps, plus checked guest reads and writes, excluding a checked plain root return.
**Verification**: Test

### EXEC-AMD64-33 AMD64 LOCK-prefixed atomics and memory fences

**Rule**: AMD64 `LOCK`-prefixed memory ALU, unary, bit-modify, `XCHG`, `XADD`, `CMPXCHG`, `CMPXCHG8B` and `CMPXCHG16B` instructions MUST check read and write permissions before committing state. `CMPXCHG16B` MUST require 16-byte alignment, and `PAUSE`, `MFENCE`, `LFENCE` and `SFENCE` MUST advance RIP without modifying operands or flags.
**Verification**: Test

### EXEC-AMD64-54 AMD64 CPUID and RDTSC

**Rule**: AMD64 `CPUID` MUST write the virtual long-mode profile into `EAX`, `EBX`, `ECX` and `EDX` and MUST clear the upper 32 bits of those registers. The profile MUST advertise only complete AMD64 sets and MUST NOT report MMX, SSE3, AVX, XSAVE, `SYSCALL` or `RDTSCP`. AMD64 `RDTSC` MUST report monotonic 1 GHz elapsed real time in `EDX:EAX`, zero-extend those registers, and leave flags unchanged.
**Verification**: Test

### EXEC-AMD64-79 AMD64 SSSE3, SSE4 and bit-count forms

**Rule**: AMD64 MUST execute complete SSSE3, the listed SSE4.1/SSE4.2 packed forms, `CRC32`, and `POPCNT`/`LZCNT` with Intel SDM lane and flag semantics. Declined AArch64 JIT forms MUST fall back to the interpreter. Win32 Tier-1 results MUST stay unchanged.
**Verification**: Test

### EXEC-AMD64-62 AMD64 x87 stack, control word and FXSAVE

**Rule**: AMD64 `FNSTCW`, `FSTCW`, `FLDCW`, `FNCLEX` and `FNINIT` MUST save, load or reset the x87 control and status words. `FXSAVE` and `FXRSTOR` MUST keep MXCSR and XMM registers in the 512-byte image. `FNINIT` MUST set the control word to `0x037F`.

Supported x87 arithmetic and memory forms MUST use the full AMD64 effective address and preserve the stack on a failed store. The FXSAVE image MUST preserve register values and the abridged tag word.
**Verification**: Test

### EXEC-AMD64-63 AMD64 segment selector moves

**Rule**: AMD64 `MOV` to or from `CS`, `DS`, `ES`, `FS`, `GS` or `SS` MUST transfer the 16-bit selector. A 32-bit or 64-bit destination MUST zero-extend that selector. Win64 state MUST start with `CS` `0x33`, `FS` `0x53` and `DS`, `ES`, `SS` and `GS` `0x2B`.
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
