#!/usr/bin/env python3
"""What a viewer sees of a virtual machine: tests/qemu/vncsee.py PORT OUT.ppm [X Y]...
(QEMU with -vnc 127.0.0.1:N listens on port 5900 + N.) Moves the mouse to every X Y, then writes the
picture and prints its size and the pointer the card shows, if it shows one: its hot spot, its size,
how many of its points are seen, and the colour of the first (blue, green, red). The monitor's
screendump has no pointer in it, and no picture at all when OpenGL made it (virtio-vga-gl)."""
import socket, struct, sys, time

def main():
    s = socket.create_connection(("127.0.0.1", int(sys.argv[1]))); s.settimeout(20)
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
    w, h = struct.unpack(">HH", get(4)); get(16); get(struct.unpack(">I", get(4))[0])
    s.sendall(struct.pack(">BxHii", 2, 2, 0, -239))     # raw, and the pointer by itself
    for x, y in zip(sys.argv[3::2], sys.argv[4::2]): s.sendall(struct.pack(">BBHH", 5, 0, int(x), int(y))); time.sleep(0.3)
    time.sleep(1)
    s.sendall(struct.pack(">BBHHHH", 3, 0, 0, 0, w, h))
    picture, pointer, have = bytearray(w * h * 3), "none", 0
    while have < w * h:
        t = get(1)[0]
        if t == 2: continue                             # a bell
        if t == 3: get(3); get(struct.unpack(">I", get(4))[0]); continue
        if t != 0: raise SystemExit(f"message {t}?")
        for _ in range(struct.unpack(">xH", get(3))[0]):
            x, y, a, b, e = struct.unpack(">HHHHi", get(12))
            if e == -239:
                points = get(a * b * 4); seen = sum(c.bit_count() for c in get((a + 7) // 8 * b))
                pointer = f"hot {x},{y} size {a}x{b} seen {seen} first {points[:3].hex()}"
                continue
            d = get(a * b * 4); have += a * b
            for r in range(b):
                row, o = d[r * a * 4:(r + 1) * a * 4], ((y + r) * w + x) * 3
                for c in range(3): picture[o + c:o + a * 3:3] = row[2 - c::4]
    open(sys.argv[2], "wb").write(b"P6 %d %d 255\n" % (w, h) + picture)
    print(f"{w}x{h}, pointer: {pointer}")

if __name__ == "__main__": main()
