#!/usr/bin/env python3
"""Click driver: find a label in a fresh screenshot, click its centre, type into a field.

Why this exists
---------------
Every UI claim in this repo has to be provable by clicking. The coordinate-only
harness (`clickcap.py`) can do that, but only with hand-measured x,y pairs, and a
measured coordinate is exactly the thing that silently rots when a row grows by
two pixels: the click lands on the neighbour and the run reports a dead control.
This driver takes a *label* instead. It grabs the window, asks tesseract where
that text sits, and clicks the middle of the box it found. Coordinates are read
off the frame that is on screen at that moment, so a layout shift cannot make a
step lie.

It also fixes the argument bug that ate a real payload: `xdotool type -y` treats
`-y` as an option and prints its help instead of typing, which is how run 33's
saved server lost the `-y` it was supposed to carry (the app was fine; the
harness was not). Text now goes to xdotool on stdin (`type --file -`), so nothing
in the payload can be mistaken for a flag.

The two hooks it does use from the app (both already in the binary, both opt-in
via `GRAVEL_RECT_LOG=1`): `RECT icon-<label>` for the sidebar's icon buttons,
which have no text to OCR, and nothing else. Everything with a label is found by
OCR.

Steps
-----
  shot:NAME              screenshot to $SHOTS/TAG-stepN-NAME.png
  click:LABEL            click the centre of the label's box (first match)
  click:LABEL@2          the second match, top to bottom
  click:LABEL~           fuzzy match (OCR misreads: 0/O, l/1)
  clickat:X,Y            a raw coordinate, for the rare spot with no text
  clickicon:Settings     click the app's own RECT icon-<label> box
  clickicon:attach       the same hook for a control with no icon- prefix:
                         the composer's paperclip (`RECT attach`) and its
                         send arrow (`RECT send`)
  type:TEXT              type into whatever has focus (stdin, so "-y" is safe);
                         newlines become Return, one line at a time
  key:Return             one key press
  wheel:N                N notches at the pointer; negative scrolls up
  move:X,Y               move the pointer without pressing
  sleep:N                wait N seconds, then shoot
  expect:LABEL           fail the run if the label is not on screen
  rect:LABEL             print where the label is, click nothing

Examples
--------
  # prove the MCP dialog saves a server, end to end, with pixels
  python3 scripts/parity/click.py --tag mcp \
      clickicon:Settings shot:settings click:MCP shot:mcp \
      click:"Add server" shot:form click:files type:clicktest \
      click:npx type:npx click:"-y" type:"-y\n@modelcontextprotocol/server-filesystem\n/tmp" \
      click:"Add server@2" shot:saved

The server must already be up and the app's token file must exist; this driver
launches the desktop against them and never starts a server of its own.

Known limits, measured 2026-12-23
---------------------------------
* Keyboard focus. On :192 an Openbox WM holds the X focus on its own 1x1 window
  and `windowfocus`/`windowactivate` do not move it, so clicks land but keystrokes
  go nowhere. Run against a display with no WM (:193, `Xvfb :193 -screen
  0 1280x900x24`) and typing works. Clicks work on either.
* Newlines. `xdotool type` does not turn a "\n" in the payload into Return, so
  `type:` splits its text on newlines and presses Return between them: one
  `type:"-y\n@modelcontextprotocol/server-filesystem\n/tmp"` fills the Arguments
  field with three lines.
* A field is focused by clicking its hint text (`click:files`, `click:npx`), which
  is what the empty field draws; a label + offset (`click:Name+0,25`) is less
  reliable because the label sits above the box.
"""
import argparse
import difflib
import hashlib
import importlib.util
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from collections import deque

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH = os.path.normpath(os.path.join(HERE, "..", "bench", "bench.py"))


def load_bench():
    """The X11 grabber from scripts/bench/bench.py, reused rather than copied."""
    spec = importlib.util.spec_from_file_location("bench", BENCH)
    mod = importlib.util.module_from_spec(spec)
    saved = sys.argv
    sys.argv = ["bench.py"]
    try:
        spec.loader.exec_module(mod)
    except SystemExit:
        pass
    finally:
        sys.argv = saved
    return mod


def norm(text):
    return re.sub(r"[^a-z0-9]+", " ", text.lower()).strip()


class Driver:
    def __init__(self, args):
        self.args = args
        self.bench = load_bench()
        self.display = args.display
        self.env = dict(os.environ, DISPLAY=args.display)
        self.log = deque(maxlen=20000)
        self.lock = threading.Lock()
        self.icons = {}
        # X11Meter opens the display from os.environ, not from a passed value
        os.environ["DISPLAY"] = self.display
        self.meter = self.bench.X11Meter()
        self.step = 0
        self.proc = None
        self.win = None

    # ---------------------------------------------------------------- app
    def launch(self):
        # A setting picked in the UI only survives into another run if both runs
        # see the same HOME/XDG tree, so --home-root pins one instead of the
        # fresh tempdir a single run gets. The root is printed either way: the
        # desktop settings a run writes live under its XDG_DATA_HOME, and a
        # drive that needs to read them back needs the path.
        root = self.args.home_root or tempfile.mkdtemp(prefix="click-")
        for sub in ("home", "cfg", "data", "cache"):
            os.makedirs(os.path.join(root, sub), exist_ok=True)
        print("launch root", root, flush=True)
        env = dict(
            os.environ,
            DISPLAY=self.display,
            HOME=os.path.join(root, "home"),
            XDG_CONFIG_HOME=os.path.join(root, "cfg"),
            XDG_DATA_HOME=os.path.join(root, "data"),
            XDG_CACHE_HOME=os.path.join(root, "cache"),
            XDG_RUNTIME_DIR=root,
            GRAVEL_RECT_LOG="1",
            WB_EVENT_DEBUG="1",
        )
        argv = [
            self.args.bin,
            "--data-dir",
            self.args.app_data,
            "--url",
            self.args.url,
        ]
        if self.args.token_file:
            argv += ["--token-file", self.args.token_file]
        # A window from an earlier run can still hold the X input focus, and then
        # every keystroke goes to a dead app while the clicks land on ours.
        subprocess.run(["pkill", "-f", "dev-fast/gravel"], capture_output=True)
        time.sleep(0.5)
        print("launch", " ".join(argv), flush=True)
        base = self.meter.window_ids()
        t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            argv,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        threading.Thread(target=self._drain, args=(self.proc.stderr,), daemon=True).start()
        win, _ = self.bench._poll_new_window(self.meter, base, t0, timeout=90)
        if not win:
            raise SystemExit("no window appeared (see stderr below)")
        self.win = win
        time.sleep(self.args.settle)
        self.xdo("windowsize", str(win), str(self.args.width), str(self.args.height))
        time.sleep(1.5)
        self.xdo("windowactivate", "--sync", str(win))
        self.xdo("windowfocus", "--sync", str(win))
        time.sleep(0.3)

    def _drain(self, pipe):
        pat = re.compile(
            r"RECT (?:icon-)?(?P<label>[A-Za-z0-9_.-]+?) x=(?P<x>-?[\d.]+) y=(?P<y>-?[\d.]+) "
            r"w=(?P<w>[\d.]+) h=(?P<h>[\d.]+) ppp=(?P<ppp>[\d.]+)"
        )
        for raw in iter(pipe.readline, b""):
            line = raw.decode("utf-8", "replace").rstrip("\n")
            m = pat.search(line)
            if m:
                ppp = float(m.group("ppp"))
                x, y = float(m.group("x")) * ppp, float(m.group("y")) * ppp
                w, h = float(m.group("w")) * ppp, float(m.group("h")) * ppp
                with self.lock:
                    self.icons[m.group("label")] = (x, y, w, h)
            with self.lock:
                self.log.append(line)

    def xdo(self, *argv):
        return subprocess.run(["xdotool", *argv], env=self.env, capture_output=True, text=True)

    # ------------------------------------------------------------- pixels
    def grab(self):
        g = self.meter._grab(self.win)
        if not g:
            raise SystemExit("grab failed")
        w, h, bpl, buf = g
        if bpl != w * 4:
            buf = b"".join(buf[y * bpl:y * bpl + w * 4] for y in range(h))
        from PIL import Image

        return Image.frombytes("RGBA", (w, h), buf[: w * h * 4])

    def shot(self, name):
        self.step += 1
        path = os.path.join(self.args.shots, "%s-step%02d-%s.png" % (self.args.tag, self.step, name))
        os.makedirs(self.args.shots, exist_ok=True)
        img = self.grab()
        img.save(path)
        print("shot", path, img.width, img.height, flush=True)
        return path

    def words(self):
        """OCR the frame as it is right now: word boxes in window pixels."""
        from PIL import Image

        img = self.grab().convert("L")
        hist = img.histogram()
        total = img.width * img.height
        mean = sum(i * c for i, c in enumerate(hist)) / max(1, total)
        if mean < 128:  # dark theme: tesseract wants dark ink on light paper
            img = Image.eval(img, lambda v: 255 - v)
        scale = self.args.ocr_scale
        img = img.resize((img.width * scale, img.height * scale), Image.LANCZOS)
        tmp = tempfile.mktemp(suffix=".png")
        img.save(tmp)
        try:
            out = subprocess.run(
                ["tesseract", tmp, "stdout", "--psm", "11", "tsv"],
                capture_output=True,
                text=True,
            )
        finally:
            os.unlink(tmp)
        words = []
        for line in out.stdout.splitlines()[1:]:
            f = line.split("\t")
            if len(f) < 12 or not f[11].strip():
                continue
            try:
                conf = float(f[10])
            except ValueError:
                continue
            if conf < self.args.ocr_min_conf:
                continue
            words.append(
                {
                    "text": f[11].strip(),
                    "x": int(f[6]) / scale,
                    "y": int(f[7]) / scale,
                    "w": int(f[8]) / scale,
                    "h": int(f[9]) / scale,
                    "conf": conf,
                    "line": int(f[4]),
                    "block": int(f[2]),
                }
            )
        return words

    def find(self, label, fuzzy=False):
        """Boxes whose text is the label, best first. Multi-word labels join
        adjacent words on one OCR line, which is how "Add server" is found."""
        want = norm(label)
        lines = {}
        for w in self.words():
            lines.setdefault((w["block"], w["line"]), []).append(w)
        hits = []
        for ws in lines.values():
            ws.sort(key=lambda w: w["x"])
            for i in range(len(ws)):
                for k in range(1, min(4, len(ws) - i) + 1):
                    span = ws[i:i + k]
                    text = norm(" ".join(w["text"] for w in span))
                    if not text:
                        continue
                    if text == want:
                        score = 0.0
                    elif fuzzy:
                        score = 1.0 - difflib.SequenceMatcher(None, text, want).ratio()
                        if score > 0.18:
                            continue
                    else:
                        continue
                    x = min(w["x"] for w in span)
                    y = min(w["y"] for w in span)
                    r = max(w["x"] + w["w"] for w in span)
                    b = max(w["y"] + w["h"] for w in span)
                    hits.append((score, y, x, (x, y, r - x, b - y), " ".join(w["text"] for w in span)))
        hits.sort(key=lambda h: (round(h[0], 2), h[1], h[2]))
        return hits

    # --------------------------------------------------------------- input
    def click_rect(self, x, y, w, h, hold=0.15):
        cx, cy = int(x + w / 2), int(y + h / 2)
        self.xdo("mousemove", "--window", str(self.win), str(cx), str(cy))
        time.sleep(0.2)
        self.xdo("mousedown", "1")
        time.sleep(hold)
        self.xdo("mouseup", "1")
        time.sleep(0.45)
        return cx, cy

    def type_text(self, text):
        for _ in range(3):
            # Openbox owns the focus on this display: asking the WM to activate
            # is what actually moves the keyboard, not XSetInputFocus alone.
            self.xdo("windowactivate", "--sync", str(self.win))
            self.xdo("windowfocus", "--sync", str(self.win))
            time.sleep(0.25)
            focused = self.xdo("getwindowfocus").stdout.strip()
            if focused == str(self.win):
                break
            print("   refocusing: focus was %s, want %s" % (focused, self.win), flush=True)
        else:
            raise SystemExit("could not focus the app window for typing")
        # One line at a time, with a real Return between them: `xdotool type`
        # writes a "\n" into the field as a character the widget ignores, so a
        # multi-line field (Arguments, one per line) came out run together.
        for index, line in enumerate(text.split("\n")):
            if index:
                self.xdo("key", "Return")
                time.sleep(0.2)
            if not line:
                continue
            # stdin, not argv: a payload starting with "-" must not be read as a flag
            r = subprocess.run(
                ["xdotool", "type", "--clearmodifiers", "--delay", "80", "--file", "-"],
                input=line,
                text=True,
                env=self.env,
                capture_output=True,
            )
            if r.returncode != 0:
                raise SystemExit("xdotool type failed: %s" % (r.stderr or r.stdout))
        time.sleep(0.5)

    # ---------------------------------------------------------------- run
    def run(self, steps):
        for spec in steps:
            kind, _, value = spec.partition(":")
            if kind == "shot":
                self.shot(value or "shot")
            elif kind in ("click", "rect", "expect"):
                fuzzy = value.endswith("~")
                if fuzzy:
                    value = value[:-1]
                dx = dy = 0.0
                if "+" in value:
                    # `label+dx,dy` is a click offset, but T3's own option
                    # labels contain a plus ("Ctrl + Enter always"), so the
                    # suffix only counts as an offset when it parses as one.
                    label_part, _, off = value.rpartition("+")
                    try:
                        dx, dy = [float(v) for v in off.split(",")]
                        value = label_part
                    except ValueError:
                        dx = dy = 0.0
                idx = 0
                if "@" in value:
                    value, _, n = value.rpartition("@")
                    idx = int(n) - 1
                hits = self.find(value, fuzzy=fuzzy)
                if not hits:
                    if kind == "expect":
                        raise SystemExit("EXPECT FAILED: %r is not on screen" % value)
                    raise SystemExit("NOT FOUND: %r (see the last shot)" % value)
                hit = hits[min(idx, len(hits) - 1)]
                x, y, w, h = hit[3]
                text = hit[4]
                print(
                    "%s %r -> %r box=(%.0f,%.0f %.0fx%.0f) %d match(es)"
                    % (kind, value, text, x, y, w, h, len(hits)),
                    flush=True,
                )
                if kind == "click":
                    cx, cy = self.click_rect(x + dx, y + dy, w, h)
                    print("   clicked (%d,%d)" % (cx, cy), flush=True)
                    self.shot("after-%s" % re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-"))
                elif kind == "expect":
                    self.shot("after-%s" % re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-"))
            elif kind == "clickicon":
                with self.lock:
                    box = self.icons.get(value)
                if not box:
                    raise SystemExit("ICON NOT FOUND: %r (is GRAVEL_RECT_LOG reaching stderr?)" % value)
                cx, cy = self.click_rect(*box)
                print("clickicon %r box=%s clicked (%d,%d)" % (value, box, cx, cy), flush=True)
                self.shot("after-icon-%s" % re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-"))
            elif kind == "clickat":
                x, y = [float(v) for v in value.split(",")]
                cx, cy = self.click_rect(x, y, 0, 0)
                print("clickat clicked (%d,%d)" % (cx, cy), flush=True)
                self.shot("after-at")
            elif kind == "type":
                self.type_text(value)
                print("type %r" % value, flush=True)
                self.shot("after-type")
            elif kind == "key":
                self.xdo("key", value)
                time.sleep(0.6)
                print("key %r" % value, flush=True)
                self.shot("after-key-%s" % value.lower())
            elif kind == "slowkey":
                # A chord whose modifier has to be down in a frame of its own:
                # `key ctrl+Return` presses and releases both inside one X
                # event batch, so the app can see Enter with Ctrl already up
                # and read a plain Enter. This holds the modifier across two
                # frames, which is what a person's hand does.
                parts = value.split("+")
                mods, last = parts[:-1], parts[-1]
                for mod in mods:
                    self.xdo("keydown", mod)
                    time.sleep(0.2)
                time.sleep(0.2)
                self.xdo("key", last)
                time.sleep(0.3)
                for mod in reversed(mods):
                    self.xdo("keyup", mod)
                    time.sleep(0.2)
                print("slowkey %r" % value, flush=True)
                self.shot("after-slowkey-%s" % re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-"))
            elif kind == "wheel":
                button = "5" if int(value) >= 0 else "4"
                for _ in range(abs(int(value))):
                    self.xdo("click", button)
                    time.sleep(0.05)
                time.sleep(0.4)
                self.shot("after-wheel")
            elif kind == "move":
                x, y = [int(float(v)) for v in value.split(",")]
                self.xdo("mousemove", "--window", str(self.win), str(x), str(y))
                time.sleep(0.4)
            elif kind == "log":
                # log:evt for the input trace, log:probe for the app's own
                # send decisions, bare log: for both.
                want = [value] if value else ["evt", "probe"]
                with self.lock:
                    tail = [l for l in self.log if any(w in l for w in want)][-25:]
                print("event trace (%d lines):" % len(tail), flush=True)
                for line in tail:
                    print("   ", line[:180], flush=True)
            elif kind == "sleep":
                time.sleep(float(value))
                self.shot("after-sleep")
            else:
                raise SystemExit("unknown step %r" % spec)

    def close(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            for _ in range(20):
                if self.proc.poll() is not None:
                    break
                time.sleep(0.2)
            if self.proc.poll() is None:
                self.proc.kill()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("steps", nargs="+")
    p.add_argument("--tag", default="click")
    p.add_argument("--bin", default=None)
    p.add_argument("--url", default="http://127.0.0.1:54733")
    p.add_argument("--token-file", default="/tmp/gravel23/server/access-token")
    p.add_argument("--app-data", default="/tmp/click-app")
    p.add_argument("--display", default=":192")
    p.add_argument("--width", type=int, default=1400)
    p.add_argument("--height", type=int, default=900)
    p.add_argument("--shots", default="/tmp/cap")
    p.add_argument("--ocr-scale", type=int, default=2)
    p.add_argument(
        "--ocr-min-conf",
        type=float,
        default=30.0,
        help="tesseract confidence floor; hint text is low contrast, so a field\'s placeholder needs a lower one",
    )
    p.add_argument("--settle", type=float, default=3.0)
    p.add_argument(
        "--home-root",
        default=None,
        help="reuse one HOME/XDG tree across runs, so a setting picked in the UI survives a relaunch (default: a fresh tempdir per run)",
    )
    p.add_argument("--hash-file", default=None, help="refuse to capture if the binary no longer matches this file")
    args = p.parse_args()

    if not args.bin:
        repo = os.path.normpath(os.path.join(HERE, "..", ".."))
        for cand in ("target/dev-fast/gravel", "target/release/gravel", "target/release/workbench-desktop"):
            path = os.path.join(repo, cand)
            if os.path.exists(path):
                args.bin = path
                break
        if not args.bin:
            raise SystemExit("no desktop binary found; build it first")

    if args.hash_file and os.path.exists(args.hash_file):
        want = open(args.hash_file).read().split()[0]
        got = hashlib.sha256(open(args.bin, "rb").read()).hexdigest()
        print("binary", got[:12], "expected", want[:12], flush=True)
        if not got.startswith(want):
            raise SystemExit("STALE BINARY: refusing to capture")
    else:
        print("binary", hashlib.sha256(open(args.bin, "rb").read()).hexdigest()[:12], flush=True)

    d = Driver(args)
    try:
        d.launch()
        d.run(args.steps)
    finally:
        d.close()
        print("done", flush=True)


if __name__ == "__main__":
    main()
