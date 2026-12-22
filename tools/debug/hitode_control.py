#!/usr/bin/env python3
"""Drive a game interactively, one command at a time, from any shell.

Usage:
  python3 tools/debug/hitode_control.py start --binary RUNNER --exe EXE --wine DIST --output RUN
                                              [--seconds S] [--debug] [play_session.py launch options]
  python3 tools/debug/hitode_control.py list
  python3 tools/debug/hitode_control.py [--pid PID] [COMMAND ...]

`start` prepares RUN as play_session.py does (overlay, Wine prefix, pinned
runner, session.json), starts the runner with --control-stdin under a
background broker and returns once the broker serves. The broker owns the
runner's stdin and answers commands from any number of later invocations over
a Unix socket or a Windows named pipe, so each command is one
shell call and the game keeps running between them. Without --seconds the
runner has no wall-clock limit; `close` ends the session. --debug also serves
the debugger (tools/debug/hitode_debug.py), and `status` names its socket.

Without COMMAND it opens a prompt. Every control command of --control-stdin
(docs/investigation.md, "Control commands") goes to the runner as it is and
prints its acknowledgement; `key`, `key-down` and `key-up` also take names
such as enter, esc, space, ctrl, up or f1. These are the broker's own:
  status                       runner state, elapsed seconds, frames, focus and
                               visible top-level windows
  shot [NAME]                  capture the current frame to RUN/shots/ and
                               print the PNG's path
  wait [--timeout S] window TEXT | frames N | hit X Y [TEXT]
                               block until a visible window's text contains
                               (or class equals) TEXT, N more frames are
                               presented, or a click at X Y reaches a window
                               whose text contains TEXT; 30 s by default
  checkpoint NAME [reset]      write RUN/NAME.json and RUN/NAME.png, then
                               optionally reset-metrics
  close                        close the game and end the session
  help                         this list

Every acknowledged input, wait, checkpoint and close is appended to
RUN/schedule.jsonl with its time since launch, so
`play_session.py --schedule RUN/schedule.jsonl` replays an explored session
headless. Queries (windows, hit, menus, dialogs, memory, capture, report,
shot, status) are not recorded. stdout.log, stderr.log, actions.json and
broker.log stay in RUN; like every run folder they are local.

Tests:
  python3 -m unittest discover -s tools/debug -p test_hitode_control.py
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import queue
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "performance"))
import play_session  # noqa: E402
from scene_schedule import valid_acknowledgement  # noqa: E402

# Commands that only read state; replaying them would write into this run.
QUERIES = {"windows", "hit", "menus", "dialogs", "memory", "capture", "report"}
KEYS = {"backspace": 8, "tab": 9, "enter": 13, "return": 13, "shift": 16, "ctrl": 17, "control": 17,
        "alt": 18, "esc": 27, "escape": 27, "space": 32, "pageup": 33, "pagedown": 34, "end": 35,
        "home": 36, "left": 37, "up": 38, "right": 39, "down": 40, "insert": 45, "delete": 46,
        **{f"f{n}": 111 + n for n in range(1, 13)},
        **{chr(c): c - 32 for c in range(ord("a"), ord("z") + 1)},
        **{str(d): 48 + d for d in range(10)}}
STARTUP_SECONDS = 60
STUCK = ("no acknowledgement in time: the execution thread may be stuck; "
         "a session started with --debug answers `hitode_debug.py samples 5`")


def registry_dir() -> Path:
    return Path(tempfile.gettempdir()) / "hitode-control"


def key_command(words: list[str]) -> str:
    """`key NAME` and its down/up forms with the name replaced by its virtual key."""
    verb, name = words
    if re.fullmatch(r"0x[0-9a-fA-F]+|\d+", name):
        return f"{verb} {name}"
    if name.lower() not in KEYS:
        raise ValueError(f"unknown key {name!r}; use a virtual key number or one of "
                         + ", ".join(sorted(k for k in KEYS if len(k) > 1)))
    return f"{verb} {KEYS[name.lower()]}"


def parse_wait(words: list[str]) -> dict:
    """`[--timeout S] window TEXT | frames N | hit X Y [TEXT]` as a play_session wait."""
    wait: dict = {}
    if words[:1] == ["--timeout"] and len(words) >= 2:
        wait["timeout"] = float(words[1])
        words = words[2:]
    kind, rest = (words[0], words[1:]) if words else ("", [])
    if kind == "window" and rest:
        wait["window"] = " ".join(rest)
    elif kind == "frames" and len(rest) == 1:
        wait["frames"] = int(rest[0])
    elif kind == "hit" and len(rest) >= 2:
        wait["hit"] = [int(rest[0]), int(rest[1])]
        if rest[2:]:
            wait["text"] = " ".join(rest[2:])
    else:
        raise ValueError("wait [--timeout S] window TEXT | frames N | hit X Y [TEXT]")
    play_session.validate_wait(wait)
    return wait


def describe_windows(response: str) -> str:
    return window_summary(json.loads(response.split(" ", 3)[3]))


def window_summary(payload: dict) -> str:
    lines = [f"frames {payload['frames']}  top {payload['top']:#x}  focus {payload['focus']:#x}  "
             f"active {payload['active']:#x}  capture {payload['capture']:#x}"]
    for window in payload["windows"]:
        if window["visible"]:
            lines.append(f"  {window['hwnd']:#x} {window['class']} {json.dumps(window['text'], ensure_ascii=False)}"
                         + ("" if window["enabled"] else " (disabled)"))
    return "\n".join(lines)


class Broker:
    """Turns command lines into runner commands and records the replayable ones."""

    def __init__(self, runner: play_session.Runner, output: Path):
        self.runner = runner
        self.output = output
        self.record_lock = threading.Lock()
        self.last_at = 0.0
        self.checkpoints: set[str] = set()
        self.shots = 0
        # Requests being answered; the broker exits only after their replies.
        self.busy = 0
        self.idle = threading.Condition()

    def record(self, at: float, step: dict) -> None:
        with self.record_lock:
            self.last_at = max(self.last_at, round(at, 3))
            with (self.output / "schedule.jsonl").open("a", encoding="utf-8") as schedule:
                schedule.write(json.dumps({"at": self.last_at, **step}, ensure_ascii=False) + "\n")

    def command(self, line: str, timeout: float = 30) -> str:
        """Send one runner command; return its acknowledgement text or raise with the error."""
        try:
            response = self.runner.send(line, timeout=timeout, check=False, echo=False)
        except queue.Empty:
            raise RuntimeError(f"{STUCK} ({timeout:g} s)") from None
        if response is None:
            raise RuntimeError(f"runner exited during {line!r}; see {self.output / 'stderr.log'}")
        if not valid_acknowledgement(line, response):
            raise RuntimeError(response.removeprefix("control error ").removeprefix("control ok "))
        return response.removeprefix("control ok ")

    def execute(self, line: str) -> str:
        words = line.split()
        verb = words[0]
        at = self.runner.elapsed()
        if verb == "help":
            return __doc__.split("These are the broker's own:\n", 1)[1].split("\n\n", 1)[0]
        if verb == "windows-json":
            return self.command("windows").removeprefix("windows ")
        if verb == "status":
            return self.status()
        if verb == "shot" and len(words) <= 2:
            self.shots += 1
            name = f"{self.shots:03d}" + (f"-{words[1]}" if len(words) == 2 else "")
            if not re.fullmatch(r"[A-Za-z0-9_-]+", name):
                raise ValueError("shot names are filename-safe")
            path = self.output / "shots" / f"{name}.png"
            path.parent.mkdir(exist_ok=True)
            self.command(f"capture {path}")
            return str(path)
        if verb == "wait":
            wait = parse_wait(words[1:])
            self.runner.wait_for(wait)
            self.record(at, {"wait": wait})
            return f"wait met after {self.runner.elapsed() - at:.2f} s"
        if verb == "checkpoint" and len(words) in (2, 3) and words[2:] in ([], ["reset"]):
            name = words[1]
            if not re.fullmatch(r"[A-Za-z0-9_-]+", name) or name in self.checkpoints:
                raise ValueError("checkpoint names are unique and filename-safe")
            self.command(f"report {self.output / (name + '.json')}")
            self.command(f"capture {self.output / (name + '.png')}")
            if words[2:]:
                self.command("reset-metrics")
            self.checkpoints.add(name)
            self.record(at, {"checkpoint": name, "reset_metrics": bool(words[2:])})
            return f"{self.output / (name + '.json')}\n{self.output / (name + '.png')}"
        if verb in ("key", "key-down", "key-up") and len(words) == 2:
            line = key_command(words)
        timeout = 30
        if verb == "await-frame" and len(words) > 2 and words[2].isdigit():
            timeout = int(words[2]) / 1000 + 30
        text = self.command(line, timeout)
        if verb not in QUERIES:
            self.record(at, {"command": line})
        if verb == "close":
            code = self.runner.process.wait(timeout=30)
            return f"{text}\nrunner exited with {code}"
        if verb == "windows":
            return describe_windows("control ok " + text)
        return text

    def status(self) -> str:
        process = self.runner.process
        state = "running" if process.poll() is None else f"exited with {process.returncode}"
        lines = [f"broker {os.getpid()}  runner {process.pid} {state}  at {self.runner.elapsed():.1f} s",
                 f"run {self.output}"]
        log = (self.output / "stderr.log").read_text(encoding="utf-8", errors="replace")
        for found in re.finditer(r"^debug: serving (.+)$", log, re.M):
            lines.append(f"debugger {found.group(1)}")
        if process.poll() is None:
            lines.append(describe_windows("control ok " + self.command("windows")))
        return "\n".join(lines)


def serve(output: Path) -> None:
    """The background broker: run the session and answer the socket until the runner exits."""
    metadata = json.loads((output / "session.json").read_text(encoding="utf-8"))
    directory = registry_dir()
    directory.mkdir(mode=0o700, exist_ok=True)
    path = directory / f"{os.getpid()}.sock"
    entry = directory / f"{os.getpid()}.json"
    stopping = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stopping.set())
    if os.name != "nt":
        signal.signal(signal.SIGHUP, lambda *_: stopping.set())
    with (output / "stdout.log").open("w", encoding="utf-8") as stdout, \
            (output / "stderr.log").open("w", encoding="utf-8") as stderr:
        runner = play_session.Runner(metadata["command"], dict(os.environ), output, stdout, stderr)
        broker = Broker(runner, output)
        if os.name == "nt":
            from multiprocessing.connection import Listener
            listener = Listener(family="AF_PIPE")
            endpoint = {"pipe": listener.address}
        else:
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            path.unlink(missing_ok=True)
            listener.bind(str(path))
            listener.listen()
            endpoint = {"socket": str(path)}
        try:
            pending = entry.with_suffix(".tmp")
            pending.write_text(json.dumps({"pid": os.getpid(), "runner_pid": runner.process.pid,
                                           "run": str(output), **endpoint,
                                           "started": time.time()}), encoding="utf-8")
            pending.replace(entry)
            # PipeListener.accept is blocking. Keep runner lifetime independent
            # of new clients on both transports.
            threading.Thread(target=accept_clients, args=(broker, listener), daemon=True).start()
            while runner.process.poll() is None and not stopping.wait(0.1):
                pass
            with broker.idle:
                broker.idle.wait_for(lambda: broker.busy == 0, timeout=60)
        finally:
            listener.close()
            runner.stop()
            remote = metadata.get("device_dir", "")
            if re.fullmatch(r"/data/local/tmp/hitode-[0-9a-f]{32}", remote):
                adb = ["adb", "-s", metadata["serial"]]
                try:
                    for name in ("final.json", "final.png"):
                        subprocess.run([*adb, "pull", f"{remote}/{name}", output / name], timeout=15)
                    subprocess.run([*adb, "shell", "rm", "-rf", remote], timeout=15)
                except (OSError, subprocess.TimeoutExpired) as error:
                    print(error, file=sys.stderr)
            metadata.update(exit_code=runner.process.returncode, wall_seconds=runner.elapsed())
            pending = output / "session.tmp"
            pending.write_text(json.dumps(metadata, indent=2, ensure_ascii=False), encoding="utf-8")
            pending.replace(output / "session.json")
            path.unlink(missing_ok=True)
            entry.unlink(missing_ok=True)


def accept_clients(broker, listener):
    while True:
        try:
            client = listener.accept()
        except OSError:
            return
        if os.name != "nt":
            client = client[0]
        threading.Thread(target=answer, args=(broker, client), daemon=True).start()


@contextmanager
def channel(connection, timeout=None):
    """UTF-8 messages on either transport. Never deserialize pipe input with pickle."""
    with connection:
        if os.name == "nt":
            def read():
                if timeout is not None and not connection.poll(timeout):
                    raise TimeoutError("control reply timed out")
                try:
                    return connection.recv_bytes().decode("utf-8")
                except EOFError:
                    return ""

            yield lambda text: connection.send_bytes(text.encode("utf-8")), read
        else:
            connection.settimeout(timeout)
            with connection.makefile("r", encoding="utf-8") as lines:
                yield lambda text: connection.sendall((text + "\n").encode("utf-8")), lines.readline


def answer(broker: Broker, connection) -> None:
    """One client: a request line in, one JSON reply out, until it hangs up."""
    with channel(connection) as (send, read):
        while line := read():
            if not line.strip():
                continue
            with broker.idle:
                broker.busy += 1
            try:
                try:
                    reply = {"ok": True, "text": broker.execute(line.strip())}
                except (RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
                    reply = {"ok": False, "text": str(error)}
                except queue.Empty:
                    reply = {"ok": False, "text": STUCK}
                send(json.dumps(reply, ensure_ascii=False))
            except OSError:
                return
            finally:
                with broker.idle:
                    broker.busy -= 1
                    broker.idle.notify_all()


def launch(args: argparse.Namespace) -> dict:
    output = args.output.resolve()
    executable, game, environment, removed = play_session.prepare(args, output)
    command = play_session.runner_command(args, output, executable, game, args.seconds)
    if args.debug:
        command.append("--debug")
    metadata = play_session.session_metadata(args, command, executable, game, removed)
    return start_broker(output, environment, metadata)


def start_broker(output: Path, environment: dict, metadata: dict) -> dict:
    metadata["interactive"] = True
    (output / "session.json").write_text(json.dumps(metadata, indent=2, ensure_ascii=False), encoding="utf-8")
    with (output / "broker.log").open("w", encoding="utf-8") as log:
        broker = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "_serve", str(output)],
                                  env=environment, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                  start_new_session=os.name != "nt",
                                  creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    entry = registry_dir() / f"{broker.pid}.json"
    deadline = time.monotonic() + STARTUP_SECONDS
    while not entry.exists():
        if broker.poll() is not None or time.monotonic() > deadline:
            broker.kill()
            raise RuntimeError(f"broker did not start; see {output / 'broker.log'}:\n"
                     + (output / "broker.log").read_text(encoding="utf-8", errors="replace")[-2000:])
        time.sleep(0.05)
    return json.loads(entry.read_text(encoding="utf-8"))


def start(args: argparse.Namespace) -> None:
    try:
        session = launch(args)
    except RuntimeError as error:
        sys.exit(str(error))
    output = session["run"]
    print(f"session {session['pid']}  runner {session['runner_pid']}\nrun {output}\n"
          f"send commands: python3 {Path(__file__).relative_to(ROOT)} --pid {session['pid']} COMMAND")


def alive(session: dict) -> bool:
    if os.name == "nt":
        # os.kill(pid, 0) terminates processes on Windows.
        import _winapi
        try:
            handle = _winapi.OpenProcess(_winapi.SYNCHRONIZE, False, session["pid"])
        except OSError:
            return False
        try:
            return _winapi.WaitForSingleObject(handle, 0) == _winapi.WAIT_TIMEOUT
        finally:
            _winapi.CloseHandle(handle)
    try:
        os.kill(session["pid"], 0)
    except ProcessLookupError:
        return False
    return Path(session["socket"]).exists()


def read_entry(entry: Path) -> dict:
    try:
        return json.loads(entry.read_text(encoding="utf-8"))
    except (FileNotFoundError, PermissionError):
        # Windows reports delete-pending entries as access denied.
        return {}


def sessions() -> list[dict]:
    """Live sessions, newest first; entries of brokers that are gone are removed."""
    found = []
    for entry in registry_dir().glob("*.json"):
        session = read_entry(entry)
        if not session:
            continue
        if not alive(session):
            entry.unlink(missing_ok=True)
            if "socket" in session:
                Path(session["socket"]).unlink(missing_ok=True)
            continue
        found.append(session)
    return sorted(found, key=lambda session: session["started"], reverse=True)


def connect_session(session: dict, timeout=None):
    if os.name == "nt":
        from multiprocessing.connection import Client
        return channel(Client(session["pipe"], family="AF_PIPE"), timeout)
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    client.settimeout(timeout)
    client.connect(session["socket"])
    return channel(client, timeout)


def connect(pid: int | None):
    live = sessions()
    chosen = next((s for s in live if pid is None or s["pid"] == pid), None)
    if chosen is None:
        sys.exit(f"no session {pid}" if pid else "no live session; start one with `start`")
    return connect_session(chosen)


def request(send, read, line: str) -> bool | None:
    """Print the reply to one line; True if it succeeded, None if the session has ended."""
    try:
        send(line)
        reply = read()
    except OSError:
        reply = ""
    if not reply:
        print("the session has ended", file=sys.stderr)
        return None
    reply = json.loads(reply)
    print(reply["text"], file=sys.stdout if reply["ok"] else sys.stderr, flush=True)
    return reply["ok"]


def main(argv: list[str]) -> None:
    if argv[:1] == ["_serve"]:
        serve(Path(argv[1]))
        return
    if argv[:1] == ["start"]:
        parser = argparse.ArgumentParser(prog="hitode_control.py start")
        play_session.add_launch_arguments(parser)
        parser.add_argument("--seconds", type=float, help="wall-clock limit for the runner; none by default")
        parser.add_argument("--debug", action="store_true", help="also serve the debugger socket")
        start(parser.parse_args(argv[1:]))
        return
    if argv[:1] == ["list"]:
        for session in sessions():
            print(f"{session['pid']:>7}  runner {session['runner_pid']:>7}  "
                  f"{time.time() - session['started']:7.0f} s  {session['run']}")
        return
    pid = None
    if argv[:1] == ["--pid"] and len(argv) >= 2:
        pid, argv = int(argv[1]), argv[2:]
    with connect(pid) as (send, read):
        if argv:
            sys.exit(0 if request(send, read, " ".join(argv)) else 1)
        if os.name != "nt":
            import readline  # noqa: F401  (line editing and history for the prompt)
        while True:
            try:
                line = input("hitode> ").strip()
            except EOFError:
                print()
                return
            if line in ("quit", "exit"):
                return
            if line and (request(send, read, line) is None or line == "close"):
                return


if __name__ == "__main__":
    main(sys.argv[1:])
