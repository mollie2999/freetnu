#!/usr/bin/env python3
"""A file and its checksum for the tests of network cards: /f gives it, /sum its SHA-1; what is PUT to /f is compared.
usage: tests/qemu/sum_server.py PORT [MB]"""
import hashlib, http.server, os, sys

DATA = os.urandom(int(sys.argv[2] if len(sys.argv) > 2 else 60) << 20)
SUM = hashlib.sha1(DATA).hexdigest()

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def answer(self, b):
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self): self.answer(DATA if self.path == "/f" else (SUM + "\n").encode())
    def do_PUT(self):
        n = int(self.headers["Content-Length"]); h = hashlib.sha1()
        if self.headers.get("Expect") == "100-continue": self.send_response_only(100); self.end_headers()
        while n and (b := self.rfile.read(min(n, 1 << 16))): h.update(b); n -= len(b)
        self.answer(b"same\n" if h.hexdigest() == SUM else b"different\n")
    def log_message(self, *a): pass

http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
