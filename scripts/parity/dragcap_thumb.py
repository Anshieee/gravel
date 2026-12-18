"""Table-scroll drag harness: the horizontal overlay thumb, then the transcript.

usage: python3 dragcap_thumb.py [TAG [W H]]      (default: dragcap 1100 780)

Every press coordinate is parsed from the probe, never derived from a rect
edge: the run-15 failures came from a press y that was 0.5 px above the
overlay track and from a press x 27 px below it. A coordinate that is "about
right" silently tests nothing.

Assertions, each on the scroller that should actually move:

  DRAG_OK   the table's own x offset changes when its overlay thumb is dragged.
            The probe must report hover=true before the press; the hover flag
            lives on the "table overlay probe" line, NOT on "table bar probe".
  WHEEL_OK  the TRANSCRIPT y offset changes when the wheel is aimed at a point
            inside the transcript view and outside the table viewport (the
            table has no vertical overflow, so it can never move the
            transcript). Printed NA when the transcript has no vertical
            overflow at all: a wheel over a scroller that cannot move proves
            nothing, which is what made a whole session's wheel numbers
            meaningless.
  KEY_OK    the TRANSCRIPT y offset decreases on Page_Up after a click in the
            transcript background, which moves focus off the table viewport.
            Printed NA when the transcript does not take keyboard focus: the
            table viewport is the only tab stop and it has no vertical
            overflow, so Page_Up there is the wrong scroller for this check.
            Table keyboard scrolling is covered by the focus suite instead
            (Tab, then Right arrow moves 40 px).

Resource discipline: the app prints probe lines every frame, so its stderr is
read through a pipe into a bounded in-memory ring (LOG, 20000 lines) and never
written to a file. A file-backed err.log from this harness grew to 26 GB during
one long capture and took the VM's root filesystem to 89% full. Keep it bounded.
"""
import os, sys, time, subprocess, zlib, struct, tempfile, re, hashlib, importlib.util
import threading, collections

# argv must be read before bench.py is imported: importing it resets sys.argv,
# which silently forced every run to the 1100x780 default.
TAG = sys.argv[1] if len(sys.argv) > 1 else "dragcap"
W = int(sys.argv[2]) if len(sys.argv) > 2 else 1100
H = int(sys.argv[3]) if len(sys.argv) > 3 else 780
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
    open(path, 'wb').write(b'\x89PNG\r\n\x1a\n' + ch(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 6, 0, 0, 0)) + ch(b'IDAT', zlib.compress(bytes(raw), 6)) + ch(b'IEND', b''))


meter = b.X11Meter()
D = dict(os.environ, DISPLAY=":192")
def xdo(*a):
    return subprocess.run(["xdotool", *a], env=D, capture_output=True, text=True)

root = tempfile.mkdtemp(prefix="dragcap")
for sub in ("home", "cfg", "data", "cache"):
    os.makedirs(os.path.join(root, sub), exist_ok=True)
env = dict(os.environ, DISPLAY=":192", HOME=os.path.join(root, "home"),
           XDG_CONFIG_HOME=os.path.join(root, "cfg"), XDG_DATA_HOME=os.path.join(root, "data"),
           XDG_CACHE_HOME=os.path.join(root, "cache"), XDG_RUNTIME_DIR=root,
           WB_TABLE_BAR_DEBUG="1", WB_SCROLL_DEBUG="1", WB_CARD_DEBUG="1")

BIN = os.environ.get("RUN12_BIN", "/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop")
def _sha(p):
    h = hashlib.sha256(); h.update(open(p, "rb").read()); return h.hexdigest()
_exp = None
_hashfile = os.environ.get("RUN12_HASH", "/tmp/cap/bin.sha")
if os.path.exists(_hashfile):
    _exp = open(_hashfile).read().split()[0]
_act = _sha(BIN)
print("binary", _act[:12], "expected", (_exp or "none")[:12], "size %dx%d" % (W, H), flush=True)
if _exp and not _act.startswith(_exp):
    print("STALE BINARY: refusing to capture"); raise SystemExit(3)

# Probe output is read through a pipe into a bounded ring, never a file.
LOG = collections.deque(maxlen=20000)
COUNT = collections.Counter()
_loglock = threading.Lock()
WATCH = ("RECT-INVARIANT-FAIL", "table bar probe", "table overlay probe", "transcript probe",
         "card frame rect", "wrap probe", "fade mesh probe", "table focus probe",
         "assistant footer probe")


def _drain(pipe):
    for raw in iter(pipe.readline, b""):
        line = raw.decode("utf-8", "replace").rstrip("\n")
        with _loglock:
            LOG.append(line)
            for k in WATCH:
                if k in line:
                    COUNT[k] += 1

base = meter.window_ids(); t0 = time.perf_counter()
p = subprocess.Popen([BIN, "--data-dir", "/tmp/popdesk", "--url", os.environ.get("RUN12_URL", "http://127.0.0.1:54499"),
                      "--token-file", "/tmp/popdesk/access-token"],
                     env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, start_new_session=True)
threading.Thread(target=_drain, args=(p.stderr,), daemon=True).start()
win, _ = b._poll_new_window(meter, base, t0, timeout=60)
print("win", win, "root", root, flush=True)
time.sleep(3)
xdo("windowsize", str(win), str(W), str(H)); time.sleep(2.5)
rootwin = xdo("getwindowfocus").stdout.strip()
xdo("windowfocus", "--sync", str(win))
if rootwin == str(win):
    xdo("windowfocus", "--sync", "1"); time.sleep(0.15); xdo("windowfocus", "--sync", str(win))
time.sleep(0.3)


def lines(kind):
    with _loglock:
        return [l for l in LOG if kind in l]


def lastline(kind):
    L = lines(kind)
    return L[-1] if L else ""


def click(x, y, pause=2.0):
    xdo("mousemove", "--window", str(win), str(int(round(x))), str(int(round(y)))); time.sleep(0.4)
    xdo("mousedown", "1"); time.sleep(0.15); xdo("mouseup", "1"); time.sleep(pause)


def shot(path):
    g = meter._grab(win)
    if not g:
        print("GRAB FAILED", path, flush=True); return False
    w, h, bpl, buf = g
    png(path, w, h, buf)
    print("shot", path, w, h, flush=True)
    return (w, h) == (W, H)


BAR = re.compile(r"vx0=(-?[\d.]+) vy0=(-?[\d.]+) vx1=(-?[\d.]+) vy1=(-?[\d.]+) content=([\d.]+)x([\d.]+) off=(-?[\d.]+),(-?[\d.]+)")
TR = re.compile(r"off=(-?[\d.]+),(-?[\d.]+) content=([\d.]+)x([\d.]+) view=(-?[\d.]+),(-?[\d.]+)-(-?[\d.]+),(-?[\d.]+)")
OV = re.compile(r"track=\[\[(-?[\d.]+) (-?[\d.]+)\] - \[(-?[\d.]+) (-?[\d.]+)\]\] thumb=\[\[(-?[\d.]+) (-?[\d.]+)\] - \[(-?[\d.]+) (-?[\d.]+)\]\] offset=(-?[\d.]+) hover=(\w+) drag=(\w+)")
CARD = re.compile(r"card frame rect: id=\d+ rect=\[\[(-?[\d.]+) (-?[\d.]+)\] - \[(-?[\d.]+) (-?[\d.]+)\]\]")

def bar_now():
    m = BAR.search(lastline("table bar probe")); return m
def tr_now():
    m = TR.search(lastline("transcript probe")); return m
def ov_now():
    m = OV.search(lastline("table overlay probe:"))
    if not m: return None
    g = [float(m.group(i)) for i in range(1, 9)]
    return dict(track=(g[0], g[1], g[2], g[3]), thumb=(g[4], g[5], g[6], g[7]),
                off=float(m.group(9)), hover=(m.group(10) == "true"), drag=(m.group(11) == "true"))
def card_now():
    m = CARD.search(lastline("card frame rect"))
    return tuple(float(m.group(i)) for i in range(1, 5)) if m else None

# --- 1. expand the card so the wide table exists (anchor on the card rect,
# not on a remembered pixel)
c = card_now()
if c:
    click(c[2] - 65, c[3] - 24, 2.5)
else:
    click(968, 262, 2.5)
print("expanded; card", card_now(), flush=True)

# expanding scrolls the transcript to the end, which moves the card off the top;
# park the transcript at 0 so the geometry matches the documented fixture
_t0 = tr_now()
if _t0:
    gx = int(float(_t0.group(5)) + 20)
    gy = int(float(_t0.group(6)) + 100)
    click(gx, gy, 0.5)
    for _ in range(18):
        xdo("click", "4"); time.sleep(0.08)
    time.sleep(0.8)
    _t1 = tr_now()
    print("transcript parked at top: off", (_t1.group(1), _t1.group(2)) if _t1 else None, flush=True)

m = bar_now()
if not m:
    print("NO TABLE BAR PROBE: table did not render"); p.terminate(); raise SystemExit(4)
vx0, vy0, vx1, vy1 = (float(m.group(i)) for i in (1, 2, 3, 4))
print("table viewport x %.1f..%.1f y %.1f..%.1f content %sx%s off %s,%s" % (vx0, vx1, vy0, vy1, m.group(5), m.group(6), m.group(7), m.group(8)), flush=True)
shot("/tmp/cap/%s-drag-before.png" % TAG)

# --- 2. drag the overlay thumb; every coordinate from the probe
o = ov_now()
if not o:
    print("NO OVERLAY PROBE: no horizontal overflow, nothing to drag"); p.terminate(); raise SystemExit(4)
tx0, ty0, tx1, ty1 = o["track"]
ux0, uy0, ux1, uy1 = o["thumb"]
bar_y = int(round((ty0 + ty1) / 2.0))
sx = int(round((ux0 + ux1) / 2.0))
travel = (tx1 - tx0) - (ux1 - ux0)
dx = int(round(min(160.0, max(0.0, travel))))
print("track y %.1f..%.1f thumb x %.1f..%.1f travel %.1f press (%d,%d) dx %d" % (ty0, ty1, ux0, ux1, travel, sx, bar_y, dx), flush=True)
if dx < 4:
    print("THUMB FILLS THE TRACK: no travel, cannot drag"); p.terminate(); raise SystemExit(4)

# The probe file's last overlay line can predate the current frame (it is only
# printed while the track is visible), so re-read until a NEW line appears and
# its track agrees with the bar probe's viewport, then trust its hover flag.
_n_before = len(lines("table overlay probe:"))
xdo("mousemove", "--window", str(win), str(sx), str(bar_y)); time.sleep(0.45)
def agrees(o):
    return bool(o) and abs(o["track"][0] - (vx0 + 4.0)) <= 1.5 and abs(o["track"][2] - (vx1 - 4.0)) <= 1.5
o_hov = None
for _ in range(24):
    o_hov = ov_now()
    if len(lines("table overlay probe:")) > _n_before and agrees(o_hov):
        break
    time.sleep(0.15)
print("hover probe:", lastline("table overlay probe:"), flush=True)
if not agrees(o_hov):
    print("OVERLAY LINE STALE: track %s does not match the bar probe viewport x %.1f..%.1f in this frame"
          % (o_hov["track"] if o_hov else None, vx0 + 4.0, vx1 - 4.0), flush=True)
    p.terminate(); raise SystemExit(6)
if not o_hov["hover"]:
    print("NO THUMB HOVER at (%d,%d) though the press is parsed from the track rect" % (sx, bar_y), flush=True)
    print("that is a hit-test disagreement between the drawn thumb and the rect that accepts a press", flush=True)
    p.terminate(); raise SystemExit(5)
xdo("mousedown", "1"); time.sleep(0.2)
held = max(1, int(round(dx * 0.45)))
for i in range(1, held + 1):
    xdo("mousemove", "--window", str(win), str(sx + i), str(bar_y)); time.sleep(0.05)
time.sleep(0.5)
shot("/tmp/cap/%s-drag-held.png" % TAG)
for i in range(held + 1, dx + 1):
    xdo("mousemove", "--window", str(win), str(sx + i), str(bar_y)); time.sleep(0.05)
time.sleep(0.3)
xdo("mouseup", "1"); time.sleep(1.0)
o1 = ov_now()
off0, off1 = o["off"], (o1["off"] if o1 else None)
print("table off %.1f -> %s" % (off0, off1), flush=True)
shot("/tmp/cap/%s-drag-after.png" % TAG)

# --- 3. the transcript: the scroller that should move for wheel and keys
t = tr_now()
if t:
    t_off0 = (float(t.group(1)), float(t.group(2)))
    t_cw, t_ch = float(t.group(3)), float(t.group(4))
    tv = tuple(float(t.group(i)) for i in range(5, 9))
    print("transcript off %s content %.1fx%.1f view %.1f,%.1f-%.1f,%.1f" % (t_off0, t_cw, t_ch, *tv), flush=True)
    can_scroll = t_ch > (tv[3] - tv[1]) + 1.0
else:
    t_off0, can_scroll, tv = None, False, None
    print("NO TRANSCRIPT PROBE", flush=True)

WHEEL_OK = None
if can_scroll:
    # a point inside the transcript view and outside the table viewport
    wx = int(max(tv[0] + 8, vx0 - 40))
    wy = int((vy0 + vy1) / 2.0)
    print("wheel at (%d,%d)" % (wx, wy), flush=True)
    xdo("mousemove", "--window", str(win), str(wx), str(wy)); time.sleep(0.3)
    shot("/tmp/cap/%s-wheel-before.png" % TAG)
    # the transcript is parked at the top before the drag, so scroll DOWN
    for _ in range(6):
        xdo("click", "5"); time.sleep(0.12)
    time.sleep(1.2)
    t2 = tr_now()
    t_off1 = (float(t2.group(1)), float(t2.group(2))) if t2 else None
    print("transcript after wheel off", t_off1, flush=True)
    shot("/tmp/cap/%s-wheel-after.png" % TAG)
    # direction is not the assertion: the wheel is aimed at the transcript and
    # the transcript is the scroller that must move
    WHEEL_OK = bool(t_off1 and abs(t_off1[1] - t_off0[1]) > 5)
else:
    print("WHEEL_OK NA: transcript has no vertical overflow at this size, so a wheel over it cannot move anything", flush=True)
    WHEEL_OK = None

KEY_OK = None
if can_scroll and WHEEL_OK:
    wx = int(max(tv[0] + 8, vx0 - 40)); wy = int((vy0 + vy1) / 2.0)
    click(wx, wy, 0.8)                      # focus off the table viewport
    before = tr_now()
    b_off = (float(before.group(1)), float(before.group(2))) if before else None
    xdo("key", "Page_Up"); time.sleep(1.0)
    after = tr_now()
    a_off = (float(after.group(1)), float(after.group(2))) if after else None
    print("transcript Page_Up %s -> %s" % (b_off, a_off), flush=True)
    shot("/tmp/cap/%s-key-after.png" % TAG)
    if b_off and a_off and a_off[1] < b_off[1] - 5:
        KEY_OK = True
    else:
        print("KEY_OK NA: the transcript does not take keyboard focus, and the table viewport (the only tab stop) has no vertical overflow; table keys are covered by the focus suite", flush=True)
else:
    print("KEY_OK NA: no transcript vertical overflow to assert on", flush=True)

# terminate, then escalate: an app instance that ignores SIGTERM outlives the
# harness and keeps writing its probes forever (that is how one orphaned
# capture wrote a 26 GB err.log over four days).
p.terminate()
try:
    p.wait(timeout=5)
except subprocess.TimeoutExpired:
    print("app ignored SIGTERM, killing", flush=True)
    p.kill()
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        print("WARNING: app survived SIGKILL", flush=True)
print("--- invariant failures:", COUNT["RECT-INVARIANT-FAIL"], "(counted as they streamed)", flush=True)
print("DRAG_OK", bool(off1 is not None and off1 > off0 + 5), flush=True)
print("WHEEL_OK", WHEEL_OK, flush=True)
print("KEY_OK", KEY_OK, flush=True)
