# Hardware integer vectors

`import_sst386.py` pins [SingleStepTests/80386](https://github.com/SingleStepTests/80386)
at commit `459d49fbe6280e9ed46fee887b58dacd9cb880ab`. Source data are public domain;
the source license is fetched alongside them. The tool uses the published
[MOO format](https://github.com/dbalsom/moo/blob/c438962d2b30856817d8e59bd5f0f4c628596ca8/doc/moo_format_v1.md),
checks downloaded Git blob identities, retains sparse register deltas and
common/per-case undefined masks, and applies the pinned upstream revocation
list. It does not execute downloaded code. Truncated data, unknown semantic
chunks and count mismatches fail conversion. Generator metadata and bus cycles
are not execution inputs.

No corpus, compiled probe or converted JSON belongs in Git. Everything defaults
to the ignored `target/cpu-reference` directory. `serde_json` is a CPU **dev**
dependency used by the example runner, not by the production executor.

## Reproduce

Run from the repository root, with Python 3 and the Rust toolchain:

```powershell
python tools/cpu/import_sst386.py
cargo run -p adv-cpu --release --example sst386 -- target/cpu-reference/sst386/vectors.jsonl 97
python tools/cpu/import_sst386.py --suite extended --out target/cpu-reference/sst386-extra
cargo run -p adv-cpu --release --example sst386 -- target/cpu-reference/sst386-extra/vectors.jsonl 97
python -m unittest discover -s tools/cpu -p 'test_*.py'
cargo test -p adv-cpu --release --example sst386 --test word_moves
& tools/cpu/test-mov16-native.ps1
& tools/cpu/test-segment-native.ps1
```

The optional integer `97` also exercises every 97th selected vector through a
compiled region. The report distinguishes wholly native cases from cases that
use the interpreter fallback. Omitting it executes every selected vector only
through the production interpreter. This is correctness validation, not a speed
benchmark. Extra opcode files can be explicitly selected with `--files`.

The native probe needs the repository's existing LLVM and Windows SDK x86 setup.
It starts one owned hidden WoW64 process with a five-second parent deadline.
There is no game, graphics, audio or DAC execution.

## What the adapter establishes

The pinned upstream corpus is **16-bit real mode**, whereas adv-cpu implements a
32-bit flat process. The runner admits only a stated register integer/flag
instruction set with no memory/stack/control-transfer effects. iced-x86 decodes
the original instruction in 16-bit mode, re-encodes the same instruction and
operands for 32-bit mode, then decodes again and checks code/operand identity.
This exercises 8-, 16- and 32-bit arithmetic while preserving full input GPRs.
An irrelevant segment prefix may be removed only for this memory-free subset.

Instruction bytes must agree with the source RAM. The source next IP must
include exactly one instruction plus its HLT sentinel. Execution stops before
an added HLT: the translated next PC is checked separately. All eight final
GPRs are compared, including registers omitted from the sparse final delta;
the CPU's full code page must remain unchanged. Architectural arithmetic and
direction flags are compared using source masks plus iced undefined-flag
metadata. Actual shift counts refine the OF/CF mask; count zero checks preserved
flags. Only the architecturally undefined BSF/BSR destination bits are masked
when its source is zero.

Memory operands, real-mode exceptions, segment behavior, control flow, bus
cycles and instructions outside the admitted set are **excluded**, not passed.
This is meaningful independent hardware coverage; it is not the full integer
acceptance required by architecture step 4, nor proof of real-mode execution.

## 2026-10-04 results and correction

| Dataset | Input vectors | Selected / passed | Excluded | JIT sampled native / fallback |
|---|---:|---:|---:|---:|
| Core | 85,500 | 85,500 | 0 | 372 / 510 |
| Extended | 215,000 | 51,230 | 163,770 | 111 / 418 |

Extended exclusions: 157,847 memory/non-GPR forms, 5,922 real-mode exceptions,
and **one explicitly identified 386EX division quirk**. Total selected hardware
vectors: **136,730**, with zero unresolved failures in this admitted subset.
Four converter tests, four adapter tests, three precise word-move/divide tests,
25 existing interpreter tests and four existing scalar tests also passed.
Clippy for the new runner/test passed with warnings denied.

The first extended run exposed 1,215 rejected word-to-word `MOVZX/MOVSX` cases.
The interpreter had rejected equal source/destination widths. Current WoW64
raw encodings `66 0F B7/BF` were independently checked in 256 register/memory
combinations: they copy the low word, preserve the destination's high word and
leave flags unchanged. The interpreter now admits them through its existing
transactional move operation. Cross-page faults preserve all pre-instruction
state before retry. These forms may still use the interpreter from a JIT region;
the test does not count that as native instruction coverage.

The remaining initial failure was `F6.7 #516`, hash
`c6d731127bec724d40594edc28a6ad8fdf14acbc`, documented in upstream
[issue 3](https://github.com/SingleStepTests/80386/issues/3).
Its `AX=-25487 / CL=71` yields a quotient below -128. The 386EX record succeeds
with a different result; current WoW64 raises `0xc0000095` for integer overflow.
The adapter excludes this exact hash **and verifies its input/output identity**.
A separate CPU test requires precise #DE with no state commit. No production
division semantics were weakened, and this exclusion is reported in the totals.
The WoW64 status-code observation does not establish the runtime's full Windows
SEH status translation for all divide faults.

Converted JSONL SHA-256:

- Core: `4fe17a787899560d2790f1b4e57f5e9858ae9536a2f2a322ca3ca75ee409f943`
- Extended: `998cc4398231ea6c90f0685f07456c7b42f22aa4af54ce02c7f9588768f558a8`

The matching manifests and result reports are in each local dataset directory.
Further work is the address/segment adapter and exception corpus coverage; a
protected-mode reference suite generated by another emulator is supplementary,
not a replacement for the independently generated hardware vectors.

# Windows x64 integer ABI probe

On x86-64 Linux with GCC and GNU binutils (including the `i386pep` linker
emulation), build the authored probe and run its native `ms_abi` oracle:

```sh
python3 tools/cpu/win64_abi_probe.py
python3 tools/cpu/win64_abi_probe.py --mismatch --output target/win64_integer_abi-mismatch.exe
```

The command writes `target/win64_integer_abi.exe`, an AMD64 PE32+ console
fixture with preferred image base `0x140000000`. The native oracle checks
full-width integer arguments and results, including the fifth argument on the
stack. The same assembly checks stack alignment, uses a home slot and calls
the probe through its PE entry, which returns zero when its result matches.
The second image changes only the expected value read by the same machine code:
it returns 73, not the launcher's generic failure status. The tool compares the
corresponding machine-code bytes in both builds. It normally stops after the
native oracle. To exercise a compatible `adv-run` build as well, add
`--adv-run <runner>` to each command. The checker requires the full guest exit
code and entry address in a fresh report as well as
the expected process exit code. It does not test unwind or Windows APIs.
For a cross-built runner, provide a QEMU wrapper that forwards every argument.

To check the resulting PE itself on x64 Windows, copy the fixture without
rebuilding it, compare its SHA-256, and check both process exit codes:

```powershell
Get-FileHash -Algorithm SHA256 target/win64_integer_abi.exe
$p = Start-Process -FilePath (Resolve-Path target/win64_integer_abi.exe).Path -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "Windows x64 integer ABI probe failed" }
$p = Start-Process -FilePath (Resolve-Path target/win64_integer_abi-mismatch.exe).Path -Wait -PassThru
if ($p.ExitCode -ne 73) { throw "Windows x64 integer ABI mismatch probe failed" }
```

# Execution acceptance

`acceptance.py` judges captured `adv-cpu` test logs: totals, crashed test
processes (a crashed binary prints no `test result` line, so pass counts alone
can look clean), `tier verification:` lines and failure names. With
`--strict`, names in `strict_baseline.txt` are expected: strict verification
replays native entries through the interpreter, so tests asserting native
shape, link reuse or interrupt timing fail by design. Anything else is new.
It accepts files or directories, including `run-cpu-tests.ps1` output, where
a device exit status of 128 or more counts as a crash.

`arm64-check.sh` runs the CPU suites once on an AArch64 Linux or macOS host and
judges the log plainly and with `--strict`. It detaches the checkout, so use a
clean clone. Logs stay in ignored `target/arm64-acceptance`.

```sh
tools/cpu/arm64-check.sh feat/some-branch
python3 tools/cpu/acceptance.py --strict target/arm64-acceptance/<sha>/tests.log
python3 -m unittest discover -s tools/cpu -p 'test_acceptance.py'
```

Update the baseline only with names that fail by design, in the same commit
that explains why.

# AArch64 encoder vectors

`a64_vectors.py` keeps `crates/adv-cpu-a64/testdata/encode.tsv`: one
`<word>\t<assembly>` line per host instruction, encoded by NDK clang
(`--target=aarch64-linux-android`). The encoder test looks every expected word
up by its assembly text and fails on vectors no encoder case covers, so no word
is typed by hand. These are host encodings, not guest code.

```powershell
python tools/cpu/a64_vectors.py --add "ldr x0, [x1]"   # append, then re-encode all
python tools/cpu/a64_vectors.py --check                # stale words fail
python -m unittest discover -s tools/cpu -p 'test_a64*.py'
cargo test -p adv-cpu-a64 --release
```

The crate's tests also run translated code under Unicorn arm64, so encoder and
translator work needs no device.

# Running the CPU tests on AArch64

The facade exposes the a64 engine, and its integration tests run on every
supported host. Run the full suite on a device with
`tools/android/run-cpu-tests.ps1 -AllTests -NoFailFast` and judge each log with
`acceptance.py --strict` against the usual baseline.

# Windows x64 paired compiler probes

On x86-64 Linux with Clang and GNU binutils, build the authored compiler
probes and, when a runner is available, compare interpreter and JIT:

```sh
python3 tools/cpu/win64_compiler_probe.py
python3 tools/cpu/win64_compiler_probe.py --adv-run path/to/adv-run
python3 -m unittest discover -s tools/cpu -p 'test_win64_compiler_probe.py'
```

Clang cross-compiles the existing C calculations to Windows x64 objects.
Authored assembly covers RCX and RSP adjustments. Interpreter exits are
76, 18, 13, 5741548, 0, 1, 56 and 136 for `score_sum`, `weighted_score`,
`clip_coordinates`, `stack_frame`, `sse2_abi`, `adjust_rcx`,
`adjust_rsp56` and `adjust_rsp136`. The JIT column needs an AArch64
`adv-run` or a QEMU wrapper. The RCX and RSP adjustments,
`weighted_score`, `clip_coordinates` and `stack_frame` must match the
interpreter, as do `score_sum` and `sse2_abi`. A guest pass also requires the
host status to match the low eight bits of the guest exit.
`--require-jit` needs `--adv-run`. Generated PE files and
`results.json` stay under `target/win64-compiler-probes`; `complete` is
true only after every selected case finishes. This optional check does
not run in CI.

# Windows x64 app-local import probe

On x86-64 Linux with GCC, host GNU binutils, the `x86_64-w64-mingw32`
GNU assembler and linker, and the MinGW-w64 `kernel32` import library,
run `python3 tools/cpu/win64_import_probe.py`.
This runs the native `ms_abi` version, checks the three real PE IAT calls and
prints SHA-256 for `target/win64-imports/win64_imports.exe` and `hitodelink.dll`.
Both PE images prefer `0x140000000`. The DLL has no entry point or runtime
service dependency; its first return reads a relocated pointer. The EXE calls
that export by name and a second, unnamed export by ordinal 7, then ends
with `kernel32` `ExitProcess`. Keeping the two files together, the expected
Windows process exit code is 47 (the low 32 bits of the native oracle's
`0x123456700000002f`). The native oracle still returns the 64-bit sum. The
build command does not itself execute either PE, and there is no Wine loader
acceptance claim.

# Frozen native Windows AMD64 exits

Native Windows sampled the hashed authored PE fixtures once. Those SHA-256
values and process exits are frozen in `win64_windows_oracle.py`. Hitode on a
supported host compares guest exits with that table. Matching interpreter and
JIT results are not a Windows match unless each equals the frozen native
exit. The table includes the import-free ISA flags probe
`isa/win64_isa_flags.exe`, whose frozen Windows process exit is 1073749888.

```sh
python3 tools/cpu/win64_windows_oracle.py --build
python3 tools/cpu/win64_windows_oracle.py --adv-run path/to/adv-run --require-jit
python3 -m unittest discover -s tools/cpu -p 'test_win64_windows_oracle.py'
```

`--build` rebuilds the fixtures on x86-64 Linux and requires the frozen
hashes. That rebuild needs the same MinGW-w64 `kernel32` import library as
the import probe. `--output-dir` is resolved from the caller's working
directory. `--fixtures` checks a transferred directory. The import pair is
included: `win64_imports.exe` ends with `ExitProcess` and must sit beside
`hitodelink.dll`. The interpreter and JIT both compare that pair, and the
other import-bearing frozen images, with the frozen Windows exits. This
optional check does not run in CI.

## Shared SSA smoke check (x86 and AMD64 guests)

The two front ends use the same SSA representation and verifier, and share
optimization passes. They do not run identical pass schedules. In particular,
the original 32-bit guest-address description in the IR module applies to
the x86 path, not to all AMD64 values.

Run the paired smoke check on the **same checkout and test binary**. From the
repository root, in a POSIX shell:

```sh
mkdir -p target
cargo test --locked -p adv-cpu-a64 --lib -- --exact \
  translate::opt::front::tests::mxcsr_mode_test_folds_to_one_path \
  translate::opt::front::amd64::tests::constant_folds_and_eliminates_dead_intermediate_flags \
  > target/shared-ssa.log 2>&1 &&
python3 tools/cpu/acceptance.py --require-shared-ssa target/shared-ssa.log
```

| Guest | Evidence in the existing fixture |
| --- | --- |
| x86 | The mode-dependent path folds away; only the loop condition remains. The fixture compares the optimized result with the interpreter. |
| AMD64 | Constant arithmetic folds to 42 and the overwritten intermediate flags disappear. The front end verifies the SSA before and after the passes. |

The optional gate requires an explicit passing test line for **each** named
fixture; one mode, an ignored case, or a successful zero-test filter is not
evidence for both. Keep the Cargo exit-status check and use the normal libtest
output, not quiet mode. These are two distinct authored inputs, not a
cross-mode differential test of an identical program, a native speed benchmark,
or a Wine64 game test.

# AMD64 JIT benchmarks

`crates/adv-cpu/examples/amd64_bench.rs` compares four AMD64 execution paths
on twelve self-authored workloads (`integer_arith`, `cond_branches`,
`nested_loops`, `function_calls`, `stack_access`, `memory_copy`, `memory_rmw`,
`pointer_chasing`, `fp_arith`, `simd_packed`, `import_calls`, and
`mixed_fallback`):

- `interpreter` (`ScalarState` reference)
- `register_jit` (legacy single-step `RegisterJit`)
- `tier1_block_jit` (continuous AMD64 Tier-1 native block JIT)
- `tier2_ssa_jit` (hot blocks promoted through the shared `translate::opt` SSA optimizer)

Every engine must match the interpreter's final `RAX`. Cold execution time,
compile time, and hot median execution time are reported separately alongside
all 19 counters (`guest_instructions`, `native_instructions`,
`interpreter_instructions`, `compiled_blocks`, `executed_blocks`,
`block_cache_hits`, `block_cache_misses`, `block_link_hits`,
`block_link_misses`, `jit_compile_time_us`, `jit_execution_time_us`,
`interpreter_execution_time_us`, `fallback_count`, `fallback_reasons`,
`translated_code_bytes`, `average_instructions_per_dispatch`,
`optimized_blocks`, `code_invalidations`, and `memory_slow_paths`).

```sh
ADV_AMD64_BENCH_SCALE=25 cargo run --locked --release -p adv-cpu --example amd64_bench
ADV_AMD64_BENCH_WORKLOADS=integer_arith,nested_loops cargo run --locked --release -p adv-cpu --example amd64_bench
```

Use `qemu-aarch64` only for functional verification and relative dispatch
comparisons; hardware throughput acceptance requires native ARM64 runs on 4 KiB
Linux and 16 KiB Apple Silicon hosts.
