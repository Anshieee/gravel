import os, sys, time, subprocess, zlib, struct, tempfile, re, hashlib, importlib.util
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
           WB_TABLE_BAR_DEBUG="1", WB_SCROLL_DEBUG="1")

BIN = "/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop"
def _sha(p):
    h = hashlib.sha256(); h.update(open(p, "rb").read()); return h.hexdigest()
_exp = None
if os.path.exists("/tmp/cap/bin.sha"):
    _exp = open("/tmp/cap/bin.sha").read().split()[0]
_act = _sha(BIN)
print("binary", _act[:12], "expected", (_exp or "none")[:12])
if _exp and not _act.startswith(_exp):
    print("STALE BINARY: refusing to capture"); raise SystemExit(3)

ERRL = root + "/err.log"
base = meter.window_ids(); t0 = time.perf_counter()
p = subprocess.Popen([BIN, "--data-dir", "/tmp/popdesk", "--url", "http://127.0.0.1:54499",
                      "--token-file", "/tmp/popdesk/access-token"],
                     env=env, stdout=subprocess.DEVNULL, stderr=open(ERRL, "w"), start_new_session=True)
win, _ = b._poll_new_window(meter, base, t0, timeout=60)
print("win", win, "root", root)
time.sleep(3)
xdo("windowsize", str(win), "1100", "780"); time.sleep(2.5)

def last(kind, n=1):
    try:
        L = [l for l in open(ERRL).read().splitlines() if kind in l]
    except FileNotFoundError:
        return []
    return L[-n:]

def click(x, y, pause=2.0):
    xdo("mousemove", "--window", str(win), str(x), str(y)); time.sleep(0.4)
    xdo("mousedown", "1"); time.sleep(0.15); xdo("mouseup", "1"); time.sleep(pause)

def shot(path):
    g = meter._grab(win)
    if g:
        w, h, bpl, buf = g
        png(path, w, h, buf)
        print("shot", path, w, h)
        return True
    print("GRAB FAILED", path)
    return False

BAR = re.compile(r"vx0=(-?[\d.]+) vy0=(-?[\d.]+) vx1=(-?[\d.]+) vy1=(-?[\d.]+) content=([\d.]+)x([\d.]+) off=(-?[\d.]+),(-?[\d.]+) outer_h=([\d.]+) strip_h=(-?[\d.]+)")
TR = re.compile(r"off=(-?[\d.]+),(-?[\d.]+) content=([\d.]+)x([\d.]+) view=(-?[\d.]+),(-?[\d.]+)-(-?[\d.]+),(-?[\d.]+)")

def bar_now():
    L = last("table bar probe")
    return BAR.search(L[-1]) if L else None

def tr_now():
    L = last("transcript probe")
    return TR.search(L[-1]) if L else None

# 1. expand the card so the wide table exists
click(968, 262, 2.5)
print("expanded")

m = bar_now()
if not m:
    print("NO TABLE BAR PROBE: table did not render"); p.terminate(); raise SystemExit(4)
vx0, vy0, vx1, vy1 = (float(m.group(i)) for i in (1, 2, 3, 4))
cw, chh = float(m.group(5)), float(m.group(6))
off0 = (float(m.group(7)), float(m.group(8)))
strip_h = float(m.group(10))
print("bar viewport x %.1f..%.1f y %.1f..%.1f content %.1fx%.1f off %.1f,%.1f strip_h %.1f"
      % (vx0, vx1, vy0, vy1, cw, chh, off0[0], off0[1], strip_h))
shot("/tmp/cap/reg-drag-before.png")

# 2. drag the horizontal bar with the mouse
import re as _re
_tr = [l for l in open(ERRL).read().splitlines() if 'table overlay probe' in l][-1]
_m = _re.search(r'track=\[\[([\d.]+) ([\d.]+)\] - \[([\d.]+) ([\d.]+)\]\]', _tr)
bar_y = int(round((float(_m.group(2)) + float(_m.group(4))) / 2.0)) if _m else int(round(vy1 + max(strip_h, 10.0) / 2.0))
print('drag y from track', bar_y, flush=True)

thumb_w = max(20.0, (vx1 - vx0) * (vx1 - vx0) / max(cw, 1.0))
sx = int(round(vx0 + min(thumb_w, (vx1 - vx0)) / 2.0))
room = max(0.0, (vx1 - vx0) - thumb_w)
dx = int(round(min(160.0, room)))
print("drag from (%d,%d) to (%d,%d) thumb_w %.1f room %.1f" % (sx, bar_y, sx + dx, bar_y, thumb_w, room))
xdo("mousemove", "--window", str(win), str(sx), str(bar_y)); time.sleep(0.4)
_hov = (last("table bar probe") or [""])[-1]
print("hover probe:", _hov[-90:], flush=True)
if "hover=true" not in _hov:
    print("NO THUMB HOVER at y", bar_y, "- harness target is wrong, not the app"); p.terminate(); raise SystemExit(5)
xdo("mousedown", "1"); time.sleep(0.2)
for i in range(1, 11):
    xdo("mousemove", "--window", str(win), str(sx + dx * i // 10), str(bar_y))
    time.sleep(0.05)
time.sleep(0.2)
xdo("mouseup", "1"); time.sleep(1.2)
m2 = bar_now()
off1 = (float(m2.group(7)), float(m2.group(8))) if m2 else (None, None)
print("after drag off", off1)
shot("/tmp/cap/reg-drag-after.png")

# 3. wheel the transcript
t = tr_now()
t_off0 = (float(t.group(1)), float(t.group(2))) if t else (None, None)
print("transcript before wheel off", t_off0)
shot("/tmp/cap/reg-wheel-before.png")
wx, wy = int((vx0 + vx1) / 2.0), int(max(vy0 + 40.0, 200.0))
xdo("mousemove", "--window", str(win), str(wx), str(wy)); time.sleep(0.3)
for _ in range(5):
    xdo("click", "4"); time.sleep(0.12)
time.sleep(1.2)
t2 = tr_now()
t_off1 = (float(t2.group(1)), float(t2.group(2))) if t2 else (None, None)
print("transcript after wheel off", t_off1)
shot("/tmp/cap/reg-wheel-after.png")

# 4. and the keyboard, as the handover asks
xdo("key", "--window", str(win), "Page_Up"); time.sleep(1.0)
t3 = tr_now()
t_off2 = (float(t3.group(1)), float(t3.group(2))) if t3 else (None, None)
print("transcript after Page_Up off", t_off2)
shot("/tmp/cap/reg-key-after.png")

p.terminate(); time.sleep(0.4)
L = open(ERRL).read().splitlines()
print("--- invariant failures:", len([l for l in L if "RECT-INVARIANT-FAIL" in l]))
print("--- table probe lines:", len([l for l in L if "table bar probe" in l]))
print("--- transcript probe lines:", len([l for l in L if "transcript probe" in l]))
print("DRAG_OK", off1[0] is not None and off0[0] is not None and off1[0] > off0[0] + 5)
print("WHEEL_OK", t_off1[1] is not None and t_off0[1] is not None and t_off1[1] < t_off0[1] - 5)
print("KEY_OK", t_off2[1] is not None and t_off1[1] is not None and t_off2[1] < t_off1[1] - 5)
