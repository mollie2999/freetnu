#!/usr/bin/env python3
"""Files for tests of network cards: GET /f gives MB megabytes that are different each time the server starts, GET /sum their
SHA-256; PUT /x answers with the SHA-256 of what came. Only for this computer (the virtual machine reaches it at 10.0.2.2).
  tests/qemu/file_server.py PORT [MB]"""
import hashlib, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DATA = os.urandom(int(sys.argv[2]) << 20 if len(sys.argv) > 2 else 60 << 20)
SUM = hashlib.sha256(DATA).hexdigest().encode() + b"\n"

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def give(self, b):
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self): self.give(SUM if self.path == "/sum" else DATA)
    def do_PUT(self):
        if "100-continue" in self.headers.get("Expect", ""): self.send_response_only(100); self.end_headers()
        h, n = hashlib.sha256(), int(self.headers["Content-Length"])
        while n > 0:
            b = self.rfile.read(min(n, 1 << 16))
            if not b: return
            h.update(b); n -= len(b)
        self.give(h.hexdigest().encode() + b"\n")
    def log_message(self, *a): pass

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
