# a64 engine architecture

ID prefix: A64A

Instruction-level contracts are in [a64.md](a64.md). The shared execution contract is in [execution.md](execution.md).

## Dependencies

### A64A-DEP-1 Module dependencies

**Rule**: A module of `adv-cpu-a64` MUST use only the modules its row lists. Code outside tests MUST NOT import a parent module with a glob. Edges in the checker's transitional list MAY remain, and the list MUST only shrink.
**Applies to**: AArch64
**Verification**: Test — cases for `tools/layering/check_modules.py`

| Module | May use |
|---|---|
| `encode`, `cache`, `jit_map`, `policy` | none |
| `asm` | `encode` |
| `runtime` | `asm`, `encode` |
| `facts` | `runtime`, `asm`, `encode` |
| `translate::front` | `encode` operation types |
| `translate::lower` | `translate::front`, `facts`, `runtime`, `asm`, `encode` |
| `translate::jit`, `translate::opt` | `translate::lower`, `translate::front`, `facts`, `runtime`, `asm`, `encode` |
| `native::store` | `cache`, `encode`, `facts`, `runtime`, `translate::front`, `translate::lower` |
| `native::compile` | `translate::jit`, `translate::opt`, `translate::front`, `translate::lower`, `facts` |
| `native::plan` | `native::store`, `native::compile`, `facts` |
| `native::offload` | `native::store`, `native::plan`, `runtime`, `translate::opt` |
| `native::run`, `executor` | every row above |
| `cpu` | `executor` |
| `amd64_jit` | `asm`, `cache`, `encode`, `policy`, `runtime`, `translate::front`, `translate::jit`, `translate::opt` |

Every module MAY use `policy` and MAY use `jit_map` behind its enable switch. Only `translate::front` MAY use `iced_x86`. Only `executor` and `native::offload` MAY use `adv_cpu_core::interpreter`.

## Modules

### A64A-ROLE-2 Front end

**Rule**: The translation front end MUST be the only module in `adv-cpu-a64` that decodes guest bytes. It MUST use reusable scratch snapshots for writable entry pages and Tier-1-only machines, and reuse valid instruction snapshots for other builds. The front end MAY name encoder operation types but MUST NOT call encoders or emit host code.
**Applies to**: AArch64
**Verification**: Test

A unit holds decoded operations, control flow, inlined frames, switch tables, addressing streams, access summaries and watched code spans. Tier-1 builds use reusable trace storage. The store keeps the immutable trace only for a nonempty Tier-1 key or a live resident form or job. Promotion and resident discovery MAY extend a trace with previously undecoded instructions. First visits execute in the core interpreter under A64-TR-2.

The page index records one dependency per site and page across all live shapes and placements. Dropping a site removes its entries from every page it depended on. Clearing generated code clears the placement index. Guest memory keeps watching decoded bytes so that writes still invalidate retained snapshots.

## Tier-1 modules

### A64A-ROLE-3 Facts

**Rule**: `facts` MUST define each generated entry assumption. Each fact kind MUST have one reader, one guard emitter and one encoding. A key MUST be a fixed-width mask and value pair.
**Applies to**: AArch64
**Verification**: Test

| Fact | Read from |
|---|---|
| x87 control word | `CpuState` x87 control |
| TOP and tags | x87 status and the tags of slots the trace reads |
| MMX mode and deferred EMMS | `CpuState` MMX mode |
| x87 status, including pending exceptions | `CpuState` x87 status |
| MXCSR class and sticky flags | `CpuState` MXCSR |
| ESP alignment and EBP relative to ESP | `CpuState` general registers |
| Exact x87 binary64 inputs | `CpuState` x87 registers |

The build key projects live facts onto the unit's trace mask. An empty mask assumes nothing. A lowering reads unassumed fields from `CpuState`.

Range guards over page facts use the Memory permission tables and stay outside the key. An invariant indirect target guard checks the slot’s readable range and value outside the key. The code store watches the prepared target’s code dependencies.

### A64A-ROLE-4 Lowerings

**Rule**: `translate::jit` and `translate::opt` MUST lower under an explicit entry fact key and build configuration. Both lowerings MUST avoid reading live guest state or guest memory. Tier-1 lowering MUST accept any fact kind unassumed.
**Applies to**: AArch64
**Verification**: Test

### A64A-ROLE-5 Code store

**Rule**: `native::store` MUST key owner code by entry EIP and fact key. It MUST be the only module that places, links, versions, watches and drops i386 translated units. Resident forms and Tier-1 versions at an entry MUST share one chain.
**Applies to**: AArch64
**Verification**: Test
**Basis**: A64-OPT-11

The chain has a resident prefix and a Tier-1 suffix. Dispatch, indirect slots, and same-head, countdown and REP continuations enter the checked Tier-1 suffix. Eligible backward links and outside direct arrivals enter the checked resident prefix. An empty key has no guards.

Ordinary Tier-1 placements keep the checked entry directly. The store allocates version metadata for keyed placements and resident state for discovered entries. Only code with a discovery edge keeps Tier-1 instruction prices. The arbiter tracks first visits independently of site plans. The owner fault index stores offsets within the code cache.

A failed key guard continues through its miss slot to the next checked version or the version-miss stub. A static edge that proves the key enters past those guards. A return continuation checks the facts its callee may change. Invalidation drops both segments.

### A64A-ROLE-6 Arbiter

**Rule**: `native::plan` MUST decide tiers, version selection, build configuration and offload in response to plan events. It MUST NOT emit host code or read guest memory.
**Applies to**: AArch64
**Verification**: Test
**Basis**: A64-OPT-12

Plan events include discovery, version misses, sensor triggers, compile completion, cold exits, faults, invalidation and probation end.

### A64A-ROLE-8 Plan events

**Rule**: Generated code MUST deliver each plan event through an in-place stub call or an exit payload. `Runtime` MUST NOT hold event fields that the owner polls after each run. Generated diagnostic counts MUST be written into diagnostic storage only when enabled.
**Applies to**: AArch64
**Verification**: Test

Events that may invalidate an active continuation MUST leave with their identity and recovery data. The owner MUST resolve recovery before changing the cache. Observations and stable link patches MAY continue through the stub. A deferred observation MUST retain the identity and generation of the source unit.

### A64A-ROLE-9 Evidence gates

**Rule**: Translation policy MUST assign each optimization to the evidence gate it needs. Static code prices MUST use AArch64 instruction words. Worker pacing MUST compare elapsed execution and wake costs in the same time unit.
**Applies to**: AArch64
**Verification**: Review — generated-code cost estimates and evidence ownership are checked at the decision sites.
**Basis**: A64-OPT-12

| Gate | Evidence | Permitted work |
|---|---|---|
| Tier-1 | Repeated arrival and decoded path | Bounded local lowering, entry-key versions and adaptive access checks |
| Loop trace | Budget-exit samples | Wider traces and loop-carried local state |
| Resident | Back-edge samples and validated recovery | Register and frame residency, reuse guarded by entry facts, checked rebuilds and cold cuts |
| Proved regions | Trip, span, alias and exact-tail proofs | Batch kernels and row-domain specialization |
| Worker | Computation proof, current range grants and scheduling demand | Detached jobs and independent slices |

The gates describe the evidence for a transform. A proved region can be local to Tier-1, resident, or a worker job under the corresponding memory contract. A detached job can be admitted independently of owner residency. Native bodies use their signature and code identity under A64-CALL-1 through A64-CALL-8.

The `policy` module owns static thresholds and budgets. `native::plan` owns feedback, break-even decisions and worker pacing. Lowering describes emitted costs and links the threshold operands. The code store binds code and retains counts for the owner.

## Leaving a Tier-1 fast path

### A64A-FALL-2 No interpreter for state

**Rule**: A key guard failure MUST continue in a version whose key holds. A Tier-1 version MUST NOT call the interpreter because the entry facts differ.
**Applies to**: AArch64
**Verification**: Test

### A64A-FALL-3 Version misses

**Rule**: A guard miss MUST look up or build the matching version on the owner without leaving generated code. A full Tier-1 suffix MUST replace its tail with a version keyed by the join of the tail and the observed facts.
**Applies to**: AArch64
**Verification**: Test

The Tier-1 suffix keeps up to three versions, from most specific to most general. A join keeps each complete field on which the keys agree. The resident prefix keeps up to three forms in discovery order. Its last miss proceeds through the checked Tier-1 suffix.

### A64A-FALL-4 Events

**Rule**: Generated events MUST name a cause in the table. Only the events marked for interpreter execution MAY run through the interpreter.
**Applies to**: AArch64
**Verification**: Test

| Event | Owner action |
|---|---|
| A host fault or a precise checked-access refusal | Replay one instruction with the recovered state (A64-MEM-5) |
| A fetch failure or invalid encoding | Resolve the outcome through the interpreter at the original EIP |
| TF or RF in EFLAGS | Execute one instruction through the interpreter |
| A waiting x87 instruction with a pending unmasked exception | Deliver #MF through the interpreter at the faulting instruction |
| A misaligned aligned access or invalid LDMXCSR value (#GP), division (#DE), UD2 (#UD), or an unmasked SSE exception (#XM) | Deliver the architectural exception with any committed state |
| A software interrupt, including INT 0x2e without a host handler | Complete the owner trap action |
| SGDT, SIDT, SLDT, CLI, STI, and segment register pushes and loads | Execute through the interpreter using the core guest system profile |
| A core semantic gap carrying the decoded form and EIP | Report the terminal unsupported-instruction outcome. This includes SMSW, STR and unsupported operands. |

### A64A-FALL-5 Value calls

**Rule**: Value calls MUST evaluate prepared core semantics on operands supplied by generated code. They MUST retain unaffected cache entries and publish and reload only the architectural sub-state the operation uses. A representable result MUST continue in the same unit.
**Applies to**: AArch64
**Verification**: Test

An exception raised by a value call MUST deliver the committed state through an event without replay. Generated access paths transfer memory operands before core evaluation and commit store results before publishing their architectural effects. A result outside the x87 run's model, including incompatible TOP or tags, dispatches with the committed state. Opt-in JIT diagnostics count value calls by site.

## Exits

### A64A-EXIT-1 Exit kinds

**Rule**: Generated code MUST leave with a kind in the table. Each kind MUST have one handler.
**Applies to**: AArch64
**Verification**: Test

| Kind | Handler |
|---|---|
| Dispatch | Continue at the guest EIP through the code store or select a first visit |
| Event | Complete the named cause in the execution owner (A64A-FALL-4) |
| Budget | Account for retirement and dispatch, preserving any REP continuation |
| Yield and Reschedule | Apply the execution owner's scheduling action |
| Computation | Offer the job through `native::offload` |
| Optimized | Materialize the recovery record at the native boundary |
| Recall | Return a worker's exact prefix to the execution owner |
| Plan | Apply the plan action after leaving generated code |

Dispatch, version misses, value calls and host calls use stubs that continue in generated code when possible.

## Tier-1 placement

### A64A-PLACE-2 Guard cost

**Rule**: An entry guard MUST cost a bounded number of loads and compares. A static edge that proves the target key MUST enter its body. An empty-key unit MUST emit its original instruction sequence when diagnostics are off.
**Applies to**: AArch64
**Verification**: Test

### A64A-PLACE-3 Policy sensors

**Rule**: An active sensor MUST use at most five words and preserve NZCV. A settled sensor MUST execute one unconditional branch past the countdown. Profitability and worth decisions MUST run on plan events or at owner safe points.
**Applies to**: AArch64
**Verification**: Test

The countdown uses a literal address or a fixed runtime slot, followed by a load, SUB, store, and a compare-and-branch to cold code. A sensor MUST NOT use a reserved register or LSE. Dynamic offers MUST recur at an owner-rearmed sampling period. A point that reads a single owner-published decision MAY use a load, test and branch when that path costs no more than a countdown.

### A64A-PLACE-4 Build location

**Rule**: A Tier-1 version miss MAY build on the owner. A fact-version rebuild MUST reuse the site's unit without reading or decoding guest code.
**Applies to**: AArch64
**Verification**: Test

Closing an execution owner MUST discard queued compilation and wait for any
compilation already in flight to finish.

## AMD64 unified translation

### A64A-AMD64-1 Dual-frontend unified pipeline

**Rule**: x86-32 and AMD64 front ends MUST keep their own semantics and memory models. Both share `translate::opt`, register allocation, `asm`/`encode`, and `cache`. AMD64 changes MUST NOT alter Win32 Tier-1 translated words or Win32's 4 GiB window.
**Applies to**: AArch64
**Verification**: Test — `translate::jit::tests::translation_words_match_baseline`, `amd64_differential`

- `adv_cpu_core::architecture` defines `GuestMode`, `AddressWidth`, and `OperandWidth`. Shared code distinguishes guest address, operand, register, and IR widths without widening Win32 hot paths.
- `translate::front::amd64::block` decodes validated AMD64 basic blocks with control-flow boundaries and RIP-relative addressing. It enforces page boundaries, length limits, and precise `FallbackReason` exits.
- `translate::jit::amd64` emits continuous AArch64 code for Tier-1 AMD64 blocks over `translate::lower::amd64` and sparse 64-bit Software TLB checks. High canonical addresses such as `0x1_4000_0000` and `0x7fff_1000_1000` remain supported. Slow-path helpers preserve `x16`/`x17` across read-modify-write sequences.
- The AMD64 SSA front end can join a short forward branch and its loop latch. The skipped arm MUST have only non-faulting register effects. Whole-register selects preserve skipped partial writes. The entry charges the longest path and the branch refunds skipped instructions before subsequent faults. Watches cover both paths. Loops reading prior arithmetic flags carry them through the loop header.
- Up to three consecutive AMD64 vector blocks ending in conditional branches may share one SSA region. Each internal taken edge MUST publish the state after that branch and refund the entire unexecuted suffix before linking. The fallthrough path keeps SSA values live across the branch. Code watches MUST cover every block. A final backedge may close the loop only when all internal taken edges exit the region.
- Hot AMD64 blocks promote into `translate::opt` (`front::amd64`, `alloc`, `back::amd64`). AMD64 skips Win32-only record reads and aliases `Low32`/`ZeroExtend32(Int32)` via `alias_root`. Software TLB slow paths preserve resident `XMM0..15` (`v0..v15`). Hot loops emit compact countdown-checked backedges with exact RFLAGS recovery.
- `amd64_jit` keys cached blocks by `(rip, guest_mode, address_space_id, page_versions, config)`. It links direct, conditional, and indirect edges and unlinks on invalidation. Page versions and `invalidate_range` handle SMC and permission changes. Declined instructions fall back to the interpreter per step without demoting execution.

## AMD64 instruction selection

### A64A-AMD64-7 AMD64 native scaled address arithmetic

**Rule**: Native LEA MUST accept a 32-bit or 64-bit destination, canonical addressing, and a GS prefix. A completed step MUST change only the destination and RIP as the scalar interpreter does. The step MUST NOT access guest memory or change guest state on decline.
**Applies to**: AArch64
**Verification**: Test

### A64A-AMD64-8 AMD64 native immediate register writes

**Rule**: Native MOV r64, imm64 MUST write all 64 immediate bits and leave flags and other registers unchanged. The native step MUST NOT accept a stack destination. Its temporary leaf MUST NOT overwrite any existing LEA leaf.
**Applies to**: AArch64
**Verification**: Test

### A64A-AMD64-9 AMD64 native register addition

**Rule**: Canonical 64-bit ADC and INC MUST use non-stack registers, and ADD MUST use non-stack operands except a sign-extended immediate to RSP. ADD and ADC MUST update the six arithmetic flags from the generated sum. INC MUST apply those flags except CF, which MUST stay unchanged.
**Verification**: Test

### A64A-AMD64-10 AMD64 native register subtraction

**Rule**: Canonical 64-bit SBB, DEC and NEG MUST use non-stack registers, and SUB MUST use non-stack operands except a sign-extended immediate from RSP. SUB and SBB MUST update the six flags from the generated difference, and DEC MUST preserve CF. NEG MUST subtract the operand from zero and write the full destination.
**Verification**: Test

### A64A-AMD64-11 AMD64 native register comparison

**Rule**: Canonical 64-bit CMP MUST update the six subtraction flags from a register or sign-extended immediate. The comparison MUST NOT write the destination register. Memory, stack and redundant-prefix forms MUST decline.
**Verification**: Test

### A64A-AMD64-12 AMD64 native flag-condition bytes

**Rule**: Canonical low-byte SETcc MUST read each needed guest flag in generated code, including forms that require REX. Compound conditions MUST combine those bits in the native step. Register forms MAY change only the low byte and RIP, and memory forms MUST follow A64A-AMD64-15.
**Verification**: Test

### A64A-AMD64-13 AMD64 native direct flag branches

**Rule**: Prefix-free rel8 and rel32 branches MUST read each needed guest flag in generated code. Compound predicates MUST combine those bits in the native step. These branches MUST leave registers and flags unchanged, check a taken target, and fall through to the next RIP.
**Verification**: Test

### A64A-AMD64-14 AMD64 native condition moves

**Rule**: Canonical register CMOVcc at 32 or 64 bits MUST combine generated flag bits in the native step. A false 64-bit move MUST keep all 64 bits, and every 32-bit destination MUST be zero-extended. Stack forms MUST decline, and memory forms MUST follow A64A-AMD64-15.
**Verification**: Test

### A64A-AMD64-15 AMD64 checked qword transfers

**Rule**: Canonical checked memory forms MUST compute a wrapping address in generated code, including GS, CALL, PUSH, POP, MUL, DIV, XADD, CMPXCHG, CMPXCHG8B and `LODS`. These forms MUST cover 8-bit through 64-bit widths where the opcode encodes them. The runtime MUST finish each checked access before RIP, flags or a destination change.
**Verification**: Test

### A64A-AMD64-16 AMD64 native single-precision register moves

**Rule**: Legacy register MOVSS encoded with F3 0F 10 and any required register extension MUST insert the source low 32 bits in generated code. It MUST preserve the destination high 96 bits, flags, and MXCSR without evaluating the floating-point value. Alternate opcodes and memory operands MUST remain outside this slice.
**Verification**: Test

### A64A-AMD64-17 AMD64 native register logic

**Rule**: Canonical 64-bit TEST and XOR MUST accept a register or sign-extended immediate and use generated logic. They MUST clear CF and OF, set SF, ZF and PF, and preserve undefined AF. TEST MUST leave the destination unchanged, while XOR MUST write the full result.
**Verification**: Test

### A64A-AMD64-18 AMD64 native direct relative jumps
**Rule**: Prefix-free JMP rel8 and rel32 MUST add the displacement to the next RIP in generated code. A register or memory JMP MUST use the operand value and pass the shared taken-target check. Every JMP MUST leave registers and flags unchanged and MUST NOT branch to a guest address on the host.
**Verification**: Test

### A64A-AMD64-19 AMD64 native 32-bit register addition
**Rule**: Canonical 32-bit ADD, ADC and INC MUST use non-stack registers and zero-extend the destination. The six arithmetic flags MUST use only the low 32 bits. INC MUST preserve CF, and immediate sources MAY be a sign-extended imm8 or an imm32.
**Verification**: Test

### A64A-AMD64-20 AMD64 native 32-bit register subtraction and comparison
**Rule**: Canonical 32-bit SUB, SBB, CMP, DEC and NEG MUST use generated subtraction or the matching immediate form. The six flags MUST use only the low 32 bits, and DEC MUST preserve CF. SUB, SBB, DEC and NEG MUST zero-extend the destination, while CMP MUST NOT write it.
**Verification**: Test

### A64A-AMD64-22 AMD64 native packed register logic
**Rule**: The canonical legacy forms below MUST compute both XMM lanes natively and retire once. They MUST preserve all other XMM registers, general registers, flags and MXCSR. Memory, MMX, VEX and EVEX forms MUST remain outside this slice.
**Verification**: Test

| Bitwise result | XMM register forms |
| --- | --- |
| `old_destination ^ source` | PXOR, XORPS, XORPD |
| `old_destination & source` | PAND, ANDPS, ANDPD |
| `old_destination \| source` | POR, ORPS, ORPD |
| `source & !old_destination` | PANDN, ANDNPS, ANDNPD |

### A64A-AMD64-23 AMD64 native 32-bit register logic
**Rule**: Canonical 32-bit TEST, XOR, AND, OR and NOT MUST use generated logic and accept a register or immediate source. Logic MUST clear CF and OF, set SF, ZF and PF from the low result and preserve AF. NOT MUST leave flags unchanged, and every write MUST zero-extend the destination.
**Verification**: Test

### A64A-AMD64-26 AMD64 native 64-bit register AND and OR
**Rule**: Canonical 64-bit AND, OR and NOT without RSP MUST execute generated logic and write the full destination. AND and OR MUST clear CF and OF, derive SF, ZF and PF, and preserve AF. NOT MUST leave every flag unchanged.
**Verification**: Test

### A64A-AMD64-27 AMD64 native register copies
**Rule**: Canonical register MOV with opcode 89 MUST use non-stack registers at 32 bits and zero-extend. The 64-bit form MUST copy all bits between non-stack registers or between RBP and RSP. Only the destination and RIP MAY change.
**Verification**: Test

### A64A-AMD64-28 AMD64 checked register stack moves
**Rule**: Canonical register or memory PUSH and POP, immediate PUSH, `PUSHFQ`, `POPFQ` and LEAVE MUST compute the stack address in generated code. The runtime MUST complete each checked access before updating RSP, RBP, RIP or a destination. Generated code MUST NOT dereference guest stack data.
**Verification**: Test

### A64A-AMD64-29 AMD64 native byte-to-dword zero extension
**Rule**: Canonical register MOVZX, MOVSX and MOVSXD MUST extend a non-stack source in generated code. A 32-bit destination MUST be zero-extended, and a 64-bit destination MUST keep the extended value. High-byte and 16-bit destinations MUST decline, and memory sources MUST follow A64A-AMD64-15.
**Verification**: Test

### A64A-AMD64-30 AMD64 checked direct calls and plain returns
**Rule**: A prefix-free direct, register or memory CALL MUST check the target before the runtime writes the return address. A prefix-free RET, including RET imm16, MUST read and validate the target before changing RSP and RIP. Generated code MUST NOT access guest stack data or branch to a guest address.
**Verification**: Test

### A64A-AMD64-31 AMD64 native CPUID and RDTSC

**Rule**: Prefix-free CPUID, RDTSC, CLC, STC, CMC, CLD, STD, `LAHF` and `SAHF` MUST commit the scalar result as native steps. NOP, `ENDBR64`, `ENDBR32`, PAUSE and the three fence encodings MUST advance RIP and leave other guest state unchanged. Prefixed CPUID and RDTSC MUST decline without changing guest state.
**Verification**: Test

### A64A-AMD64-32 AMD64 native 32-bit immediate register writes

**Rule**: Canonical `MOV r32, imm32` MUST zero-extend the immediate into a non-stack destination and leave flags and other registers unchanged. Memory, 16-bit, and `C7` encodings MUST NOT execute on this native step.
**Verification**: Test

### A64A-AMD64-33 AMD64 native shifts and rotates

**Rule**: Canonical SHL, SHR, SAR, ROL, ROR, `RCL`, `RCR`, `SHLD` and `SHRD` MUST use a count of 1, CL or imm8 on register destinations. A masked zero count MUST leave flags unchanged and MUST still zero-extend a 32-bit register destination. A nonzero count MUST update the defined flags and MUST preserve OF unless the masked count is 1.
**Verification**: Test

### A64A-AMD64-34 AMD64 native multiply, exchange and conversion

**Rule**: Canonical register IMUL, XCHG, BSWAP, conversions, bit tests, bit scans, MUL, one-operand IMUL, DIV, IDIV, XADD and CMPXCHG MUST match the scalar step. Two-operand and three-operand IMUL MUST write the low product and set CF and OF only when the signed product does not fit. A bit test MUST update CF, and a zero bit scan MUST set ZF and leave the destination.
**Verification**: Test
