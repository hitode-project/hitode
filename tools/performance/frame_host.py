#!/usr/bin/env python3
"""Owner-thread host work per guest frame from a --schedule-profile trace.

Usage: python tools/performance/frame_host.py SCHEDULE_TSV [--from-s A] [--to-s B]
Reads the frame_host rows (macOS) that follow each completed guest frame and
prints retired host instructions and cycles per frame over the window, in
millions. Instruction counts do not depend on host load, core type or
frequency, so two runs compare on a busy machine. Cycles add IPC, which
depends on the core: --fastest keeps only frames run wholly on the fastest
cores. A frame that took more than one guest frame period also did catch-up
work; --one-period keeps only frames of one period.
"""

import argparse
import csv


def frames(path, begin_s=None, end_s=None):
    """Per-frame (instructions, cycles, period multiple, wholly fastest) deltas."""
    rows = []
    with open(path, encoding="utf-8", newline="") as stream:
        for row in csv.DictReader(stream, delimiter="\t"):
            if row["event"] in ("frame", "frame_host"):
                rows.append(row)
    out, last, frame_at = [], None, None
    previous_frame = None
    for row in rows:
        at = int(row["time_ns"]) / 1e9
        if row["event"] == "frame":
            frame_at = (at, int(row["c"]))
            continue
        counts = (int(row["a"]), int(row["b"]), int(row["c"]))
        if last is not None and frame_at is not None and previous_frame is not None:
            inside = (begin_s is None or at >= begin_s) and (end_s is None or at < end_s)
            period = frame_at[1] / 1e9 if frame_at[1] else None
            multiple = round((frame_at[0] - previous_frame) / period) if period else 1
            if inside:
                cycles = counts[1] - last[1]
                fastest = counts[2] - last[2] == cycles
                out.append((counts[0] - last[0], cycles, max(multiple, 1), fastest))
        last = counts
        previous_frame = frame_at[0] if frame_at else None
    return out


def summary(deltas):
    if not deltas:
        return "no frames"
    instructions = sorted(d[0] for d in deltas)
    cycles = sorted(d[1] for d in deltas)
    pick = lambda values, p: values[min(len(values) - 1, int(len(values) * p))]
    total_i, total_c = sum(instructions), sum(cycles)
    return (f"frames {len(deltas)} | instructions/frame mean {total_i / len(deltas) / 1e6:.2f}M "
            f"p50 {pick(instructions, .5) / 1e6:.2f}M p95 {pick(instructions, .95) / 1e6:.2f}M | "
            f"cycles/frame mean {total_c / len(deltas) / 1e6:.2f}M p50 {pick(cycles, .5) / 1e6:.2f}M | "
            f"IPC {total_i / total_c if total_c else 0:.2f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("schedule")
    parser.add_argument("--from-s", type=float)
    parser.add_argument("--to-s", type=float)
    parser.add_argument("--one-period", action="store_true")
    parser.add_argument("--fastest", action="store_true")
    args = parser.parse_args()
    deltas = frames(args.schedule, args.from_s, args.to_s)
    if args.one_period:
        deltas = [d for d in deltas if d[2] == 1]
    if args.fastest:
        deltas = [d for d in deltas if d[3]]
    print(summary(deltas))


if __name__ == "__main__":
    main()
