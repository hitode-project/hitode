"""Test the interactive control broker against an authored stand-in runner.

Run: python3 -m unittest discover -s tools/debug -p test_hitode_control.py
The stand-in speaks the --control-stdin protocol; no game or runner is used.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import hitode_control  # noqa: E402
import play_session  # noqa: E402

TOOL = Path(__file__).resolve().parent / "hitode_control.py"

# Acknowledges commands as adv-run --control-stdin does; every `windows`
# query presents one more frame.
STAND_IN = textwrap.dedent("""\
    import json, sys
    frames = 0
    for line in sys.stdin:
        words = line.split()
        verb = words[0]
        if verb == "windows":
            frames += 1
            reply = "windows " + json.dumps({"frames": frames, "top": 65538, "focus": 65538,
                "active": 65538, "capture": 0, "windows": [
                {"hwnd": 65538, "parent": 0, "id": 0, "class": "Main", "text": "Title",
                 "visible": True, "enabled": True},
                {"hwnd": 65540, "parent": 0, "id": 0, "class": "Hidden", "text": "",
                 "visible": False, "enabled": True}]})
        elif verb in ("capture", "report"):
            with open(line.split(" ", 1)[1].strip(), "w") as out:
                out.write(json.dumps({"frames": frames}))
            reply = verb
        elif verb == "key" and words[1:] and words[1].isdigit():
            reply = "key " + words[1]
        elif verb in ("click", "reset-metrics", "close"):
            reply = " ".join(words)
        else:
            print("control error unsupported " + verb, flush=True)
            continue
        print("control ok " + reply, flush=True)
        if verb == "close":
            break
""")


class ParsingTests(unittest.TestCase):
    def test_key_names_become_virtual_keys_and_numbers_pass(self):
        self.assertEqual(hitode_control.key_command(["key", "Enter"]), "key 13")
        self.assertEqual(hitode_control.key_command(["key-down", "ctrl"]), "key-down 17")
        self.assertEqual(hitode_control.key_command(["key-up", "f5"]), "key-up 116")
        self.assertEqual(hitode_control.key_command(["key", "a"]), "key 65")
        self.assertEqual(hitode_control.key_command(["key", "0x0d"]), "key 0x0d")
        with self.assertRaisesRegex(ValueError, "unknown key"):
            hitode_control.key_command(["key", "hyper"])

    def test_waits_parse_into_validated_schedule_waits(self):
        self.assertEqual(hitode_control.parse_wait(["window", "Main", "Menu"]), {"window": "Main Menu"})
        self.assertEqual(hitode_control.parse_wait(["--timeout", "5", "frames", "3"]),
                         {"timeout": 5.0, "frames": 3})
        self.assertEqual(hitode_control.parse_wait(["hit", "10", "-2", "OK"]),
                         {"hit": [10, -2], "text": "OK"})
        for words in (["frames"], ["frames", "0"], ["hit", "1"], ["--timeout", "0", "frames", "1"], []):
            with self.subTest(words=words), self.assertRaises(ValueError):
                hitode_control.parse_wait(words)


class SessionTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.environment = dict(os.environ, TMPDIR=str(self.root))
        # Python runs the authored script as the first positional argument on both hosts.
        (self.root / "game.exe").write_text(STAND_IN, encoding="utf-8")
        self.output = self.root / "run"

    def wait_broker(self, pid):
        # The close acknowledgement precedes the broker releasing its log.
        if os.name == "nt":
            deadline = time.monotonic() + 10
            while hitode_control.alive({"pid": int(pid)}):
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)

    def tool(self, *args, check=True):
        result = subprocess.run([sys.executable, str(TOOL), *args], env=self.environment,
                                capture_output=True, text=True, timeout=60)
        if check:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def test_commands_reach_the_running_session_and_explored_steps_replay(self):
        started = self.tool("start", "--binary", sys.executable, "--exe", str(self.root / "game.exe"),
                            "--wine", str(self.root), "--output", str(self.output))
        pid = started.stdout.split()[1]
        self.assertIn(pid, self.tool("list").stdout)
        session = ["--pid", pid]
        status = self.tool(*session, "status").stdout
        self.assertIn("running", status)
        self.assertIn('0x10002 Main "Title"', status)
        self.assertNotIn("Hidden", status)
        self.assertEqual(self.tool(*session, "key", "enter").stdout.strip(), "key 13")
        self.assertEqual(self.tool(*session, "click", "320", "240").stdout.strip(), "click 320 240")
        self.assertIn("wait met", self.tool(*session, "wait", "frames", "2").stdout)
        shot = Path(self.tool(*session, "shot", "menu").stdout.strip())
        self.assertEqual(shot, self.output / "shots" / "001-menu.png")
        self.assertTrue(shot.exists())
        self.tool(*session, "checkpoint", "first", "reset")
        self.assertTrue((self.output / "first.json").exists())
        refused = self.tool(*session, "checkpoint", "first", check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("unique", refused.stderr)
        failed = self.tool(*session, "menus", check=False)
        self.assertEqual(failed.returncode, 1)
        self.assertIn("unsupported menus", failed.stderr)
        self.assertIn("frames", self.tool(*session, "windows").stdout)
        self.assertIn("runner exited with 0", self.tool(*session, "close").stdout)
        self.wait_broker(pid)
        deadline = time.monotonic() + 10
        while self.tool("list").stdout and time.monotonic() < deadline:
            time.sleep(0.1)
        self.assertEqual(self.tool("list").stdout, "")
        self.assertIn("no session", self.tool(*session, "status", check=False).stderr)

        steps = play_session.load_schedule(self.output / "schedule.jsonl")
        self.assertEqual([{key: value for key, value in step.items() if key != "at"} for step in steps], [
            {"command": "key 13"}, {"command": "click 320 240"}, {"wait": {"frames": 2}},
            {"checkpoint": "first", "reset_metrics": True}, {"command": "close"}])
        metadata = json.loads((self.output / "session.json").read_text(encoding="utf-8"))
        self.assertTrue(metadata["interactive"])
        self.assertNotIn("--seconds", metadata["command"])
        self.assertEqual(metadata["exit_code"], 0)

    def test_prompt_reads_commands_until_close(self):
        started = self.tool("start", "--binary", sys.executable, "--exe", str(self.root / "game.exe"),
                            "--wine", str(self.root), "--output", str(self.output), "--seconds", "600")
        pid = started.stdout.split()[1]
        result = subprocess.run([sys.executable, str(TOOL), "--pid", pid], input="key space\nbogus\nclose\n",
                                env=self.environment, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("key 32", result.stdout)
        self.assertIn("unsupported bogus", result.stderr)
        self.assertIn("runner exited with 0", result.stdout)
        self.wait_broker(pid)
        command = json.loads((self.output / "session.json").read_text(encoding="utf-8"))["command"]
        self.assertEqual(command[command.index("--seconds") + 1], "600.0")


if __name__ == "__main__":
    unittest.main()
