"""Create a private launcher import link on the NAS host, outside Compose."""

import argparse
import base64
import getpass
import json
import os
from pathlib import Path
import re
import secrets
from urllib.parse import urlsplit
import warnings


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True, help="HTTPS origin including port")
    parser.add_argument("--secret-file", type=Path, default=os.getenv("HITODE_NAS_SECRET"))
    parser.add_argument("--passphrase", action="store_true", help="prompt for an existing repository passphrase")
    args = parser.parse_args()
    if not args.secret_file:
        parser.error("set HITODE_NAS_SECRET or specify --secret-file")
    try:
        url = urlsplit(args.endpoint)
        if (url.scheme != "https" or not url.hostname or url.username is not None
                or url.path not in ("", "/") or url.query or url.fragment or url.port == 0
                or any(c.isspace() or c == "\\" for c in args.endpoint)):
            raise ValueError
        secret = args.secret_file.read_bytes().rstrip(b"\n")
        if not re.fullmatch(rb"[0-9a-fA-F]{64}", secret):
            raise ValueError
    except (ValueError, OSError):
        parser.error("expected an HTTPS origin and a readable 64-digit hexadecimal secret file")

    if args.passphrase:
        with warnings.catch_warnings():
            warnings.simplefilter("error", getpass.GetPassWarning)
            try:
                phrase = getpass.getpass("Repository passphrase: ")
            except (getpass.GetPassWarning, EOFError):
                parser.error("a private terminal is required")
        if not phrase.strip():
            parser.error("empty passphrase")
    else:
        phrase = secrets.token_urlsafe(32)
    bundle = {
        "v": 2, "encrypt": True, "autoSyncOnLaunch": True, "autoSyncOnExit": True,
        "backend": {
            "kind": "s3", "endpoint": args.endpoint.rstrip("/"), "region": "us-east-1",
            "bucket": "hitode-saves", "accessKeyId": "hitode-player", "forcePathStyle": True,
        },
        "s3SecretAccessKey": secret.decode("ascii"), "passphrase": phrase,
    }
    raw = json.dumps(bundle, separators=(",", ":")).encode()
    print("hitode-cloud://v2#" + base64.urlsafe_b64encode(raw).rstrip(b"=").decode())


if __name__ == "__main__":
    main()
