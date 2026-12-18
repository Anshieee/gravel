"""T3 reference capture: launch the T3 app, size the window, shoot a frame.

usage: python3 t3cap.py TAG W H [--state DIR]

What this drives, as recovered after the 2026-12-18 /tmp wipe:

  asar    /tmp/t3asar/squashfs-root/resources/app.asar
          the T3 web app's bundle (246 MB, extracted from the T3 AppImage,
          build dated 2026-12-08). This survived the wipe.
  state   /tmp/stateW by default: a seeded state directory with the sandbox
          layout the captures use (home/, cfg/, data/, cache/, run/, t3home/,
          t3.log). This survived too.
  display Xvfb :192, the same display our own harness uses.

What is NOT recovered: the Electron runtime binary and prep8.py, the payload
rewrite that made the app print geometry to stderr. Both lived in the wiped
scratch dirs. So this script takes the runtime path from T3_RUNTIME (or the
first of the usual candidates) and refuses with a clear message when it is
missing, rather than launching nothing and blaming the app.

Consequence for parity work: T3 frames that already exist in /tmp/cap and
/downloads/t3ref stay usable, and every element so far has been measured from
them. A NEW T3 frame needs the runtime back: download the T3 AppImage again and
point T3_RUNTIME at its extracted binary (the AppImage is the whole runtime;
extract it and keep squashfs-root/electron or AppRun). Without prep8.py the app
will not print probe numbers, so a new frame gives pixels only, which is enough
for anything measured by scanning a screenshot.

Frames land in /tmp/cap/<TAG>-<W>x<H>.png. stderr is read through a pipe into a
bounded ring and never written to a file.
"""
import os, sys, time, subprocess, zlib, struct, glob, importlib.util
import threading, collections

ARGS = [a for a in sys.argv[1:] if not a.startswith("--")]
TAG = ARGS[0] if len(ARGS) > 0 else "t3cap"
W = int(ARGS[1]) if len(ARGS) > 1 else 1100
H = int(ARGS[2]) if len(ARGS) > 2 else 780
STATE = "/tmp/stateW"
if "--state" in sys.argv:
    STATE = sys.argv[sys.argv.index("--state") + 1]

ASAR = os.environ.get("T3_ASAR", "/tmp/t3asar/squashfs-root/resources/app.asar")
CANDIDATES = [os.environ.get("T3_RUNTIME", "")] + sorted(glob.glob("/tmp/t3asar/squashfs-root/AppRun")) + sorted(
    glob.glob("/tmp/t3asar/squashfs-root/electron")) + sorted(glob.glob("/tmp/t3app/*/electron")) + sorted(
    glob.glob("/opt/electron*/electron")) + ["/usr/bin/electron"]
RUNTIME = next((c for c in CANDIDATES if c and os.path.isfile(c) and os.access(c, os.X_OK)), None)

missing = [p for p in (ASAR, STATE) if not os.path.exists(p)]
if missing:
    print("MISSING INPUT:", ", ".join(missing))
    print("The T3 bundle or its state fixture is gone; re-extract the AppImage and reseed the state dir.")
    raise SystemExit(4)
if RUNTIME is None:
    print("MISSING RUNTIME: no Electron binary found (checked T3_RUNTIME, the /tmp/t3asar extraction, /opt, /usr/bin).")
    print("The runtime was lost in the 2026-12-18 wipe. Re-download the T3 AppImage, extract it, and set T3_RUNTIME.")
    print("Existing T3 frames in /tmp/cap remain valid; this only blocks NEW T3 captures.")
    raise SystemExit(4)

spec = importlib.util.spec_from_file_location("b", "/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b = importlib.util.module_from_spec(spec)
sys.argv = ["bench.py"]
try:
    spec.loader.exec_module(b)
except SystemExit:
    pass


def png(path, w, h, buf):
    raw = bytearray()
    for y in range(h):
        raw.append(0); raw += buf[y*w*4:(y+1)*w*4]
    def ch(t, d):
        return struct.pack('>I', len(d)) + t + d + struct.pack('>I', zlib.crc32(t+d) & 0xffffffff)
    open(path, 'wb').write(b'\x89PNG\r\n\x1a\n' + ch(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 6, 0, 0, 0))
                          + ch(b'IDAT', zlib.compress(bytes(raw), 6)) + ch(b'IEND', b''))


os.environ["DISPLAY"] = os.environ.get("CAP_DISPLAY", ":192")
meter = b.X11Meter()
D = dict(os.environ, DISPLAY=":192")


def xdo(*a):
    return subprocess.run(["xdotool", *a], env=D, capture_output=True, text=True)


env = dict(os.environ, DISPLAY=":192",
           HOME=os.path.join(STATE, "home"), XDG_CONFIG_HOME=os.path.join(STATE, "cfg"),
           XDG_DATA_HOME=os.path.join(STATE, "data"), XDG_CACHE_HOME=os.path.join(STATE, "cache"),
           XDG_RUNTIME_DIR=os.path.join(STATE, "run"))

LOG = collections.deque(maxlen=20000)
_lock = threading.Lock()


def _drain(pipe):
    for raw in iter(pipe.readline, b""):
        with _lock:
            LOG.append(raw.decode("utf-8", "replace").rstrip("\n"))


base = meter.window_ids()
t0 = time.perf_counter()
packaged = not os.path.basename(RUNTIME).endswith("electron")
cmd = [RUNTIME, "--no-sandbox"] if packaged else [RUNTIME, ASAR]
if packaged:
    print("note: packaged runtime, using its own bundle rather than T3_ASAR", flush=True)
print("runtime", RUNTIME, "asar", ASAR, "state", STATE, flush=True)
p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, start_new_session=True)
threading.Thread(target=_drain, args=(p.stderr,), daemon=True).start()
try:
    win, _ = b._poll_new_window(meter, base, t0, timeout=90)
    print("win", win, flush=True)
    time.sleep(4)
    xdo("windowsize", str(win), str(W), str(H)); time.sleep(3)
    xdo("windowfocus", "--sync", str(win)); time.sleep(0.6)
    path = "/tmp/cap/%s-%dx%d.png" % (TAG, W, H)
    g = meter._grab(win)
    if not g:
        print("GRAB FAILED", path, flush=True)
        raise SystemExit(5)
    w, h, bpl, buf = g
    png(path, w, h, buf)
    print("shot", path, w, h, flush=True)
finally:
    p.terminate()
    for _ in range(20):
        if p.poll() is not None:
            break
        time.sleep(0.25)
    if p.poll() is None:
        p.kill()
    print("done", flush=True)
