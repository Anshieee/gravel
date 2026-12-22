"""Click harness: launch our desktop, size it, then click coordinates and shoot each step.

usage: python3 clickcap.py TAG W H "x,y[,holdms]" ["x,y[,holdms]" ...]

The T3-side helper this replaces (barcap.py/clickcap.py) lived only in /tmp and
was lost in a scratch wipe on 2026-12-18; this is the rebuild, committed so the
next wipe cannot cost the tooling. Behaviour it must keep, from the handover:

  * freshness gate: compare the running binary's sha256 against the hash file
    (/tmp/cap/bin.sha by default) and refuse to capture on a mismatch. Write
    that file only after a build reports Finished.
  * a 150 ms hold by default between press and release, which is what a real
    click on a resting control needs; a press/release in the same frame tests
    nothing.
  * one screenshot per step into /tmp/cap, named TAG-stepN.png, so a before and
    after pair always exists for the frame that changed.

Resource discipline: the app prints probe lines every frame, so stderr is read
through a pipe into a bounded ring (20000 lines) and never written to a file.
A file-backed log from an earlier harness grew to 26 GB and filled the VM.

The fixture must be up first (see HANDOVER: server on /tmp/popdata at
127.0.0.1:54499, desktop pointed at it with /tmp/popdesk/access-token).
"""
import os, sys, time, subprocess, zlib, struct, tempfile, re, hashlib, importlib.util
import threading, collections

TAG = sys.argv[1] if len(sys.argv) > 1 else "click"
W = int(sys.argv[2]) if len(sys.argv) > 2 else 1100
H = int(sys.argv[3]) if len(sys.argv) > 3 else 780
CLICKS = sys.argv[4:]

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


root = tempfile.mkdtemp(prefix="clickcap")
for sub in ("home", "cfg", "data", "cache"):
    os.makedirs(os.path.join(root, sub), exist_ok=True)
env = dict(os.environ, DISPLAY=":192", HOME=os.path.join(root, "home"),
           XDG_CONFIG_HOME=os.path.join(root, "cfg"), XDG_DATA_HOME=os.path.join(root, "data"),
           XDG_CACHE_HOME=os.path.join(root, "cache"), XDG_RUNTIME_DIR=root,
           WB_TABLE_BAR_DEBUG="1", WB_SCROLL_DEBUG="1", WB_CARD_DEBUG="1")

def _default_bin():
    """The desktop binary, whichever name the build currently uses.

    The rename to gravel moves this path; trying both keeps a harness runnable
    across the change instead of failing with a stale-binary message.
    """
    root = "/home/t3code/.t3/projects/t3-rust/target/release"
    for name in ("gravel", "workbench-desktop"):
        candidate = os.path.join(root, name)
        if os.path.exists(candidate):
            return candidate
    return os.path.join(root, "workbench-desktop")


BIN = os.environ.get("RUN12_BIN", _default_bin())


def _sha(p):
    h = hashlib.sha256()
    h.update(open(p, "rb").read())
    return h.hexdigest()


_exp = None
_hashfile = os.environ.get("RUN12_HASH", "/tmp/cap/bin.sha")
if os.path.exists(_hashfile):
    _exp = open(_hashfile).read().split()[0]
_act = _sha(BIN)
print("binary", _act[:12], "expected", (_exp or "none")[:12], "size %dx%d" % (W, H), flush=True)
if _exp and not _act.startswith(_exp):
    print("STALE BINARY: refusing to capture")
    raise SystemExit(3)

LOG = collections.deque(maxlen=20000)
_lock = threading.Lock()
WATCH = ("RECT-INVARIANT-FAIL", "RECT-UTIL", "RECT icon", "RECT send", "RECT attach", "keys:", "tab probe", "table bar probe", "table overlay probe", "transcript probe",
         "card frame rect", "assistant footer probe")


def _drain(pipe):
    for raw in iter(pipe.readline, b""):
        line = raw.decode("utf-8", "replace").rstrip("\n")
        with _lock:
            LOG.append(line)


base = meter.window_ids()
t0 = time.perf_counter()
p = subprocess.Popen([BIN, "--data-dir", "/tmp/popdesk",
                      "--url", os.environ.get("RUN12_URL", "http://127.0.0.1:54499"),
                      "--token-file", "/tmp/popdesk/access-token"],
                     env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, start_new_session=True)
threading.Thread(target=_drain, args=(p.stderr,), daemon=True).start()
try:
    win, _ = b._poll_new_window(meter, base, t0, timeout=60)
    print("win", win, "root", root, flush=True)
    time.sleep(3)
    xdo("windowsize", str(win), str(W), str(H)); time.sleep(2.5)
    xdo("windowfocus", "--sync", str(win)); time.sleep(0.4)

    def shot(label):
        path = "/tmp/cap/%s-%s.png" % (TAG, label)
        g = meter._grab(win)
        if not g:
            print("GRAB FAILED", path, flush=True)
            return None
        w, h, bpl, buf = g
        png(path, w, h, buf)
        print("shot", path, w, h, flush=True)
        return w, h
        return path

    frame = shot("step0")
    # Coordinates in the steps are WINDOW pixels, and the PNG this harness
    # writes is the same size - so a coordinate measured on the PNG needs no
    # conversion. What does need one is a coordinate measured on a *displayed*
    # copy of the PNG: a 1400x900 grab shown at 1337x859 makes every reading
    # 4.7% short, and small targets (a checkbox box, a dropdown button, a combo
    # arrow) then swallow the click while the wide rows around them still take
    # it. That is what made General's widgets look inert on Dec 20 and sent a
    # run hunting a regression that did not exist. Multiply by
    # png_width / displayed_width before using a measured coordinate.
    print(
        "coordinate space: %dx%d window pixels (PNG is the same size; scale a "
        "measured coordinate if your viewer shows it smaller)" % (frame or (0, 0)),
        flush=True,
    )
    for i, spec_s in enumerate(CLICKS, 1):
        # A step is either "x,y[,holdms]" (a click), "type:TEXT" (typing into
        # whatever has focus) or "key:NAME" (one key press, e.g. key:Return).
        if spec_s.startswith("sleep:"):
            # sleep:N waits N seconds without clicking, so a run started by the
            # previous step can stream before the next shot.
            time.sleep(float(spec_s[6:]))
            shot("step%d" % i)
            continue
        if spec_s.startswith("type:"):
            active = xdo("getactivewindow").stdout.strip()
            focused = xdo("getwindowfocus").stdout.strip()
            print(
                "   focus: active=%s focused=%s win=%s" % (active, focused, win),
                flush=True,
            )
            xdo("windowactivate", "--sync", str(win))
            time.sleep(0.3)
            xdo("type", "--clearmodifiers", "--delay", "120", spec_s[5:])
            time.sleep(0.6)
            shot("step%d" % i)
            continue
        if spec_s.startswith("wheel:"):
            # wheel:N scrolls N notches down at the current pointer; a negative
            # N scrolls up.
            notches = int(spec_s[6:])
            button = "5" if notches >= 0 else "4"
            for _ in range(abs(notches)):
                xdo("click", button)
                time.sleep(0.05)
            time.sleep(0.4)
            shot("step%d" % i)
            continue
        if spec_s.startswith("combo:"):
            # xdotool "key ctrl+Return" presses and releases the modifier inside
            # one frame, which egui then sees without ctrl. Hold it across a
            # sleep instead: combo:ctrl+Return.
            combo = spec_s[6:]
            modifier, _, key = combo.partition("+")
            xdo("keydown", modifier)
            time.sleep(0.15)
            xdo("key", key)
            time.sleep(0.15)
            xdo("keyup", modifier)
            time.sleep(0.6)
            shot("step%d" % i)
            continue
        if spec_s.startswith("burst:"):
            # burst:x,y opens whatever is at the point and takes two shots a
            # short interval apart. A popup that fades in differs between them;
            # one drawn instantly is byte-identical. That is how a setting whose
            # whole effect is timing gets proved in still frames.
            bx, by = [int(float(v)) for v in spec_s[6:].split(",")]
            xdo("mousemove", "--window", str(win), str(bx), str(by))
            time.sleep(0.25)
            xdo("mousedown", "1")
            time.sleep(0.06)
            xdo("mouseup", "1")
            shot("step%d-a" % i)
            time.sleep(0.12)
            shot("step%d-b" % i)
            time.sleep(0.2)
            shot("step%d-c" % i)
            time.sleep(0.3)
            continue
        if spec_s.startswith("fast:"):
            # fast:x,y clicks and screenshots with no wait, so a frame caught
            # mid-animation is visible - the 500 ms wait a normal click takes is
            # longer than any animation this build can produce.
            fx, fy = [int(float(v)) for v in spec_s[5:].split(",")]
            xdo("mousemove", "--window", str(win), str(fx), str(fy))
            time.sleep(0.25)
            xdo("mousedown", "1")
            time.sleep(0.12)
            xdo("mouseup", "1")
            time.sleep(0.02)
            shot("step%d" % i)
            time.sleep(0.4)
            continue
        if spec_s.startswith("move:"):
            # move:x,y moves the pointer without pressing. egui repaints on the
            # pointer event, which is what makes a popup that opened on the last
            # click actually appear in the next frame.
            mx, my = [int(float(v)) for v in spec_s[5:].split(",")]
            xdo("mousemove", "--window", str(win), str(mx), str(my))
            time.sleep(0.5)
            shot("step%d" % i)
            continue
        if spec_s.startswith("drag:"):
            # drag:x1,y1,x2,y2 presses at the first point, moves in steps and
            # releases at the second, which is how egui sees a row drag.
            x1, y1, x2, y2 = [int(float(v)) for v in spec_s[5:].split(",")]
            xdo("mousemove", "--window", str(win), str(x1), str(y1))
            time.sleep(0.25)
            xdo("mousedown", "1")
            time.sleep(0.2)
            steps = 8
            for s_i in range(1, steps + 1):
                mx = x1 + (x2 - x1) * s_i // steps
                my = y1 + (y2 - y1) * s_i // steps
                xdo("mousemove", "--window", str(win), str(mx), str(my))
                time.sleep(0.06)
            time.sleep(0.2)
            xdo("mouseup", "1")
            time.sleep(0.6)
            shot("step%d" % i)
            continue
        if spec_s.startswith("key:"):
            xdo("key", spec_s[4:])
            time.sleep(0.6)
            shot("step%d" % i)
            continue
        parts = spec_s.split(",")
        x, y = int(float(parts[0])), int(float(parts[1]))
        hold = float(parts[2]) if len(parts) > 2 else 150.0
        xdo("mousemove", "--window", str(win), str(x), str(y)); time.sleep(0.25)
        xdo("mousedown", "1"); time.sleep(hold / 1000.0); xdo("mouseup", "1")
        time.sleep(0.5)
        shot("step%d" % i)
        with _lock:
            tail = [l for l in LOG if any(k in l for k in WATCH)][-3:]
        for l in tail:
            print("   ", l[:200], flush=True)
    stream = [l for l in list(LOG) if l.startswith("stream:") or l.startswith("poll:") or l.startswith("theme:")]
    if stream:
        print("stream log (%d lines):" % len(stream), flush=True)
        for l in stream[-40:]:
            print("   ", l[:200], flush=True)
    fails = [l for l in list(LOG) if "RECT-INVARIANT-FAIL" in l]
    print("invariant failures:", len(fails), flush=True)
    # WB_EVENT_DEBUG makes the app print every key, pointer button and text
    # event it received plus which path moved the workspace tab. A click step
    # only shows the last three watched lines, which is not enough to tell a
    # stray modifier from a click, so the whole trace is printed at the end.
    if os.environ.get("WB_EVENT_DEBUG"):
        trace = [l for l in list(LOG) if l.startswith("evt ")]
        print("event trace (%d lines):" % len(trace), flush=True)
        for line in trace[-200:]:
            print("   ", line[:200], flush=True)
finally:
    p.terminate()
    for _ in range(20):
        if p.poll() is not None:
            break
        time.sleep(0.25)
    if p.poll() is None:
        p.kill()
    print("done", flush=True)
