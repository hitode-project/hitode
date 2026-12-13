"""Frame host-count tests with a synthetic schedule trace.

Run: python -m unittest discover -s tools/performance -p test_frame_host.py
"""
from pathlib import Path
import tempfile
import unittest

import frame_host


class FrameHostTests(unittest.TestCase):
    def test_deltas_follow_frames_and_mark_catch_up(self):
        period = 16_666_666
        lines = ["time_ns\tevent\tcontext\ta\tb\tc"]
        # The third frame ran partly on slower cores.
        counts = [(100, 50, 50), (1100, 550, 550), (3100, 1550, 1250), (4100, 2050, 1750)]
        times = [0, period, 3 * period, 4 * period]
        for n, (at, (instructions, cycles, fastest)) in enumerate(zip(times, counts)):
            lines.append(f"{at}\tframe\t1\t{n}\t0\t{period}")
            lines.append(f"{at + 1000}\tframe_host\t1\t{instructions}\t{cycles}\t{fastest}")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "schedule.tsv"
            path.write_text("\n".join(lines) + "\n", encoding="utf-8")
            deltas = frame_host.frames(path)
        self.assertEqual(
            deltas, [(1000, 500, 1, True), (2000, 1000, 2, False), (1000, 500, 1, True)])
        self.assertIn("frames 3", frame_host.summary(deltas))


if __name__ == "__main__":
    unittest.main()
