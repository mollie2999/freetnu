#!/usr/bin/env python3
"""Why the browser is slow: the browser of a live image does the same things every time, and the times are written down.

  bench.py ISO OUT [--clothes DIR] [--pref NAME=VALUE]... [--css TEXT] [--only scroll,wheel,...] [--env NAME=VALUE]...
           [--size 1920x1080] [--mem 6G] [--smp 4] [--port 9200] [--options "..."] [--files DIR] [--kernel FILE] [--net SPEC]
           [--do COMMAND] [--stay] [-- QEMU ARGS]

ISO: astraOS or the KDE edition of FreeTNU (x86_64; -aarch64 in the name: 64-bit ARM, which a Mac runs at full speed).
--clothes: apps/browser/src of astraOS, instead of what the image has. --files: a tree that is laid over the root.
--kernel: another kernel (kernel/target/.../release/freetnu) instead of the image's.
--net: how the line is, "delay=40,loss=1,dns=silent" (line.py); the part "search" looks at that.
--do: a command (as root) before the browser starts.
--tabs: how many tabs the part "tabs" opens, and how many MB each takes (with --mem 4G they do not fit).
--stay: the machine stays on afterwards (console on the port, root / freetnu).
Results: OUT/result.json, and a table. What the parts are: PARTS below. The image itself is not changed.
"""
import argparse, select, socket, http.server, json, os, queue, re, shutil, subprocess, sys, tarfile, io, threading, time, urllib.parse
HERE = os.path.dirname(os.path.abspath(__file__)); sys.path[:0] = [HERE, os.path.join(HERE, "..", "..", "tools")]
import vm

# ------------------------------------------------------------------ the host's side
class Host:
    """Serves the pages, hands out what the browser is to do, takes what it says."""
    def __init__(self, port, files):
        self.next, self.done, self.says, self.log = queue.Queue(), queue.Queue(), queue.Queue(), []; self.delay = 0.0; host = self
        class H(http.server.SimpleHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def __init__(self, *a, **k): super().__init__(*a, directory=files, **k)
            def log_message(self, *a): pass
            def give(self, b, kind="application/json", code=200):
                self.send_response(code); self.send_header("Content-Type", kind); self.send_header("Content-Length", str(len(b))); self.send_header("Cache-Control", "no-store"); self.end_headers(); self.wfile.write(b)
            def do_GET(self):
                p = urllib.parse.urlparse(self.path); host.log.append((time.time(), self.path))
                if p.path == "/next":
                    b = None; end = time.time() + 50
                    while b is None and time.time() < end:
                        # (a browser that has been closed takes no work any more)
                        if select.select([self.connection], [], [], 0)[0] and not self.connection.recv(1, socket.MSG_PEEK): return
                        try: b = host.next.get(timeout=.2)
                        except queue.Empty: pass
                    return self.give((b or "").encode(), "text/plain", 200 if b else 204)
                if host.delay: time.sleep(host.delay)
                if p.path == "/suggest": w = urllib.parse.parse_qs(p.query).get("q", [""])[0]; return self.give(json.dumps([f"{w} {x}" for x in ("roma", "meteo", "ricette", "notizie", "mappa", "prezzo", "2026", "immagini", "traduzione", "come si fa")]).encode())
                super().do_GET()
            def do_POST(self):
                b = self.rfile.read(int(self.headers.get("Content-Length", 0))); (host.done if self.path == "/done" else host.says).put(json.loads(b or b"null")); self.give(b"{}")
        class S(http.server.ThreadingHTTPServer): daemon_threads = True; request_queue_size = 128
        self.s = S(("127.0.0.1", port), H); self.port = port; threading.Thread(target=self.s.serve_forever, daemon=True).start()
    def tell(self, js, secs=60):
        """Runs JavaScript in the browser's own window, with all rights."""
        while not self.done.empty(): self.done.get()
        self.next.put(js); return self.done.get(timeout=secs)
    def hear(self, what, secs):
        end = time.time() + secs
        while True:
            r = self.says.get(timeout=max(.1, end - time.time()))
            if r["what"] == what: return r
    def quiet(self):
        while not self.says.empty(): self.says.get()

def pictures(to):
    """The pages with small pictures and films, made once."""
    if os.path.exists(to + "/film/ready"): shutil.copytree(HERE + "/www", to, dirs_exist_ok=True); return
    os.makedirs(to + "/img", exist_ok=True); os.makedirs(to + "/film", exist_ok=True); shutil.copytree(HERE + "/www", to, dirs_exist_ok=True); ff = lambda *a: subprocess.run(["ffmpeg", "-y", "-loglevel", "error", *a], check=True)
    ff("-f", "lavfi", "-i", "mandelbrot=size=640x400:rate=1", "-frames:v", "24", "-start_number", "0", "-q:v", "4", to + "/img/%d.jpg"); ff("-f", "lavfi", "-i", "testsrc2=size=64x64:rate=1", "-frames:v", "24", "-start_number", "0", to + "/img/icon%d.png")
    src = ["-f", "lavfi", "-i", "mandelbrot=size=1920x1080:rate=30,noise=alls=8:allf=t", "-t", "10", "-pix_fmt", "yuv420p"]
    ff(*src, "-c:v", "libx264", "-preset", "veryfast", "-b:v", "5M", "-movflags", "+faststart", to + "/film/h264.mp4"); ff("-i", to + "/film/h264.mp4", "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8", "-row-mt", "1", "-b:v", "4M", to + "/film/vp9.webm"); ff("-i", to + "/film/h264.mp4", "-c:v", "libsvtav1", "-preset", "12", "-b:v", "3M", to + "/film/av1.mp4"); open(to + "/film/ready", "w").close()

# ------------------------------------------------------------------ the image, with a small layer over it
def member(t, name, data, mode=0o644, uid=0): i = tarfile.TarInfo(name); i.size, i.mode, i.uid, i.gid = len(data), mode, uid, uid; t.addfile(i, io.BytesIO(data))
def folder(t, name, mode=0o755, uid=0): i = tarfile.TarInfo(name); i.type, i.mode, i.uid, i.gid = tarfile.DIRTYPE, mode, uid, uid; t.addfile(i)
def out_of(iso, path, by):
    """A file of an ISO."""
    if os.path.exists(by): os.chmod(by, 0o600); os.remove(by)
    subprocess.run(["xorriso", "-osirrox", "on", "-indev", iso, "-extract", path, by], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); os.chmod(by, 0o600); return open(by, "rb").read()

def layer(a, iso, to):
    """What a test needs beside the image: somebody to sign in as, a console, the hook in the browser."""
    import hashlib; sh = lambda w: "$tnu$73616c74$" + hashlib.sha256(b"73616c74" + w.encode()).hexdigest(); hook = open(HERE + "/hook.js").read().replace("@PORT@", str(a.port + 9)); cfg = None
    if a.clothes: cfg = open(a.clothes + "/planet.cfg").read()
    elif not a.kde: cfg = a.planet
    else: cfg = "// first line\n"
    more = "".join("try { defaultPref(%s, %s); } catch (e) {}\n" % (json.dumps(k), v if re.fullmatch(r"-?\d+|true|false", v) else json.dumps(v)) for k, v in (p.split("=", 1) for p in a.pref))
    css = "".join(open(a.clothes + "/chrome.css").read() if a.clothes else a.look) + "\n" + a.css if (a.clothes or a.css) and not a.kde else None
    with tarfile.open(to, "w", format=tarfile.USTAR_FORMAT) as t:
        member(t, "usr/lib/firefox/planet.cfg", (cfg + "\n" + more + hook).encode())
        if a.kde: member(t, "usr/lib/firefox/defaults/pref/autoconfig.js", b'// ours\npref("general.config.filename", "planet.cfg"); pref("general.config.obscure_value", 0); pref("general.config.sandbox_enabled", false);\n')
        if css: member(t, "System/Library/Astra/browser/chrome.css", css.encode())
        if a.clothes and not a.kde:
            for f, p in (("start.html", "System/Library/Astra/browser/start.html"), ("policies.json", "usr/lib/firefox/distribution/policies.json")): member(t, p, open(f"{a.clothes}/{f}", "rb").read())
        if not a.kde:
            member(t, "etc/passwd", b"root:x:0:0:root:/root:/bin/tsh\nmessagebus:x:101:101:D-Bus:/run/dbus:/bin/false\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\nada:x:1000:1000:Ada:/home/ada:/bin/tsh\n")
            member(t, "etc/shadow", f"root:{sh('freetnu')}:20000:0:99999:7:::\nmessagebus:!:20000:0:99999:7:::\nnobody:!:20000:0:99999:7:::\nada:{sh('ada')}:20000:0:99999:7:::\n".encode(), 0o600)
            member(t, "etc/group", (re.sub(r"^((?:audio|video|users|netdev|bluetooth):x:\d+:).*$", r"\1ada", a.group, flags=re.M).rstrip() + "\nada:x:1000:\n").encode())
            member(t, "etc/bootd/services/90-test.service", b"[Service]\nDescription=Test console\nType=simple\nExec=/sbin/login\nRestart=always\nForeground=yes\n")
            member(t, "etc/astra/people.json", json.dumps({"all": [{"user": "ada", "name": "Ada", "face": "", "auto": True}], "last": "ada", "developer": False}).encode())
            # (an installed astraOS makes itself known to the project's server a minute after its start: not one that lives for a test)
            member(t, "System/Library/Astra/site", b"http://localhost:9\n")
            for d in ("home/ada", "home/ada/.config", "home/ada/.config/astra", "home/ada/Desktop"): folder(t, d, 0o700, 1000)
            member(t, "home/ada/.config/astra/settings.json", b'{"lang": "en", "region": "US", "shade": "light", "done": true, "screen_plugged": 0, "screen_battery": 0, "sleep_battery": 0, "saver_after": 0, "natural": false}', uid=1000)
        env = "".join(e + "\n" for e in a.env)
        if env: member(t, "etc/astra/environment" if not a.kde else "etc/environment", env.encode())
        for d, _, fs in os.walk(a.files) if a.files else []:
            for f in fs: p = os.path.join(d, f); member(t, os.path.relpath(p, a.files), open(p, "rb").read(), os.stat(p).st_mode & 0o7777)

def image(a, out):
    """The image with that layer as a second module of the boot loader (a copy that shares its blocks)."""
    iso = os.path.join(out, "try.iso")
    if subprocess.run(["cp", "-c", a.iso, iso], stderr=subprocess.DEVNULL).returncode: shutil.copyfile(a.iso, iso)
    os.chmod(iso, 0o644); conf = out_of(a.iso, "/boot/limine/limine.conf", out + "/limine.conf").decode(); conf = conf.replace("    module_path: boot():/boot/initrd.tar\n", "    module_path: boot():/boot/initrd.tar\n    module_path: boot():/boot/layer.tar\n"); conf = re.sub(r"^(    cmdline: .*)$", lambda m: re.sub(r" (quiet|splash|vt=off|astra\.live)\b", "", m[1]) + (" " + a.options if a.options else ""), conf, flags=re.M)
    layer(a, a.iso, out + "/layer.tar"); open(out + "/limine.conf", "w").write(conf)
    r = subprocess.run(["xorriso", "-dev", iso, "-boot_image", "any", "keep", "-map", out + "/limine.conf", "/boot/limine/limine.conf", "-map", out + "/layer.tar", "/boot/layer.tar", *(["-map", a.kernel, "/boot/freetnu"] if a.kernel else []), "-commit"], capture_output=True, text=True)
    if "completed successfully" not in r.stderr: sys.exit(r.stderr)
    return iso

# ------------------------------------------------------------------ the machine's side
class Bench:
    def __init__(self, a):
        self.a, self.out = a, a.out; self.table = {}
        self.host = Host(a.port + 9, a.www); a.group = a.planet = a.look = ""
        if not a.kde: self.from_image(a)
        iso = image(a, a.out); t0 = time.time(); self.m = vm.Machine(iso, a.arm, a.port, a.out, *a.size, mem=a.mem, smp=a.smp, more=a.qemu, net=a.net); slow = self.slow = 1 if self.m.fast else 8
        _, ok = self.m.until(lambda t: "login:" in t, 60 * slow); assert ok, "no login"; self.boot = time.time() - t0
        self.m.say("root\n"); self.m.until(lambda t: "assword" in t, 20 * slow); self.m.say("freetnu\n"); _, ok = self.m.until(lambda t: re.search(r"[#$] *$", t), 30 * slow); assert ok, "no prompt"
        self.m.run("stty -echo; PS1='# '; dmesg -n 1", 20)
    def from_image(self, a):
        """What the image has of the files that get something added."""
        d = os.path.join(a.out, "had"); shutil.rmtree(d, ignore_errors=True); os.makedirs(d); want = ["./etc/group", "./usr/lib/firefox/planet.cfg", "./System/Library/Astra/browser/chrome.css"]
        subprocess.run(["sh", "-c", 'bsdtar -xOf "$0" boot/initrd.tar | bsdtar -xzf - -C "$1" ' + " ".join(want), a.iso, d], stderr=subprocess.DEVNULL); a.group, a.planet, a.look = (open(os.path.join(d, w)).read() for w in want)
    def sh(self, c, secs=30): return self.m.run(c, secs * (1 if self.m.fast else 5))
    def user(self, c, secs=30): u, i = ("liveuser", 1000) if self.a.kde else ("ada", 1000); return self.sh(f"su {u} -c \"XDG_RUNTIME_DIR=/run/user/{i} {c}\"", secs)

    def desktop(self):
        end = time.time() + 120 * self.slow; want = "plasmashell" if self.a.kde else "sysboard"
        while "yes" not in self.sh(f"pgrep {want} >/dev/null && echo yes", 20):
            if time.time() > end: sys.exit("no desktop")
            time.sleep(1)
        time.sleep(6 * self.slow if self.a.kde else 3 * self.slow); self.m.shot(self.out + "/desktop.png")
    def start(self):
        """Starts the browser as a person does; how long until it can be used."""
        t0 = time.time(); n = len(self.host.log)
        if self.a.kde: self.sh("tr '\\0' '\\n' < /proc/$(pgrep plasmashell | head -1)/environ | grep -E 'DISPLAY|XDG_|DBUS|XAUTH|KWIN|QT_|LIBGL|MOZ|GDK|GTK' > /tmp/env; printf 'set -a; . /tmp/env; set +a\\ncd; exec \"$@\"\\n' > /tmp/s.sh; " + "".join(f"echo '{e}' >> /tmp/env; " for e in self.a.env) + "su liveuser -c 'sh /tmp/s.sh firefox' > /tmp/fx.log 2>&1 &", 8)
        else: self.user("/System/Core/astra-run --start browser", 20)
        while not any(p == "/next" for _, p in self.host.log[n:]):
            if time.time() - t0 > 120 * self.slow: self.m.shot(self.out + "/nobrowser.png"); sys.exit("the browser does not come: " + self.sh("dmesg | tail -20; tail -20 /tmp/fx.log /var/log/astra/session.log /run/user/1000/sysboard.log", 20))
            time.sleep(.05)
        self.host.tell('Services.prefs.setBoolPref("browser.translations.automaticallyPopup", false); return 1', 60 * self.slow); self.table["start"] = {"window_ms": round((next(t for t, p in self.host.log[n:] if p == "/next") - t0) * 1000)}; time.sleep(4 * self.slow)
    def page(self): self.host.tell("win.gBrowser.selectedBrowser.focus(); return 1", 60 * self.slow)
    def calm(self, name="quiet", most=90):
        """Waits until the browser does nothing of its own accord; how long that took and what it cost. (With a new profile it is
        quiet at first: half a minute after its start it takes in its lists.)"""
        t0 = time.time(); names = self.names(); first = last = self.times(); n = 0
        while time.time() - t0 < most * self.slow and (n < 2 or time.time() - t0 < 40 * self.slow):
            time.sleep(2); now = self.times(); w = self.share(last, now, names)["who"]; last = now; n = n + 1 if sum(p["cpu"] for k, p in w.items() if k.startswith("fx")) < 15 else 0
        r = {"after_s": round(time.time() - t0, 1), "work": self.share(first, last, self.names())}; self.table[name] = r; print(f"{name} after {r['after_s']} s", flush=True); self.show(r)
    def why(self, secs=8):
        """For looking into something: what the threads of the browser's first process are doing right now, by Mozilla's own profiler."""
        r = self.host.tell("""
          const p = Services.profiler; await p.StartProfiler(1 << 22, 2, ["js", "stackwalk", "cpu", "nostacksampling"].slice(0, 3), ["GeckoMain", "IPDL Background", "Renderer", "Compositor"]); await new Promise(r => win.setTimeout(r, SECS * 1000)); const d = await p.getProfileDataAsync(); p.StopProfiler(); const o = {};
          for (const t of d.threads) { const st = t.stackTable, fr = t.frameTable, S = t.stringTable, incl = {}, self = {}; let n = 0; for (const s of t.samples.data) { let k = s[t.samples.schema.stack]; if (k == null) continue; const seen = new Set(); let leaf = true, idle = false; const all = []; while (k != null) { const e = st.data[k]; const name = S[fr.data[e[st.schema.frame]][fr.schema.location]]; all.push(name); k = e[st.schema.prefix]; } if (all.some(x => /poll|nsThread::ProcessNextEvent wait|Waiting|futex/i.test(x))) continue; n++; self[all[0]] = (self[all[0]] || 0) + 1; for (const x of new Set(all)) incl[x] = (incl[x] || 0) + 1; }
            const top = m => Object.entries(m).sort((a, b) => b[1] - a[1]).slice(0, 45); o[t.name] = { n, all: t.samples.data.length, self: top(self), incl: top(incl) }; } return o;""".replace("SECS", str(secs)), (secs + 90) * self.slow); json.dump(r, open(self.out + "/why.json", "w"), indent=1); print("why: see why.json", flush=True)
    def burst(self, name="burst", secs=80, step=5):
        """What the browser does of its own accord after its start, in slices of time; its own profiler runs meanwhile."""
        got = {}; t = threading.Thread(target=lambda: got.update(r=self.why(secs - 5)), daemon=True); t.start(); names = self.names(); last = self.times(); r = []
        for i in range(secs // step):
            time.sleep(step); now = self.times(); w = self.share(last, now, names); last = now; x = w["who"]; r.append(w); print(f"  {(i + 1) * step:3} s: {w['all']:4}%  {w['calls']:6} calls/s  " + "  ".join(f"{k} {p['cpu']}% ({', '.join(f'{n} {c}' for n, c in list(p['threads'].items())[:3])})" for k, p in list(x.items())[:3] if p["cpu"] > 2), flush=True)
        self.table[name] = r; t.join(60)
    def again(self):
        """The browser is closed and started once more, with the same profile."""
        try: self.host.tell("win.setTimeout(() => Services.startup.quit(Ci.nsIAppStartup.eForceQuit), 300); return 1", 20)
        except queue.Empty: pass
        t0 = time.time(); time.sleep(1); gone = lambda: "no" in self.sh("pgrep -x firefox >/dev/null || echo no", 20).split()
        while not gone() and time.time() - t0 < 90 * self.slow: time.sleep(.3)
        self.table["quit"] = {"gone_ms": round((time.time() - t0) * 1000)}; print("quit", json.dumps(self.table["quit"]), flush=True); time.sleep(1); self.start(); print("start", json.dumps(self.table["start"]), flush=True)
    def trace(self, ms=250):
        """Which threads make which calls while a page is scrolled (x86 numbers): a quarter of a second of each name, from the kernel's log."""
        o = {}
        for name in ("sysboard", "kwin_wayland", "draw", "firefox", "Renderer", "SwComposite", "WRRende", "Compositor", "glean", "Isolated", "IPC", "Timer"):
            if name in ("sysboard", "firefox", "Compositor"): self.go("scroll.html?secs=14&tag=trace"); time.sleep(4 * self.slow)
            t = self.sh(f"dmesg -C; ktrace {name} >/dev/null; sleep {ms / 1000}; ktrace off >/dev/null; dmesg", 60); n = {}
            for w, c in re.findall(r"\[trace ([^\]]*?):\d+\] (\d+)\(", t): n.setdefault(w, {}); n[w][c] = n[w].get(c, 0) + 1
            o[name] = n; open(f"{self.out}/trace-{name}.txt", "w").write(t); [print(f"  {w:18}", {c: round(k * 1000 / ms) for c, k in sorted(d.items(), key=lambda x: -x[1])[:9]}, "/s", flush=True) for w, d in n.items()]
        self.table["trace"] = o
    def go(self, page, host="10.0.2.2"): self.host.quiet(); self.host.tell("win.gBrowser.selectedBrowser.fixupAndLoadURIString(%s, { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal() }); return 1" % json.dumps(f"http://{host}:{self.host.port}/{page}"), 60 * self.slow)
    # ---- who works
    def mark(self):
        """Notes the counters of now, in the machine (what goes over its serial line holds up everything else: a film would show it)."""
        self.marks = getattr(self, "marks", 0) + 1; f = f"/tmp/mark.{self.marks}"; self.sh("{ cat /proc/[0-9]*/task/[0-9]*/stat 2>/dev/null; echo =====; grep -H Tgid /proc/[0-9]*/task/[0-9]*/status 2>/dev/null; echo =====; cat /proc/uptime; echo =====; cat /proc/lock_stat; grep RES /proc/interrupts; } > " + f, 60); return f
    def times(self, f=None):
        """Processor time of every thread so far (or at a `mark`), in ms; the kernel's own count of calls and of waiting for its lock."""
        o = self.sh(f"cat {f or self.mark()}", 60); st, tg, up, lk = (o.split("=====") + [""] * 3)[:4]; r = {}
        for l in st.splitlines():
            q = re.match(r"(\d+) \((.*)\) (.*)", l)
            if q: f = q[3].split(); r[int(q[1])] = {"name": q[2], "ms": (int(f[11]) + int(f[12])) * 10, "sys": int(f[12]) * 10}
        for t, p in re.findall(r"/task/(\d+)/status:Tgid:\s*(\d+)", tg):
            if int(t) in r: r[int(t)]["pid"] = int(p)
        c = {k: int(v) for k, v in re.findall(r"^(waits|waited_us) (\d+)", lk, re.M)} | {k: int(v) for k, v in re.findall(r"^((?:call|trap) \d+) +(\d+)", lk, re.M)}; c["kicks"] = sum(map(int, re.findall(r"\d+", (re.findall(r"RES:(.*)", lk) or [""])[0])))
        return r, float(up.split()[0]) if up.split() else 0, c
    def names(self): return {int(p): c for p, c in re.findall(r"^\s*(\d+) (.*)$", self.sh("for p in /proc/[0-9]*; do echo ${p#/proc/} $(tr '\\0' ' ' < $p/cmdline 2>/dev/null | cut -c1-600); done", 60), re.M)}
    def kind(self, pid, names):
        c = names.get(pid, "").strip(); w = c.split(" ")
        if "-contentproc" in w: return "fx:" + w[-1]
        return "fx:main" if re.search(r"(^|/)firefox( |$)", w[0]) else os.path.basename(w[0]) if w[0] else "kernel"
    def share(self, was, now, names):
        """Percent of one processor by process and by its busiest threads; the calls per second and the waiting for the kernel's lock."""
        (a, t0, c0), (b, t1, c1) = was, now; d = max(.01, t1 - t0); by = {}
        for t, x in b.items():
            o = a.get(t, {"ms": 0, "sys": 0}); p = by.setdefault(self.kind(x.get("pid", t), names), {"cpu": 0.0, "sys": 0.0, "threads": {}}); c = (x["ms"] - o["ms"]) / d / 10
            p["cpu"] += c; p["sys"] += (x["sys"] - o["sys"]) / d / 10; n = re.sub(r"[ #~]*\d+$", "", x["name"]); p["threads"][n] = p["threads"].get(n, 0) + c
        o = {k: {"cpu": round(p["cpu"], 1), "sys": round(p["sys"], 1), "threads": {n: round(c, 1) for n, c in sorted(p["threads"].items(), key=lambda x: -x[1])[:7] if c >= .5}} for k, p in sorted(by.items(), key=lambda x: -x[1]["cpu"]) if p["cpu"] >= .3}
        n = {k: round((v - c0.get(k, 0)) / d) for k, v in c1.items()}; calls = {k[5:]: v for k, v in n.items() if k.startswith("call ") and v > 20}
        return {"all": round(sum(p["cpu"] for p in by.values())), "calls": sum(v for k, v in n.items() if k.startswith("call ")), "faults": n.get("trap 14", 0) + n.get("trap 32", 0) * 0, "kicks": n["kicks"], "lock_wait_ms": round(n.get("waited_us", 0) / 1000), "top": dict(sorted(calls.items(), key=lambda x: -x[1])[:8]), "who": o}
    def show(self, r):
        w = r["work"]; print(f"    {w['all']}% of a processor, {w['calls']} calls/s {w['top']}, {w['kicks']} kicks/s, {w['lock_wait_ms']} ms/s waiting for the lock"); [print(f"    {k:14} {p['cpu']:6.1f}% (kernel {p['sys']:.1f})  " + "  ".join(f"{n} {c}" for n, c in p["threads"].items())) for k, p in list(w["who"].items())[:7]]; sys.stdout.flush()
    def locks(self): return self.sh("cat /proc/lock_stat | head -40", 20)
    def part(self, name, page, what, secs, hands=None):
        """One page: it does its work, somebody turns the wheel or types meanwhile, and we look who is busy."""
        tag = f"{'&' if '?' in page else '?'}secs={secs}&tag={name}"; self.go(page + tag)
        time.sleep(1.5 * self.slow); self.page(); time.sleep((2.5 if hands else .5) * self.slow); a = self.mark()
        if hands: hands()
        try: r = self.host.hear(what, (secs + 25) * self.slow)
        except queue.Empty: self.m.shot(f"{self.out}/{name}.png"); self.table[name] = {"error": "no answer"}; print(name, "the page does not answer", flush=True); return
        # (their names only now: to ask for them starts some hundred programs, and a film would show it)
        b = self.mark(); r["work"] = self.share(self.times(a), self.times(b), self.names()); self.table[name] = r; self.m.shot(f"{self.out}/{name}.png"); print(name, json.dumps({k: v for k, v in r.items() if k not in ("work", "what", "tag")}), flush=True); self.show(r)
    # ---- the parts
    def about(self):
        r = self.host.tell("""
          const { Troubleshoot } = ChromeUtils.importESModule("resource://gre/modules/Troubleshoot.sys.mjs"); const s = await new Promise(ok => { const r = Troubleshoot.snapshot(ok); r?.then?.(ok); }); const g = s.graphics; const pick = {};
          for (const k of ["windowLayerManagerType", "windowLayerManagerRemote", "numAcceleratedWindows", "numTotalWindows", "adapterDescription", "adapterVendorID", "adapterDeviceID", "driverVendor", "driverVersion", "webgl1Renderer", "webgl2Renderer", "webgl2WSIInfo", "windowProtocol", "desktopEnvironment", "targetFrameRate", "featureLog", "info", "failures", "supportsHardwareH264", "codecSupportInfo", "windowUsingAdvancedLayers"]) pick[k] = g[k];
          const dpr = win.devicePixelRatio, a11y = Services.appinfo.accessibilityEnabled; return { graphics: pick, a11y: s.accessibility, a11yOn: a11y, processes: s.processes, dpr, size: win.outerWidth + "x" + win.outerHeight, version: Services.appinfo.version, sandbox: s.sandbox, fission: s.application.fissionAutoStart, a11yBy: s.accessibility?.isActive };""", 90 * self.slow)
        json.dump(r, open(self.out + "/about.json", "w"), indent=1); g = r.get("graphics", {}); self.table["about"] = {k: g.get(k) for k in ("windowLayerManagerType", "adapterDescription", "windowProtocol", "targetFrameRate", "failures")} | {k: r.get(k) for k in ("a11yOn", "dpr", "size", "version")}; print("about", json.dumps(self.table["about"]), flush=True)
    def scroll(self): self.part("scroll", "scroll.html", "scroll", 10)
    def wheel(self):
        def hands():
            for d in (9, 0): self.m.move(self.a.size[0] // 2 - d, self.a.size[1] * 2 // 3); time.sleep(.2)
            end = time.time() + 11 * (1 if self.m.fast else 1.5)
            while time.time() < end: self.m.wheel(); time.sleep(.05)
        self.part("wheel", "scroll.html?hand=1&settle=1500", "wheel", 10, hands)
    def typing(self):
        def hands():
            for _ in range(3): self.m.write("meteo roma domani "); time.sleep(.1)
        self.part("typing", "results.html?type=1", "typing", 9 if self.m.fast else 30, hands)
    def results(self):
        v = []
        for i in range(6): self.go(f"results.html?p={i}&tag=results"); v.append(self.host.hear("results", 60 * self.slow)); time.sleep(.6 * self.slow)
        mid = lambda k: sorted(x[k] for x in v[1:])[2]; self.table["results"] = {"first": v[0]} | {k: mid(k) for k in ("first_byte", "dom", "paint", "load")}; print("results", json.dumps(self.table["results"]), flush=True)
    def search(self):
        """A page of results from a host whose name was never asked for (through --net), and then further ones from the same host."""
        o = {}
        for kind in ("new", "same"):
            v = []
            for i in range(12 if kind == "new" and self.m.fast else 6):
                h = f"www.search{i}.test" if kind == "new" else "www.search0.test"; self.go(f"results.html?p={i}&tag=search", h)
                try: v.append(self.host.hear("results", 40 * self.slow))
                except queue.Empty: v.append(None); self.m.shot(f"{self.out}/search-{kind}-{i}.png")
                time.sleep(.5 * self.slow)
            o[kind] = v; print("search,", kind, "host:", "  ".join("no answer" if x is None else f"dns {x['dns']} connect {x['connect']} first byte {x['first_byte']} paint {x['paint']} dom {x['dom']} load {x['load']}" for x in v), sep="\n    " if 0 else " ", flush=True)
        self.table["search"] = o
    def video(self):
        for f in ("h264.mp4", "vp9.webm", "av1.mp4"): self.part("video-" + f.split(".")[0], "video.html?src=film/" + f, "video", 8)
    def idle(self):
        self.go("idle.html"); self.host.hear("idle", 60 * self.slow); time.sleep(12 * self.slow); names = self.names(); a = self.times(); time.sleep(20); b = self.times(); r = {"work": self.share(a, b, names)}; self.table["idle"] = r; print("idle", flush=True); self.show(r)
    def bar(self):
        """The address bar: from the key to the list below it, looked at from within."""
        self.go("idle.html"); time.sleep(2 * self.slow)
        r = self.host.tell("""
          const u = win.gURLBar, v = [], w = []; let t = 0, got = null; const ear = { onQueryResults() { got?.(win.performance.now() - t); got = null; } }, c = u.controller ?? u; c.addListener ? c.addListener(ear) : c.addQueryListener(ear); u.focus(); u.value = "";
          for (const l of "http meteo roma") { const first = new Promise(r => { got = r; win.setTimeout(() => r(2000), 2000); }); t = win.performance.now(); u.inputField.setRangeText(l, u.inputField.value.length, u.inputField.value.length, "end"); u.inputField.dispatchEvent(new win.InputEvent("input", { data: l, inputType: "insertText", bubbles: true })); await new Promise(r => win.requestAnimationFrame(() => win.setTimeout(r, 0))); v.push(win.performance.now() - t); w.push(await first); await new Promise(r => win.setTimeout(r, 120)); }
          (c.removeListener ?? c.removeQueryListener).call(c, ear); u.view.close(); u.value = ""; const s = x => { x = [...x].sort((a, b) => a - b); return { mid: +x[x.length >> 1].toFixed(1), max: +x[x.length - 1].toFixed(1) }; }; return { picture: s(v), list: s(w) };""", 60 * self.slow); self.table["bar"] = r; print("bar", json.dumps(r), flush=True)
    def tabs(self):
        """More tabs than the memory holds, each looked at once: are the old ones put away, or does something die?"""
        r = []; n, mb = map(int, self.a.tabs.split("x"))
        for i in range(n):
            t = time.time()
            try:
                o = self.host.tell("""const b = win.gBrowser, t = b.addTab(%s, { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal() }); b.selectedTab = t;
                  for (let i = 0; i < 300 && !t.label.startsWith("heavy "); i++) await new Promise(r => win.setTimeout(r, 100));
                  return { open: b.tabs.length, away: b.tabs.filter(t => t.hasAttribute("discarded") || !t.linkedPanel).length, dead: b.tabs.filter(t => t.hasAttribute("crashed")).length, ready: t.label.startsWith("heavy ") }""" % json.dumps(f"http://10.0.2.2:{self.host.port}/heavy.html?mb={mb}&n={i}"), 60 * self.slow)
            except queue.Empty: print("the browser does not answer any more", flush=True); r.append(None); break
            o["ms"] = round((time.time() - t) * 1000); o["free"] = int((re.findall(r"MemAvailable:\s*(\d+)", self.sh("cat /proc/meminfo", 60)) or [0])[0]) >> 10; r.append(o); print("  tab", i + 1, json.dumps(o), flush=True); time.sleep(6)
        self.table["tabs"] = r; print("tabs: killed:", self.sh("dmesg | grep -iE 'out of memory|oom|killed' | tail -5 | cut -c1-160", 20), flush=True)
PARTS = ["about", "calm", "scroll", "wheel", "typing", "results", "bar", "video", "idle"]

def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); add = a.add_argument
    argv = sys.argv[1:]; more = argv[argv.index("--") + 1:] if "--" in argv else []; argv = argv[:argv.index("--")] if "--" in argv else argv
    add("iso"); add("out"); add("--clothes"); add("--pref", action="append", default=[]); add("--css", default=""); add("--only", default=",".join(PARTS)); add("--env", action="append", default=[]); add("--size", default="1920x1080"); add("--mem", default="6G"); add("--smp", type=int, default=4); add("--port", type=int, default=9200); add("--options", default=""); add("--files"); add("--kernel"); add("--net", default=""); add("--tabs", default="16x250"); add("--do"); add("--stay", action="store_true"); a = a.parse_args(argv)
    a.qemu = more; a.size = tuple(map(int, a.size.split("x"))); a.arm = "aarch64" in os.path.basename(a.iso); a.kde = "kde" in os.path.basename(a.iso).lower(); a.out = os.path.abspath(a.out); os.makedirs(a.out, exist_ok=True); a.www = os.path.join(os.path.dirname(a.out), "www"); pictures(a.www)
    b = Bench(a)
    try:
        b.desktop()
        if a.do: print(b.sh(a.do))
        b.start()
        for p in a.only.split(","): getattr(b, p)()
        b.table["mem"] = b.sh("free -m; cat /proc/loadavg", 20); b.table["locks"] = b.locks()
    except (Exception, SystemExit) as e:
        print("stopped:", repr(e), flush=True)
        if not a.stay: raise
    finally:
        json.dump(b.table, open(a.out + "/result.json", "w"), indent=1)
        if a.stay: open(a.out + "/dmesg.txt", "w").write(b.sh("dmesg", 60)); print("the machine stays on: pid", b.m.p.pid, flush=True); b.m.p.wait()
        b.m.stop(); os.remove(a.out + "/try.iso")
if __name__ == "__main__": main()
