#!/usr/bin/env python3
"""Xyrion Overlay 2.0 + Orb QML smoke test.

Spawns `qs -p <repo>/overlay --allow-duplicate`, waits for the socket and the
`{"event":"ready"}` handshake, then exercises the JSON-lines protocol on the
live niri session (layer-shell overlay on the real screen), takes screenshots
via `niri msg action screenshot-screen`, and cleans everything up.

Usage:
    python3 scripts/overlay_smoke.py                 # full run + screenshots
    python3 scripts/overlay_smoke.py --no-screenshots
    python3 scripts/overlay_smoke.py --shots-dir /tmp/xyrion-v010-shots/overlay-qml

Env:
    WAYLAND_DISPLAY       default: wayland-1
    NIRI_SOCKET           auto-detected from /run/user/$UID/niri.wayland-*.sock
    XDG_RUNTIME_DIR       default: /run/user/$UID
    XYRION_OVERLAY_DIR    default: <repo>/overlay

Input simulation (only for the live test):
    xyrion-absptr (move/click/drag/scroll) and ydotool key/type.
The test is short (< 15 s per scene) and always restores the screen: orb hidden,
scene cleared, `shutdown` sent, `qs` killed if needed, pointer restored, socket
removed.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import socket
import stat
import subprocess
import sys
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
DEFAULT_OVERLAY = REPO / "overlay"
DEFAULT_SHOTS = Path("/tmp/xyrion-v010-shots/overlay-qml")
ABSPTR = Path.home() / ".local/bin/xyrion-absptr"

# linux input keycodes (for ydotool key)
KEY_ESC = 1
KEY_0 = 11
KEY_MINUS = 12
KEY_EQUAL = 13
KEY_ENTER = 28
KEY_UP = 103
KEY_LEFT = 105
KEY_RIGHT = 106
KEY_DOWN = 108

STEP = 0


def log(msg: str) -> None:
    print(msg, flush=True)


def section(name: str) -> None:
    log(f"\n== {name} ==")


def run(cmd, timeout=8, check=False, env=None):
    try:
        p = subprocess.run([str(c) for c in cmd], capture_output=True, text=True, timeout=timeout,
                           env=env or os.environ.copy())
    except subprocess.TimeoutExpired:
        if check:
            raise RuntimeError(f"timeout: {' '.join(str(c) for c in cmd)}")
        return None
    if check and p.returncode != 0:
        raise RuntimeError(f"failed ({p.returncode}): {' '.join(str(c) for c in cmd)}\n{p.stderr[:400]}")
    return p


class Overlay:
    """Thin JSON-lines client with an async reader (events + replies)."""

    def __init__(self, sock_path: str, timeout: float = 8.0):
        self.path = sock_path
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                self.sock.connect(sock_path)
                break
            except OSError as e:
                last = e
                time.sleep(0.05)
        else:
            raise RuntimeError(f"cannot connect to {sock_path}: {last}")
        self.sock.settimeout(1.0)
        self.buf = b""
        self.events = []
        self.replies = {}
        self.raw = []
        self.cond = threading.Condition()
        self.closed = False
        self._id = 0
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self):
        try:
            while True:
                try:
                    chunk = self.sock.recv(65536)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                self.buf += chunk
                while b"\n" in self.buf:
                    line, self.buf = self.buf.split(b"\n", 1)
                    text = line.decode("utf-8", "replace").strip()
                    if not text:
                        continue
                    try:
                        obj = json.loads(text)
                    except json.JSONDecodeError:
                        obj = {"event": "_invalid", "raw": text}
                    with self.cond:
                        self.raw.append(text)
                        if isinstance(obj, dict) and "event" in obj:
                            self.events.append(obj)
                        elif isinstance(obj, dict):
                            self.replies[obj.get("id")] = obj
                        self.cond.notify_all()
        finally:
            with self.cond:
                self.closed = True
                self.cond.notify_all()

    def send(self, obj):
        data = (json.dumps(obj) + "\n").encode("utf-8")
        try:
            self.sock.sendall(data)
        except (BrokenPipeError, ConnectionResetError, OSError) as e:
            raise RuntimeError(f"overlay connection lost while sending {obj.get('op')}/{obj.get('action', '')}: {e!r} (qs probably exited/crashed)")

    def request(self, obj, timeout=6.0, expect_ok=True):
        obj = dict(obj)
        self._id += 1
        rid = obj.setdefault("id", f"r{self._id}")
        with self.cond:
            self.replies.pop(rid, None)
        self.send(obj)
        deadline = time.time() + timeout
        with self.cond:
            while rid not in self.replies:
                rem = deadline - time.time()
                if rem <= 0:
                    raise TimeoutError(f"no reply for {rid} ({obj.get('op')}) in {timeout}s")
                self.cond.wait(min(rem, 0.5))
            rep = self.replies.pop(rid)
        if expect_ok and not rep.get("ok", False):
            raise AssertionError(f"reply not ok for {obj.get('op')}: {rep}")
        return rep

    def mark(self) -> int:
        with self.cond:
            return len(self.events)

    def wait_event(self, name, pred=None, timeout=8.0, since=0):
        deadline = time.time() + timeout
        idx = since
        with self.cond:
            while True:
                for i in range(idx, len(self.events)):
                    e = self.events[i]
                    if e.get("event") == name and (pred is None or pred(e)):
                        return e
                idx = len(self.events)
                rem = deadline - time.time()
                if rem <= 0:
                    seen = [e for e in self.events[since:]]
                    raise TimeoutError(f"event {name!r} not seen in {timeout}s; events={seen}")
                self.cond.wait(min(rem, 0.5))

    def drain_events(self, since=0):
        with self.cond:
            return list(self.events[since:])

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class Smoke:
    def __init__(self, args):
        self.args = args
        self.shots = Path(args.shots_dir)
        self.fixtures = self.shots / "fixtures"
        self.sock_path = str(Path(os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")) / "xyrion-overlay.sock")
        self.ipc: Overlay | None = None
        self.qs = None
        self.qs_log = None
        self.shot_n = 0
        self.t0 = time.time()
        self.results = []
        self.screen = self._screen_size()
        self.initial_cursor = self._cursor()
        self.overlay_dir = Path(args.overlay_dir)
        self.dvorak = self._is_dvorak()

    # ── environment ────────────────────────────────────────────────────────
    def _screen_size(self):
        p = run(["niri", "msg", "--json", "focused-output"], timeout=4)
        if p and p.returncode == 0:
            try:
                return int(p.stdout.strip().splitlines()[0].split(",")[0])
            except Exception:
                pass
        return 1536

    def _is_dvorak(self):
        p = run(["niri", "msg", "keyboard-layouts"], timeout=4)
        return bool(p and p.returncode == 0 and "Dvorak" in p.stdout)

    def _dvorak_to_qwerty(self, text):
        # `ydotool type` emits QWERTY keycodes; on a Dvorak layout the physical
        # keys must be mapped back so the overlay receives the intended text.
        rev = {
            "a": "a", "b": "n", "c": "i", "d": "h", "e": "d", "f": "y", "g": "u",
            "h": "j", "i": "g", "j": "c", "k": "v", "l": "p", "m": "m", "n": "l",
            "o": "s", "p": "r", "q": "x", "r": "o", "s": ";", "t": "k", "u": "f",
            "v": ".", "w": ",", "x": "b", "y": "t", "z": "/",
            ".": "e", ",": "w", "'": "q", ";": "z", "/": "[", "-": "'", "=": "]",
            "[": "-", "]": "=",
        }
        out = []
        for ch in text:
            if ch.isalpha():
                low = ch.lower()
                q = rev.get(low, low)
                out.append(q.upper() if ch.isupper() else q)
            else:
                out.append(rev.get(ch, ch))
        return "".join(out)

    def _cursor(self):
        if not ABSPTR.exists():
            return None
        p = run([ABSPTR, "status"], timeout=4)
        if p and p.returncode == 0:
            try:
                d = json.loads(p.stdout.strip().splitlines()[-1])
                c = d.get("cursor")
                if c:
                    return (int(c[0]), int(c[1]))
            except Exception:
                pass
        return None

    # ── input helpers ──────────────────────────────────────────────────────
    def absptr(self, *args, timeout=6):
        p = run([ABSPTR, *args], timeout=timeout)
        if p is None or p.returncode != 0:
            raise RuntimeError(f"absptr {args} failed: {getattr(p, 'stderr', '')}")
        return p

    def move(self, x, y):
        self.absptr("move", str(int(x)), str(int(y)))

    def click(self, x, y, button="left"):
        self.move(x, y)
        time.sleep(0.12)
        self.absptr("click", button, "1")
        time.sleep(0.12)

    def drag(self, x1, y1, x2, y2, ms=450):
        self.absptr("drag", str(int(x1)), str(int(y1)), str(int(x2)), str(int(y2)), str(int(ms)))
        time.sleep(0.15)

    def scroll(self, dy, dx=0):
        self.absptr("scroll", str(int(dy)), str(int(dx)))
        time.sleep(0.15)

    def key(self, code, delay=0.12):
        p = run(["ydotool", "key", f"{code}:1", f"{code}:0"], timeout=4)
        if p is None or p.returncode != 0:
            raise RuntimeError(f"ydotool key {code} failed: {getattr(p, 'stderr', '')}")
        time.sleep(delay)

    def type_text(self, text):
        send = self._dvorak_to_qwerty(text) if self.dvorak else text
        p = run(["ydotool", "type", send], timeout=6)
        if p is None or p.returncode != 0:
            raise RuntimeError(f"ydotool type failed: {getattr(p, 'stderr', '')}")
        time.sleep(0.25)

    # ── screenshots ────────────────────────────────────────────────────────
    def shot(self, name, note=""):
        if not self.args.screenshots:
            log(f"   [shot skipped] {name} {note}")
            return None
        niri_sock = os.environ.get("NIRI_SOCKET")
        if not niri_sock:
            cands = sorted(Path(f"/run/user/{os.getuid()}").glob("niri.wayland-*.sock"))
            if cands:
                niri_sock = str(cands[0])
                os.environ["NIRI_SOCKET"] = niri_sock
        if not niri_sock:
            log("   [shot skipped: no NIRI_SOCKET]")
            return None
        self.shot_n += 1
        path = self.shots / name
        if path.exists():
            path.unlink()
        p = run(["niri", "msg", "action", "screenshot-screen", "--show-pointer", "false", "--path", str(path)], timeout=8)
        deadline = time.time() + 8
        while time.time() < deadline:
            if path.exists() and path.stat().st_size > 1000:
                break
            time.sleep(0.08)
        if not path.exists():
            raise RuntimeError(f"screenshot failed ({name}): {getattr(p, 'stderr', '')}")
        log(f"   shot -> {path} {note}  [+{time.time()-self.t0:.2f}s]")
        return str(path)

    # ── fixtures ───────────────────────────────────────────────────────────
    def make_fixtures(self):
        self.fixtures.mkdir(parents=True, exist_ok=True)
        specs = [
            ("analisis.png", (1200, 800), "#0e2233", "#164e63", "Analisis Penjualan Q4", "Naik 18% dibanding Q3", [("Q1", 42), ("Q2", 55), ("Q3", 61), ("Q4", 78)], "#22d3ee"),
            ("slide-1.png", (1200, 800), "#141a2e", "#312e81", "Ringkasan Eksekutif", "Tiga hal yang perlu diketahui", [("Retensi", 72), ("Konversi", 48), ("NPS", 66)], "#a9aefe"),
            ("slide-2.png", (1200, 800), "#1b1426", "#5b21b6", "Rencana Q1", "Fokus pada kanal organik", [("Konten", 60), ("SEO", 75), ("Komunitas", 52)], "#fff59b"),
            ("slide-3.png", (1200, 800), "#0f2420", "#115e59", "Risiko & Mitigasi", "Tiga risiko utama", [("Biaya", 35), ("Churn", 28), ("Kompetisi", 44)], "#9bfece"),
        ]
        missing = [s for s in specs if not (self.fixtures / s[0]).exists()]
        if not missing:
            return
        try:
            from PIL import Image, ImageDraw, ImageFont
        except Exception as e:  # pragma: no cover
            raise RuntimeError(f"Pillow required to build fixtures: {e}")
        fonts = [
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        ]

        def font(size, bold=False):
            cands = (["/usr/share/fonts/noto/NotoSans-Bold.ttf"] if bold else []) + fonts
            for f in cands:
                if os.path.exists(f):
                    try:
                        return ImageFont.truetype(f, size)
                    except Exception:
                        pass
            return ImageFont.load_default()

        for fn, (w, h), c1, c2, title, sub, bars, accent in specs:
            img = Image.new("RGB", (w, h), c1)
            px = img.load()
            r1, g1, b1 = int(c1[1:3], 16), int(c1[3:5], 16), int(c1[5:7], 16)
            r2, g2, b2 = int(c2[1:3], 16), int(c2[3:5], 16), int(c2[5:7], 16)
            for y in range(h):
                t = y / (h - 1)
                for x in range(0, w, 4):
                    u = x / (w - 1)
                    k = 0.55 * t + 0.45 * u
                    rgb = (int(r1 + (r2 - r1) * k), int(g1 + (g2 - g1) * k), int(b1 + (b2 - b1) * k))
                    for xx in range(x, min(x + 4, w)):
                        px[xx, y] = rgb
            d = ImageDraw.Draw(img, "RGBA")
            ar, ag, ab = int(accent[1:3], 16), int(accent[3:5], 16), int(accent[5:7], 16)
            # soft grid
            for gx in range(0, w, 80):
                d.line([(gx, 0), (gx, h)], fill=(255, 255, 255, 12), width=1)
            for gy in range(0, h, 80):
                d.line([(0, gy), (w, gy)], fill=(255, 255, 255, 12), width=1)
            # header card
            d.rounded_rectangle([70, 64, w - 70, 230], radius=26, fill=(5, 11, 18, 170), outline=(255, 255, 255, 36), width=2)
            d.text((104, 92), title, font=font(46, True), fill=(226, 238, 250, 255))
            d.text((106, 162), sub, font=font(24), fill=(139, 155, 171, 255))
            d.rectangle([104, 208, 190, 213], fill=(ar, ag, ab, 255))
            # bar chart
            base_y = h - 110
            max_v = max(v for _, v in bars)
            for i, (label, val) in enumerate(bars):
                bx = 130 + i * 190
                bh = int(420 * val / max_v)
                d.rounded_rectangle([bx, base_y - bh, bx + 120, base_y], radius=16, fill=(ar, ag, ab, 210))
                d.rounded_rectangle([bx, base_y - bh, bx + 120, base_y - bh + 22], radius=16, fill=(255, 255, 255, 40))
                d.text((bx + 22, base_y - bh - 44), f"{val}", font=font(30, True), fill=(226, 238, 250, 255))
                d.text((bx + 30, base_y + 16), label, font=font(24), fill=(202, 218, 232, 255))
            # footer note
            d.text((w - 420, h - 62), "Xyrion overlay fixture", font=font(20), fill=(139, 155, 171, 160))
            img.save(self.fixtures / fn)
        log(f"   fixtures -> {self.fixtures}")

    # ── lifecycle ──────────────────────────────────────────────────────────
    def start(self):
        self.shots.mkdir(parents=True, exist_ok=True)
        self.make_fixtures()
        env = os.environ.copy()
        env.setdefault("WAYLAND_DISPLAY", "wayland-1")
        if "NIRI_SOCKET" not in env:
            cands = sorted(Path(f"/run/user/{os.getuid()}").glob("niri.wayland-*.sock"))
            if cands:
                env["NIRI_SOCKET"] = str(cands[0])
                os.environ["NIRI_SOCKET"] = env["NIRI_SOCKET"]
        env.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
        os.environ.update({k: env[k] for k in ("WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "NIRI_SOCKET") if k in env})
        # Refuse to run while another overlay instance (e.g. the Xyrion app's
        # prewarmed qs or a manual test) owns the same socket: two layer-shell
        # windows fight over keyboard focus and the socket path.
        existing = []
        for pid_s in (run(["pgrep", "-f", "^qs -p "], timeout=3) or type("x", (), {"stdout": ""})).stdout.split():
            try:
                pid = int(pid_s)
                cmdline = Path(f"/proc/{pid}/cmdline").read_bytes().decode("utf-8", "replace")
                if str(self.overlay_dir) in cmdline:
                    existing.append(pid)
            except Exception:
                pass
        if existing:
            if not self.args.force:
                raise RuntimeError(
                    "another overlay qs is already running (pids " + ", ".join(str(p) for p in existing)
                    + "). Stop the Xyrion app / other overlay test first, or pass --force to kill them. "
                    "Two overlay instances fight over the socket and keyboard focus.")
            for pid in existing:
                try:
                    os.kill(pid, signal.SIGKILL)
                except Exception:
                    pass
            log(f"killed {len(existing)} existing qs instance(s) (--force): {existing}")
            time.sleep(0.3)
        if Path(self.sock_path).exists():
            try:
                Path(self.sock_path).unlink()
            except OSError:
                pass
        self.qs_log = open(self.shots / "qs.log", "w")
        self.qs_log_path = self.shots / "qs.log"
        cmd = ["qs", "-p", str(self.overlay_dir), "--allow-duplicate"]
        log(f"spawn: {' '.join(cmd)}")
        self.qs = subprocess.Popen(cmd, stdout=self.qs_log, stderr=subprocess.STDOUT, env=env, start_new_session=True)
        log(f"   qs pid={self.qs.pid}")
        deadline = time.time() + 10
        while time.time() < deadline:
            if self.qs.poll() is not None:
                raise RuntimeError(f"qs exited early ({self.qs.returncode}); see {self.shots / 'qs.log'}")
            if Path(self.sock_path).exists():
                break
            time.sleep(0.05)
        else:
            raise RuntimeError(f"socket {self.sock_path} did not appear")
        self.ipc = Overlay(self.sock_path, timeout=6)
        ready = self.ipc.wait_event("ready", timeout=6, since=0)
        assert ready.get("v") == 1, ready
        # the overlay chmods the socket to 0600 *before* announcing ready
        mode = stat.S_IMODE(os.stat(self.sock_path).st_mode)
        log(f"ready: {ready}  sock mode={oct(mode)}")
        self.results.append(("boot/ready", True))
        assert mode == 0o600, f"socket mode is {oct(mode)}, expected 0o600"
        self.results.append(("socket 0600", True))

    def stop(self):
        if self.ipc:
            try:
                self.ipc.request({"op": "orb", "action": "hide"}, timeout=2)
            except Exception:
                pass
            try:
                self.ipc.request({"op": "clear", "all": True}, timeout=2)
            except Exception:
                pass
            try:
                self.ipc.request({"op": "shutdown"}, timeout=2)
            except Exception:
                pass
            self.ipc.close()
            self.ipc = None
        if self.qs:
            try:
                self.qs.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                log("   qs still alive after shutdown; sending SIGTERM")
                try:
                    os.killpg(os.getpgid(self.qs.pid), signal.SIGTERM)
                except Exception:
                    self.qs.terminate()
                try:
                    self.qs.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    log("   qs ignored SIGTERM; sending SIGKILL")
                    try:
                        os.killpg(os.getpgid(self.qs.pid), signal.SIGKILL)
                    except Exception:
                        self.qs.kill()
                    try:
                        self.qs.wait(timeout=1.0)
                    except subprocess.TimeoutExpired:
                        pass
            self.qs = None
        if self.qs_log:
            self.qs_log.close()
            self.qs_log = None
        # restore pointer, remove stale socket
        if self.initial_cursor:
            run([ABSPTR, "move", str(self.initial_cursor[0]), str(self.initial_cursor[1])], timeout=3)
        if Path(self.sock_path).exists():
            try:
                Path(self.sock_path).unlink()
            except OSError:
                pass
        left = run(["pgrep", "-f", f"qs -p {self.overlay_dir}"], timeout=3)
        if left and left.stdout.strip():
            run(["pkill", "-f", f"qs -p {self.overlay_dir}"], timeout=3)
        log("cleanup done (orb hidden, scene cleared, qs stopped, socket removed)")

    # ── test steps ─────────────────────────────────────────────────────────
    def t_ping(self):
        section("ping / handshake")
        r = self.ipc.request({"v": 1, "id": "boot", "op": "ping"})
        assert r.get("pong") is True, r
        assert r.get("sw") == 1536 and r.get("sh") == 864, f"unexpected logical screen {r.get('sw')}x{r.get('sh')}"
        log(f"   ping -> {json.dumps(r)}")
        self.results.append(("ping", True))

    def t_image(self):
        section("image viewer (interactive): open / zoom / pan / fit / close")
        img = self.fixtures / "analisis.png"
        m = self.ipc.mark()
        r = self.ipc.request({"v": 1, "id": "img1", "op": "show", "scene": {
            "mode": "interactive", "dim": 0.6, "close_on_click_outside": True, "watchdog_ms": 60000,
            "title": "Analisis penjualan", "caption": "Grafik Q4 · 2026",
            "layers": [{"type": "image", "src": str(img), "title": "Analisis penjualan",
                        "caption": "Grafik Q4 · 2026", "fit": "contain", "controls": True}],
            "actions": [{"id": "buka", "label": "Buka file"}, {"id": "tutup", "label": "Tutup", "role": "close"}],
        }})
        assert r.get("interactive") is True and r.get("mode") == "interactive", r
        log(f"   show -> {json.dumps(r)}")
        time.sleep(0.9)
        self.shot("01-image.png", "(contain viewer, caption, actions, hint)")
        # wheel zoom in at image centre
        self.move(768, 400)
        self.scroll(-4, 0)
        time.sleep(0.5)
        self.shot("02-image-zoom.png", "(wheel zoom in > 100%)")
        # pan while zoomed
        self.drag(700, 420, 840, 480, 450)
        time.sleep(0.35)
        self.shot("03-image-pan.png", "(drag pan)")
        # keyboard: 0 -> fit, then Esc -> close
        self.key(KEY_0)
        time.sleep(0.35)
        closed_mark = self.ipc.mark()
        self.key(KEY_ESC)
        ev = self.ipc.wait_event("closed", timeout=4, since=closed_mark)
        assert ev.get("reason") == "escape", ev
        log(f"   closed -> {json.dumps(ev)}")
        time.sleep(0.3)
        self.results.append(("image: show/zoom/pan/fit/Esc", True))

    def t_gallery(self):
        section("gallery: arrows / keyboard / thumbnails / action click / close button")
        items = [
            {"src": str(self.fixtures / "slide-1.png"), "title": "Ringkasan Eksekutif", "caption": "Slide 1 dari 3"},
            {"src": str(self.fixtures / "slide-2.png"), "title": "Rencana Q1", "caption": "Slide 2 dari 3"},
            {"src": str(self.fixtures / "slide-3.png"), "title": "Risiko & Mitigasi", "caption": "Slide 3 dari 3"},
        ]
        r = self.ipc.request({"v": 1, "id": "gal1", "op": "show", "scene": {
            "mode": "interactive", "dim": 0.6, "close_on_click_outside": True,
            "layers": [{"type": "gallery", "items": items, "index": 0, "interval_ms": 0, "loop": True,
                        "thumbnails": True, "title": "Ringkasan Eksekutif",
                        "actions": [{"id": "tandai", "label": "Tandai"}]}],
        }})
        assert r.get("interactive") is True, r
        time.sleep(0.9)
        self.shot("04-gallery.png", "(slide 1/3, arrows, dots, counter, thumbs, action)")
        # keyboard -> next slide
        self.key(KEY_RIGHT)
        time.sleep(0.7)
        self.shot("05-gallery-2.png", "(slide 2/3 after Right key)")
        # click the single action button (centred, above hint)
        hint_y = 864 - 24 - 32
        actions_y = hint_y - 10 - 36
        act_mark = self.ipc.mark()
        self.click(768, actions_y + 18)
        ev = self.ipc.wait_event("action", timeout=4, since=act_mark)
        assert ev.get("id") == "tandai", ev
        log(f"   action -> {json.dumps(ev)}")
        # close button (top-right 36px at 24,24)
        closed_mark = self.ipc.mark()
        self.click(1536 - 24 - 18, 24 + 18)
        ev = self.ipc.wait_event("closed", timeout=4, since=closed_mark)
        assert ev.get("reason") == "close_button", ev
        log(f"   closed -> {json.dumps(ev)}")
        time.sleep(0.35)
        self.results.append(("gallery: keyboard/thumbnails/action/close_button", True))

    def t_passive(self):
        section("passive layers: pointer + highlight + draw/ink/write + text + toast + hud")
        d = self.fixtures / "analisis.png"
        r = self.ipc.request({"v": 1, "id": "pass1", "op": "show", "scene": {
            "mode": "passive",
            "layers": [
                {"type": "backdrop", "dim": 0.18},
                {"type": "pointer", "x": 360, "y": 300, "label": "Klik di sini", "style": "ring", "duration_ms": 2800},
                {"type": "highlight", "rect": [560, 240, 320, 110], "label": "Bagian penting", "shape": "box", "color": "attention", "ttl_ms": 2800},
                {"type": "draw", "ttl_ms": 3000,
                 "strokes": [
                     {"points": [[180, 560], [250, 528], [330, 560], [410, 604], [500, 580], [590, 548]], "color": "attention", "width": 4, "arrow": True},
                     {"points": [[980, 320], [1040, 280], [1100, 330], [1160, 290]], "color": "accent", "width": 5, "smooth": True},
                 ],
                 "shapes": [
                     {"type": "rect", "rect": [620, 470, 250, 84], "color": "accent", "width": 3},
                     {"type": "arrow", "from": [980, 540], "to": [1160, 470], "color": "attention", "width": 3.5},
                 ],
                 "write": [{"x": 640, "y": 570, "text": "Catatan: Q4 naik 18%", "size": 15, "color": "accent"}]},
                {"type": "text", "text": "Ini hasil analisis penjualan Q4.", "title": "Hasil", "style": "banner", "ttl_ms": 2800},
                {"type": "toast", "text": "Analisis selesai", "ttl_ms": 2800},
                {"type": "hud", "text": "Mengunduh laporan…", "progress": 0.6, "ttl_ms": 2800},
            ],
        }})
        assert r.get("interactive") is False and r.get("mode") == "passive", r
        log(f"   show -> {json.dumps(r)}")
        closed_mark = self.ipc.mark()
        time.sleep(1.15)
        self.shot("06-passive-layers.png", "(pointer ring, highlight box, ink/arrow/rect/write, banner, toast, hud)")
        ev = self.ipc.wait_event("closed", timeout=7, since=closed_mark)
        assert ev.get("reason") == "timeout", ev
        log(f"   closed -> {json.dumps(ev)}")
        time.sleep(0.3)

        # spotlight pointer + ellipse highlight
        self.ipc.request({"v": 1, "id": "pass2", "op": "show", "scene": {
            "mode": "passive",
            "layers": [
                {"type": "pointer", "x": 540, "y": 470, "label": "Fokus ke grafik ini", "style": "spotlight", "radius": 64, "duration_ms": 2200},
                {"type": "highlight", "rect": [400, 380, 360, 170], "label": "Area grafik", "shape": "ellipse", "color": "accent", "ttl_ms": 2200},
                {"type": "text", "text": "Perhatikan grafik batang di tengah.", "style": "pill", "position": "bottom", "ttl_ms": 2200},
            ],
        }})
        closed_mark = self.ipc.mark()
        time.sleep(0.95)
        self.shot("07-spotlight-ellipse.png", "(spotlight pointer + ellipse highlight + pill text)")
        ev = self.ipc.wait_event("closed", timeout=6, since=closed_mark)
        assert ev.get("reason") == "timeout", ev
        time.sleep(0.3)
        self.results.append(("passive: pointer/highlight/draw/text/toast/hud + ttl timeout", True))

    def t_orb_states(self):
        section("orb: show / state machine / hover / drag / act tether / user")
        r = self.ipc.request({"v": 1, "id": "orb1", "op": "orb", "action": "show", "state": "idle", "pinned": True, "x": 1320, "y": 760})
        assert r.get("visible") is True and r.get("state") == "idle", r
        time.sleep(1.0)
        self.shot("08-orb-idle.png", "(idle orb 64px + 'Siap' label)")
        for name, fname, note in [
            ("listening", "09-orb-listening.png", "(88px, rings keluar, 'Mendengarkan…')"),
            ("thinking", "10-orb-thinking.png", "(88px, violet swirl, 'Mikir…')"),
            ("speaking", "11-orb-speaking.png", "(88px, pulse, 'Ngobrol…')"),
            ("awaiting", "12-orb-awaiting.png", "(88px, amber pulse, 'Butuh jawabanmu')"),
            ("error", "13-orb-error.png", "(88px, pink broken rings, 'Error')"),
        ]:
            r = self.ipc.request({"v": 1, "id": f"orb-{name}", "op": "orb", "action": "state", "state": name})
            assert r.get("state") == name, r
            time.sleep(0.95)
            self.shot(fname, note)
        r = self.ipc.request({"v": 1, "id": "orb-idle2", "op": "orb", "action": "state", "state": "idle"})
        assert r.get("state") == "idle", r
        time.sleep(0.5)

        # bubble: click orb -> orb_click, type, Enter -> orb_bubble_send + close
        mc = self.ipc.mark()
        self.click(1320, 760)
        ev = self.ipc.wait_event("orb_click", timeout=4, since=mc)
        log(f"   orb_click -> {json.dumps(ev)}")
        time.sleep(0.55)
        self.shot("14-orb-bubble.png", "(bubble input anchored to orb, 380px, Mic/Kirim/Buka dashboard)")
        self.type_text("Halo Xyrion")
        time.sleep(0.25)
        self.shot("15-orb-bubble-typed.png", "(typed text + enabled Kirim)")
        sm = self.ipc.mark()
        self.key(KEY_ENTER)
        ev = self.ipc.wait_event("orb_bubble_send", timeout=4, since=sm)
        log(f"   orb_bubble_send -> {json.dumps(ev)}  (layout={'dvorak' if self.dvorak else 'qwerty'})")
        assert ev.get("text") == "Halo Xyrion", ev
        ev2 = self.ipc.wait_event("orb_bubble_close", timeout=4, since=sm)
        assert ev2.get("reason") == "send", ev2
        log(f"   orb_bubble_close -> {json.dumps(ev2)}")
        time.sleep(0.45)

        # right click -> menu, keyboard Down x2 + Enter -> orb_menu pin
        rm = self.ipc.mark()
        self.click(1320, 760, "right")
        ev = self.ipc.wait_event("orb_right_click", timeout=4, since=rm)
        log(f"   orb_right_click -> {json.dumps(ev)}")
        time.sleep(0.5)
        self.shot("16-orb-menu.png", "(context menu: Salah deteksi / Tadi aku panggil / Pin orb / Buka dashboard / Tutup overlay / Keluar)")
        mm = self.ipc.mark()
        self.key(KEY_DOWN)
        self.key(KEY_DOWN)
        self.key(KEY_ENTER)
        ev = self.ipc.wait_event("orb_menu", timeout=4, since=mm)
        assert ev.get("item") == "pin", ev
        log(f"   orb_menu -> {json.dumps(ev)}")
        time.sleep(0.3)
        r = self.ipc.request({"v": 1, "id": "orb-pin-off", "op": "orb", "action": "pin", "pinned": False})
        assert r.get("pinned") is False, r
        # re-pin for the remaining tests (no auto-hide surprises)
        r = self.ipc.request({"v": 1, "id": "orb-pin-on", "op": "orb", "action": "pin", "pinned": True})
        assert r.get("pinned") is True, r

        # hover tooltip (400 ms hover); move away first so onEntered fires again
        self.move(900, 500)
        time.sleep(0.3)
        self.move(1320, 760)
        time.sleep(1.0)
        self.shot("17-orb-hover-tooltip.png", "(hover 400 ms -> tooltip)")
        self.move(900, 500)
        time.sleep(0.25)

        # drag: 1320,760 -> 1120,610 -> orb_moved
        dm = self.ipc.mark()
        self.drag(1320, 760, 1120, 610, 550)
        ev = self.ipc.wait_event("orb_moved", timeout=4, since=dm)
        log(f"   orb_moved -> {json.dumps(ev)}")
        assert abs(ev.get("x", 0) - 1120) < 40 and abs(ev.get("y", 0) - 610) < 40, ev
        time.sleep(0.6)
        self.shot("18-orb-dragged.png", "(orb dragged to ~1120,610)")

        # act: AI cursor glide + tether + ripple, then user stops the chase
        r = self.ipc.request({"v": 1, "id": "orb-act", "op": "orb", "action": "act", "x": 560, "y": 360, "label": "Klik di sini"})
        assert r.get("state") == "acting", r
        time.sleep(0.16)
        self.shot("19-orb-act-glide.png", "(orb gliding to target, tether draw-on, trail)")
        time.sleep(0.55)
        self.shot("20-orb-act-arrived.png", "(orb at target, tether + pulse + ripple, label)")
        time.sleep(0.2)
        um = self.ipc.mark()
        r = self.ipc.request({"v": 1, "id": "orb-user", "op": "orb", "action": "user"})
        assert r.get("state") == "idle", r
        time.sleep(0.95)
        self.shot("21-orb-user-returned.png", "(after action=user: tether gone, orb back at base)")
        self.results.append(("orb: states/bubble/typing/menu/hover/drag/act/user", True))

    def t_card_pull(self):
        section("card pull with orb visible: orb -> anchor -> tether -> off-center card + 48px orb")
        img = self.fixtures / "analisis.png"
        r = self.ipc.request({"v": 1, "id": "pull1", "op": "show", "scene": {
            "mode": "interactive", "dim": 0.6, "close_on_click_outside": True,
            "layers": [{"type": "image", "src": str(img), "title": "Analisis penjualan", "caption": "Grafik Q4 · 2026"}],
            "actions": [{"id": "tutup", "label": "Tutup", "role": "close"}],
        }})
        assert r.get("interactive") is True, r
        time.sleep(0.48)
        self.shot("22-card-pull.png", "(card pull: orb settling at the card corner, tether to the card, card scaling in)")
        time.sleep(0.95)
        self.shot("23-card-with-orb.png", "(card open, orb parked 48px at card corner)")
        closed_mark = self.ipc.mark()
        self.key(KEY_ESC)
        ev = self.ipc.wait_event("closed", timeout=4, since=closed_mark)
        assert ev.get("reason") == "escape", ev
        log(f"   closed -> {json.dumps(ev)}")
        time.sleep(0.85)
        r = self.ipc.request({"v": 1, "id": "ping-after-card", "op": "ping"})
        assert r.get("scene_open") is False and r.get("orb_visible") is True, r
        self.shot("24-orb-after-card.png", "(card closed, orb back at base position)")
        self.results.append(("card pull + 48px orb + close", True))

    def t_reduced(self):
        section("reduced motion (config op): fade-only, no draw-on/tether/pulse")
        r = self.ipc.request({"v": 1, "id": "cfg-reduced", "op": "config", "reduced_motion": True, "orb_fps": 60, "orb_size": 64})
        assert r.get("reduced_motion") is True, r
        r = self.ipc.request({"v": 1, "id": "ping-reduced", "op": "ping"})
        assert r.get("reduced_motion") is True, r
        d = self.fixtures / "analisis.png"
        self.ipc.request({"v": 1, "id": "red1", "op": "show", "scene": {
            "mode": "passive",
            "layers": [
                {"type": "highlight", "rect": [560, 240, 320, 110], "label": "Bagian penting", "ttl_ms": 2000},
                {"type": "draw", "ttl_ms": 2200,
                 "strokes": [{"points": [[180, 560], [250, 528], [330, 560], [410, 604], [500, 580]], "color": "attention", "width": 4, "arrow": True}],
                 "write": [{"x": 600, "y": 560, "text": "Tanpa draw-on", "size": 15, "color": "accent"}]},
                {"type": "pointer", "x": 360, "y": 300, "label": "Klik di sini", "duration_ms": 2000},
                {"type": "text", "text": "Mode kurangi animasi aktif.", "title": "Reduced motion", "style": "banner", "ttl_ms": 2000},
            ],
        }})
        closed_mark = self.ipc.mark()
        time.sleep(0.55)
        self.shot("25-reduced-motion.png", "(reduced motion: everything already at final state, fade only)")
        ev = self.ipc.wait_event("closed", timeout=6, since=closed_mark)
        assert ev.get("reason") == "timeout", ev
        r = self.ipc.request({"v": 1, "id": "cfg-motion", "op": "config", "reduced_motion": False})
        assert r.get("reduced_motion") is False, r
        time.sleep(0.3)
        self.results.append(("reduced motion via config op", True))

    def t_error(self):
        section("image error path: error event + error card")
        missing = "/tmp/xyrion-v010-shots/overlay-qml/fixtures/tidak-ada.png"
        em = self.ipc.mark()
        self.ipc.request({"v": 1, "id": "err1", "op": "show", "scene": {
            "mode": "interactive", "dim": 0.6,
            "layers": [{"type": "image", "src": missing, "title": "Hilang"}],
        }})
        ev = self.ipc.wait_event("error", timeout=5, since=em)
        assert missing in ev.get("message", ""), ev
        log(f"   error -> {json.dumps(ev)}")
        time.sleep(0.7)
        self.shot("26-image-error.png", "(error card 'Gambar tidak bisa dimuat' + Tutup)")
        cm = self.ipc.mark()
        self.key(KEY_ESC)
        ev = self.ipc.wait_event("closed", timeout=4, since=cm)
        assert ev.get("reason") == "escape", ev
        time.sleep(0.3)
        self.results.append(("image error event + error card", True))

    def t_misc(self):
        section("misc protocol: idempotent show, update patch, append, clear layer, suspend, clear-on-close")
        # idempotent show
        r1 = self.ipc.request({"v": 1, "id": "idem1", "op": "show", "scene": {"mode": "passive", "layers": [{"type": "text", "text": "Halo", "ttl_ms": 6000}]}})
        r2 = self.ipc.request({"v": 1, "id": "idem1", "op": "show", "scene": {"mode": "passive", "layers": [{"type": "text", "text": "Halo", "ttl_ms": 6000}]}})
        assert r2.get("idempotent") is True, r2
        # update patch (dim + caption) + append a second text layer
        r3 = self.ipc.request({"v": 1, "id": "upd1", "op": "update", "patch": {"dim": 0.25, "title": "Judul baru"}})
        assert r3.get("ok") is True, r3
        r4 = self.ipc.request({"v": 1, "id": "app1", "op": "append", "layer": {"type": "text", "text": "Lapisan tambahan", "style": "pill", "position": "bottom", "ttl_ms": 6000}})
        assert r4.get("appended") == 1 and r4.get("layers") == 2, r4
        # suspend hides for 400ms and restores
        r5 = self.ipc.request({"v": 1, "id": "susp1", "op": "suspend", "ms": 400})
        assert r5.get("suspended") is True, r5
        time.sleep(0.25)
        r6 = self.ipc.request({"v": 1, "id": "susp-ping", "op": "ping"})
        assert r6.get("ok") is True, r6
        time.sleep(0.5)
        # clear one layer, then clear all
        r7 = self.ipc.request({"v": 1, "id": "clr1", "op": "clear", "layer_id": "L1_text"})
        # layer keys are internal; a non-matching clear simply reports 0
        assert r7.get("ok") is True, r7
        closed_mark = self.ipc.mark()
        r8 = self.ipc.request({"v": 1, "id": "clr-all", "op": "clear", "all": True})
        ev = self.ipc.wait_event("closed", timeout=4, since=closed_mark)
        assert ev.get("reason") == "clear", ev
        log(f"   closed -> {json.dumps(ev)}  (clear)")
        # scene with actions: click role=close -> action + closed reason action
        r9 = self.ipc.request({"v": 1, "id": "closeact", "op": "show", "scene": {
            "mode": "interactive", "dim": 0.4,
            "layers": [{"type": "text", "text": "Konfirmasi", "title": "Pilihan", "style": "card"}],
            "actions": [{"id": "tutup", "label": "Tutup", "role": "close"}],
        }})
        assert r9.get("interactive") is True, r9
        time.sleep(0.6)
        hint_y = 864 - 24 - 32
        actions_y = hint_y - 10 - 36
        cm = self.ipc.mark()
        self.click(768, actions_y + 18)
        ev = self.ipc.wait_event("action", timeout=4, since=cm)
        ev2 = self.ipc.wait_event("closed", timeout=4, since=cm)
        assert ev.get("id") == "tutup" and ev2.get("reason") == "action", (ev, ev2)
        log(f"   action+closed -> {json.dumps(ev)} {json.dumps(ev2)}")
        time.sleep(0.3)
        self.results.append(("misc: idempotent/update/append/suspend/clear/action-close", True))

    def run(self):
        try:
            self.start()
            self.t_ping()
            self.t_image()
            self.t_gallery()
            self.t_passive()
            self.t_orb_states()
            self.t_card_pull()
            self.t_misc()
            self.t_reduced()
            self.t_error()
        finally:
            self.stop()
        # verify clean screen
        try:
            if self.args.screenshots:
                self.shot("99-clean.png", "(screen restored after cleanup)")
        except Exception as e:
            log(f"   clean shot failed: {e}")
        log("\n== SUMMARY ==")
        for name, ok in self.results:
            log(f"  {'PASS' if ok else 'FAIL'}  {name}")
        log(f"\nAll {len(self.results)} checks passed. Screenshots: {self.shots}")


def main():
    ap = argparse.ArgumentParser(description="Xyrion overlay + orb QML smoke test")
    ap.add_argument("--overlay-dir", default=os.environ.get("XYRION_OVERLAY_DIR", str(DEFAULT_OVERLAY)))
    ap.add_argument("--shots-dir", default=str(DEFAULT_SHOTS))
    ap.add_argument("--no-screenshots", dest="screenshots", action="store_false")
    ap.add_argument("--no-input", dest="input", action="store_false", help="skip pointer/keyboard injection tests")
    ap.add_argument("--force", action="store_true", help="kill other `qs -p overlay` instances before starting (default: refuse)")
    ap.set_defaults(screenshots=True, input=True)
    args = ap.parse_args()
    if not ABSPTR.exists():
        log(f"warning: {ABSPTR} not found; pointer interaction tests will fail")
    sm = Smoke(args)
    try:
        sm.run()
    except Exception as e:
        log(f"\nFAILED: {type(e).__name__}: {e}")
        import traceback
        traceback.print_exc()
        try:
            rc = sm.qs.poll() if sm.qs else None
            log(f"qs returncode: {rc}")
            lp = getattr(sm, "qs_log_path", None)
            if lp and lp.exists():
                lines = [l for l in lp.read_text(errors="replace").splitlines()
                         if l.strip() and not any(x in l for x in ("WARN qt.qpa", "INFO:", "noctalia-qs was built", "propertyCache"))]
                log("qs.log tail:\n  " + "\n  ".join(lines[-10:]))
        except Exception:
            pass
        sys.exit(1)


if __name__ == "__main__":
    main()
