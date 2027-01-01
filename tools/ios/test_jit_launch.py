"""Debugger window and detach sequencing (IOS-JIT-1)."""
import unittest
from unittest.mock import Mock, call, patch

import jit_launch as jit


class DebuggerTests(unittest.TestCase):
    def setUp(self):
        self.proxy = Mock()
        self.debugger = jit.Debugger(self.proxy, None)
        self.debugger.ack = False
        self.ready = [self.proxy.stdout], [], []
        self.timeout = [], [], []
        self.select = self.enter_mock("jit_launch.select.select")
        self.select.return_value = self.ready
        self.read = self.enter_mock("jit_launch.os.read")

    def enter_mock(self, target):
        patcher = patch(target)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def test_mid_window_error_stops_writes_and_consumes_all_replies(self):
        self.read.side_effect = [jit.frame("E09") + jit.frame("OK") * 15, jit.frame("OK")]
        with self.assertRaisesRegex(SystemExit, "E09"):
            self.debugger.prepare(0, 17 * jit.PAGE)
        self.assertEqual(self.debugger.pending, 0)
        self.debugger.detach()
        writes = b"".join(jit.frame(f"M{i * jit.PAGE:x},1:00") for i in range(16))
        self.assertEqual(self.proxy.stdin.write.call_args_list, [call(writes), call(jit.frame("D"))])

    def test_partial_reply_resumes_before_detach(self):
        self.select.side_effect = [self.ready, self.timeout, self.ready, self.ready]
        self.read.side_effect = [jit.frame("OK") + b"$O", b"K#9a" + jit.frame("OK"), jit.frame("E01")]
        with self.assertRaisesRegex(SystemExit, "timed out"):
            self.debugger.prepare(0, 3 * jit.PAGE)
        self.assertEqual(self.debugger.pending, 2)
        with self.assertRaisesRegex(SystemExit, "detach failed"):
            self.debugger.detach()
        self.assertEqual(self.debugger.pending, 0)
        self.proxy.stdin.write.assert_called_with(jit.frame("D"))

    def test_stalled_drain_sends_detach_without_consuming_late_ok(self):
        self.select.side_effect = [self.timeout, self.timeout]
        self.read.return_value = jit.frame("OK")
        with self.assertRaisesRegex(SystemExit, "timed out"):
            self.debugger.prepare(0, jit.PAGE)
        with self.assertRaisesRegex(SystemExit, "timed out"):
            self.debugger.detach()
        self.assertLessEqual(self.select.call_args.args[-1], 5)
        self.proxy.stdin.write.assert_called_with(jit.frame("D"))
        self.read.assert_not_called()

    def test_incomplete_send_never_accepts_a_detach_reply(self):
        self.proxy.stdin.flush.side_effect = [BrokenPipeError(), None]
        with self.assertRaises(BrokenPipeError):
            self.debugger.prepare(0, jit.PAGE)
        with self.assertRaisesRegex(SystemExit, "interrupted"):
            self.debugger.detach()
        self.proxy.stdin.write.assert_called_with(jit.frame("D"))
        self.read.assert_not_called()
