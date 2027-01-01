import unittest

from check_modules import added_exceptions, arch_violations, dx_violations, violations


class ModuleDependenciesTest(unittest.TestCase):
    # spec: A64A-DEP-1, A64A-ROLE-6
    def test_both_modes_must_use_shared_policy_outside_tests(self):
        shared = {"policy::tier1::Heat": ("native::plan", "executor::amd64::plan")}
        sources = {
            "native/plan.rs": "use crate::policy::tier1::Heat as Seen; struct Plan { heat: Seen }",
            "executor/amd64/plan.rs": """
use crate::policy::tier1::Heat;
#[cfg(test)] fn check() { let _ = Heat::default(); }
struct Plan { heat: u8 }
""",
        }
        self.assertEqual(violations(sources, set(), shared=shared), [
            "executor::amd64::plan must use policy::tier1::Heat in production",
        ])
        sources["executor/amd64/plan.rs"] += "fn start() { let _ = Heat::default(); }"
        self.assertEqual(violations(sources, set(), shared=shared), [])

    # spec: A64A-DEP-1, A64A-ROLE-5
    def test_a_local_link_table_does_not_satisfy_the_shared_dependency(self):
        shared = {"cache::links::Links": ("native::store", "executor::amd64::store::links")}
        sources = {
            "native/store.rs": "use crate::cache::links::Links as Incoming; type T = Incoming<u32, X>;",
            "executor/amd64/store/links.rs": "struct Links<K, V>(K, V); type T = Links<u64, X>;",
        }
        self.assertEqual(violations(sources, set(), shared=shared), [
            "executor::amd64::store::links must use cache::links::Links in production",
        ])

    # spec: A64A-DEP-1
    def test_test_only_copy_does_not_exempt_the_native_compiler(self):
        self.assertEqual(violations({
            "lib.rs": """
#[cfg(native)] mod native;
#[cfg(all(not(native), test, emulator))] mod native { pub(crate) mod compile; }
""",
            "native.rs": "#[cfg(native)] mod compile;",
            "native/compile/workers.rs": "fn leak(c: &mut crate::cache::CodeCache) { c.sync(); }",
        }, set()), [
            "native/compile/workers.rs:1: native::compile::workers -> cache: disallowed",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-6
    def test_dispatch_exports_and_core_memory_do_not_bypass_roles(self):
        self.assertEqual(violations({
            "executor/amd64/compile.rs": "use crate::amd64::CodeStore as Store;",
            "executor/amd64/tier1.rs": "fn leak(e: &mut crate::Amd64Executor) {}",
            "executor/amd64/plan.rs": "fn read(m: &crate::amd64::SparseMemory) {}",
            "native/plan.rs": "use adv_cpu_core::{memory::Memory, GuestMem, backend::{Guest, Pace}};",
        }, set()), [
            "executor/amd64/compile.rs:1: executor::amd64::compile -> executor::amd64: disallowed",
            "executor/amd64/plan.rs:1: executor::amd64::plan -> executor::amd64: disallowed",
            "executor/amd64/tier1.rs:1: executor::amd64::lower -> executor::amd64: disallowed",
            "native/plan.rs:1: native::plan -> adv_cpu_core::GuestMem: disallowed",
            "native/plan.rs:1: native::plan -> adv_cpu_core::backend::Guest: disallowed",
            "native/plan.rs:1: native::plan -> adv_cpu_core::memory: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_replacing_a_transitional_edge_does_not_count_as_shrinking(self):
        base = 'TRANSITIONAL: set[tuple[str, str]] = {("old.rs", "iced_x86")}'
        self.assertEqual(added_exceptions(base, set()), [])
        self.assertEqual(added_exceptions(base, {("new.rs", "iced_x86")}), [
            "new.rs -> iced_x86: new transitional edge",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-5
    def test_long_mode_workers_and_lowerings_cannot_publish_code(self):
        self.assertEqual(violations({
            "executor/amd64/compile.rs": """
use crate::native::compile::{workers::Results, pool::Pool};
use super::{tier1::Unit, ssa::Installed, store::Entry};
fn publish() { use crate::cache as c; c::CodeCache::new(0); }
""",
            "executor/amd64/tier1.rs": "type Back = Option<super::store::Entry>;",
            "executor/amd64/abi.rs": "use super::fault::Active;",
            "executor/amd64/fault.rs": "use crate::cache::{CHUNK, CodeCache};",
            "executor/amd64/store.rs": "use super::{compile::Job, plan::Heat, tier1::Unit};",
        }, set()), [
            "executor/amd64/abi.rs:1: executor::amd64::lower -> executor::amd64::fault: disallowed",
            "executor/amd64/compile.rs:2: executor::amd64::compile -> native::compile: disallowed",
            "executor/amd64/compile.rs:3: executor::amd64::compile -> executor::amd64::store: disallowed",
            "executor/amd64/compile.rs:4: executor::amd64::compile -> cache: disallowed",
            "executor/amd64/fault.rs:1: executor::amd64::fault -> cache: disallowed",
            "executor/amd64/tier1.rs:1: executor::amd64::lower -> executor::amd64::store: disallowed",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-6
    def test_arbiter_inputs_exclude_guest_memory_and_code(self):
        self.assertEqual(violations({
            "executor/amd64/plan.rs": """
use crate::{asm::Asm, cache::CodeCache, policy::amd64::LEAST};
fn price(_: &adv_cpu_core::amd64::SparseMemory) { crate::jit_map::enabled(); }
""",
            "native/plan.rs": "use adv_cpu_core::{backend::Pace, Memory};",
            "policy.rs": "use crate::executor::ExecutionContext;",
        }, set()), [
            "executor/amd64/plan.rs:2: executor::amd64::plan -> asm: disallowed",
            "executor/amd64/plan.rs:2: executor::amd64::plan -> cache: disallowed",
            "executor/amd64/plan.rs:3: executor::amd64::plan -> adv_cpu_core: disallowed",
            "executor/amd64/plan.rs:3: executor::amd64::plan -> jit_map: disallowed",
            "native/plan.rs:1: native::plan -> adv_cpu_core::Memory: disallowed",
            "policy.rs:1: policy -> executor: disallowed",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-4
    def test_shared_translation_cannot_select_a_mode(self):
        self.assertEqual(violations({
            "cache/links.rs": "use crate::policy::amd64::HOT;",
            "native/compile/workers.rs": "use crate::policy::amd64::MAX_JOBS;",
            "translate/opt/back.rs": "use self::amd64::Wide;",
            "translate/opt/back/amd64.rs": "use super::Wide;",
            "translate/opt/front.rs": "fn f() { crate::translate::opt::front::amd64::run(); }",
            "translate/front/mod.rs": "use crate::policy as p; fn f() { p::amd64::inline_call(); }",
        }, set()), [
            "cache/links.rs:1: cache -> amd64 implementation: disallowed",
            "native/compile/workers.rs:1: native::compile::workers -> amd64 implementation: disallowed",
            "translate/front/mod.rs:1: translate::front -> amd64 implementation: disallowed",
            "translate/opt/back.rs:1: translate::opt -> amd64 implementation: disallowed",
            "translate/opt/front.rs:1: translate::opt -> amd64 implementation: disallowed",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-9
    def test_production_roles_and_prices_have_explicit_owners(self):
        self.assertEqual(violations({
            "policy.rs": "mod amd64 { pub const HOT: u8 = 8; }",
            "executor/amd64.rs": """
mod plan { pub const HOT: u8 = 4; }
mod unknown {}
#[cfg(test)] mod sample { const HOT: u8 = 2; }
#[cfg(all(native, test))] mod fixture;
""",
            "executor/amd64/fixture.rs": "const HOT: u8 = 1;",
            "native/plan.rs": "use crate::policy::resident::HOT;",
        }, set()), [
            "executor/amd64.rs:2: HOT already belongs to policy",
            "executor/amd64.rs:3: no module role for executor::amd64::unknown",
        ])

    # spec: A64A-DEP-1
    def test_grouped_imports_follow_target_roles(self):
        sources = {
            "asm.rs": "",
            "native/store.rs": "",
            "translate/front/decode.rs": "use iced_x86::Instruction;",
            "translate/front/trace.rs": "use super::decode::Opcode;",
            "translate/mod.rs": "use self::front::{decode::Opcode, trace::Trace};",
            "facts.rs": "use crate::{asm::Asm, native::{store::CodeStore as Store}};",
        }
        self.assertEqual(violations(sources, set()), [
            "facts.rs:1: facts -> native::store: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_assembler_and_store_may_encode_branches(self):
        self.assertEqual(violations({
            "asm.rs": "use crate::encode::{b, bl};",
            "native/store.rs": "use crate::encode::{b, bl};",
            "encode.rs": "",
        }, set()), [])

    # spec: A64A-DEP-1
    def test_qualified_types_and_calls_follow_inline_module_roles(self):
        self.assertEqual(violations({
            "encode.rs": "",
            "native.rs": """
mod store { pub struct Entry; }
mod compile {
    pub(in crate::native) type Entry = super::store::Entry;
    fn emit() { crate::encode::b(0); }
}
mod plan { fn read(_: Option<super::store::Entry>) { crate::encode::b(0); } }
""",
            "asm.rs": "fn emit() { crate::encode::b(0); }",
        }, set()), [
            "native.rs:4: native::compile -> native::store: disallowed",
            "native.rs:5: native::compile -> encode: disallowed",
            "native.rs:7: native::plan -> encode: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_qualified_paths_resolve_local_aliases_in_their_block(self):
        self.assertEqual(violations({
            "encode.rs": "",
            "policy.rs": "",
            "cache.rs": """
use crate as engine;
fn ok() { use crate::policy as engine; engine::encode::flag(); }
fn bad() { engine::encode::b(0); }
""",
        }, set()), ["cache.rs:4: cache -> encode: disallowed"])

    # spec: A64A-DEP-1
    def test_qualified_paths_in_tests_comments_and_literals_are_exempt(self):
        self.assertEqual(violations({
            "encode.rs": "",
            "cache.rs": '''
#[cfg(test)] type Op = crate::encode::Same;
#[cfg(test)] fn helper(_: u8, _: crate::encode::Same) { crate::encode::b(0); }
#[test] fn check() { crate::encode::b(0); }
#[cfg(test)] mod tests { fn emit() { super::super::encode::b(0); } }
// crate::encode::b(0)
/* crate::encode::Same */
const TEXT: &str = r#"crate::encode::b(0)"#;
''',
        }, set()), [])

    # spec: A64A-ROLE-6
    def test_arbiter_can_decide_from_facts_and_artifacts_but_cannot_emit(self):
        self.assertEqual(violations({
            "asm.rs": "",
            "cache.rs": "",
            "encode.rs": "",
            "facts.rs": "",
            "runtime.rs": "",
            "native/store.rs": "",
            "native/compile.rs": "",
            "native/plan.rs": (
                "use crate::{facts::Key, asm::Asm, encode::b, cache::CodeCache, runtime::Runtime};\n"
                "use super::{store::CodeStore, compile::Compiler};"
            ),
        }, set()), [
            "native/plan.rs:1: native::plan -> asm: disallowed",
            "native/plan.rs:1: native::plan -> cache: disallowed",
            "native/plan.rs:1: native::plan -> encode: disallowed",
            "native/plan.rs:1: native::plan -> runtime: disallowed",
        ])

    # spec: A64A-DEP-1, A64A-ROLE-2
    def test_front_may_name_encoder_operation_types_only(self):
        self.assertEqual(violations({
            "encode.rs": "",
            "translate/front/plans.rs": "use crate::encode::{Float, Same, b};",
            "translate/front/trace.rs": "fn emit() { crate::encode::b(0); }",
            "translate/front/types.rs": "use crate::encode::{Logic, Same}; const OP: crate::encode::Same = Same::Add;",
            "translate/front/variants.rs": "use crate::encode::Same::*;",
        }, set()), [
            "translate/front/plans.rs:1: translate::front -> encode (operation types only): disallowed",
            "translate/front/trace.rs:1: translate::front -> encode (operation types only): disallowed",
            "translate/front/variants.rs:1: translate::front -> encode (operation types only): disallowed",
        ])

    # spec: A64A-DEP-1
    def test_optimized_and_tier1_lowerings_cannot_use_each_other(self):
        self.assertEqual(violations({
            "translate/jit/mod.rs": "use super::opt::analyze;",
            "translate/opt/mod.rs": "use super::jit::Translator;",
        }, set()), [
            "translate/jit/mod.rs:1: translate::jit -> translate::opt: disallowed",
            "translate/opt/mod.rs:1: translate::opt -> translate::jit: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_parent_globs_and_test_scopes(self):
        sources = {
            "lib.rs": "#[cfg(test)] mod helpers;",
            "helpers.rs": "use super::*;",
            "translate/mod.rs": "",
            "translate/jit/ops.rs": """
#[cfg(all(test, native))] mod differential { use super::*; }
#[test] fn unit_test() { use super::*; }
#[cfg(any(test, native))] use crate::translate::jit::{*};
use crate::encode::*;
""",
            "encode.rs": "",
        }
        self.assertEqual(violations(sources, set()), [
            "translate/jit/ops.rs:4: translate::jit -> parent glob crate::translate::jit::*: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_external_uses_include_qualified_paths_and_grouped_imports(self):
        self.assertEqual(violations({
            "executor.rs": "use adv_cpu_core::interpreter::Interpreter;",
            "native/offload.rs": "use adv_cpu_core::interpreter as interp;",
            "translate/jit/simd.rs": """
use adv_cpu_core::{Memory, interpreter::Step};
fn lower(insn: ::iced_x86::Instruction) {}
""",
            "translate/front/decode.rs": "fn decode() { iced_x86::Decoder::new(); }",
        }, set()), [
            "translate/jit/simd.rs:2: translate::jit -> adv_cpu_core::interpreter: disallowed",
            "translate/jit/simd.rs:3: translate::jit -> iced_x86: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_comments_and_literals_are_not_imports(self):
        self.assertEqual(violations({
            "executor.rs": "",
            "cache.rs": '''
/* " /* nested comment */ */
use crate::executor::Executor;
// use iced_x86::Code;
const TEXT: &str = r#"use super::*; iced_x86::Decoder"#;
''',
        }, set()), ["cache.rs:3: cache -> executor: disallowed"])

    # spec: A64A-DEP-1
    def test_transitional_edges_expire_and_do_not_cover_other_files(self):
        transitional = {("native/plan.rs", "iced_x86")}
        sources = {
            "native/plan.rs": "use iced_x86::Code;",
            "native/run.rs": "use iced_x86::Code;",
        }
        self.assertEqual(violations(sources, transitional), [
            "native/run.rs:1: native::run -> iced_x86: disallowed",
        ])
        sources["native/plan.rs"] = "#[cfg(test)] mod tests { use iced_x86::code_asm::*; }"
        self.assertEqual(violations(sources, transitional), [
            "native/plan.rs -> iced_x86: transitional edge is gone; drop it",
            "native/plan.rs:1: native::plan -> iced_x86 (tests): disallowed",
            "native/run.rs:1: native::run -> iced_x86: disallowed",
        ])

    # spec: A64A-DEP-1
    def test_interpreter_form_exception_expires_with_the_call(self):
        allowed = {("translate/jit/simd.rs", "interpreter form sse-mxcsr")}
        sources = {"translate/jit/simd.rs": """
fn floating() {
    self.helper_for(index, cause); // transitional interpreter form: sse-mxcsr
}
"""}
        self.assertEqual(violations(sources, allowed), [])
        self.assertEqual(violations(sources, set()), [
            "translate/jit/simd.rs:3: translate::jit -> interpreter form sse-mxcsr: disallowed",
        ])
        sources["translate/jit/simd.rs"] = ""
        self.assertEqual(violations(sources, allowed), [
            "translate/jit/simd.rs -> interpreter form sse-mxcsr: transitional edge is gone; drop it",
        ])


if __name__ == "__main__":
    unittest.main()


class DirectXModuleDependenciesTest(unittest.TestCase):
    def test_shared_modules_cannot_reference_fronts(self):
        self.assertEqual(dx_violations({
            "record.rs": "use crate::{d3d9::Device, shader::Program};",
            "record/damage.rs": "type Key = super::super::ddraw::Key;",
            "shader.rs": "type State = adv_dx::d3d11::State;",
            "fixed.rs": "use crate::pacing::Clock;",
            "d3d9/recording.rs": "use crate::record::Recording;",
        }), [
            "record.rs:1: record -> d3d9: disallowed",
            "record/damage.rs:1: record -> ddraw: disallowed",
            "shader.rs:1: shader -> d3d11: disallowed",
        ])


class ArchModuleIsolationTest(unittest.TestCase):
    def test_x86_and_amd64_submodules_cannot_cross_import_each_other(self):
        sources = {
            "lib.rs": """
pub mod x86;
pub mod amd64;
use crate::x86::X86Regs;
use crate::amd64::Amd64Regs;
""",
            "x86/mod.rs": """
use crate::amd64::Amd64Regs;
use super::amd64::decode;
use adv_cpu_core::amd64::Step;
use adv_cpu_amd64::Decoder;
fn bad() { crate::amd64::run(); }
""",
            "amd64/ops.rs": """
use crate::x86::X86Regs;
use super::super::x86::flags;
use adv_abi::x86::StdCall;
use adv_cpu_x86::Decoder;
fn bad() { adv_cpu_core::x86::step(); }
""",
            "translate/amd64/lower.rs": "use super::super::x86::lower::emit;",
            "inline.rs": """
mod x86 {
    use super::amd64::Helper;
}
mod amd64 {
    pub struct Helper;
    fn f() { super::x86::run(); }
}
""",
        }
        self.assertEqual(arch_violations(sources, crate_name="adv-cpu-core"), [
            "amd64/ops.rs:2: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:3: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:4: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:5: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:6: amd64 -> x86: cross-arch import disallowed",
            "inline.rs:3: x86 -> amd64: cross-arch import disallowed",
            "inline.rs:7: amd64 -> x86: cross-arch import disallowed",
            "translate/amd64/lower.rs:1: amd64 -> x86: cross-arch import disallowed",
            "x86/mod.rs:2: x86 -> amd64: cross-arch import disallowed",
            "x86/mod.rs:3: x86 -> amd64: cross-arch import disallowed",
            "x86/mod.rs:4: x86 -> amd64: cross-arch import disallowed",
            "x86/mod.rs:5: x86 -> amd64: cross-arch import disallowed",
            "x86/mod.rs:6: x86 -> amd64: cross-arch import disallowed",
        ])

    def test_same_arch_shared_stdlib_and_comments_are_allowed(self):
        sources = {
            "lib.rs": "use crate::{x86::A, amd64::B};",
            "x86/decode.rs": """
use super::regs::X86Regs;
use crate::shared::Memory;
use iced_x86::Decoder;
use std::arch::x86_64::_mm_pause;
// use crate::amd64::Amd64Regs;
const DOC: &str = "crate::amd64::Amd64Regs";
""",
            "amd64/decode.rs": """
use super::regs::Amd64Regs;
use crate::shared::Memory;
use core::arch::x86::__cpuid;
use core::arch as host_arch;
use core::arch::x86 as host_x86;
use std::arch::x86_64::_mm_pause;
fn probe() {
    let _ = core::arch::x86::__cpuid(1);
    let _ = ::core::arch::x86::__cpuid(1);
    let _ = std::arch::x86_64::_mm_pause();
    let _ = host_arch::x86::__cpuid(1);
    let _ = host_x86::__cpuid(1);
}
// use crate::x86::X86Regs;
const DOC: &str = "crate::x86::X86Regs";
""",
        }
        self.assertEqual(arch_violations(sources, crate_name="adv-cpu-core"), [])

    def test_imported_module_aliases_and_tagged_crates_are_enforced(self):
        aliased_sources = {
            "amd64/ops.rs": """
use crate::architecture as arch;
use arch::x86::State;
use crate::legacy;
use legacy::x86::Flags;
use adv_cpu_core as core_cpu;
fn bad() {
    arch::x86::run();
    core_cpu::x86::step();
}
""",
        }
        self.assertEqual(arch_violations(aliased_sources, crate_name="adv-cpu-core"), [
            "amd64/ops.rs:3: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:5: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:8: amd64 -> x86: cross-arch import disallowed",
            "amd64/ops.rs:9: amd64 -> x86: cross-arch import disallowed",
        ])

        tagged_crate_sources = {
            "decode.rs": """
use adv_abi::x86::StdCall;
use adv_cpu_x86::Regs;
use crate::x86::Legacy;
fn ok() {
    let _ = core::arch::x86::__cpuid(1);
    let _ = std::arch::x86_64::_mm_pause();
}
""",
        }
        self.assertEqual(arch_violations(tagged_crate_sources, crate_name="adv-cpu-amd64"), [
            "decode.rs:2: amd64 -> x86: cross-arch import disallowed",
            "decode.rs:3: amd64 -> x86: cross-arch import disallowed",
            "decode.rs:4: amd64 -> x86: cross-arch import disallowed",
        ])

    def test_lexical_block_aliases_stay_isolated_in_both_sibling_orders(self):
        # Order A: safe core::arch alias in first function, disallowed crate::architecture alias in second.
        ok_then_bad = {
            "amd64/ops.rs": """
fn ok() {
    use core::arch as host;
    let _ = host::x86::__cpuid(1);
}
fn bad() {
    use crate::architecture as host;
    host::x86::run();
}
""",
        }
        self.assertEqual(arch_violations(ok_then_bad, crate_name="adv-cpu-core"), [
            "amd64/ops.rs:8: amd64 -> x86: cross-arch import disallowed",
        ])

        # Order B: disallowed crate::architecture alias in first function, safe core::arch alias in second.
        bad_then_ok = {
            "amd64/ops.rs": """
fn bad() {
    use crate::architecture as host;
    host::x86::run();
}
fn ok() {
    use core::arch as host;
    let _ = host::x86::__cpuid(1);
}
""",
        }
        self.assertEqual(arch_violations(bad_then_ok, crate_name="adv-cpu-core"), [
            "amd64/ops.rs:4: amd64 -> x86: cross-arch import disallowed",
        ])

        # Module-level disallowed alias shadowed inside one function by safe core::arch alias
        # must still catch unshadowed sibling functions while allowing the shadowed one.
        shadowed = {
            "amd64/ops.rs": """
use crate::architecture as host;
fn ok() {
    use core::arch as host;
    let _ = host::x86::__cpuid(1);
}
fn bad() {
    host::x86::run();
}
""",
        }
        self.assertEqual(arch_violations(shadowed, crate_name="adv-cpu-core"), [
            "amd64/ops.rs:8: amd64 -> x86: cross-arch import disallowed",
        ])
