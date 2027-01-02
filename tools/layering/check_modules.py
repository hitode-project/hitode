#!/usr/bin/env python3
"""Check Rust module dependencies for adv-cpu-a64, adv-dx, and x86/amd64 arch isolation."""

from __future__ import annotations

import argparse
import ast
from bisect import bisect_right
import os
from pathlib import Path
import re
import subprocess
import sys

SRCDIR = Path(__file__).resolve().parents[2] / "crates/adv-cpu-a64/src"

DX_SRC = SRCDIR.parent.parent / "adv-dx/src"
DX_SHARED = {"fixed", "shader", "record", "pacing"}
DX_FRONTS = {"d3d9", "ddraw", "dshow", "dsound", "wmvcore", "xaudio2", "dxgi", "d3d10", "d3d11"}
ARCH_SUBMODULES = ("x86", "amd64")

EMIT = {"runtime", "asm", "encode"}
LOWER = EMIT | {"translate::front", "facts"}
FRONT_ENCODER_TYPES = {"Float", "Logic", "Narrowing", "Permute", "Same", "ShiftImm"}
RULES = {
    "encode": set(),
    "asm": {"encode"},
    "cache": set(),
    "jit_map": set(),
    "policy": set(),
    "runtime": {"asm", "encode"},
    "facts": EMIT,
    "translate::front": {"encode"},
    "translate::context": {"translate::front"},
    "translate::lower": LOWER,
    "translate::jit": LOWER | {"translate::lower", "translate::context"},
    "translate::opt": LOWER | {"translate::lower", "translate::context"},
    "native::store": {"cache", "encode", "facts", "runtime", "translate::front", "translate::lower"},
    "native::diagnostics": {"runtime"},
    "native::compile::workers": set(),
    "native::compile": {"native::compile::workers", "translate::jit", "translate::opt", "translate::front", "translate::lower", "facts"},
    "native::plan": {"native::store", "native::compile", "facts"},
    "native::offload": {"native::diagnostics", "native::store", "native::plan", "runtime", "translate::opt"},
    "cpu": {"executor"},
}
RULES["native::run"] = set(RULES) - {"cpu"}
RULES["executor"] = RULES["native::run"] | {"native::run"}
# A long-mode worker can build immutable units but cannot see the owner's
# cache. Only the owner may publish a build, link an exit or retire an entry.
AMD64 = "executor::amd64"
CONTRACT = f"{AMD64}::contract"
PLAN = f"{AMD64}::plan"
CODEGEN = f"{AMD64}::lower"
FAULT = f"{AMD64}::fault"
COMPILER = f"{AMD64}::compile"
SSA = f"{AMD64}::ssa"
OFFLOAD = f"{AMD64}::offload"
STORE = f"{AMD64}::store"
KERNELS = f"{AMD64}::kernels"
RULES.update({
    CONTRACT: set(),
    PLAN: set(),
    FAULT: {CODEGEN},
    CODEGEN: {CONTRACT, "asm", "encode", "translate::front", "translate::lower"},
    KERNELS: {CODEGEN, "translate::front", "asm", "encode"},
    OFFLOAD: {CODEGEN, PLAN, "translate::front", "translate::lower"},
    SSA: {CODEGEN, FAULT, PLAN, "asm", "translate::front", "translate::lower", "translate::opt"},
    COMPILER: {CODEGEN, KERNELS, SSA, OFFLOAD, "translate::front", "native::compile::workers"},
    STORE: {CONTRACT, CODEGEN, FAULT, PLAN, COMPILER, KERNELS, SSA, OFFLOAD, "cache", "encode", "translate::front"},
    AMD64: {CONTRACT, STORE},
})
RULES["cpu"].add(AMD64)
# lib.rs exposes the crate's public entry points.
RULES["lib"] = {"cache", "cpu", "executor", AMD64, CONTRACT}
# The translation root exposes its public types from their owning modules.
RULES["translate"] = {"translate::front", "translate::jit", "translate::lower"}

# Longest matching Rust module path wins. Files below the same role are
# implementation details of that role.
ROLES = {tuple(role.split("::")): role for role in RULES if role != "lib"}
ROLES.update({
    ("native",): "native::run",
    ("executor", "amd64", "ShadowReturn"): CONTRACT,
    ("executor", "amd64", "Prepared"): CONTRACT,
    ("executor", "amd64", "dataflow"): KERNELS,
    **{("executor", "amd64", name): CODEGEN for name in (
        "abi", "address", "flags", "fp", "integer", "memory", "packed",
        "shadow", "strings", "tier1", "tier2",
    )},
})

# A64A-DEP-1. Each side must use the shared implementation in production.
# Merely importing it, or exercising it only in a test, does not count.
SHARED = {
    "policy::tier1::Heat": ("native::plan", PLAN),
    "policy::region::Budget": ("translate::front::trace", f"{AMD64}::tier1"),
    "cache::links::Links": ("native::store", f"{STORE}::links"),
    "native::compile::workers::channel": ("native::compile::pool", COMPILER),
    "translate::opt::back::alloc::allocate": ("translate::opt::back", "translate::opt::back::amd64"),
}


# (Current file, disallowed dependency or parent glob). Delete an entry
# in the same change that removes its last occurrence.
TRANSITIONAL: set[tuple[str, str]] = {
    # Existing test assemblies and reference interpreters.
    ("translate/front/decode.rs", "adv_cpu_core::interpreter (tests)"),
    ("executor.rs", "iced_x86 (tests)"),
    ("executor/differential.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/channels.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/helper_gaps.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/loop_units.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/native_forms.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/pixel_loops.rs", "iced_x86 (tests)"),
    ("executor/differential/native_instructions/x87_wide.rs", "iced_x86 (tests)"),
    ("executor/differential/resident.rs", "iced_x86 (tests)"),
    ("executor/host_call_tests.rs", "iced_x86 (tests)"),
    ("native/offload.rs", "iced_x86 (tests)"),
    ("translate/jit/body.rs", "iced_x86 (tests)"),
    ("translate/opt/computation.rs", "iced_x86 (tests)"),
    ("translate/jit/integer.rs", "iced_x86 (tests)"),
    ("translate/opt/front/tests.rs", "adv_cpu_core::interpreter (tests)"),
    ("translate/opt/front/tests.rs", "iced_x86 (tests)"),
    ("translate/jit/parts.rs", "iced_x86 (tests)"),
    ("translate/jit/residency.rs", "iced_x86 (tests)"),
    ("translate/jit/simd.rs", "iced_x86 (tests)"),
    ("translate/jit/strings.rs", "iced_x86 (tests)"),
    ("translate/jit/tests.rs", "adv_cpu_core::interpreter (tests)"),
    ("translate/jit/tests.rs", "iced_x86 (tests)"),
    ("translate/jit/tests/opt_back/inline.rs", "adv_cpu_core::interpreter (tests)"),
    ("translate/jit/x87.rs", "iced_x86 (tests)"),
}

INTERPRETER_FORM = re.compile(r"\bself\.helper(?:_for)?\([^;]+\); // transitional interpreter form: ([\w-]+)$", re.M)

TOKEN = re.compile(
    r'(?P<comment>//[^\n]*|/\*)'
    r'|(?P<literal>[bc]?r(?P<hashes>\#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"|'
    r"'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\\n])'"
    r')|::|\w+|[^\s]',
    re.DOTALL,
)
BLOCK_COMMENT = re.compile(r"/\*|\*/")
CLOSE = {"(": ")", "[": "]", "{": "}"}


def lex(source: str) -> tuple[list[str], list[int]]:
    tokens, lines = [], []
    newlines = [match.start() for match in re.finditer("\n", source)]
    end = 0
    while match := TOKEN.search(source, end):
        end = match.end()
        if match.group() == "/*":
            depth = 1
            for delimiter in BLOCK_COMMENT.finditer(source, match.end()):
                depth += 1 if delimiter.group() == "/*" else -1
                if depth == 0:
                    end = delimiter.end()
                    break
            continue
        if match.group("comment"):
            continue
        tokens.append('""' if match.group("literal") else match.group())
        lines.append(bisect_right(newlines, match.start()) + 1)
    return tokens, lines


def delimiters(tokens: list[str]) -> dict[int, int]:
    stack = []
    ends = {}
    for i, token in enumerate(tokens):
        if token in CLOSE:
            stack.append(i)
        elif token in CLOSE.values():
            start = stack.pop()
            ends[start] = i
    return ends


def cfg_without_test(tokens: list[str], ends: dict[int, int],
                     start: int, end: int) -> bool | None:
    """Evaluate a cfg predicate with test=false and other flags unknown."""
    if tokens[start:end] == ["test"]:
        return False
    name = tokens[start]
    if name not in {"all", "any", "not"} or tokens[start + 1] != "(":
        return None
    values = []
    i = start + 2
    while i < end - 1:
        stop = i
        while stop < end - 1 and tokens[stop] != ",":
            stop = ends.get(stop, stop) + 1
        values.append(cfg_without_test(tokens, ends, i, stop))
        i = stop + 1
    if name == "not":
        return None if values[0] is None else not values[0]
    if name == "all":
        return False if False in values else None if None in values else True
    return True if True in values else None if None in values else False


def _use_tree_entries(
    tokens: list[str],
    i: int,
    prefix: tuple[str, ...],
    is_absolute: bool,
) -> tuple[list[tuple[tuple[str, ...], str | None, bool]], int]:
    """Flatten Rust's grouped import tree into (path, local_binding, is_absolute) tuples."""
    path = list(prefix)
    if not prefix and tokens[i] == "::":
        is_absolute = True
        i += 1
    while tokens[i] != "{":
        path.append(tokens[i])
        i += 1
        if tokens[i] != "::":
            alias = None
            if tokens[i] == "as":
                alias = tokens[i + 1]
                i += 2
            full = tuple(path)
            if full and full[-1] == "self":
                full = full[:-1]
                binding = None if alias == "_" else (alias or (full[-1] if full else None))
            elif full and full[-1] == "*":
                binding = None
            else:
                binding = None if alias == "_" else (alias or (full[-1] if full else None))
            return [(full, binding, is_absolute)], i
        i += 1
    i += 1
    entries = []
    while tokens[i] != "}":
        children, i = _use_tree_entries(tokens, i, tuple(path), is_absolute)
        entries.extend(children)
        if tokens[i] == ",":
            i += 1
    return entries, i + 1


def use_tree_aliases(tokens: list[str], i: int) -> tuple[list[tuple[tuple[str, ...], str | None, bool]], int]:
    return _use_tree_entries(tokens, i, (), False)


def external(path: tuple[str, ...]) -> str | None:
    if path[0] == "iced_x86":
        return "iced_x86"
    if path[:2] in {("adv_cpu_core", "interpreter"), ("crate", "interpreter")}:
        return "adv_cpu_core::interpreter"
    return None


def inspect(source: str, module: tuple[str, ...], *, dx=False, shared=()):
    """Collect imports and qualified paths with their module and test scopes."""
    tokens, lines = lex(source)
    ends = delimiters(tokens)
    imports, test_modules, declarations = [], set(), []
    # Lexical block aliases: each `{ ... }` block
    # pushes a child scope inheriting its parent's aliases without mutating it,
    # and `mod name { ... }` begins an isolated module alias scope.
    block_aliases: list[dict[str, tuple[tuple[str, ...], bool]]] = [{}]
    block_parent: list[int | None] = [None]
    references = []

    def new_block(parent: int | None) -> int:
        block_id = len(block_aliases)
        block_aliases.append({})
        block_parent.append(parent)
        return block_id

    def walk(start: int, end: int, scope: tuple[str, ...], in_test: bool, block_id: int) -> None:
        only_test = False
        i = start
        while i < end:
            token = tokens[i]
            if token == "#" and tokens[i + 1] == "[":
                bracket = ends[i + 1]
                if tokens[i + 2:i + 4] == ["cfg", "("]:
                    only_test |= cfg_without_test(tokens, ends, i + 4, bracket - 1) is False
                elif tokens[i + 2:bracket] == ["test"]:
                    only_test = True
                i = bracket + 1
                continue
            if token == "mod" and tokens[i + 2] in {"{", ";"}:
                name = scope + (tokens[i + 1],)
                if not (in_test or only_test):
                    declarations.append((token, name, lines[i]))
                if tokens[i + 2] == "{":
                    stop = ends[i + 2]
                    walk(i + 3, stop, name, in_test or only_test, new_block(None))
                    i = stop
                else:
                    if in_test or only_test:
                        test_modules.add(name)
                    i += 2
                only_test = False
            elif (token == "const" and not (in_test or only_test)
                  and tokens[i + 2:i + 3] == [":"] and tokens[i + 3] != "Self"):
                declarations.append((token, scope + (tokens[i + 1],), lines[i]))
            elif token == "use" and tokens[i + 1] != "<":
                entries, stop = use_tree_aliases(tokens, i + 1)
                for path, binding, is_absolute in entries:
                    imports.append((scope, block_id, path, i, in_test or only_test, is_absolute))
                    if binding and path:
                        block_aliases[block_id][binding] = (path, is_absolute)
                i = stop
                only_test = False
            elif token == "pub" and tokens[i + 1:i + 3] == ["(", "in"]:
                # Visibility restrictions name ancestors without depending on them.
                i = ends[i + 1]
            elif token in CLOSE:
                stop = ends[i]
                child_block = new_block(block_id) if token == "{" else block_id
                walk(i + 1, stop, scope, in_test or only_test, child_block)
                i = stop
                if token == "{":
                    only_test = False
            elif token in {";", ","}:
                only_test = False
            elif (
                token.isidentifier()
                and i + 2 < end
                and tokens[i + 1] == "::"
                and tokens[i + 2].isidentifier()
                and (i == start or tokens[i - 1] != ".")
            ):
                absolute = i > start and tokens[i - 1] == "::"
                j = i + 2
                while j + 2 < end and tokens[j + 1] == "::" and tokens[j + 2].isidentifier():
                    j += 2
                path = tuple(tokens[i:j + 1:2])
                imports.append((scope, block_id, path, i, in_test or only_test, absolute))
                i = j
            elif shared and token.isidentifier() and not (in_test or only_test):
                # Bare type names and direct calls can use a local alias.
                if tokens[i + 1:i + 2] in (["<"], ["("]) or (i > start and tokens[i - 1] == ":"):
                    references.append((scope, block_id, i))
            i += 1

    walk(0, len(tokens), module, False, 0)
    paths = []
    for scope, block_id, i in references:
        path, absolute = resolve_alias((tokens[i],), False, block_id, block_aliases, block_parent)
        if import_path(scope, path) in shared:
            paths.append((scope, path, lines[i], False, absolute, False))
    for scope, block_id, path, i, in_test, absolute in imports:
        if not dx:
            path, absolute = resolve_alias(path, absolute, block_id, block_aliases, block_parent)
        if path:
            paths.append((scope, path, lines[i], in_test, absolute, tokens[i] == "use"))
    return paths, test_modules, declarations


def module_path(file: str) -> tuple[str, ...]:
    path = Path(file).with_suffix("").parts
    return path[:-1] if path[-1] in {"lib", "mod"} else path


def role(module: tuple[str, ...]) -> str | None:
    for length in range(len(module), 0, -1):
        if name := ROLES.get(module[:length]):
            return name
    return "lib" if not module else None


def import_path(scope: tuple[str, ...], path: tuple[str, ...]) -> tuple[str, ...]:
    if path[0] == "crate":
        return path[1:]
    if path[0] == "self":
        return scope + path[1:]
    if path[0] == "super":
        parents = 0
        while parents < len(path) and path[parents] == "super":
            parents += 1
        return scope[:-parents] + path[parents:]
    return scope + path


def disallowed(source: str, scope: tuple[str, ...], path: tuple[str, ...],
               in_test: bool, is_import: bool) -> str | None:
    if dep := external(path):
        if dep == "iced_x86":
            allowed = source == "translate::front"
        else:
            allowed = source in {"executor", "native::offload"}
        return None if allowed else dep + (" (tests)" if in_test else "")
    if in_test:
        return None
    if source in {PLAN, "policy"} and path[0].startswith("adv_"):
        return path[0]
    if source == "native::plan" and path[0] == "adv_cpu_core":
        if path[1:2] == ("backend",):
            if len(path) < 3 or path[2] not in {"Completion", "OfferGate", "Pace", "host_tick_hz"}:
                return "::".join(path[:3])
        elif path[1:] != ("PROCESSORS",):
            return "::".join(path[:2])
    target = import_path(scope, path)
    # lib.rs exposes these dispatch types both directly and via its amd64 facade.
    if target[:1] == ("amd64",):
        target = ("executor", *target)
    elif target[:1] in {("Amd64Executor",), ("Amd64Cpu",)}:
        target = ("executor", "amd64", *target)
    if source == FAULT and target == ("cache", "CHUNK"):
        return None
    if source in {"cache", "policy", "native::compile::workers", "translate::front",
                  "translate::context", "translate::opt", "translate::lower"}:
        # Selected front ends and backends may depend on shared algorithms.
        # A shared algorithm must not select a guest implementation.
        if not arch_of(scope) and (arch := arch_of(target)):
            return f"{arch} implementation"
    if source == "translate::front" and target[:1] == ("encode",):
        # Expressions can name variants such as Same::Add. Import only the type.
        if len(target) < 2 or target[1] not in FRONT_ENCODER_TYPES or (is_import and len(target) != 2):
            return "encode (operation types only)"
    if path[-1] == "*" and len(target) <= len(scope) and scope[:len(target) - 1] == target[:-1]:
        return f"parent glob {'::'.join(('crate', *target))}"
    # The longest role prefix also covers inline modules and items in a parent.
    dest = role(target) if target else None
    if (not dest and source in {PLAN, "native::plan", "policy"}
            and path[0] in {"crate", "super", "self"} and target
            and not (source == "native::plan" and target[0] == "ExecutionContext")):
        return "::".join(target[:2])
    if dest == "jit_map":
        return dest if source in {PLAN, "native::plan", "policy"} else None
    if dest and dest not in {source, "policy"} and dest not in RULES[source]:
        return dest
    return None


def violations(sources: dict[str, str], transitional=TRANSITIONAL, *, shared=None) -> list[str]:
    required: dict[tuple[str, ...], set[tuple[str, ...]]] = {}
    for item, users in (shared or {}).items():
        for user in users:
            required.setdefault(tuple(user.split("::")), set()).add(tuple(item.split("::")))
    parsed = {}
    for file, text in sources.items():
        module = module_path(file)
        parsed[file] = inspect(text, module, shared=required.get(module, ()))
    tests = set().union(*(modules for _, modules, _ in parsed.values()))
    # An emulator test can load the same module as a native production build.
    tests.difference_update(path for _, _, items in parsed.values()
                            for kind, path, _ in items if kind == "mod")
    prices = {path[-1] for _, _, items in parsed.values() for kind, path, _ in items
              if kind == "const" and path[0] == "policy"}
    found: dict[tuple[str, str, str], int] = {}
    errors = []
    for file, (imports, _, declarations) in parsed.items():
        module = module_path(file)
        test_file = any(module[:len(test)] == test for test in tests)
        source = role(module) or "test"
        if source == "test" and not test_file:
            errors.append(f"{file}: no module role in tools/layering/check_modules.py")
            continue
        if not test_file:
            for kind, path, line in declarations:
                if kind == "mod" and path[:-1] == ("executor", "amd64") and path not in ROLES:
                    errors.append(f"{file}:{line}: no module role for {'::'.join(path)}")
                # Reserve policy names in the execution owners and trace builders.
                # Encoder and layout modules can have unrelated names such as WINDOW.
                if (kind == "const" and path[-1] in prices
                        and (path[0] in {"executor", "native"} or path[:2] == ("translate", "front"))):
                    errors.append(f"{file}:{line}: {path[-1]} already belongs to policy")
        for match in INTERPRETER_FORM.finditer(sources[file]):
            line = sources[file].count("\n", 0, match.start()) + 1
            found[(file, source, f"interpreter form {match[1]}")] = line
        for scope, path, line, in_test, _, is_import in imports:
            owner = role(scope) or source
            if not (in_test or test_file or is_import) and scope in required:
                target = import_path(scope, path)
                required[scope].difference_update(target[:i] for i in range(1, len(target) + 1))
            if dep := disallowed(owner, scope, path, in_test or test_file, is_import):
                found.setdefault((file, owner, dep), line)
    for scope, missing in required.items():
        for item in missing:
            errors.append(f"{'::'.join(scope)} must use {'::'.join(item)} in production")
    for (file, owner, dep), line in found.items():
        if (file, dep) not in transitional:
            errors.append(f"{file}:{line}: {owner} -> {dep}: disallowed")
    for file, dep in transitional - {(file, dep) for file, _, dep in found}:
        errors.append(f"{file} -> {dep}: transitional edge is gone; drop it")
    return sorted(errors)


def dx_violations(sources: dict[str, str]) -> list[str]:
    errors = set()
    for file, source in sources.items():
        module = module_path(file)
        if not module or module[0] not in DX_SHARED:
            continue
        imports, _, _ = inspect(source, module, dx=True)
        for scope, path, line, _, _, _ in imports:
            if path[0] == "adv_dx":
                path = ("crate", *path[1:])
            target = import_path(scope, path)
            if target and target[0] in DX_FRONTS | {"*"}:
                errors.add(f"{file}:{line}: {module[0]} -> {target[0]}: disallowed")
    return sorted(errors)


def crate_arch(crate_name: str | None) -> str | None:
    if not crate_name:
        return None
    parts = crate_name.replace("-", "_").split("_")
    for arch in ARCH_SUBMODULES:
        if arch in parts:
            return arch
    return None


def arch_of(scope: tuple[str, ...], crate_name: str | None = None) -> str | None:
    for part in reversed(scope):
        if part in ARCH_SUBMODULES:
            return part
    return crate_arch(crate_name)


def lookup_alias(
    head: str,
    block_id: int,
    block_aliases: list[dict[str, tuple[tuple[str, ...], bool]]],
    block_parent: list[int | None],
) -> tuple[int, tuple[str, ...], bool] | None:
    cur: int | None = block_id
    while cur is not None:
        if head in block_aliases[cur]:
            target, target_abs = block_aliases[cur][head]
            return cur, target, target_abs
        cur = block_parent[cur]
    return None


def resolve_alias(
    path: tuple[str, ...],
    is_absolute: bool,
    block_id: int,
    block_aliases: list[dict[str, tuple[tuple[str, ...], bool]]],
    block_parent: list[int | None],
) -> tuple[tuple[str, ...], bool]:
    current = path
    absolute = is_absolute
    cur_block = block_id
    seen: set[tuple[int, str]] = set()
    for _ in range(16):
        if absolute or not current:
            break
        head = current[0]
        if head in {"crate", "self", "super"}:
            break
        found = lookup_alias(head, cur_block, block_aliases, block_parent)
        if found is None:
            break
        found_block, target, target_abs = found
        if (found_block, head) in seen or target == current:
            break
        seen.add((found_block, head))
        current = target + current[1:]
        absolute = target_abs
        cur_block = found_block
    return current, absolute


def arch_violations(sources: dict[str, str], crate_name: str | None = None) -> list[str]:
    """Ensure x86 and amd64 arch-specific submodules and crates never cross-import each other."""
    crate_ident = crate_name.replace("-", "_") if crate_name else None
    errors = set()
    for file, source in sources.items():
        module = module_path(file)
        imports, _, _ = inspect(source, module)
        for scope, resolved, line, _, resolved_abs, _ in imports:
            src_arch = arch_of(scope, crate_name)
            if src_arch is None:
                continue
            other_arch = "amd64" if src_arch == "x86" else "x86"
            head = resolved[0]
            if not resolved_abs and head in {"crate", "self", "super"}:
                target = import_path(scope, resolved)
            elif crate_ident and head == crate_ident:
                target = resolved[1:]
            elif head.startswith("adv_"):
                if other_arch in head.split("_"):
                    errors.add(f"{file}:{line}: {src_arch} -> {other_arch}: cross-arch import disallowed")
                    continue
                target = resolved[1:]
            elif not resolved_abs and head == other_arch:
                target = resolved
            else:
                continue
            if other_arch in target:
                errors.add(f"{file}:{line}: {src_arch} -> {other_arch}: cross-arch import disallowed")
    return sorted(errors)


def added_exceptions(previous: str, current=TRANSITIONAL) -> list[str]:
    """Read the base revision's literal without running its code."""
    for node in ast.parse(previous).body:
        if (isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name)
                and node.target.id == "TRANSITIONAL"):
            old = ast.literal_eval(node.value)
            return [f"{file} -> {dep}: new transitional edge" for file, dep in sorted(current - old)]
    raise ValueError("Missing TRANSITIONAL declaration in base revision")


def git(*args: str) -> str:
    env = {k: v for k, v in os.environ.items() if k not in ("GIT_DIR", "GIT_WORK_TREE")}
    return subprocess.check_output(["git", *args], cwd=SRCDIR, env=env, encoding="utf-8")


def a64_sources(staged: bool) -> dict[str, str]:
    if not staged:
        return {path.relative_to(SRCDIR).as_posix(): path.read_text(encoding="utf-8")
                for path in SRCDIR.rglob("*.rs")}
    # Only partially staged files need a separate read from the index.
    dirty = set(git("diff", "--relative", "--name-only", "--no-renames", "-z", "--", "*.rs").split("\0"))
    return {name: git("show", f":./{name}") if name in dirty else (SRCDIR / name).read_text(encoding="utf-8")
            for name in git("ls-files", "-z", "--", "*.rs").split("\0") if name}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--staged", action="store_true", help="check the staged A64 sources")
    parser.add_argument("--base", help="revision whose transitional edges may remain")
    args = parser.parse_args()
    sources = a64_sources(args.staged)
    errors = violations(sources, shared=SHARED)
    if args.base:
        errors.extend(added_exceptions(git("show", f"{args.base}:tools/layering/check_modules.py")))
    for error in errors:
        print(error)
    print("a64 module dependencies:", "FAILED" if errors else "ok")
    dx_sources = {path.relative_to(DX_SRC).as_posix(): path.read_text(encoding="utf-8")
                  for path in DX_SRC.rglob("*.rs")}
    dx_errors = dx_violations(dx_sources)
    for error in dx_errors:
        print(error)
    print("adv-dx module dependencies:", "FAILED" if dx_errors else "ok")
    crates_dir = SRCDIR.parent.parent
    arch_errors = []
    for crate_dir in sorted(crates_dir.iterdir()):
        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue
        crate_sources = sources if src_dir == SRCDIR else {
            path.relative_to(src_dir).as_posix(): path.read_text(encoding="utf-8")
            for path in src_dir.rglob("*.rs")
        }
        for error in arch_violations(crate_sources, crate_name=crate_dir.name):
            arch_errors.append(f"{crate_dir.name}/src/{error}")
    for error in arch_errors:
        print(error)
    print("arch module isolation:", "FAILED" if arch_errors else "ok")
    return int(bool(errors or dx_errors or arch_errors))


if __name__ == "__main__":
    sys.exit(main())
