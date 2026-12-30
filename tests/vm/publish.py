#!/usr/bin/env python3
"""Create an update source with signed releases, in the formats of minisign.

Usage: publish.py DIRECTORY VERSION ARCHIVE

Prints the public key. The secret key stays in the directory, because this is only a test.
"""

import base64
import hashlib
import pathlib
import shutil
import subprocess
import sys

# Always 8 bytes.
KEY_ID = b"kubelikt"


def openssl(*arguments):
    return subprocess.run(["openssl", *arguments], check=True, capture_output=True).stdout


def main():
    directory, version, archive = sys.argv[1:]
    root = pathlib.Path(directory)
    release = root / version
    (root / "channels").mkdir(parents=True, exist_ok=True)
    release.mkdir(exist_ok=True)
    key = root / "secret.pem"
    if not key.exists():
        openssl("genpkey", "-algorithm", "ed25519", "-out", str(key))
    public = openssl("pkey", "-in", str(key), "-pubout", "-outform", "DER")[-32:]

    def sign(data):
        message = root / "message"
        message.write_bytes(data)
        return openssl("pkeyutl", "-sign", "-inkey", str(key), "-rawin", "-in", str(message))

    name = f"kbk-{version}-linux-amd64.tar.gz"
    shutil.copyfile(archive, release / name)
    digest = hashlib.sha256((release / name).read_bytes()).hexdigest()
    sums = f"{digest}  {name}\n".encode()
    (release / "SHA256SUMS").write_bytes(sums)
    signature = sign(hashlib.blake2b(sums).digest())
    comment = f"kubelik {version}".encode()
    lines = [
        b"untrusted comment: test",
        base64.b64encode(b"ED" + KEY_ID + signature),
        b"trusted comment: " + comment,
        base64.b64encode(sign(signature + comment)),
    ]
    (release / "SHA256SUMS.minisig").write_bytes(b"\n".join(lines) + b"\n")
    (root / "channels" / "stable").write_text(f"{version}\n")
    print(base64.b64encode(b"Ed" + KEY_ID + public).decode())


main()
