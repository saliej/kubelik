"""An image registry with one tiny image, for tests. Pulling needs the user `me`.

Usage: registry.py PORT PASSWORD
"""

import base64
import gzip
import hashlib
import io
import json
import socket
import sys
import tarfile
from http.server import BaseHTTPRequestHandler, HTTPServer

CONFIG = "application/vnd.oci.image.config.v1+json"
LAYER = "application/vnd.oci.image.layer.v1.tar+gzip"
MANIFEST = "application/vnd.oci.image.manifest.v1+json"


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def describe(media_type, data):
    return {"mediaType": media_type, "digest": digest(data), "size": len(data)}


archive = io.BytesIO()
with tarfile.open(fileobj=archive, mode="w") as tar:
    tar.addfile(tarfile.TarInfo("empty"))
layer = gzip.compress(archive.getvalue())
config = json.dumps({
    "architecture": "amd64",
    "os": "linux",
    "config": {"Cmd": ["/missing"]},
    "rootfs": {"type": "layers", "diff_ids": [digest(archive.getvalue())]},
}).encode()
manifest = json.dumps({
    "schemaVersion": 2,
    "mediaType": MANIFEST,
    "config": describe(CONFIG, config),
    "layers": [describe(LAYER, layer)],
}).encode()
objects = {digest(layer): (LAYER, layer), digest(config): (CONFIG, config)}
for name in ("1", digest(manifest)):
    objects[name] = (MANIFEST, manifest)
login = "Basic " + base64.b64encode(f"me:{sys.argv[2]}".encode()).decode()


class Handler(BaseHTTPRequestHandler):
    def handle(self):
        # containerd tries TLS first. It continues without TLS if the answer looks like HTTP.
        if self.connection.recv(1, socket.MSG_PEEK) == b"\x16":
            self.wfile.write(b"HTTP/1.0 400 Bad Request\r\n\r\n")
        else:
            super().handle()

    def do_GET(self):
        media_type, data = objects.get(self.path.rsplit("/", 1)[1], ("text/plain", b""))
        if self.headers.get("Authorization") != login:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="test"')
            media_type, data = "text/plain", b""
        else:
            self.send_response(200 if data else 404)
            self.send_header("Docker-Content-Digest", digest(data))
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command == "GET":
            self.wfile.write(data)

    do_HEAD = do_GET


HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
