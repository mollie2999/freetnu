#!/usr/bin/env python3
"""Resize the window of a virtual machine, as a viewer does: tests/qemu/vncsize.py PORT WIDTH HEIGHT
(QEMU with -vnc 127.0.0.1:N listens on port 5900 + N.) Prints the size the screen has afterwards."""
import socket, struct, sys, time

def main():
    port, w, h = map(int, sys.argv[1:4])
    s = socket.create_connection(("127.0.0.1", port)); s.settimeout(10)
    def get(n):
        b = b""
        while len(b) < n:
            d = s.recv(n - len(b))
            if not d: raise EOFError
            b += d
        return b
    get(12); s.sendall(b"RFB 003.008\n")
    get(get(1)[0]); s.sendall(b"\x01"); get(4)          # no password
    s.sendall(b"\x01")
    size = struct.unpack(">HH", get(4)); get(16); get(struct.unpack(">I", get(4))[0])
    s.sendall(struct.pack(">BxHiii", 2, 3, 0, -308, -223))  # raw, and the size of the desktop
    s.sendall(struct.pack(">BBHHHH", 3, 0, 0, 0, 1, 1))
    def updates(until):
        nonlocal size
        while time.time() < until:
            s.settimeout(max(0.1, until - time.time()))
            try: t = get(1)[0]
            except (TimeoutError, socket.timeout): return
            s.settimeout(10)
            if t != 0: raise SystemExit(f"message {t}?")
            for _ in range(struct.unpack(">xH", get(3))[0]):
                x, y, a, b, e = struct.unpack(">HHHHi", get(12))
                if e == 0: get(a * b * 4)
                elif e == -308: size = (a, b); get(16 * struct.unpack(">Bxxx", get(4))[0])
                elif e == -223: size = (a, b)
            s.sendall(struct.pack(">BBHHHH", 3, 1, 0, 0, 1, 1))
    updates(time.time() + 1)
    s.sendall(struct.pack(">BxHHBxIHHHHI", 251, w, h, 1, 0, 0, 0, w, h, 0))
    try: updates(time.time() + 3)
    except (EOFError, OSError): pass  # (the machine was switched off)
    print(f"{size[0]}x{size[1]}")

if __name__ == "__main__": main()
