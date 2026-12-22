#!/usr/bin/env python3
"""Interactive debugger for a running Hitode session (adv-run --debug, or the
launcher / adv-run started with ADV_DEBUG=1; on Android, `adb shell setprop
debug.hitode.debug 1` before starting the game, then --adb).

Usage:
  python3 tools/debug/hitode_debug.py list
  python3 tools/debug/hitode_debug.py [--pid PID | --socket PATH | --adb] [COMMAND ...]
  python3 tools/debug/hitode_debug.py --snapshot FILE tl|prof|speed|analyze [OPTIONS]

Without COMMAND it opens a prompt. Session commands (see `help`) go to the
runner as they are; these are shaped here:
  tl [SECONDS] [--gap MS]   frame gaps of the timeline, busy or waiting
  prof [SECONDS] [--slice MS] [--mark N] [--window S] [--range A:B]
                            sampled execution thread by slice, hottest guest
                            units (module+offset) and host functions
  speed [SECONDS] [--range A:B | --marks A:B | --frame N]
                            sample shares, retired instructions, ns/inst, MIPS
                            and hottest guest units by execution form
  damage on|off            show or hide GPU damage tints
  observe on|off            record every host call for `calls` and `boundary`;
                            stops direct bodies and computation while on
  boundary [reset]          native body host work and tail calls
  d3d9 [reset|frame [2]]    D3D9 counts, or a trace of one or two consecutive frames
                            whole surfaces changed, flushes by reason; `frame`
                            captures the next frame's commands (run it twice)
  snap [LABEL], pull [NAME] save a snapshot under target/investigations/debug
  analyze [--gap MS]        snapshot now and explain each stall in it
  watch [--gap MS]          pull, save and analyze every new snapshot until
                            the session ends; reports go to stdout and
                            target/investigations/debug/<pid>-analysis.txt
Alt+Shift+F12 in the game window marks the moment and keeps a snapshot; a
busy frame gap of 250 ms or more keeps one by itself 2 s later. `snaps`
lists them and `pull` fetches one; `--snapshot` runs `tl`, `prof`, `speed` and
`analyze` over a pulled snapshot after the session has ended. Output stays local: snapshots hold
game text and must not enter the repository.
"""

import argparse
from collections import Counter, defaultdict
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
OUTPUT = ROOT / "target" / "investigations" / "debug"


def socket_dir():
    return Path(tempfile.gettempdir()) / "hitode-debug"


class Session:
    def __init__(self, path=None, port=None, timeout=None):
        """A local socket path, or a TCP port that adb forwards to an
        Android session."""
        self.path = path
        if port is None:
            self.pid = int(path.name.split("-")[0])
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(timeout)
            self.sock.connect(str(path))
        else:
            self.sock = socket.create_connection(("127.0.0.1", port), timeout)
        self.reader = self.sock.makefile("r", encoding="utf-8")
        self.next_id = 0
        if port is not None:
            try:
                self.info = self.read_info()
                self.pid = int(self.info.get("pid", 0))
            except Exception:
                self.reader.close()
                self.sock.close()
                raise

    def read_info(self):
        return dict(line.split("=", 1) for line in self.text("info").splitlines() if "=" in line)

    def ask(self, line):
        """(ok, text) for one request line."""
        self.next_id += 1
        self.sock.sendall(f"{self.next_id} {line}\n".encode())
        reply = self.reader.readline()
        if not reply:
            raise ConnectionError("the session closed the connection")
        reply = json.loads(reply)
        return reply["ok"], reply["text"]

    def text(self, line):
        ok, text = self.ask(line)
        if not ok:
            raise RuntimeError(text)
        return text


class Snapshot:
    """A pulled snapshot answering client report requests."""

    SECTIONS = {"timeline": "timeline (last 30 s)", "samples": "samples (last 30 s)",
                "hot": "hot instructions (last 30 s)",
                "retirement": "retirement (last 30 s)",
                "modules": "modules", "marks": "marks", "info": "info",
                "boundary": "boundary (since previous snapshot)"}

    def __init__(self, path=None, text=None):
        self.sections, title = {}, None
        text = path.read_text(encoding="utf-8") if text is None else text
        for line in text.splitlines():
            if line.startswith("== "):
                title = line[3:]
                self.sections[title] = []
            elif title is not None:
                self.sections[title].append(line)
        self.info = dict(line.split("=", 1) for line in self.sections.get("info", []) if "=" in line)
        self.pid = int(self.info.get("pid", 0))

    def text(self, line):
        title = self.SECTIONS.get(line.split()[0])
        if title not in self.sections:
            raise RuntimeError(f"the snapshot has no {title or line!r} section")
        return "\n".join(self.sections[title])


def sessions():
    """(path, alive) for every socket, newest first."""
    if os.name == "nt":
        return []  # Windows connects to Android through adb, never a local runner.
    found = []
    for path in socket_dir().glob("*.sock"):
        try:
            os.kill(int(path.name.split("-")[0]), 0)
            alive = True
        except (OSError, ValueError):
            alive = False
        found.append((path, alive))
    return sorted(found, key=lambda item: item[0].stat().st_mtime, reverse=True)


def table(text):
    """Rows of a TSV reply with a header line, as dicts."""
    lines = [line for line in text.splitlines() if line]
    if not lines:
        return []
    header = lines[0].split("\t")
    return [dict(zip(header, line.split("\t"))) for line in lines[1:]]


def frame_gaps(rows, gap_ms):
    """Frames that followed a gap of at least gap_ms: (end_us, gap_ms, busy%, row)."""
    gaps = []
    for previous, row in zip(rows, rows[1:]):
        gap = (int(row["unix_us"]) - int(previous["unix_us"])) / 1000
        if gap >= gap_ms:
            busy = 100 * int(row["busy_us"]) / 1000 / gap if gap else 0
            gaps.append((int(row["unix_us"]), gap, min(busy, 100.0), row))
    return gaps


def parse_modules(text):
    # Wine module lists are scoped by guest PID. Samples carry no guest PID,
    # so these tables cannot symbolize historical samples.
    if text.startswith("pid "):
        return []
    modules = []
    for line in text.splitlines():
        parts = line.split(None, 3)
        if len(parts) == 4:
            modules.append((int(parts[0], 16), int(parts[1], 16), parts[3]))
    return modules


def place(eip, modules):
    for base, size, name in modules:
        if base <= eip < base + size:
            return f"{name}+{eip - base:#x}"
    return f"{eip:#010x}"


def slices(samples, slice_us):
    """Per slice start: Counter of sample kinds."""
    by_slice = defaultdict(Counter)
    for sample in samples:
        start = int(sample["unix_us"]) // slice_us * slice_us
        by_slice[start][sample["kind"]] += 1
    return dict(sorted(by_slice.items()))


def readable(name):
    """A Rust v0 symbol as its path (adv_cpu_core::memory::Memory::write)."""
    if not name.startswith("_R"):
        return name
    text, parts, i = name[2:], [], 0
    while i < len(text):
        digits = len(text[i:]) - len(text[i:].lstrip("0123456789"))
        if digits:
            length = int(text[i:i + digits])
            ident = text[i + digits:i + digits + length]
            if len(ident) == length and (ident[:1].isalpha() or ident[:1] == "_"):
                parts.append(ident)
                i += digits + length
                continue
            i += digits
        elif text.startswith("Cs", i) or text[i] in "Bs":
            # Crate hashes, back-references and disambiguators end at '_'.
            end = text.find("_", i)
            i = end + 1 if end >= 0 and text[i + 1:end].isalnum() or end == i + 1 else i + 1
        else:
            i += 1
    return "::".join(parts) or name


def android_symbolize(addresses, image):
    """Host addresses in an Android session's library through the NDK's
    llvm-symbolizer and the unstripped local build (HITODE_ANDROID_LIB)."""
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    library = Path(os.environ.get("HITODE_ANDROID_LIB") or
                   target / "aarch64-linux-android" / "release" / Path(image[0]).name)
    ndk = Path(os.environ.get("NDK_HOME") or os.environ.get("ANDROID_NDK_HOME", ""))
    tool = "llvm-symbolizer.exe" if sys.platform == "win32" else "llvm-symbolizer"
    tools = sorted(ndk.glob(f"toolchains/llvm/prebuilt/*/bin/{tool}"))
    if not library.exists() or not tools:
        return {}
    base = int(image[1], 16)
    # Addresses in other images would give negative offsets.
    addresses = [address for address in addresses if int(address, 16) > base]
    offsets = [f"{int(address, 16) - base:#x}" for address in addresses]
    try:
        out = subprocess.run([str(tools[0]), f"--obj={library}", "--functions=linkage",
                              "--no-inlines", "--output-style=JSON", *offsets],
                             capture_output=True, text=True, timeout=120).stdout
        # One JSON array of address records.
        records = json.loads(out or "[]")
    except (OSError, subprocess.TimeoutExpired, ValueError):
        return {}
    names = {}
    for address, record in zip(addresses, records):
        symbol = (record.get("Symbol") or [{}])[0].get("FunctionName", "")
        if symbol and symbol != "??":
            names[address] = readable(symbol)
    return names


def symbolize(pid, addresses, image=None):
    """Host addresses to names through atos on macOS, or llvm-symbolizer for
    an Android image; empty elsewhere. With image=(path, base) it reads the
    binary, so the process may have ended."""
    if image and image[0].startswith("/data/") and addresses:
        return android_symbolize(addresses, image)
    if sys.platform != "darwin" or not addresses:
        return {}
    target = ["-o", image[0], "-l", image[1]] if image else ["-p", str(pid)]
    try:
        out = subprocess.run(["atos", *target, *addresses], capture_output=True,
                             text=True, timeout=60).stdout.splitlines()
    except (OSError, subprocess.TimeoutExpired):
        return {}
    return {address: readable(name.split(" (in ")[0]) for address, name in zip(addresses, out)
            if not name.startswith("0x")}


def host_names(session, samples):
    """pc -> readable name for the host pcs among samples."""
    pcs = Counter(s["pc"] for s in samples if s["kind"] in ("Host", "HostFromGuest"))
    info = getattr(session, "info", {})
    image = (info["host_image"], info["host_base"]) if "host_base" in info else None
    names = symbolize(session.pid, [pc for pc, _ in pcs.most_common(200)], image)
    for sample in samples:
        pc = sample["pc"]
        if pc != "-" and pc not in names:
            names[pc] = f"{sample['image']}!{readable(sample['symbol']) or pc}"
    return names


def regions(units, modules, span=0x400):
    """Counter of guest unit EIPs -> [(count, label, lo, hi)], units of one
    module within `span` of each other merged, busiest first."""
    ranked = []
    current = None
    for eip in sorted(units):
        module = next(((base, name) for base, size, name in modules if base <= eip < base + size), None)
        if current and current[0] == module and eip - current[3] <= span:
            current[1] += units[eip]
            current[3] = eip
        else:
            if current:
                ranked.append(current)
            current = [module, units[eip], eip, eip]
    if current:
        ranked.append(current)
    out = []
    for module, count, lo, hi in ranked:
        if module:
            base, name = module
            label = f"{name}+{lo - base:#x}" + (f"..{hi - base:#x}" if hi != lo else "")
        else:
            label = f"{lo:#010x}" + (f"..{hi:#010x}" if hi != lo else "")
        out.append((count, label, lo, hi))
    return sorted(out, key=lambda r: -r[0])


def code_parts(samples):
    """Counter of what generated code was doing: a part of a unit (body,
    cold, x87-entry, x87-publish), a shared stub (stub:NAME) or host code
    called from a unit (host). Snapshots without the column give nothing."""
    return Counter(s["part"] for s in samples if s.get("part", "-") != "-")


def instructions(samples, modules):
    """Counter of (guest instruction as module+offset, part) over samples
    that carry the instruction or a stub."""
    counts = Counter()
    for s in samples:
        inst, part = s.get("inst", "-"), s.get("part", "-")
        if inst == "-" and not part.startswith("stub:"):
            continue
        counts[(place(int(inst, 16), modules) if inst != "-" else "-", part)] += 1
    return counts


def forms(samples, hot):
    """Samples grouped by the form of their guest instruction, from the
    snapshot's `hot instructions` rows: family (mnemonic) -> (samples,
    {form: samples}, instructions, mean host body bytes). Instructions
    outside the table count under `other`."""
    by_eip = {int(row["eip"], 16): row for row in hot}
    groups = {}
    for s in samples:
        inst = s.get("inst", "-")
        if inst == "-":
            continue
        row = by_eip.get(int(inst, 16))
        form = row["form"] if row else "other"
        family = form.split("_")[0]
        entry = groups.setdefault(family, [0, Counter(), set(), []])
        entry[0] += 1
        entry[1][form] += 1
        if row and inst not in entry[2]:
            entry[2].add(inst)
            entry[3].append(int(row["body_bytes"]) // 4)
    return {family: (count, forms_, len(eips), sum(sizes) / len(sizes) if sizes else 0)
            for family, (count, forms_, eips, sizes) in groups.items()}


def form_lines(samples, hot, total, top=12):
    lines = []
    ranked = sorted(forms(samples, hot).items(), key=lambda item: -item[1][0])
    for family, (count, by_form, eips, words) in ranked[:top]:
        detail = ", ".join(f"{form} {n}" for form, n in by_form.most_common(3))
        lines.append(f"{count:6} {100 * count / total:5.1f}% {family:<10} {eips:3} insts, "
                     f"{words:5.0f} host words/inst  ({detail})")
    return lines


def parse_slow(lines):
    """Rows of a `slow` table: (total, interpreted, faulted, helper, eip, rest)."""
    rows = []
    for line in lines:
        parts = line.split(None, 5)
        if len(parts) >= 5 and parts[0].isdigit():
            rows.append((*map(int, parts[:4]), int(parts[4], 16), parts[5] if len(parts) > 5 else ""))
    return rows


def explain_stall(gap, busy, shares, guest, host_from_guest, host_only, parts=None):
    """One-line verdicts from a stall's shares (fractions of its samples)
    and the parts of generated code its samples were in."""
    verdicts = []
    if busy < 50:
        verdicts.append(f"waiting: the execution thread was in guest steps only {busy:.0f}% of the gap; "
                        "see the waits under `threads`")
    if shares["Idle"] >= 0.5:
        verdicts.append("sampled idle: blocked in the host (wait or sleep)")
    if shares["Guest"] >= 0.4 and guest:
        verdicts.append(f"generated code: {guest[0][1]} holds {guest[0][0]} samples")
    if parts:
        total = sum(parts.values())
        overhead = [(part, count) for part, count in parts.most_common()
                    if part not in ("body", "host") and count >= 0.1 * total]
        for part, count in overhead:
            verdicts.append(f"generated-code overhead: {part} takes {100 * count / total:.0f}% "
                            "of the samples in generated code")
    if shares["HostFromGuest"] >= 0.2 and host_from_guest:
        name, count = host_from_guest[0]
        verdicts.append(f"host calls from guest code: {name} ({count} samples)")
    if shares["Host"] >= 0.2 and host_only:
        name, count = host_only[0]
        kind = "translation" if "translate" in name else "host work outside guest code"
        verdicts.append(f"{kind}: {name} ({count} samples)")
    return verdicts or ["no dominant cause in the samples"]


def analyze(snapshot, gap_ms=100.0, top=6):
    """Report text explaining each frame gap of at least gap_ms in a snapshot."""
    rows = table(snapshot.text("timeline"))
    samples = table(snapshot.text("samples")) if "samples (last 30 s)" in snapshot.sections else []
    module_text = snapshot.text("modules")
    modules = parse_modules(module_text)
    # Wine slow paths describe the presented process, whereas samples span the family.
    slow = [] if module_text.startswith("pid ") else parse_slow(
        snapshot.sections.get("slow paths (since previous snapshot)")
        or snapshot.sections.get("slow paths (whole session)", []))
    names = host_names(snapshot, samples)
    retirement = table(snapshot.text("retirement")) if "retirement (last 30 s)" in snapshot.sections else []
    speed_names = speed_symbols(snapshot, samples) if retirement else {}
    out = []
    if len(rows) < 2:
        return "fewer than two frames in the snapshot"
    first = int(rows[0]["unix_us"])
    intervals = sorted((int(b["unix_us"]) - int(a["unix_us"])) / 1000 for a, b in zip(rows, rows[1:]))
    out.append(f"{len(rows)} frames over {(int(rows[-1]['unix_us']) - first) / 1e6:.1f} s; interval p50 "
               f"{intervals[len(intervals) // 2]:.1f} ms, p95 {intervals[int(len(intervals) * 0.95)]:.1f} ms, "
               f"max {intervals[-1]:.1f} ms; {len(samples)} samples")
    marks = [line.split("\t") for line in snapshot.sections.get("marks", []) if "\t" in line]
    for at, label in marks:
        if int(at) >= first:
            out.append(f"mark t={(int(at) - first) / 1e6:.2f}s {label}")
    gaps = frame_gaps(rows, gap_ms)
    if not gaps:
        out.append(f"no frame gap of {gap_ms:.0f} ms or more")
    for end, gap, busy, row in sorted(gaps, key=lambda g: -g[1])[:8]:
        start = end - gap * 1000
        inside = [s for s in samples if start <= int(s["unix_us"]) <= end]
        kinds = Counter(s["kind"] for s in inside)
        total = max(len(inside), 1)
        shares = {k: kinds[k] / total for k in ("Guest", "HostFromGuest", "Host", "Idle")}
        out.append("")
        out.append(f"stall t={(start - first) / 1e6:.2f}..{(end - first) / 1e6:.2f}s frame {row['frame']}: "
                   f"{gap:.0f} ms, busy {busy:.0f}%, host_calls {row['host_calls']}, "
                   f"native {row['native_entries']}, interpreted {row['interpreter_entries']}")
        out.append("  samples: " + ", ".join(f"{k} {100 * v:.0f}%" for k, v in shares.items())
                   + f" of {len(inside)}")
        busy_samples = [s for s in inside if s["kind"] != "Idle"]
        guest = regions(Counter(int(s["eip"], 16) for s in busy_samples if s["eip"] != "-"), modules)
        for count, label, _, _ in guest[:top]:
            out.append(f"  guest   {count:6} {100 * count / total:5.1f}% {label}")
        parts = code_parts(busy_samples)
        if parts:
            coded = sum(parts.values())
            out.append("  parts:  " + ", ".join(f"{part} {100 * count / coded:.0f}%"
                                                 for part, count in parts.most_common(8)))
            for (where, part), count in instructions(busy_samples, modules).most_common(top * 2):
                out.append(f"  inst    {count:6} {100 * count / total:5.1f}% {where} {part}")
        hot = table("\n".join(snapshot.sections.get("hot instructions (last 30 s)", [])))
        if hot:
            for line in form_lines(busy_samples, hot, total):
                out.append(f"  form  {line}")
        from_guest = Counter(names[s["pc"]] for s in inside if s["kind"] == "HostFromGuest")
        callers = defaultdict(Counter)
        for s in inside:
            if s["kind"] == "HostFromGuest":
                callers[names[s["pc"]]][place(int(s["eip"], 16), modules)] += 1
        for name, count in from_guest.most_common(top):
            caller = callers[name].most_common(1)[0][0]
            out.append(f"  called  {count:6} {100 * count / total:5.1f}% {name[:90]} from {caller}")
        host_only = Counter(names[s["pc"]] for s in inside if s["kind"] == "Host")
        for name, count in host_only.most_common(top):
            out.append(f"  host    {count:6} {100 * count / total:5.1f}% {name[:110]}")
        for count, label, lo, hi in guest[:3]:
            near = [r for r in slow if lo - 0x40 <= r[4] <= hi + 0x400]
            for total_runs, interpreted, faulted, helper, eip, rest in near[:4]:
                out.append(f"  slow    {total_runs:8} at {rest} (interpreted {interpreted}, "
                           f"helper {helper}) near {label}")
        if busy >= 50:
            out.append(speed_table(snapshot, samples, retirement, start, end, top, speed_names))
        if not inside:
            out.append("  => no samples in this gap (sampler off, or a snapshot from before samples were kept)"
                       + ("; waiting" if busy < 50 else "; busy"))
            continue
        for verdict in explain_stall(gap, busy, shares, guest, from_guest.most_common(1),
                                     host_only.most_common(1), parts):
            out.append(f"  => {verdict}")
    return "\n".join(out)


def show_analysis(session, args):
    parser = argparse.ArgumentParser(prog="analyze")
    parser.add_argument("--gap", type=float, default=100.0, help="smallest frame gap in ms")
    options = parser.parse_args(args)
    if not isinstance(session, Snapshot):
        name, _, body = session.text("snap analyze").partition("\n")
        write(name, body)
        session = Snapshot(text=body)
    print(analyze(session, options.gap))


def watch(session, args):
    """Pulls each new snapshot, saves it and prints its analysis."""
    parser = argparse.ArgumentParser(prog="watch")
    parser.add_argument("--gap", type=float, default=100.0)
    options = parser.parse_args(args)
    report = OUTPUT / f"{session.pid}-analysis.txt"
    seen = set()
    print(f"watching session {session.pid}; reports also go to {report}", flush=True)
    while True:
        try:
            names = [n for n in session.text("snaps").splitlines() if n]
        except (ConnectionError, OSError):
            print("session ended", flush=True)
            return
        for name in names:
            if name in seen:
                continue
            seen.add(name)
            _, _, body = session.text(f"pull {name}").partition("\n")
            path = write(name, body)
            text = f"== {name} ({path})\n{analyze(Snapshot(text=body), options.gap)}\n"
            print(text, flush=True)
            with report.open("a", encoding="utf-8") as file:
                file.write(text + "\n")
        time.sleep(2)


def show_timeline(session, args):
    parser = argparse.ArgumentParser(prog="tl")
    parser.add_argument("seconds", nargs="?", type=int, default=30)
    parser.add_argument("--gap", type=float, default=50.0)
    options = parser.parse_args(args)
    rows = table(session.text(f"timeline {options.seconds}"))
    if len(rows) < 2:
        print("fewer than two frames in that window")
        return
    first = int(rows[0]["unix_us"])
    intervals = sorted((int(b["unix_us"]) - int(a["unix_us"])) / 1000 for a, b in zip(rows, rows[1:]))
    print(f"{len(rows)} frames; interval p50 {intervals[len(intervals) // 2]:.1f} ms, "
          f"p95 {intervals[int(len(intervals) * 0.95)]:.1f} ms, max {intervals[-1]:.1f} ms")
    print(f"gaps >= {options.gap:.0f} ms (t from window start; busy = execution thread in guest steps):")
    for end, gap, busy, row in frame_gaps(rows, options.gap):
        print(f"  t={(end - first) / 1e6:7.2f}s gap {gap:8.1f} ms busy {busy:5.1f}% "
              f"host_calls {row['host_calls']:>8} native {row['native_entries']:>8} "
              f"interpreted {row['interpreter_entries']:>6}")


# Order also defines the five engine counter columns. REP elements are separate
# work, and never enter the instruction total a second time.
SPEED_FORMS = ("translated", "apply", "interpret", "interpreter", "rep_elements")
SPEED_BUCKETS = (*SPEED_FORMS, "access", "host calls", "memory", "waiting", "other host")


def speed_symbols(session, samples):
    """Resolve the recorded host frames together, preserving each sample's chain."""
    addresses = set()
    for sample in samples:
        # A guest sample's PC is in generated code, which has no symbols.
        if sample.get("pc", "-") != "-" and sample.get("kind") != "Guest":
            addresses.add(sample["pc"])
        addresses.update(f for f in sample.get("callers", "-").split(",") if f not in ("", "-"))
    info = getattr(session, "info", {})
    image = (info["host_image"], info["host_base"]) if "host_base" in info else None
    names = symbolize(session.pid, sorted(addresses), image)
    for sample in samples:
        pc = sample.get("pc", "-")
        if pc != "-" and pc not in names:
            names[pc] = f"{sample.get('image', '')}!{readable(sample.get('symbol', '')) or pc}"
    return names


def speed_form(sample, names):
    """Execution form from unit marks, shared stubs, and symbolized host owners."""
    part = sample.get("part", "-")
    stubs = set(sample.get("stubs", "").split(","))
    if part.startswith("stub:"):
        stubs.add(part[5:])
    chain = [names.get(sample.get("pc"), ""),
             *(names.get(f, f) for f in sample.get("callers", "-").split(","))]
    leaf = chain[0]
    if sample["kind"] == "Idle" or any(name in leaf for name in (
            "mach_msg", "semaphore_wait", "__psynch_cvwait", "__ulock_wait", "nanosleep",
            "kevent", "pthread_cond_wait", "mach_wait_until", "__psynch_mutexwait",
            "__semwait_signal", "semaphore_timedwait", "__select", "__pselect", "usleep")):
        return "waiting", leaf
    # A host boundary may be called through an interpret helper. Charge its
    # synchronous work to the host function, rather than to that helper.
    if "call" in stubs or any(any(token in name for token in (
            "adv_cpu_core::trap::call_trap", "adv_cpu_core::trap::call_host",
            "adv_abi::", "adv_nt::dispatch", "adv_unix::dispatch")) for name in chain):
        return "host calls", leaf
    if "access" in stubs or any("adv_cpu_a64::native::access" in name for name in chain):
        return "access", leaf
    if any(any(token in name for token in (
            "adv_cpu_core::memory::", "adv_cpu_core::virtual_memory::")) for name in chain):
        return "memory", leaf
    if part == "rep-elements" or sample.get("owner_part") == "rep-elements" or any(
            "adv_cpu_core::interpreter::strings::repeat" in name for name in chain):
        return "rep_elements", leaf
    if "apply" in stubs or any("translate::apply::run" in name for name in chain):
        return "apply", leaf
    if "interpret" in stubs or any("adv_cpu_a64::native::interpret" in name for name in chain):
        return "interpret", leaf
    if any(any(token in name for token in (
            "adv_cpu_a64::translate::first::", "adv_cpu_core::interpreter::")) for name in chain):
        return "interpreter", leaf
    if sample["kind"] == "Guest":
        return "translated", leaf
    if any("adv_cpu_a64::native::dispatch" in name or "adv_cpu_a64::translate::" in name for name in chain):
        return "other host", leaf
    if sample["kind"] == "HostFromGuest":
        return "host calls", leaf
    return "other host", leaf


def speed_table(session, samples, counters, low, high, top=3, names=None):
    """Join samples to cumulative counters at matching execution boundaries.

    Windows are trimmed inward to recorded counter checkpoints. No counter
    interpolation or extrapolation is used; a frame gap has exact checkpoints.
    Sample shares estimate time, so the rates are statistical estimates.
    """
    points = [r for r in counters if low <= int(r["unix_us"]) <= high]
    if len(points) < 2:
        return "speed: insufficient retirement checkpoints in this window"
    first, last = points[0], points[-1]
    start, end = int(first["unix_us"]), int(last["unix_us"])
    inside = [s for s in samples if start < int(s["unix_us"]) <= end]
    retired = {f: int(last[f]) - int(first[f]) for f in SPEED_FORMS}
    names = speed_symbols(session, inside) if names is None else names
    counts, units, hosts = Counter(), defaultdict(Counter), Counter()
    for sample in inside:
        form, host = speed_form(sample, names)
        counts[form] += 1
        eip = sample.get("eip", "-")
        units[form][eip] += 1
        if form == "host calls":
            hosts[host] += 1
    modules = parse_modules(session.text("modules"))
    duration_ns = (end - start) * 1000
    n = len(inside)
    out = [f"speed: {n} samples, {(end - start) / 1e6:.6f} s at retirement checkpoints "
           f"{start}..{end} us (sample-estimated time)",
           "  form             samples   share       retired      ns/inst  effective MIPS"]

    def row(form, count, instructions, ns):
        share = f"{100 * count / n:6.1f}%" if n else "     n/a"
        rate = f"{ns / instructions:12.2f} {instructions * 1000 / ns:15.2f}" \
            if instructions and ns else f"{'n/a':>12} {'n/a':>15}"
        return f"  {form:<16} {count:7} {share} {str(instructions) if instructions is not None else '-':>13} {rate}"

    for form in SPEED_BUCKETS:
        ns = duration_ns * counts[form] / n if n else 0
        out.append(row(form, counts[form], retired.get(form), ns))
        for eip, count in units[form].most_common(top):
            label = place(int(eip, 16), modules) if eip != "-" else "unattributed guest unit"
            out.append(f"    {count:6} samples {duration_ns * count / n / 1e6:9.3f} ms  {label}")
    active = n - counts["waiting"]
    out.append(row("total active", active, sum(retired[f] for f in SPEED_FORMS[:4]),
                   duration_ns * active / n if n else 0))
    out.append(f"  total samples: {n}; REP elements are work units, excluded from the instruction total")
    for host, count in hosts.most_common(top):
        out.append(f"  host call {count:6} samples  {host}")
    return "\n".join(out)


def show_speed(session, args):
    parser = argparse.ArgumentParser(prog="speed")
    parser.add_argument("seconds", nargs="?", type=int, default=30)
    select = parser.add_mutually_exclusive_group()
    select.add_argument("--range", help="A:B seconds from the first retirement checkpoint")
    select.add_argument("--marks", help="A:B mark indices, newest is -1")
    select.add_argument("--frame", type=int, help="gap ending at frame N")
    parser.add_argument("--top", type=int, default=3)
    options = parser.parse_args(args)
    counters = table(session.text(f"retirement {options.seconds}"))
    samples = table(session.text(f"samples {options.seconds}"))
    if len(counters) < 2:
        print("speed: insufficient retirement checkpoints in this window")
        return
    low, high = int(counters[0]["unix_us"]), int(counters[-1]["unix_us"])
    low = max(low, high - options.seconds * 1_000_000)
    if options.range:
        low, high = (low + float(edge) * 1e6 for edge in options.range.split(":"))
    elif options.marks:
        marks = [line.split("\t") for line in session.text("marks").splitlines() if line]
        low, high = (int(marks[int(edge)][0]) for edge in options.marks.split(":"))
    elif options.frame is not None:
        rows = table(session.text(f"timeline {options.seconds}"))
        at = next(i for i, row in enumerate(rows) if int(row["frame"]) == options.frame)
        if at == 0:
            raise ValueError("the preceding frame is outside this window")
        low, high = int(rows[at - 1]["unix_us"]), int(rows[at]["unix_us"])
    if high <= low:
        raise ValueError("speed window must end after it starts")
    print(speed_table(session, samples, counters, low, high, options.top))


def show_profile(session, args):
    parser = argparse.ArgumentParser(prog="prof")
    parser.add_argument("seconds", nargs="?", type=int, default=30)
    parser.add_argument("--slice", type=int, default=250, help="slice in ms")
    parser.add_argument("--mark", type=int, help="centre on mark N (from `marks`, newest is -1)")
    parser.add_argument("--window", type=float, default=10.0, help="seconds around the mark")
    parser.add_argument("--range", help="A:B seconds from the window start, e.g. a stall from `tl`")
    parser.add_argument("--top", type=int, default=20)
    options = parser.parse_args(args)
    samples = table(session.text(f"samples {options.seconds if options.mark is None else 60}"))
    if options.mark is not None:
        marks = [line.split("\t") for line in session.text("marks").splitlines() if line]
        at = int(marks[options.mark][0])
        half = options.window * 1e6 / 2
        samples = [s for s in samples if abs(int(s["unix_us"]) - at) <= half]
    if options.range and samples:
        start = int(samples[0]["unix_us"])
        low, high = (start + float(edge) * 1e6 for edge in options.range.split(":"))
        samples = [s for s in samples if low <= int(s["unix_us"]) <= high]
    if not samples:
        print("no samples in that window (`profile` shows the sampler rate)")
        return
    first = int(samples[0]["unix_us"])
    print(f"{len(samples)} samples; per {options.slice} ms slice: Guest/HostFromGuest/Host/Idle %")
    for start, kinds in slices(samples, options.slice * 1000).items():
        total = sum(kinds.values())
        shares = " ".join(f"{100 * kinds[k] / total:5.1f}" for k in ("Guest", "HostFromGuest", "Host", "Idle"))
        bar = "#" * round(20 * (total - kinds["Idle"]) / total)
        print(f"  t={(start - first) / 1e6:7.2f}s {shares}  {bar}")
    modules = parse_modules(session.text("modules"))
    busy = [s for s in samples if s["kind"] != "Idle"]
    units = Counter(s["eip"] for s in busy if s["eip"] != "-")
    print(f"guest units (start EIP) in {len(busy)} busy samples:")
    for eip, count in units.most_common(options.top):
        print(f"  {count:6} {100 * count / len(busy):5.1f}% {eip} {place(int(eip, 16), modules)}")
    parts = code_parts(busy)
    if parts:
        coded = sum(parts.values())
        print("generated code by part: " + ", ".join(f"{part} {100 * count / coded:.1f}%"
                                                      for part, count in parts.most_common()))
        hot = table(session.text("hot")) if isinstance(session, Snapshot) and \
            "hot instructions (last 30 s)" in session.sections else []
        if hot:
            print("instruction families (samples, distinct instructions, host words per instruction):")
            for line in form_lines(busy, hot, len(busy)):
                print(f"  {line}")
        print("guest instructions (module+offset, part):")
        for (where, part), count in instructions(busy, modules).most_common(options.top * 2):
            print(f"  {count:6} {100 * count / len(busy):5.1f}% {where} {part}")
    hosts = Counter(s["pc"] for s in busy if s["kind"] in ("Host", "HostFromGuest"))
    info = getattr(session, "info", {})
    image = (info["host_image"], info["host_base"]) if "host_base" in info else None
    names = symbolize(session.pid, [pc for pc, _ in hosts.most_common(200)], image)
    by_name = Counter()
    for pc, count in hosts.items():
        sample = next(s for s in busy if s["pc"] == pc)
        by_name[names.get(pc) or f"{sample['image']}!{sample['symbol'] or pc}"] += count
    print("host functions in busy samples:")
    for name, count in by_name.most_common(options.top):
        print(f"  {count:6} {100 * count / len(busy):5.1f}% {name[:140]}")
    chains = Counter(s["callers"] for s in busy
                     if s["kind"] in ("Host", "HostFromGuest") and s.get("callers", "-") not in ("-", ""))
    if chains:
        frames = Counter(frame for chain, count in chains.items() for frame in chain.split(","))
        called = symbolize(session.pid, [frame for frame, _ in frames.most_common(400)], image)
        by_chain = Counter()
        for s in busy:
            chain = s.get("callers", "-")
            if s["kind"] in ("Host", "HostFromGuest") and chain not in ("-", ""):
                pc = names.get(s["pc"]) or f"{s['image']}!{s['symbol'] or s['pc']}"
                by_chain[" <- ".join([pc, *(called.get(f, f) for f in chain.split(","))])] += 1
        print("host call chains in busy samples (function <- callers):")
        for chain, count in by_chain.most_common(options.top):
            print(f"  {count:6} {100 * count / len(busy):5.1f}% {chain[:400]}")


def write(name, body):
    OUTPUT.mkdir(parents=True, exist_ok=True)
    path = OUTPUT / f"{name}.txt"
    path.write_text(body, encoding="utf-8")
    return path


def save(text, fallback):
    name, _, body = text.partition("\n")
    path = write(name or fallback, body)
    print(f"saved {path}")
    for line in body.splitlines()[:12]:
        print(f"  {line}")


def run(session, line):
    words = shlex.split(line)
    if not words:
        return
    command, args = words[0], words[1:]
    if command == "damage":
        parser = argparse.ArgumentParser(prog="damage")
        parser.add_argument("state", choices=("on", "off"))
        state = parser.parse_args(args).state
        print(session.text(f"damage {state}"))
    elif command == "tl":
        show_timeline(session, args)
    elif command == "prof":
        show_profile(session, args)
    elif command == "speed":
        show_speed(session, args)
    elif command == "analyze":
        show_analysis(session, args)
    elif command == "watch":
        watch(session, args)
    elif command in ("snap", "pull"):
        save(session.text(line), command)
    else:
        ok, text = session.ask(line)
        print(text if ok else f"error: {text}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pid", type=int)
    parser.add_argument("--socket", type=Path)
    parser.add_argument("--adb", action="store_true",
                        help="attach to the Android session that `adb shell setprop debug.hitode.debug 1` started")
    parser.add_argument("--snapshot", type=Path, help="read a pulled snapshot instead of a session")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    options = parser.parse_args()
    if options.command[:1] == ["list"]:
        for path, alive in sessions():
            print(f"{'live' if alive else 'dead'}  {path}")
        return
    if options.snapshot is not None:
        snapshot = Snapshot(options.snapshot)
        command, args = options.command[0], options.command[1:]
        {"tl": show_timeline, "prof": show_profile, "speed": show_speed, "analyze": show_analysis}[command](snapshot, args)
        return
    if options.adb:
        port = subprocess.run(["adb", "forward", "tcp:0", "localabstract:hitode-debug"],
                              capture_output=True, text=True, check=True).stdout.strip()
        try:
            session = Session(port=int(port))
            print(f"attached to the Android session {session.pid} on port {port}")
            if options.command:
                run(session, shlex.join(options.command))
            else:
                interact(session)
        finally:
            subprocess.run(["adb", "forward", "--remove", f"tcp:{port}"])
        return
    path = options.socket
    if path is None:
        live = [p for p, alive in sessions() if alive and (options.pid is None or p.name.startswith(f"{options.pid}-"))]
        if not live:
            sys.exit("no live session; start adv-run with --debug or set ADV_DEBUG=1")
        path = live[0]
    session = Session(path)
    if options.command:
        run(session, shlex.join(options.command))
        return
    print(f"attached to {path.name}; `help` lists commands, Ctrl+D leaves")
    interact(session)


def interact(session):
    try:
        import readline
        history = Path.home() / ".hitode_debug_history"
        if history.exists():
            readline.read_history_file(history)
    except (ImportError, OSError):
        readline = None
    try:
        while True:
            try:
                line = input("hitode> ")
            except EOFError:
                print()
                break
            try:
                run(session, line)
            except (RuntimeError, ValueError, IndexError, SystemExit) as error:
                print(f"error: {error}")
    finally:
        if readline is not None:
            try:
                readline.write_history_file(history)
            except OSError:
                pass


if __name__ == "__main__":
    main()
