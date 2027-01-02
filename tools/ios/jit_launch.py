#!/usr/bin/env python3
"""Launch the iOS player under a Mac-side debugger that speaks StikDebug's
universal JIT protocol (IOS-JIT-1), so test devices take the iOS 26 TXM path.

The app raises `brk #0xf00d` with the command in x16: 1 prepares a
read-execute region of x1 bytes (x0 = null asks the debugger to allocate)
and returns it in x0; 0 detaches. The CoreDevice debug proxy exposes the raw
gdb-remote stream, so the launcher can issue a whole window of writes
before it reads their replies. On iOS 26 and later the
debugger also writes one byte per 16 KiB page, which is what TXM accepts as
debugger-prepared; earlier systems need only the attach.

usage: xcrun python3 tools/ios/jit_launch.py <device-udid> [--bundle ID]
       [--touch] [--log FILE]
"""
import argparse
import json
import os
import re
import select
import subprocess
import tempfile
import time

REMOTECTL = "/usr/libexec/remotectl"
WINDOW = 16
BRK_F00D = 0xD43E01A0
PAGE = 16 << 10
PC = 0x20
X16 = 0x10


def devicectl(*arguments):
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "result.json")
        subprocess.run(["xcrun", "devicectl", *arguments, "--json-output", path],
                       check=True, stdout=subprocess.DEVNULL)
        with open(path) as file:
            return json.load(file)["result"]


def remote_device(udid):
    """Resolve the selected CoreDevice to the remote service directory's UUID."""
    device = devicectl("device", "info", "details", "--device", udid)
    expected = device["hardwareProperties"]["udid"]
    devices = subprocess.check_output([REMOTECTL, "list"], text=True)
    for uuid in re.findall(r"\b[0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}\b", devices):
        result = subprocess.run([REMOTECTL, "get-property", uuid, "UniqueDeviceID"],
                                capture_output=True, text=True)
        if result.stdout.strip() == expected:
            return uuid
    raise SystemExit(f"no remote device {udid}")


def frame(body):
    return f"${body}#{sum(body.encode()) & 255:02x}".encode()


class Debugger:
    def __init__(self, proxy, log):
        self.proxy = proxy
        self.log = log
        self.buffer = bytearray()
        self.ack = True
        self.pending = 0
        self.sending = False

    def send(self, data):
        if self.log:
            print(">", data.decode(), file=self.log)
        self.proxy.stdin.write(data)
        self.proxy.stdin.flush()

    def requests(self, data, count):
        self.pending = count
        self.sending = True
        self.send(data)
        self.sending = False

    def reply(self, deadline=None):
        if deadline is None:
            deadline = time.monotonic() + 60
        # Keep a partial packet intact if the work deadline expires. Cleanup
        # can then finish this exact reply before issuing the detach.
        prefix = b"+$" if self.ack else b"$"
        while True:
            end = self.buffer.find(b"#")
            if end >= 0 and len(self.buffer) >= end + 3:
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.proxy.stdout], [], [], remaining)[0]:
                raise SystemExit("debugger timed out")
            data = os.read(self.proxy.stdout.fileno(), 4096)
            if not data:
                raise SystemExit("debugger disconnected")
            self.buffer.extend(data)
        if not self.buffer.startswith(prefix):
            raise SystemExit("unexpected debugger packet")
        body = self.buffer[len(prefix):end]
        checksum = int(self.buffer[end + 1:end + 3], 16)
        if self.ack and checksum != sum(body) & 255:
            raise SystemExit("debugger checksum mismatch")
        del self.buffer[:end + 3]
        self.pending -= 1
        if self.ack:
            self.send(b"+")
        if self.log:
            print("<", body.decode(), file=self.log)
        return body.decode()

    def packet(self, text):
        self.requests(frame(text), 1)
        return self.reply()

    def detach(self):
        try:
            if self.sending:
                raise SystemExit("interrupted debugger send")
            deadline = time.monotonic() + 5
            while self.pending:
                self.reply(deadline)
        finally:
            # Still send D on a broken stream. Only a successful drain
            # permits interpreting a subsequent OK as its acknowledgement.
            self.send(frame("D"))
        self.pending = 1
        if self.reply(time.monotonic() + 3) != "OK":
            raise SystemExit("debugger detach failed")

    def prepare(self, address, size):
        for start in range(0, size, WINDOW * PAGE):
            offsets = range(start, min(start + WINDOW * PAGE, size), PAGE)
            writes = b"".join(frame(f"M{address + offset:x},1:00") for offset in offsets)
            self.requests(writes, len(offsets))
            replies = [self.reply() for _ in offsets]
            for offset, reply in zip(offsets, replies):
                if reply != "OK":
                    raise SystemExit(f"prepare page {address + offset:#x}: {reply}")

    def register(self, tid, number):
        reply = self.packet(f"p{number:x};thread:{tid};")
        return int.from_bytes(bytes.fromhex(reply), "little")

    def write(self, tid, number, value):
        reply = self.packet(f"P{number:x}={value.to_bytes(8, 'little').hex()};thread:{tid};")
        if reply != "OK":
            raise SystemExit(f"write register {number:#x}: {reply}")

    def attach(self, pid):
        self.send(b"++")
        for request in ("QSetDetachOnError:1", "QStartNoAckMode"):
            if self.packet(request) != "OK":
                raise SystemExit(f"debugger rejected {request}")
        self.ack = False
        stop = self.packet(f"vAttach;{pid:x}")
        if not stop.startswith("T"):
            raise SystemExit(f"attach failed: {stop}")


def host_info(debugger):
    reply = debugger.packet("qHostInfo")
    return dict(field.split(":", 1) for field in reply.rstrip(";").split(";"))


def serve(debugger, touch, mask):
    """Answers JIT calls until the app detaches or exits."""
    while True:
        reply = debugger.packet("c")
        if reply[:1] in ("W", "X"):
            print(f"process ended: {reply}")
            return True
        fields = dict(field.split(":", 1) for field in reply[3:].split(";") if ":" in field)
        tid = fields.get("thread")
        pc = debugger.register(tid, PC) if tid else None
        word = pc is not None and debugger.packet(f"m{pc & mask:x},4")
        if not word or int.from_bytes(bytes.fromhex(word), "little") != BRK_F00D:
            # Not a JIT call: the app handles its own exception once detached.
            print(f"not a JIT call, detaching: {reply[:3]} at {pc}")
            return
        command = debugger.register(tid, X16)
        debugger.write(tid, PC, pc + 4)
        if command == 0:
            print("app detached the JIT debugger")
            return
        if command != 1:
            raise SystemExit(f"unknown JIT command {command}")
        address, size = debugger.register(tid, 0), debugger.register(tid, 1)
        started = time.monotonic()
        if address == 0:
            reply = debugger.packet(f"_M{size:x},rx")
            if reply.startswith("E"):
                print(f"allocate {size} bytes failed ({reply}); returning 0 for step-down")
                debugger.write(tid, 0, 0)
                continue
            address = int(reply, 16)
        if touch:
            debugger.prepare(address, size)
        debugger.write(tid, 0, address)
        print(f"prepared {size >> 20} MiB at {address:#x} "
              f"in {time.monotonic() - started:.1f} s")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("udid")
    parser.add_argument("--bundle", default="org.hitode.launcher")
    parser.add_argument("--touch", action="store_true",
                        help="write every page even before iOS 26")
    parser.add_argument("--log", help="record gdb-remote packets to this file")
    arguments = parser.parse_args()
    started = time.monotonic()
    pid = devicectl("device", "process", "launch", "--device", arguments.udid,
                    "--start-stopped", "--terminate-existing",
                    arguments.bundle)["process"]["processIdentifier"]
    print(f"launched {arguments.bundle} stopped as pid {pid} "
          f"in {time.monotonic() - started:.1f} s")
    started = time.monotonic()
    device = remote_device(arguments.udid)
    command = [REMOTECTL, "netcat", device, "com.apple.internal.dt.remote.debugproxy"]
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proxy:
        log = open(arguments.log, "w") if arguments.log else None
        debugger = Debugger(proxy, log)
        try:
            exited = False
            try:
                debugger.attach(pid)
                print(f"attached in {time.monotonic() - started:.1f} s")
                started = time.monotonic()
                info = host_info(debugger)
                touch = arguments.touch or int(info["os_version"].split(".")[0]) >= 26
                mask = (1 << int(info.get("addressing_bits", 47))) - 1
                exited = serve(debugger, touch, mask)
            finally:
                if not exited and not debugger.ack:
                    debugger.detach()
            print(f"served until detach in {time.monotonic() - started:.1f} s")
        finally:
            proxy.terminate()
            if log:
                log.close()


if __name__ == "__main__":
    main()
