#!/usr/bin/env python3
"""Reject launcher HTTP clients that would panic on Android.

reqwest verifies certificates with rustls-platform-verifier unless a client
names its own roots. On Android that verifier panics at the first HTTPS
connection, because the launcher doesn't set up its JNI side. No other platform
shows it, so each client must call `tls_certs_only` with
`metadata::system_certificates()`. A client that Android never builds carries a
`// not-android: why` comment on the same or the previous line. Test modules
are not checked.
Tests: python3 -m unittest tools/android/test_check_tls.py
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "vfs"))
from check_namespace import TEST_FILE, production  # noqa: E402

ROOTS = [Path("apps/adv-launcher/src-tauri/src"), Path("apps/adv-launcher/src-tauri/plugins")]
CLIENT = re.compile(r"\bClient::(builder|new)\(|\bClientBuilder::new\(|\breqwest::(blocking::)?get\(")
FUNCTION = re.compile(r"^\s*(pub(\([^)]*\))? )?(async )?fn ")


def unsafe_clients(source: str) -> list[tuple[int, str]]:
    """The lines that make a client without naming its roots in the same function."""
    if "reqwest" not in source:
        return []
    lines = source.splitlines()
    bad = []
    for number, line in production(lines):
        if not CLIENT.search(line.split("//", 1)[0]):
            continue
        previous = lines[number - 2] if number > 1 else ""
        if "// not-android:" in line or "// not-android:" in previous:
            continue
        rest = []
        for after in lines[number:]:
            # The next client or function has to name its own.
            if FUNCTION.match(after) or CLIENT.search(after):
                break
            rest.append(after.split("//", 1)[0])
        if ".tls_certs_only(" not in "\n".join([line, *rest]):
            bad.append((number, line.strip()))
    return bad


def main() -> int:
    bad = []
    for root in ROOTS:
        for path in sorted(root.rglob("*.rs")):
            if not TEST_FILE.search(path.as_posix()):
                bad += [f"{path}:{number}: {line}" for number, line in unsafe_clients(path.read_text())]
    if bad:
        print("on Android an HTTP client must call tls_certs_only(metadata::system_certificates()?)"
              " (or mark `// not-android: why`):")
        print("\n".join(f"  {entry}" for entry in bad))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
