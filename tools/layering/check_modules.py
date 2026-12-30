#!/usr/bin/env python3
"""Check Rust module dependencies for adv-cpu-a64, adv-dx, and x86/amd64 arch isolation."""

from __future__ import annotations

from bisect import bisect_right
from pathlib import Path
import re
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
    "translate::lower": LOWER,
    "translate::jit": LOWER | {"translate::lower"},
    "translate::opt": LOWER | {"translate::lower"},
    "native::store": {"cache", "encode", "facts", "runtime", "translate::front", "translate::lower"},
    "native::compile": {"translate::jit", "translate::opt", "translate::front", "translate::lower", "facts"},
    "native::plan": {"native::store", "native::compile", "facts"},
    "native::offload": {"native::store", "native::plan", "runtime", "translate::opt"},
    "cpu": {"executor"},
}
RULES["native::run"] = set(RULES) - {"cpu"}
RULES["executor"] = RULES["native::run"]
# lib.rs exposes the crate's public entry points.
RULES["lib"] = {"cache", "cpu", "executor"}
# The translation root exposes its public types from their owning modules.
RULES["translate"] = {"translate::front", "translate::jit", "translate::lower"}

# Longest matching Rust module path wins. Files below the same role are
# implementation details of that role.
ROLES = {tuple(role.split("::")): role for role in RULES if role != "lib"}
ROLES.update({
    ("native",): "native::run",
})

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


def use_tree(tokens: list[str], i: int) -> tuple[list[tuple[str, ...]], int]:
    """Flatten Rust's grouped import tree into its individual paths."""
    entries, stop = use_tree_aliases(tokens, i)
    return [path for path, _, _ in entries], stop


def external(path: tuple[str, ...]) -> str | None:
    if path[0] == "iced_x86":
        return "iced_x86"
    if path[:2] in {("adv_cpu_core", "interpreter"), ("crate", "interpreter")}:
        return "adv_cpu_core::interpreter"
    return None


def inspect(source: str, module: tuple[str, ...], *, dx=False, arch=False):
    """Collect imports, qualified external paths and test scopes."""
    tokens, lines = lex(source)
    ends = delimiters(tokens)
    imports, external_paths, test_modules = [], [], set()
    # Lexical block alias stack/tree for arch isolation: each `{ ... }` block
    # pushes a child scope inheriting its parent's aliases without mutating it,
    # and `mod name { ... }` begins an isolated module alias scope.
    block_aliases: list[dict[str, tuple[tuple[str, ...], bool]]] = [{}]
    block_parent: list[int | None] = [None]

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
                if tokens[i + 2] == "{":
                    stop = ends[i + 2]
                    mod_block = new_block(None) if arch else block_id
                    walk(i + 3, stop, name, in_test or only_test, mod_block)
                    i = stop
                else:
                    if in_test or only_test:
                        test_modules.add(name)
                    i += 2
                only_test = False
            elif token == "use" and tokens[i + 1] != "<":
                if arch:
                    entries, stop = use_tree_aliases(tokens, i + 1)
                    scope_aliases = block_aliases[block_id]
                    for path, binding, is_absolute in entries:
                        imports.append((scope, block_id, path, lines[i], in_test or only_test, is_absolute))
                        if binding and path:
                            scope_aliases[binding] = (path, is_absolute)
                else:
                    paths, stop = use_tree(tokens, i + 1)
                    imports.extend((scope, path, lines[i], in_test or only_test) for path in paths)
                i = stop
                only_test = False
            elif token == "{":
                stop = ends[i]
                child_block = new_block(block_id) if arch else block_id
                walk(i + 1, stop, scope, in_test or only_test, child_block)
                i = stop
                only_test = False
            elif token in {";", ","}:
                only_test = False
            elif dx and token in {"crate", "super", "adv_dx"} and tokens[i + 1:i + 2] == ["::"]:
                path = ["crate" if token == "adv_dx" else token]
                j = i + 2
                while tokens[j + 1:j + 2] == ["::"]:
                    path.append(tokens[j])
                    j += 2
                imports.append((scope, tuple(path + [tokens[j]]), lines[i], in_test))
                i = j
            elif (
                arch
                and token == "::"
                and i + 2 < end
                and tokens[i + 1].isidentifier()
                and tokens[i + 2] == "::"
                and (i == start or tokens[i - 1] not in {"::", "."})
            ):
                path = [tokens[i + 1]]
                j = i + 3
                last_consumed = i + 1
                while j < end and tokens[j] != "<":
                    if not tokens[j].isidentifier() and tokens[j] != "*":
                        break
                    path.append(tokens[j])
                    last_consumed = j
                    if j + 1 < end and tokens[j + 1] == "::":
                        j += 2
                        continue
                    break
                imports.append((scope, block_id, tuple(path), lines[i], in_test, True))
                i = last_consumed
            elif (
                arch
                and token.isidentifier()
                and tokens[i + 1:i + 2] == ["::"]
                and tokens[i + 2:i + 3] != ["<"]
                and (i == start or tokens[i - 1] not in {"::", "."})
            ):
                path = [token]
                j = i + 2
                last_consumed = i
                while j < end and tokens[j] != "<":
                    if not tokens[j].isidentifier() and tokens[j] != "*":
                        break
                    path.append(tokens[j])
                    last_consumed = j
                    if j + 1 < end and tokens[j + 1] == "::":
                        j += 2
                        continue
                    break
                imports.append((scope, block_id, tuple(path), lines[i], in_test, False))
                i = last_consumed
            elif tokens[i:i + 4] == ["crate", "::", "encode", "::"]:
                if role(module) == "translate::front":
                    imports.append((scope, ("crate", "encode", tokens[i + 4]), lines[i], in_test))
            elif tokens[i + 1:i + 2] == ["::"]:
                if dep := external(tuple(tokens[i:i + 3:2])):
                    external_paths.append((dep, lines[i], in_test or only_test))
            i += 1

    walk(0, len(tokens), module, False, 0)
    if arch:
        return imports, block_aliases, block_parent
    return imports, external_paths, test_modules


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
               modules: set[tuple[str, ...]], in_test: bool) -> str | None:
    if dep := external(path):
        if dep == "iced_x86":
            allowed = source == "translate::front"
        else:
            allowed = source in {"executor", "native::offload"}
        return None if allowed else dep + (" (tests)" if in_test else "")
    if in_test:
        return None
    target = import_path(scope, path)
    if source == "translate::front" and target[:1] == ("encode",):
        if len(target) != 2 or target[1] not in FRONT_ENCODER_TYPES:
            return "encode (operation types only)"
    if path[-1] == "*" and len(target) <= len(scope) and scope[:len(target) - 1] == target[:-1]:
        return f"parent glob {'::'.join(('crate', *target))}"
    for length in range(len(target), 0, -1):
        if target[:length] in modules:
            dest = role(target[:length])
            if dest and dest != source and dest not in {"jit_map", "policy"} and dest not in RULES[source]:
                return dest
            break
    return None


def violations(sources: dict[str, str], transitional=TRANSITIONAL) -> list[str]:
    modules = {module_path(file) for file in sources}
    parsed = {file: inspect(text, module_path(file)) for file, text in sources.items()}
    tests = set().union(*(result[2] for result in parsed.values()))
    found: dict[tuple[str, str], int] = {}
    errors = []
    for file, (imports, external_paths, _) in parsed.items():
        module = module_path(file)
        test_file = any(module[:len(test)] == test for test in tests)
        source = role(module) or "test"
        if source == "test" and not test_file:
            errors.append(f"{file}: no module role in tools/layering/check_modules.py")
            continue
        for match in INTERPRETER_FORM.finditer(sources[file]):
            found[(file, f"interpreter form {match[1]}")] = sources[file].count("\n", 0, match.start()) + 1
        for scope, path, line, in_test in imports:
            if dep := disallowed(source, scope, path, modules, in_test or test_file):
                found.setdefault((file, dep), line)
        for dep, line, in_test in external_paths:
            path = tuple(dep.split("::"))
            if dep := disallowed(source, module, path, modules, in_test or test_file):
                found.setdefault((file, dep), line)
    for (file, dep), line in found.items():
        if (file, dep) not in transitional:
            errors.append(f"{file}:{line}: {role(module_path(file)) or 'test'} -> {dep}: disallowed")
    for file, dep in transitional - found.keys():
        errors.append(f"{file} -> {dep}: transitional edge is gone; drop it")
    return sorted(errors)


def dx_violations(sources: dict[str, str]) -> list[str]:
    errors = set()
    for file, source in sources.items():
        module = module_path(file)
        if not module or module[0] not in DX_SHARED:
            continue
        imports, _, _ = inspect(source, module, dx=True)
        for scope, path, line, _ in imports:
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
        imports, block_aliases, block_parent = inspect(source, module, arch=True)
        for scope, block_id, path, line, _, is_absolute in imports:
            src_arch = arch_of(scope, crate_name)
            if src_arch is None or not path:
                continue
            other_arch = "amd64" if src_arch == "x86" else "x86"
            resolved, resolved_abs = resolve_alias(
                path, is_absolute, block_id, block_aliases, block_parent
            )
            if not resolved:
                continue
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


def main() -> int:
    sources = {path.relative_to(SRCDIR).as_posix(): path.read_text(encoding="utf-8")
               for path in SRCDIR.rglob("*.rs")}
    errors = violations(sources)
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
        crate_sources = {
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
