#!/usr/bin/env python3
"""Workbench vs T3 Code runtime -- benchmark harness (PARITY batch 23).

Identical probes are run against both targets. The four axes:

1. cold_start_ms
   Median of N fresh spawns (fresh data directory each): process exec ->
   first HTTP response on GET / (poll every 25 ms; any HTTP status counts
   as "responding", connection errors do not).

2. idle PSS (MiB), three states. PSS is read from /proc/<pid>/smaps_rollup
   and summed over the whole app process tree (server + descendants).
   a. idle_thread_open: server up with the fixture project + one thread
      seeded, settled 5 s; median of 3 samples 1 s apart.
   b. preview_open: same, with an interactive preview tab open (the
      server-side Chromium alive in the tree); median of 3 samples.
   c. build_peak: maximum PSS sampled every 250 ms while `cargo build`
      runs inside a thread terminal (fixture crate whose build.rs sleeps
      20 s so the window is sampleable on a slow box).

3. tti_ms (time-to-interactive proxy)
   Headless Chromium driven over CDP (the same browser/CDP machinery the
   HTTP suite's preview tests use): Page.navigate -> Page.loadEventFired
   -> double requestAnimationFrame settle. Median of N fresh profiles.

4. round_trip_ms
   100 sequential GET / requests over one keep-alive connection on the
   main instance; median and p95 reported separately.

States a target cannot reach without an interactive browser pairing flow
are recorded as blocked with the reason. No number is ever synthesized.
Only processes this script spawns are signalled (by exact pid/group).

The T3 Code Electron desktop (AppImage) is probed as a third, separate
target (`t3_desktop`): same axes against its managed backend server
(port discovered from its log — it sequential-scans from 3773). Its idle
state is the settled onboarding screen: reaching a runnable thread needs
a provider agent, whose setup flows are sign-ins this harness never
performs, so preview/build stay blocked there too. T3CODE_HOME plus
HOME/XDG are pointed at fresh scratch dirs per spawn, because the
desktop resolves its T3 home independently of $HOME and otherwise
adopts/conflicts with any already-running service.
"""

import argparse
import base64
import ctypes
import http.client
import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent


# --------------------------------------------------------------------------
# small helpers
# --------------------------------------------------------------------------

def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def median(xs):
    return statistics.median(xs) if xs else None


def p95(xs):
    if not xs:
        return None
    ordered = sorted(xs)
    return ordered[min(len(ordered) - 1, int(0.95 * len(ordered)))]


def spawn(cmd, cwd=None, env=None, log_path=None):
    log = open(log_path, "ab") if log_path else subprocess.DEVNULL
    proc = subprocess.Popen(
        cmd, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    proc._bench_log = log
    return proc


def kill_tree(proc, timeout=6.0):
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, 15)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(proc.pid, 9)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def http_probe(url, timeout=2.0):
    """Return (status_or_None, elapsed_ms). Any HTTP response counts."""
    t0 = time.perf_counter()
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "wb-bench"})
        with urllib.request.urlopen(req, timeout=timeout) as r:
            r.read()
            return r.status, (time.perf_counter() - t0) * 1000
    except urllib.error.HTTPError as e:
        return e.code, (time.perf_counter() - t0) * 1000
    except Exception:
        return None, (time.perf_counter() - t0) * 1000


def wait_http(url, deadline_s=120.0):
    """Poll every 25 ms until any HTTP response; return seconds waited."""
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < deadline_s:
        status, _ = http_probe(url, timeout=2.0)
        if status is not None:
            return time.perf_counter() - t0
        time.sleep(0.025)
    raise TimeoutError(f"no HTTP response from {url} within {deadline_s}s")


# --------------------------------------------------------------------------
# process-tree PSS (/proc smaps_rollup)
# --------------------------------------------------------------------------

def _children_map():
    children = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            stat = Path(f"/proc/{entry}/stat").read_text()
        except OSError:
            continue
        # comm may contain spaces/parens; ppid follows the last ')'
        try:
            rest = stat.rsplit(")", 1)[1].split()
            ppid = int(rest[1])
        except (IndexError, ValueError):
            continue
        children.setdefault(ppid, []).append(int(entry))
    return children


def tree_pids(root):
    children = _children_map()
    seen, stack = [], [root]
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.append(pid)
        stack.extend(children.get(pid, []))
    return seen


def tree_pss_mb(root):
    total_kb, pids = 0, tree_pids(root)
    for pid in pids:
        try:
            for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"):
                    total_kb += int(line.split()[1])
                    break
        except (OSError, IndexError, ValueError):
            continue
    return total_kb / 1024.0, len(pids)


def tree_comms(root):
    comms = set()
    for pid in tree_pids(root):
        try:
            comms.add(Path(f"/proc/{pid}/comm").read_text().strip())
        except OSError:
            continue
    return comms


def sample_pss_median(root, samples=3, gap=1.0):
    vals, counts = [], []
    for _ in range(samples):
        mb, n = tree_pss_mb(root)
        vals.append(mb)
        counts.append(n)
        if _ < samples - 1:
            time.sleep(gap)
    return {"pss_mb": round(median(vals), 2), "processes": counts[len(counts) // 2],
            "samples_mb": [round(v, 2) for v in vals]}


# --------------------------------------------------------------------------
# minimal WebSocket client (stdlib only): workbench RPC + CDP share it
# --------------------------------------------------------------------------

class WSClient:
    def __init__(self, url, headers=None, timeout=10.0):
        parsed = urllib.parse.urlparse(url)
        host, port = parsed.hostname, parsed.port or 80
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.buf = b""
        self.inbox = []
        self._frag = b""
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {parsed.netloc}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in (headers or {}).items():
            lines.append(f"{k}: {v}")
        self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        while b"\r\n\r\n" not in self.buf:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("WS handshake closed early")
            self.buf += chunk
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        if b" 101 " not in head.splitlines()[0]:
            raise ConnectionError(f"WS handshake refused: {head[:200]!r}")

    # -- framing -----------------------------------------------------------
    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("WS closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _send_frame(self, opcode, payload: bytes):
        mask = os.urandom(4)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        header = bytes([0x80 | opcode])
        ln = len(payload)
        if ln < 126:
            header += bytes([0x80 | ln])
        elif ln < 65536:
            header += bytes([0x80 | 126]) + ln.to_bytes(2, "big")
        else:
            header += bytes([0x80 | 127]) + ln.to_bytes(8, "big")
        self.sock.sendall(header + mask + masked)

    def send_text(self, text):
        self._send_frame(0x1, text.encode())

    def recv_text(self, timeout=10.0):
        self.sock.settimeout(timeout)
        while True:
            b0, b1 = self._read_exact(2)
            fin, opcode = b0 & 0x80, b0 & 0x0F
            masked, ln = b1 & 0x80, b1 & 0x7F
            if ln == 126:
                ln = int.from_bytes(self._read_exact(2), "big")
            elif ln == 127:
                ln = int.from_bytes(self._read_exact(8), "big")
            mask = self._read_exact(4) if masked else b""
            payload = self._read_exact(ln) if ln else b""
            if masked:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            if opcode == 0x9:  # ping -> pong
                self._send_frame(0xA, payload)
                continue
            if opcode == 0x8:
                raise ConnectionError("WS close frame")
            if opcode in (0x1, 0x2):
                self._frag = payload
            elif opcode == 0x0:
                self._frag += payload
            else:
                continue
            if fin:
                out, self._frag = self._frag, b""
                return out.decode("utf-8", "replace")

    # -- JSON pumps --------------------------------------------------------
    def _pump_until(self, pred, timeout):
        deadline = time.perf_counter() + timeout
        while True:
            for i, msg in enumerate(self.inbox):
                if pred(msg):
                    return self.inbox.pop(i)
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise TimeoutError("WS wait timed out")
            msg = json.loads(self.recv_text(timeout=remaining))
            if pred(msg):
                return msg
            self.inbox.append(msg)

    def call_workbench(self, tag, payload, timeout=60.0):
        """One-shot RPC in the host envelope; replies are _tag=Exit frames."""
        self.send_text(json.dumps(
            {"_tag": "Request", "id": 1, "tag": tag, "payload": payload, "headers": []}))

        def is_reply(m):
            if m.get("_tag") == "Ping":
                self.send_text('{"_tag":"Pong"}')
                return False
            return m.get("_tag") == "Exit" and str(m.get("requestId")) == "1"

        return self._pump_until(is_reply, timeout)


def find_defect(v):
    if isinstance(v, dict):
        if "defect" in v or "_tag" in v and v.get("_tag") == "Defect":
            return v
        for x in v.values():
            d = find_defect(x)
            if d:
                return d
    elif isinstance(v, list):
        for x in v:
            d = find_defect(x)
            if d:
                return d
    return None


# --------------------------------------------------------------------------
# HTTP round-trip latency (keep-alive, sequential)
# --------------------------------------------------------------------------

def latency_probe(base_url, n=100):
    parsed = urllib.parse.urlparse(base_url)
    conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=15)
    times = []
    try:
        for _ in range(n):
            t0 = time.perf_counter()
            conn.request("GET", parsed.path or "/",
                         headers={"User-Agent": "wb-bench"})
            resp = conn.getresponse()
            resp.read()
            times.append((time.perf_counter() - t0) * 1000)
    finally:
        conn.close()
    return {"median_ms": round(median(times), 3), "p95_ms": round(p95(times), 3),
            "n": n, "min_ms": round(min(times), 3), "max_ms": round(max(times), 3)}


# --------------------------------------------------------------------------
# Chromium TTI over CDP
# --------------------------------------------------------------------------

def find_chromium(explicit=None):
    cands = []
    if explicit:
        cands.append(explicit)
    if os.environ.get("WORKBENCH_BROWSER_BIN"):
        cands.append(os.environ["WORKBENCH_BROWSER_BIN"])
    cands += ["/snap/bin/chromium", "/usr/bin/chromium",
              "/usr/bin/google-chrome", "/usr/bin/chromium-browser"]
    for c in cands:
        if c and Path(c).is_file():
            return c
    raise FileNotFoundError("no Chromium binary found")


def chromium_tti_once(binary, url, cookie=None):
    profile = tempfile.mkdtemp(prefix="wb-bench-chrome-")
    proc = subprocess.Popen(
        [binary, "--headless=new", "--disable-gpu", "--no-sandbox",
         "--hide-scrollbars", "--remote-debugging-port=0",
         f"--user-data-dir={profile}", "about:blank"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
        start_new_session=True,
    )
    ws = None
    try:
        lines = []

        def drain():
            try:
                for line in proc.stderr:
                    lines.append(line)
            except ValueError:
                pass

        t = threading.Thread(target=drain, daemon=True)
        t.start()
        ws_url = None
        deadline = time.time() + 20
        while time.time() < deadline and not ws_url:
            for line in lines:
                m = re.search(r"DevTools listening on (ws://\S+)", line)
                if m:
                    ws_url = m.group(1)
                    break
            if not ws_url:
                time.sleep(0.05)
        if not ws_url:
            raise TimeoutError("Chromium DevTools endpoint never appeared")
        ws = WSClient(ws_url, timeout=15)
        next_id = [1]

        def cdp(method, params=None, session=None, timeout=30.0):
            i = next_id[0]
            next_id[0] += 1
            payload = {"id": i, "method": method, "params": params or {}}
            if session:
                payload["sessionId"] = session
            ws.send_text(json.dumps(payload))
            return ws._pump_until(lambda m: m.get("id") == i, timeout)

        tgt = cdp("Target.createTarget", {"url": "about:blank"})
        target_id = tgt["result"]["targetId"]
        att = cdp("Target.attachToTarget", {"targetId": target_id, "flatten": True})
        session = att["result"]["sessionId"]
        cdp("Page.enable", session=session)
        if cookie:
            cdp("Network.enable", session=session)
            parsed = urllib.parse.urlparse(url)
            origin = f"{parsed.scheme}://{parsed.netloc}"
            cdp("Network.setCookie",
                {"name": cookie[0], "value": cookie[1], "url": origin},
                session=session)
        t0 = time.perf_counter()
        cdp("Page.navigate", {"url": url}, session=session)
        ws._pump_until(
            lambda m: m.get("method") == "Page.loadEventFired"
            and m.get("sessionId") == session, 30.0)
        expr = ("new Promise(r=>requestAnimationFrame("
                "()=>requestAnimationFrame(()=>r(1))))")
        cdp("Runtime.evaluate",
            {"expression": expr, "awaitPromise": True, "returnByValue": True},
            session=session)
        return (time.perf_counter() - t0) * 1000
    finally:
        try:
            if ws is not None:
                ws.send_text(json.dumps({"id": 99999, "method": "Browser.close", "params": {}}))
        except Exception:
            pass
        kill_tree(proc, timeout=4)
        shutil.rmtree(profile, ignore_errors=True)


def tti_probe(binary, url, runs=5, cookie=None):
    vals = []
    for _ in range(runs):
        vals.append(chromium_tti_once(binary, url, cookie=cookie))
    return {"median_ms": round(median(vals), 2),
            "samples_ms": [round(v, 2) for v in vals], "runs": runs}


# --------------------------------------------------------------------------
# fixtures
# --------------------------------------------------------------------------

def make_fixture(root: Path) -> Path:
    proj = root / "proj"
    (proj / "src").mkdir(parents=True, exist_ok=True)
    (proj / "Cargo.toml").write_text(
        '[package]\nname = "benchfix"\nversion = "0.1.0"\nedition = "2021"\n')
    (proj / "src" / "lib.rs").write_text(
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n")
    # build.rs sleep lengthens the build window so PSS sampling can catch
    # the peak on a 2-CPU box; it is inert for every other probe.
    (proj / "build.rs").write_text(
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(20)); }\n")
    for cmd in (["git", "init", "-q"], ["git", "add", "-A"],
                ["git", "-c", "user.email=b@b", "-c", "user.name=b",
                 "commit", "-qm", "bench fixture"]):
        subprocess.run(cmd, cwd=proj, check=True, capture_output=True)
    return proj


# --------------------------------------------------------------------------
# workbench scenario
# --------------------------------------------------------------------------

def wb_json_id(stdout_text):
    m = re.search(r"\{.*\}", stdout_text, re.S)
    if m:
        try:
            return json.loads(m.group(0)).get("id")
        except Exception:
            pass
    return None


def workbench_scenario(args, fixture: Path, scratch: Path):
    out = {"target": "workbench", "binary": str(args.workbench_bin)}
    bin_path = str(args.workbench_bin)
    log_path = scratch / "workbench.log"

    def serve_cmd(data_dir, port):
        return [bin_path, "serve", "--data-dir", str(data_dir),
                "--listen", f"127.0.0.1:{port}", "--require-token"]

    # --- cold start ---------------------------------------------------------
    cold = []
    for i in range(args.runs):
        data = scratch / f"cold-{i}"
        data.mkdir(parents=True, exist_ok=True)
        port = free_port()
        t0 = time.perf_counter()
        proc = spawn(serve_cmd(data, port), log_path=log_path)
        try:
            wait_http(f"http://127.0.0.1:{port}/", deadline_s=60)
            cold.append((time.perf_counter() - t0) * 1000)
        finally:
            kill_tree(proc)
    out["cold_start_ms"] = {"median_ms": round(median(cold), 2),
                            "samples_ms": [round(v, 2) for v in cold], "runs": args.runs}

    # --- main instance ------------------------------------------------------
    data = scratch / "main-wb"
    data.mkdir(parents=True, exist_ok=True)
    port = free_port()
    env = dict(os.environ, WORKBENCH_DATA_DIR=str(data))
    tok = subprocess.run([bin_path, "token", "--data-dir", str(data)],
                         capture_output=True, text=True, env=env, timeout=30)
    token = tok.stdout.strip().splitlines()[-1].strip()
    proc = spawn(serve_cmd(data, port), env=env, log_path=log_path)
    base = f"http://127.0.0.1:{port}"
    try:
        wait_http(base + "/", deadline_s=60)
        ap = subprocess.run(
            [bin_path, "add-project", "--data-dir", str(data), "--url", base,
             str(fixture)], capture_output=True, text=True, env=env, timeout=60)
        project_id = wb_json_id(ap.stdout)
        if project_id is None:
            raise RuntimeError(f"add-project failed: {ap.stdout[:200]} {ap.stderr[:200]}")
        nt = subprocess.run(
            [bin_path, "new-thread", "--data-dir", str(data), "--url", base,
             str(project_id), "Bench thread"],
            capture_output=True, text=True, env=env, timeout=60)
        thread_id = wb_json_id(nt.stdout)
        if thread_id is None:
            req = urllib.request.Request(base + "/api/v1/threads",
                                         headers={"Authorization": f"Bearer {token}"})
            with urllib.request.urlopen(req, timeout=15) as r:
                threads = json.loads(r.read())
            thread_id = threads[0]["id"] if isinstance(threads, list) and threads else None
        if thread_id is None:
            raise RuntimeError(f"new-thread failed: {nt.stdout[:200]} {nt.stderr[:200]}")
        out["seeded"] = {"project_id": project_id, "thread_id": thread_id}

        time.sleep(5)
        out["pss_idle_thread_open"] = sample_pss_median(proc.pid)

        # --- preview-open state ---------------------------------------------
        try:
            ws = WSClient(f"ws://127.0.0.1:{port}/ws?orchestrationProtocol=2",
                          headers={"Authorization": f"Bearer {token}"}, timeout=15)
            reply = ws.call_workbench("preview.open", {
                "threadId": thread_id, "runtime": "server", "url": base + "/",
                "viewport": {"_tag": "fill"}}, timeout=90)
            defect = find_defect(reply)
            if defect:
                raise RuntimeError(f"preview.open defect: {json.dumps(defect)[:300]}")
            time.sleep(2)
            out["pss_preview_open"] = sample_pss_median(proc.pid)
            try:
                ws.call_workbench("preview.close", {"threadId": thread_id}, timeout=30)
            except Exception:
                pass
            ws.sock.close()
        except Exception as e:  # recorded honestly, never synthesized
            out["pss_preview_open"] = {"error": str(e)}

        # --- build-peak state -------------------------------------------------
        try:
            def term_post(body):
                req = urllib.request.Request(
                    f"{base}/api/v1/threads/{thread_id}/terminal/session",
                    data=json.dumps(body).encode(),
                    headers={"Authorization": f"Bearer {token}",
                             "Content-Type": "application/json"}, method="POST")
                with urllib.request.urlopen(req, timeout=20) as r:
                    return r.status, r.read()

            term_post({"operation": "open"})
            term_post({"operation": "input", "input": "cargo build\n"})
            peak, saw_build, gone_streak = 0.0, False, 0
            deadline = time.time() + 180
            while time.time() < deadline:
                mb, _n = tree_pss_mb(proc.pid)
                peak = max(peak, mb)
                comms = tree_comms(proc.pid)
                if comms & {"cargo", "rustc"}:
                    saw_build = True
                    gone_streak = 0
                elif saw_build:
                    gone_streak += 1
                    if gone_streak >= 3:
                        break
                time.sleep(0.25)
            if not saw_build:
                out["pss_build_peak"] = {"error": "cargo/rustc never observed in process tree"}
            else:
                out["pss_build_peak"] = {"pss_mb": round(peak, 2)}
            try:
                term_post({"operation": "close"})
            except Exception:
                pass
        except Exception as e:
            out["pss_build_peak"] = {"error": str(e)}

        time.sleep(3)
        out["round_trip"] = latency_probe(base + "/", n=100)
        out["tti"] = tti_probe(args.chromium, base + "/", runs=args.runs,
                                cookie=("workbench_session", token))
    finally:
        kill_tree(proc)
    return out


# --------------------------------------------------------------------------
# T3 Code scenario (identical probes; authenticated states need the
# browser pairing redeem flow, which this harness does not automate)
# --------------------------------------------------------------------------

def t3_scenario(args, fixture: Path, scratch: Path):
    out = {"target": "t3-code-0.1.15", "binary": str(args.t3_bin),
           "auth_note": ("thread/preview/build states require completing the local "
                         "browser pairing redeem flow; not automated (see PARITY batch 23)")}
    bin_path = str(args.t3_bin)
    log_path = scratch / "t3-bench.log"

    def t3_cmd(data_dir, port):
        return [bin_path, "--port", str(port), "--host", "127.0.0.1",
                "--base-dir", str(data_dir), "--no-browser",
                "--auto-bootstrap-project-from-cwd"]

    cold = []
    for i in range(args.runs):
        data = scratch / f"t3-cold-{i}"
        data.mkdir(parents=True, exist_ok=True)
        port = free_port()
        t0 = time.perf_counter()
        proc = spawn(t3_cmd(data, port), cwd=fixture, log_path=log_path)
        try:
            wait_http(f"http://127.0.0.1:{port}/", deadline_s=120)
            cold.append((time.perf_counter() - t0) * 1000)
        finally:
            kill_tree(proc)
    out["cold_start_ms"] = {"median_ms": round(median(cold), 2),
                            "samples_ms": [round(v, 2) for v in cold], "runs": args.runs}

    data = scratch / "main-t3"
    data.mkdir(parents=True, exist_ok=True)
    port = free_port()
    proc = spawn(t3_cmd(data, port), cwd=fixture, log_path=log_path)
    base = f"http://127.0.0.1:{port}"
    try:
        wait_http(base + "/", deadline_s=120)
        time.sleep(5)
        idle = sample_pss_median(proc.pid)
        idle["state_note"] = ("bootstrap project from cwd; no thread (thread creation "
                              "is behind the pairing flow)")
        out["pss_idle_thread_open"] = idle
        out["pss_preview_open"] = {"blocked": out["auth_note"]}
        out["pss_build_peak"] = {"blocked": out["auth_note"]}
        out["round_trip"] = latency_probe(base + "/", n=100)
        out["tti"] = tti_probe(args.chromium, base + "/", runs=args.runs)
    finally:
        kill_tree(proc)
    return out


# --------------------------------------------------------------------------
# In-process X11 frame meter (batch 35 step 0). Replaces xdotool/xwd
# polling (50 ms / 100 ms quantization on a ~110 ms quantity) with
# direct libX11 calls via ctypes: XQueryTree diff for appearance,
# XGetWindowAttributes map_state for mapped, XGetImage pixel sampling
# for non-blank. Validated against a probe window with known delays
# before first use (see batch-35 validation run).
# --------------------------------------------------------------------------

class _XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int), ("y", ctypes.c_int),
        ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("border_width", ctypes.c_int), ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p), ("root", ctypes.c_ulong),
        ("clazz", ctypes.c_int), ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong), ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong),
        ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_long), ("your_event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int), ("screen", ctypes.c_void_p),
    ]


class _XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("xoffset", ctypes.c_int), ("format", ctypes.c_int),
        ("data", ctypes.c_void_p), ("byte_order", ctypes.c_int),
        ("bitmap_unit", ctypes.c_int), ("bitmap_bit_order", ctypes.c_int),
        ("bitmap_pad", ctypes.c_int), ("depth", ctypes.c_int),
        ("bytes_per_line", ctypes.c_int), ("bits_per_pixel", ctypes.c_int),
        ("red_mask", ctypes.c_ulong), ("green_mask", ctypes.c_ulong),
        ("blue_mask", ctypes.c_ulong), ("obdata", ctypes.c_void_p),
    ]


class X11Meter:
    """libX11 window/frame meter (ctypes). One connection per meter."""

    def __init__(self):
        self.lib = ctypes.CDLL("libX11.so.6")
        lib = self.lib
        lib.XOpenDisplay.restype = ctypes.c_void_p
        lib.XOpenDisplay.argtypes = [ctypes.c_char_p]
        lib.XDefaultRootWindow.restype = ctypes.c_ulong
        lib.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        lib.XQueryTree.restype = ctypes.c_int
        lib.XQueryTree.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                   ctypes.POINTER(ctypes.c_ulong),
                                   ctypes.POINTER(ctypes.c_ulong),
                                   ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
                                   ctypes.POINTER(ctypes.c_uint)]
        lib.XFree.argtypes = [ctypes.c_void_p]
        lib.XGetWindowAttributes.restype = ctypes.c_int
        lib.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                             ctypes.POINTER(_XWindowAttributes)]
        lib.XGetImage.restype = ctypes.POINTER(_XImage)
        lib.XGetImage.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                  ctypes.c_int, ctypes.c_int,
                                  ctypes.c_uint, ctypes.c_uint,
                                  ctypes.c_ulong, ctypes.c_int]
        lib.XDestroyImage.argtypes = [ctypes.POINTER(_XImage)]
        lib.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.dpy = lib.XOpenDisplay(None)
        if not self.dpy:
            raise RuntimeError("XOpenDisplay failed (DISPLAY set and X server reachable?)")
        self.root = lib.XDefaultRootWindow(self.dpy)
        # Ignore async X errors. Some targets (T3's Electron splash) destroy
        # windows while we are polling them, and Xlib's default error handler
        # aborts the whole process on BadWindow - which silently kills a
        # measurement batch mid-run. Installing a no-op handler keeps the
        # meter alive and lets the poll loop simply skip dead windows.
        self._x_error_handler = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p
        )(lambda _dpy, _ev: 0)
        lib.XSetErrorHandler.argtypes = [
            ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
        ]
        lib.XSetErrorHandler.restype = ctypes.c_void_p
        lib.XSetErrorHandler(self._x_error_handler)

    def close(self):
        if self.dpy:
            self.lib.XCloseDisplay(self.dpy)
            self.dpy = None

    def window_ids(self):
        root_ret = ctypes.c_ulong(0)
        parent_ret = ctypes.c_ulong(0)
        children = ctypes.POINTER(ctypes.c_ulong)()
        n = ctypes.c_uint(0)
        if not self.lib.XQueryTree(self.dpy, self.root, ctypes.byref(root_ret),
                                   ctypes.byref(parent_ret), ctypes.byref(children),
                                   ctypes.byref(n)):
            return set()
        out = {children[i] for i in range(n.value)}
        if children:
            self.lib.XFree(children)
        return out

    def attributes(self, win):
        attrs = _XWindowAttributes()
        if not self.lib.XGetWindowAttributes(self.dpy, win, ctypes.byref(attrs)):
            return None
        return attrs

    def is_viewable(self, win):
        attrs = self.attributes(win)
        return attrs is not None and attrs.map_state == 2  # IsViewable

    def _grab(self, win):
        attrs = self.attributes(win)
        if attrs is None or attrs.width <= 0 or attrs.height <= 0:
            return None
        img = self.lib.XGetImage(self.dpy, win, 0, 0, attrs.width, attrs.height,
                                 ctypes.c_ulong(0xFFFFFFFF), 2)  # ZPixmap
        if not img:
            return None
        try:
            im = img.contents
            if im.bits_per_pixel != 32 or not im.data:
                return None
            data = ctypes.string_at(im.data, im.bytes_per_line * im.height)
            return im.width, im.height, im.bytes_per_line, data
        finally:
            self.lib.XDestroyImage(img)

    def is_nonblank(self, win, step=16):
        grab = self._grab(win)
        if not grab:
            return False
        w, h, bpl, data = grab
        lit = total = 0
        for y in range(0, h, step):
            row = y * bpl
            for x in range(0, w, step):
                total += 1
                o = row + x * 4
                if data[o] > 16 or data[o + 1] > 16 or data[o + 2] > 16:
                    lit += 1
        return lit > max(4, total // 200)

    def frame_hash(self, win, step=8):
        import hashlib
        grab = self._grab(win)
        if not grab:
            return None
        w, h, bpl, data = grab
        px = bytearray()
        for y in range(0, h, step):
            row = y * bpl
            for x in range(0, w, step):
                o = row + x * 4
                px += data[o:o + 3]
        return hashlib.sha256(bytes(px)).hexdigest()


def _poll_new_window(meter, baseline_ids, t0, timeout=120.0):
    """First big (>=400x300) new top-level window id + elapsed ms."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        for win in meter.window_ids() - baseline_ids:
            attrs = meter.attributes(win)
            if attrs and attrs.width >= 400 and attrs.height >= 300:
                return win, (time.perf_counter() - t0) * 1000
        time.sleep(0.005)
    return None, None


def _poll_mapped_frame(meter, win, t0, timeout=120.0):
    """(mapped_ms, frame_ms): first IsViewable, then first non-blank grab."""
    mapped_ms = frame_ms = None
    deadline = time.time() + timeout
    while time.time() < deadline:
        if mapped_ms is None and meter.is_viewable(win):
            mapped_ms = (time.perf_counter() - t0) * 1000
        if mapped_ms is not None and meter.is_nonblank(win):
            frame_ms = (time.perf_counter() - t0) * 1000
            break
        time.sleep(0.005)
    return mapped_ms, frame_ms


def _loadavg1():
    try:
        return float(Path("/proc/loadavg").read_text().split()[0])
    except Exception:
        return -1.0


def _mesa_cache_state(home: Path):
    cache = home / ".cache" / "mesa_shader_cache"
    if not cache.exists():
        return "absent"
    total = sum(p.stat().st_size for p in cache.rglob("*") if p.is_file())
    return f"{total // 1024}KiB"


# --------------------------------------------------------------------------
# Workbench desktop (eframe) scenario: native window on Xvfb.
# cold_start_ms = exec -> first interactive frame (window mapped AND
# root-capture content differs from the empty-desktop baseline);
# window_ms breaks out exec -> window mapped. tti_ms is the same
# first-interactive-frame measurement (the native analogue of the
# Chromium load axis). Thread-open needs no clicks: on connect the
# client auto-opens the first thread (verified by screenshot in the
# batch-24 exploration run).
# --------------------------------------------------------------------------

def _xwd_hash(display_env, scratch: Path, tag: str):
    import hashlib
    p = scratch / f"xwd-{tag}.xwd"
    r = subprocess.run(["xwd", "-root", "-screen", "-silent", "-out", str(p)],
                       env=display_env, capture_output=True, timeout=30)
    if r.returncode != 0 or not p.exists():
        return None
    digest = hashlib.sha256(p.read_bytes()).hexdigest()
    p.unlink(missing_ok=True)
    return digest


def workbench_desktop_scenario(args, fixture: Path, scratch: Path):
    out = {"target": "workbench-desktop", "binary": str(args.workbench_desktop_bin),
           "tti_definition": "exec -> first interactive frame (window mapped + non-blank root capture); cold_start_ms is the same measurement",
           "auth_note": "preview-open/build-peak need in-thread GUI tab flows (Browser/Terminal tabs) this harness does not drive"}
    bin_path = str(args.workbench_desktop_bin)
    display_env = dict(os.environ, DISPLAY=os.environ.get("DISPLAY") or ":192")
    native = Path("/tmp/t3-rust-native-display/root/usr/lib/aarch64-linux-gnu")
    if native.is_dir():
        display_env["LD_LIBRARY_PATH"] = str(native) + ":" + display_env.get("LD_LIBRARY_PATH", "")

    def spawn_desktop(data_dir, extra_args=()):
        env = dict(display_env, WORKBENCH_DATA_DIR=str(data_dir))
        return spawn([bin_path, "--data-dir", str(data_dir), *extra_args],
                     env=env, log_path=scratch / "wb-desktop.log")

    def wait_window(proc, t0, timeout=120.0):
        deadline = time.perf_counter() + timeout
        while time.perf_counter() < deadline:
            r = subprocess.run(["xdotool", "search", "--name", "^T3 Code$"],
                               capture_output=True, text=True, env=display_env, timeout=15)
            ids = [ln for ln in r.stdout.splitlines() if ln.strip()]
            if ids:
                return ids[0], (time.perf_counter() - t0) * 1000
            if proc.poll() is not None:
                raise RuntimeError(f"workbench-desktop exited early rc={proc.poll()}")
            time.sleep(0.05)
        raise TimeoutError("workbench-desktop window never appeared")

    def wait_interactive(t0, baseline, timeout=120.0):
        deadline = time.perf_counter() + timeout
        while time.perf_counter() < deadline:
            h = _xwd_hash(display_env, scratch, "probe")
            if h is not None and h != baseline:
                return (time.perf_counter() - t0) * 1000
            time.sleep(0.1)
        raise TimeoutError("workbench-desktop first frame never rendered")

    baseline = _xwd_hash(display_env, scratch, "baseline")
    if baseline is None:
        raise RuntimeError("xwd baseline capture failed (is X DISPLAY up?)")

    cold, win = [], []
    for i in range(args.runs):
        data = scratch / f"wbdesk-cold-{i}"
        data.mkdir(parents=True, exist_ok=True)
        t0 = time.perf_counter()
        proc = spawn_desktop(data)
        try:
            _wid, t_win = wait_window(proc, t0)
            t_tt = wait_interactive(t0, baseline)
            win.append(t_win)
            cold.append(t_tt)
        finally:
            kill_tree(proc, timeout=10)
    out["cold_start_ms"] = {"median_ms": round(median(cold), 2),
                            "samples_ms": [round(v, 2) for v in cold], "runs": args.runs}
    out["window_ms"] = {"median_ms": round(median(win), 2),
                        "samples_ms": [round(v, 2) for v in win]}
    out["tti"] = {"median_ms": round(median(cold), 2),
                  "samples_ms": [round(v, 2) for v in cold], "runs": args.runs}

    # Idle: fresh data dir, no server configured (first-run connection screen).
    data = scratch / "wbdesk-main"
    data.mkdir(parents=True, exist_ok=True)
    proc = spawn_desktop(data)
    try:
        t0 = time.perf_counter()
        wait_window(proc, t0)
        wait_interactive(t0, baseline)
        time.sleep(8)
        idle = sample_pss_median(proc.pid)
        idle["state_note"] = "fresh data dir, default URL, no server reachable (first-run connection screen)"
        out["pss_idle"] = idle
    finally:
        kill_tree(proc, timeout=10)

    # Thread-open: seeded scratch server; client auto-opens the first thread.
    try:
        sdata = scratch / "wbdesk-server"
        sdata.mkdir(parents=True, exist_ok=True)
        senv = dict(os.environ, WORKBENCH_DATA_DIR=str(sdata))
        stok = subprocess.run([str(args.workbench_bin), "token", "--data-dir", str(sdata)],
                              capture_output=True, text=True, env=senv, timeout=30)
        token = stok.stdout.strip().splitlines()[-1].strip()
        sport = free_port()
        sbase = f"http://127.0.0.1:{sport}"
        srv = spawn([str(args.workbench_bin), "serve", "--data-dir", str(sdata),
                     "--listen", f"127.0.0.1:{sport}", "--require-token"],
                    env=senv, log_path=scratch / "wbdesk-server.log")
        try:
            wait_http(sbase + "/", deadline_s=60)
            ap = subprocess.run([str(args.workbench_bin), "add-project", "--data-dir", str(sdata),
                                 "--url", sbase, str(fixture)],
                                capture_output=True, text=True, env=senv, timeout=60)
            nt = subprocess.run([str(args.workbench_bin), "new-thread", "--data-dir", str(sdata),
                                 "--url", sbase, str(wb_json_id(ap.stdout)), "Bench thread"],
                                capture_output=True, text=True, env=senv, timeout=60)
            thread_id = wb_json_id(nt.stdout)
            if thread_id is None:
                raise RuntimeError(f"seeding failed: {nt.stdout[:160]} {nt.stderr[:160]}")
            token_file = scratch / "wbdesk-token"
            token_file.write_text(token)
            ddata = scratch / "wbdesk-thread"
            ddata.mkdir(parents=True, exist_ok=True)
            proc = spawn_desktop(ddata, extra_args=("--url", sbase, "--token-file", str(token_file)))
            try:
                t0 = time.perf_counter()
                wait_window(proc, t0)
                wait_interactive(t0, baseline)
                time.sleep(8)  # connect + auto-open first thread + settle
                opened = sample_pss_median(proc.pid)
                opened["state_note"] = (f"connected to seeded server, thread #{thread_id} "
                                        "auto-opened on connect (no clicks)")
                out["pss_thread_open"] = opened
            finally:
                kill_tree(proc, timeout=10)
        finally:
            kill_tree(srv, timeout=10)
    except Exception as e:
        out["pss_thread_open"] = {"error": str(e)}
    out["pss_preview_open"] = {"blocked": out["auth_note"]}
    out["pss_build_peak"] = {"blocked": out["auth_note"]}
    return out


# --------------------------------------------------------------------------
# T3 Code Electron desktop scenario (AppImage; separate column, never
# blended with the runtime numbers)
# --------------------------------------------------------------------------

def desktop_scenario(args, scratch: Path):
    out = {"target": "t3-code-desktop-0.1.15-appimage",
           "binary": str(args.t3_desktop_appimage),
           "auth_note": ("runnable thread/preview/build states need a provider agent; "
                         "agent setup is a sign-in flow this harness never performs. "
                         "Onboarding 'Start without an agent' reaches only an empty "
                         "thread view (measured separately by hand: 655.1 MB PSS).")}
    appimage = str(args.t3_desktop_appimage)

    def make_env(tag):
        root = scratch / f"desk-{tag}"
        for sub in ("home", "xdg-config", "xdg-data", "xdg-cache",
                    "xdg-runtime", "t3home"):
            (root / sub).mkdir(parents=True, exist_ok=True)
        os.chmod(root / "xdg-runtime", 0o700)
        return dict(os.environ,
                    HOME=str(root / "home"),
                    DISPLAY=os.environ.get("DISPLAY") or ":192",
                    XDG_CONFIG_HOME=str(root / "xdg-config"),
                    XDG_DATA_HOME=str(root / "xdg-data"),
                    XDG_CACHE_HOME=str(root / "xdg-cache"),
                    XDG_RUNTIME_DIR=str(root / "xdg-runtime"),
                    ELECTRON_DISABLE_SANDBOX="1",
                    T3CODE_HOME=str(root / "t3home"))

    def discover_port(log_path, timeout=180.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                text = Path(log_path).read_text(errors="replace")
            except OSError:
                text = ""
            m = re.search(r"selected backend port.*?port:\s*(\d+)", text, re.S)
            if m:
                return int(m.group(1))
            time.sleep(0.25)
        raise TimeoutError("desktop backend port never appeared in log")

    # First-interactive-frame axis (same technique as the workbench
    # desktop: window mapped + non-blank root capture via xwd).
    x_env = dict(os.environ, DISPLAY=os.environ.get("DISPLAY") or ":192")
    baseline = _xwd_hash(x_env, scratch, "desktop-baseline")
    cold, first_frame, win_times = [], [], []
    for i in range(args.runs):
        logp = scratch / f"desk-cold-{i}.log"
        t0 = time.perf_counter()
        proc = spawn([appimage], env=make_env(f"cold-{i}"), log_path=logp)
        try:
            wid = None
            deadline = time.time() + 120
            while time.time() < deadline and not wid:
                r = subprocess.run(["xdotool", "search", "--name", "T3"],
                                   capture_output=True, text=True, env=x_env, timeout=15)
                ids = [ln for ln in r.stdout.splitlines() if ln.strip()]
                if ids:
                    wid = ids[0]
                    win_times.append((time.perf_counter() - t0) * 1000)
                    break
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
            if wid:
                deadline = time.time() + 120
                while time.time() < deadline:
                    h = _xwd_hash(x_env, scratch, f"desk-frame-{i}")
                    if h is not None and h != baseline:
                        first_frame.append((time.perf_counter() - t0) * 1000)
                        break
                    time.sleep(0.1)
            port = discover_port(logp)
            wait_http(f"http://127.0.0.1:{port}/", deadline_s=120)
            cold.append((time.perf_counter() - t0) * 1000)
        finally:
            kill_tree(proc, timeout=10)
    out["cold_start_ms"] = {"median_ms": round(median(cold), 2),
                            "samples_ms": [round(v, 2) for v in cold], "runs": args.runs}
    if first_frame:
        out["first_frame_ms"] = {"median_ms": round(median(first_frame), 2),
                                 "samples_ms": [round(v, 2) for v in first_frame],
                                 "window_ms_median": round(median(win_times), 2),
                                 "definition": "exec -> window mapped + non-blank root capture (xwd hash != empty-desktop baseline), same technique as workbench_desktop"}

    logp = scratch / "desk-main.log"
    proc = spawn([appimage], env=make_env("main"), log_path=logp)
    try:
        port = discover_port(logp)
        base = f"http://127.0.0.1:{port}"
        wait_http(base + "/", deadline_s=120)
        time.sleep(20)  # onboarding settles (splash -> agent setup screen)
        idle = sample_pss_median(proc.pid)
        idle["state_note"] = ("desktop onboarding settled, no agent (--no-sign-in); "
                              "a runnable thread needs a provider agent setup flow")
        out["pss_idle_thread_open"] = idle
        out["pss_preview_open"] = {"blocked": out["auth_note"]}
        out["pss_build_peak"] = {"blocked": out["auth_note"]}
        out["round_trip"] = latency_probe(base + "/", n=100)
        out["tti"] = tti_probe(args.chromium, base + "/", runs=args.runs)
        out["backend_port"] = port
    finally:
        kill_tree(proc, timeout=10)
    return out


# --------------------------------------------------------------------------
# First-frame metrics with the X11 meter (batch 35 step 0): three
# separate quantities, never blended — exec->window mapped,
# exec->complete first frame (non-blank grab), exec->usable thread
# view (frame hash stable across two polls 300 ms apart after the
# app's own connect/click path). Nine runs minimum per app; median,
# min and p90 reported with per-run load + Mesa shader-cache state
# (fresh HOME per T3 run = cold cache; workbench runs inherit the
# operator HOME = warm cache, size recorded).
# --------------------------------------------------------------------------

def _stats(samples):
    if not samples:
        return None
    ordered = sorted(samples)
    return {"median_ms": round(statistics.median(ordered), 1),
            "min_ms": round(ordered[0], 1),
            "p90_ms": round(ordered[min(len(ordered) - 1, int(0.9 * len(ordered)))], 1),
            "samples_ms": [round(v, 1) for v in samples]}


def first_frame_scenario(args, fixture: Path, scratch: Path):
    if not os.environ.get("DISPLAY"):
        os.environ["DISPLAY"] = ":192"
    runs_n = max(args.runs, 9)
    meter = X11Meter()
    out = {"runs": runs_n, "workbench_desktop": {}, "t3_desktop": {}}
    native = Path("/tmp/t3-rust-native-display/root/usr/lib/aarch64-linux-gnu")
    x_env = dict(os.environ)
    if native.is_dir():
        x_env["LD_LIBRARY_PATH"] = str(native) + ":" + x_env.get("LD_LIBRARY_PATH", "")

    def poll_stable(win, t0, timeout=60.0):
        deadline = time.time() + timeout
        prev = None
        while time.time() < deadline:
            h = meter.frame_hash(win)
            if h is not None and h == prev:
                return (time.perf_counter() - t0) * 1000
            prev = h
            time.sleep(0.3)
        return None

    def measure_runs(spawn_one, usable=None):
        mapped, frame, usable_ts, loads, caches = [], [], [], [], []
        for i in range(runs_n):
            baseline = meter.window_ids()
            home = spawn_one.home_for(i)
            caches.append(_mesa_cache_state(home))
            loads.append(_loadavg1())
            t0 = time.perf_counter()
            proc = spawn_one(i)
            try:
                win, _ = _poll_new_window(meter, baseline, t0, timeout=180)
                if not win:
                    continue
                m_ms, f_ms = _poll_mapped_frame(meter, win, t0, timeout=180)
                if m_ms is not None:
                    mapped.append(m_ms)
                if f_ms is not None:
                    frame.append(f_ms)
                if usable is not None and f_ms is not None:
                    u = usable(win, t0)
                    if u is not None:
                        usable_ts.append(u)
            finally:
                kill_tree(proc, timeout=10)
        return {"mapped": _stats(mapped), "first_frame": _stats(frame),
                "usable_thread_view": _stats(usable_ts), "loads_1min": loads,
                "mesa_cache_before": caches}

    # --- workbench desktop: disconnected first frame + connected usable ---
    wb_bin = str(args.workbench_desktop_bin)

    def wb_spawn_disconnected(i):
        data = scratch / f"ff-wb-{i}"
        data.mkdir(parents=True, exist_ok=True)
        env = dict(x_env, WORKBENCH_DATA_DIR=str(data))
        return spawn([wb_bin, "--data-dir", str(data)], env=env,
                     log_path=scratch / "ff-wb.log")

    wb_spawn_disconnected.home_for = lambda i: Path.home()
    out["workbench_desktop"] = measure_runs(wb_spawn_disconnected)

    sdata = scratch / "ff-server"
    sdata.mkdir(parents=True, exist_ok=True)
    senv = dict(os.environ, WORKBENCH_DATA_DIR=str(sdata))
    stok = subprocess.run([str(args.workbench_bin), "token", "--data-dir", str(sdata)],
                          capture_output=True, text=True, env=senv, timeout=30)
    stoken = stok.stdout.strip().splitlines()[-1].strip()
    sport = free_port()
    srv = spawn([str(args.workbench_bin), "serve", "--data-dir", str(sdata),
                 "--listen", f"127.0.0.1:{sport}", "--require-token"],
                env=senv, log_path=scratch / "ff-server.log")
    try:
        wait_http(f"http://127.0.0.1:{sport}/", deadline_s=60)
        ap = subprocess.run([str(args.workbench_bin), "add-project", "--data-dir", str(sdata),
                             "--url", f"http://127.0.0.1:{sport}", str(fixture)],
                            capture_output=True, text=True, env=senv, timeout=60)
        subprocess.run([str(args.workbench_bin), "new-thread", "--data-dir", str(sdata),
                        "--url", f"http://127.0.0.1:{sport}", str(wb_json_id(ap.stdout)),
                        "Frame bench"], capture_output=True, text=True, env=senv, timeout=60)
        token_file = scratch / "ff-token"
        token_file.write_text(stoken)

        def wb_spawn_connected(i):
            data = scratch / f"ff-wbu-{i}"
            data.mkdir(parents=True, exist_ok=True)
            env = dict(x_env, WORKBENCH_DATA_DIR=str(data))
            return spawn([wb_bin, "--data-dir", str(data),
                          "--url", f"http://127.0.0.1:{sport}",
                          "--token-file", str(token_file)],
                         env=env, log_path=scratch / "ff-wbu.log")

        wb_spawn_connected.home_for = lambda i: Path.home()

        def wb_usable(win, t0):
            return poll_stable(win, t0, timeout=60)

        out["workbench_desktop_connected"] = measure_runs(
            wb_spawn_connected, usable=wb_usable)
    finally:
        kill_tree(srv, timeout=10)

    # --- T3 desktop: onboarding clicks to a usable thread view --------------
    def t3_env(tag):
        root = scratch / f"ff-t3-{tag}"
        for sub in ("home", "xdg-config", "xdg-data", "xdg-cache",
                    "xdg-runtime", "t3home"):
            (root / sub).mkdir(parents=True, exist_ok=True)
        os.chmod(root / "xdg-runtime", 0o700)
        return dict(os.environ,
                    HOME=str(root / "home"),
                    DISPLAY=os.environ.get("DISPLAY") or ":192",
                    XDG_CONFIG_HOME=str(root / "xdg-config"),
                    XDG_DATA_HOME=str(root / "xdg-data"),
                    XDG_CACHE_HOME=str(root / "xdg-cache"),
                    XDG_RUNTIME_DIR=str(root / "xdg-runtime"),
                    ELECTRON_DISABLE_SANDBOX="1",
                    T3CODE_HOME=str(root / "t3home"))

    def t3_spawn(i):
        env = t3_env(i)
        return spawn([str(args.t3_desktop_appimage)], env=env,
                     log_path=scratch / f"ff-t3-{i}.log")

    t3_spawn.home_for = lambda i: scratch / f"ff-t3-{i}" / "home"

    def click_relative(win, fx, fy):
        attrs = meter.attributes(win)
        if not attrs:
            return
        x = int(attrs.x + attrs.width * fx)
        y = int(attrs.y + attrs.height * fy)
        subprocess.run(["xdotool", "mousemove", str(x), str(y), "click", "1"],
                       env=x_env, capture_output=True, timeout=15)

    def t3_usable(win, t0):
        # Onboarding: "Start without an agent" caption, then Start,
        # then "Start without a project" (coordinates measured from
        # the batch-28 GUI run at 1280x800 window geometry).
        click_relative(win, 0.664, 0.860)
        time.sleep(1.5)
        click_relative(win, 0.754, 0.860)
        time.sleep(2)
        click_relative(win, 0.645, 0.679)
        return poll_stable(win, t0, timeout=60)

    try:
        out["t3_desktop"] = measure_runs(t3_spawn, usable=t3_usable)
    except Exception as e:
        out["t3_desktop"] = {"error": str(e)}
    meter.close()
    return out


# --------------------------------------------------------------------------
# Round-trip operations on real work (batch 35 correction): each side
# over its own protocol, raw ms + ratio per op, median/p95, n=100.
#   thread_list : workbench HTTP GET /api/v1/threads (full body,
#                 keep-alive) vs T3 WS orchestration.subscribeShell
#                 (full snapshot, fresh connection per iteration)
#   ws_rpc      : workbench WS server.probe vs T3 WS
#                 subscribeServerLifecycle (first welcome chunk),
#                 fresh connection per iteration both sides
#   send_ack    : workbench HTTP POST send (202); T3 blocked — its
#                 submit dispatch is provider-gated and was not
#                 capturable headlessly (see blocked note).
# T3 auth for WS ops uses a session cookie minted by redeeming a
# locally minted pairing token in headless Chromium (loopback only).
# --------------------------------------------------------------------------

def _chromium_redeem_cookie(t3_bin, base_dir, port, scratch, chromium):
    tok = None
    deadline = time.time() + 60
    while time.time() < deadline and not tok:
        out = subprocess.run([str(t3_bin), "pair", "--base-dir", str(base_dir),
                              "--ttl", "30m"], capture_output=True, text=True, timeout=30)
        for line in out.stdout.splitlines():
            if line.startswith("Token:"):
                tok = line.split()[1].strip()
        if not tok:
            time.sleep(2)
    if not tok:
        raise RuntimeError("t3 pair mint failed")
    profile = scratch / "roundtrip-chrome"
    proc = subprocess.Popen(
        [chromium, "--headless=new", "--disable-gpu", "--no-sandbox",
         "--remote-debugging-port=0", f"--user-data-dir={profile}", "about:blank"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, start_new_session=True)
    try:
        lines = []

        def drain():
            try:
                for line in proc.stderr:
                    lines.append(line)
            except ValueError:
                pass

        threading.Thread(target=drain, daemon=True).start()
        ws_url = None
        deadline = time.time() + 20
        while time.time() < deadline and not ws_url:
            for line in lines:
                m = re.search(r"DevTools listening on (ws://\S+)", line)
                if m:
                    ws_url = m.group(1)
                    break
            if not ws_url:
                time.sleep(0.05)
        if not ws_url:
            raise TimeoutError("chromium DevTools endpoint never appeared")
        ws = WSClient(ws_url, timeout=15)
        next_id = [1]

        def cdp(method, params=None, session=None, timeout=30.0):
            i = next_id[0]
            next_id[0] += 1
            payload = {"id": i, "method": method, "params": params or {}}
            if session:
                payload["sessionId"] = session
            ws.send_text(json.dumps(payload))
            return ws._pump_until(lambda m: m.get("id") == i, timeout)

        sess = cdp("Target.attachToTarget",
                   {"targetId": cdp("Target.createTarget", {"url": "about:blank"})["result"]["targetId"],
                    "flatten": True})["result"]["sessionId"]
        cdp("Page.enable", session=sess)
        cdp("Network.enable", session=sess)
        cdp("Page.navigate", {"url": f"http://127.0.0.1:{port}/pair#token={tok}"}, session=sess)
        time.sleep(6)
        cdp("Page.navigate", {"url": f"http://127.0.0.1:{port}/"}, session=sess)
        time.sleep(3)
        cookies = cdp("Network.getCookies", {"urls": [f"http://127.0.0.1:{port}"]},
                      session=sess).get("result", {}).get("cookies", [])
        if not cookies:
            raise RuntimeError("no session cookie after redeem")
        return "; ".join(f"{c['name']}={c['value']}" for c in cookies)
    finally:
        kill_tree(proc, timeout=4)
        shutil.rmtree(profile, ignore_errors=True)


def _await_ws_chunk(ws, req_id, kind, timeout=15.0):
    total = 0
    deadline = time.time() + timeout
    while time.time() < deadline:
        msg = json.loads(ws.recv_text(timeout=max(0.1, deadline - time.time())))
        tag = msg.get("_tag")
        if tag == "Ping":
            ws.send_text('{"_tag":"Pong"}')
            continue
        if tag == "Chunk" and str(msg.get("requestId")) == str(req_id):
            ws.send_text(json.dumps({"_tag": "Ack", "requestId": msg["requestId"]}))
            for v in msg.get("values", []):
                total += len(json.dumps(v))
                if v.get("kind") == kind or v.get("type") == kind:
                    return total
        elif tag == "Exit" and str(msg.get("requestId")) == str(req_id):
            return total
    raise TimeoutError(f"no {kind} chunk for request {req_id}")


def roundtrip_scenario(args, fixture: Path, scratch: Path):
    n = 100
    out = {"n": n, "workbench": {}, "t3": {}}
    wb_bin = str(args.workbench_bin)
    # --- workbench side (seeded fixture project + threads) ------------------
    sdata = scratch / "rt-server"
    sdata.mkdir(parents=True, exist_ok=True)
    fake_codex = scratch / "rt-fake-codex"
    fake_codex.write_text("\n".join([
        "#!/bin/sh",
        "cat > /dev/null",
        "echo '{\"type\":\"thread.started\",\"thread_id\":\"fake\"}'",
        "printf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}'",
        "echo '{\"type\":\"turn.completed\"}'",
        "",
    ]))
    fake_codex.chmod(0o755)
    senv = dict(os.environ, WORKBENCH_DATA_DIR=str(sdata), T3_CODEX_BIN=str(fake_codex))
    stok = subprocess.run([wb_bin, "token", "--data-dir", str(sdata)],
                          capture_output=True, text=True, env=senv, timeout=30)
    token = stok.stdout.strip().splitlines()[-1].strip()
    sport = free_port()
    srv = spawn([wb_bin, "serve", "--data-dir", str(sdata),
                 "--listen", f"127.0.0.1:{sport}", "--require-token"],
                env=senv, log_path=scratch / "rt-server.log")
    try:
        wait_http(f"http://127.0.0.1:{sport}/", deadline_s=60)
        ap = subprocess.run([wb_bin, "add-project", "--data-dir", str(sdata),
                             "--url", f"http://127.0.0.1:{sport}", str(fixture)],
                            capture_output=True, text=True, env=senv, timeout=60)
        pid = wb_json_id(ap.stdout)
        nt = subprocess.run([wb_bin, "new-thread", "--data-dir", str(sdata),
                             "--url", f"http://127.0.0.1:{sport}", str(pid), "Roundtrip bench"],
                            capture_output=True, text=True, env=senv, timeout=60)
        tid = wb_json_id(nt.stdout)
        # Thread list, full body, keep-alive.
        conn = http.client.HTTPConnection("127.0.0.1", sport, timeout=15)
        times, sizes = [], []
        for _ in range(n):
            t0 = time.perf_counter()
            conn.request("GET", "/api/v1/threads",
                         headers={"Authorization": f"Bearer {token}"})
            resp = conn.getresponse()
            body = resp.read()
            times.append((time.perf_counter() - t0) * 1000)
            sizes.append(len(body))
        conn.close()
        out["workbench"]["http_thread_list"] = {
            "median_ms": round(median(times), 3), "p95_ms": round(p95(times), 3),
            "median_bytes": round(statistics.median(sizes))}
        # Cheap WS RPC, fresh connection per call.
        times = []
        for _ in range(n):
            t0 = time.perf_counter()
            ws = WSClient(f"ws://127.0.0.1:{sport}/ws?orchestrationProtocol=2",
                          headers={"Authorization": f"Bearer {token}"}, timeout=15)
            ws.call_workbench("server.probe", {}, timeout=15)
            times.append((time.perf_counter() - t0) * 1000)
            ws.sock.close()
        out["workbench"]["ws_probe"] = {"median_ms": round(median(times), 3),
                                        "p95_ms": round(p95(times), 3)}
        # Send ack (202); retry outside the timed section while busy.
        times = []
        for _ in range(n):
            ok = False
            for _attempt in range(200):
                t0 = time.perf_counter()
                req = urllib.request.Request(
                    f"http://127.0.0.1:{sport}/api/v1/threads/{tid}/send",
                    data=json.dumps({"prompt": "bench ping"}).encode(),
                    headers={"Authorization": f"Bearer {token}",
                             "Content-Type": "application/json"}, method="POST")
                try:
                    with urllib.request.urlopen(req, timeout=15) as r:
                        r.read()
                    times.append((time.perf_counter() - t0) * 1000)
                    ok = True
                    break
                except urllib.error.HTTPError as e:
                    if e.code != 409:
                        raise
                    time.sleep(0.1)
            assert ok, "send never accepted"
        out["workbench"]["http_send_ack"] = {"median_ms": round(median(times), 3),
                                             "p95_ms": round(p95(times), 3)}
    finally:
        kill_tree(srv, timeout=10)

    # --- T3 side (scratch runtime, paired cookie) ---------------------------
    tdata = scratch / "rt-t3-data"
    tdata.mkdir(parents=True, exist_ok=True)
    tport = free_port()
    t3 = spawn([str(args.t3_bin), "--port", str(tport), "--host", "127.0.0.1",
                "--base-dir", str(tdata), "--no-browser",
                "--auto-bootstrap-project-from-cwd"],
               cwd=fixture, log_path=scratch / "rt-t3.log")
    try:
        wait_http(f"http://127.0.0.1:{tport}/", deadline_s=120)
        cookie = _chromium_redeem_cookie(args.t3_bin, tdata, tport, scratch, args.chromium)
        ws_url = (f"ws://127.0.0.1:{tport}/ws?clientSurface=web&clientAppVersion=0.1.15"
                  f"&clientDeviceType=desktop&clientOs=Linux&clientWebDeployment=server"
                  f"&orchestrationProtocol=2&frameParts=1&ackWindow=4")

        def t3_connect():
            return WSClient(ws_url, headers={"Cookie": cookie}, timeout=15)

        times, sizes = [], []
        for _ in range(n):
            t0 = time.perf_counter()
            ws = t3_connect()
            ws.send_text(json.dumps({
                "_tag": "Request", "id": 1, "tag": "orchestration.subscribeShell",
                "payload": {"requestCompletionMarker": True, "omitIdleSubagents": True,
                            "omitOlderSettled": True, "compactShell": True,
                            "compactIds": True, "acceptShellDeltas": True},
                "headers": []}))
            sizes.append(_await_ws_chunk(ws, 1, "synchronized"))
            times.append((time.perf_counter() - t0) * 1000)
            ws.sock.close()
        out["t3"]["ws_subscribe_shell"] = {
            "median_ms": round(median(times), 3), "p95_ms": round(p95(times), 3),
            "median_bytes": round(statistics.median(sizes))}
        times = []
        for _ in range(n):
            t0 = time.perf_counter()
            ws = t3_connect()
            ws.send_text(json.dumps({
                "_tag": "Request", "id": 2, "tag": "subscribeServerLifecycle",
                "payload": {}, "headers": []}))
            _await_ws_chunk(ws, 2, "welcome")
            times.append((time.perf_counter() - t0) * 1000)
            ws.sock.close()
        out["t3"]["ws_lifecycle"] = {"median_ms": round(median(times), 3),
                                     "p95_ms": round(p95(times), 3)}
        out["t3"]["http_send_ack"] = {
            "blocked": "T3 submit path not drivable headlessly (provider-gated composer; dispatch payload not captured despite CDP UI driving)"}
    finally:
        kill_tree(t3, timeout=10)
    return out


# --------------------------------------------------------------------------
# main
# --------------------------------------------------------------------------

def version_of(binary):
    try:
        r = subprocess.run([str(binary), "--version"], capture_output=True,
                           text=True, timeout=10)
        return (r.stdout or r.stderr).strip().splitlines()[0][:120]
    except Exception as e:
        return f"<{e}>"


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--workbench-bin", default=REPO / "target/release/workbench")
    ap.add_argument("--t3-bin", default="/home/t3code/.t3/runtime/versions/0.1.15/t3")
    ap.add_argument("--workbench-desktop-bin", default=REPO / "target/release/workbench-desktop")
    ap.add_argument("--t3-desktop-appimage",
                    default="/home/t3code/workbench-terminal-verification/t3-desktop/T3-Code-arm64.AppImage")
    ap.add_argument("--chromium", default=None)
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--only", default="both",
                    help="comma-separated subset of workbench,t3,desktop,wbdesktop,roundtrip, or both")
    ap.add_argument("--out", default=str(Path(__file__).parent / "results.json"))
    ap.add_argument("--keep-scratch", action="store_true")
    args = ap.parse_args()

    args.chromium = find_chromium(args.chromium)
    cargo_bin = Path.home() / ".cargo" / "bin"
    if (cargo_bin / "cargo").is_file():
        os.environ["PATH"] = f"{cargo_bin}:{os.environ.get('PATH', '')}"

    scratch = Path(tempfile.mkdtemp(prefix="wb-bench-"))
    results = {
        "schema": 1,
        "host": {"cpus": os.cpu_count(), "platform": sys.platform,
                 "chromium": args.chromium},
        "targets": {},
    }
    only = set(a.strip() for a in args.only.split(",") if a.strip())
    valid_only = {"workbench", "t3", "desktop", "wbdesktop", "roundtrip", "firstframe", "both"}
    if not only or not only <= valid_only:
        ap.error(f"--only must be a comma-separated subset of {sorted(valid_only)}")
    if "both" in only:
        only = valid_only - {"both"}
    args.only = only
    try:
        fixture = make_fixture(scratch)
        if "workbench" in args.only:
            results["targets"]["workbench"] = workbench_scenario(args, fixture, scratch)
            results["targets"]["workbench"]["version"] = version_of(args.workbench_bin)
            results["targets"]["workbench"]["binary_bytes"] = Path(args.workbench_bin).stat().st_size
        if "t3" in args.only:
            results["targets"]["t3"] = t3_scenario(args, fixture, scratch)
            results["targets"]["t3"]["version"] = version_of(args.t3_bin)
        if "desktop" in args.only:
            results["targets"]["t3_desktop"] = desktop_scenario(args, scratch)
        if "wbdesktop" in args.only:
            results["targets"]["workbench_desktop"] = workbench_desktop_scenario(args, fixture, scratch)
            results["targets"]["workbench_desktop"]["version"] = version_of(args.workbench_desktop_bin)
        if "roundtrip" in args.only:
            results["targets"]["roundtrip"] = roundtrip_scenario(args, fixture, scratch)
        if "firstframe" in args.only:
            results["targets"]["first_frame"] = first_frame_scenario(args, fixture, scratch)
    finally:
        if not args.keep_scratch:
            shutil.rmtree(scratch, ignore_errors=True)

    Path(args.out).write_text(json.dumps(results, indent=2))
    print(json.dumps(results, indent=2))

    # per-axis ratios (T3 / workbench; >1 means workbench is faster/smaller)
    wb, t3 = results["targets"].get("workbench", {}), results["targets"].get("t3", {})
    def ratio(label, a, b):
        if isinstance(a, (int, float)) and isinstance(b, (int, float)) and b:
            print(f"RATIO {label}: t3/workbench = {a / b:.2f}x")
    if wb and t3:
        ratio("cold_start_ms", t3.get("cold_start_ms", {}).get("median_ms"),
              wb.get("cold_start_ms", {}).get("median_ms"))
        ratio("pss_idle_thread_open_mb", t3.get("pss_idle_thread_open", {}).get("pss_mb"),
              wb.get("pss_idle_thread_open", {}).get("pss_mb"))
        ratio("tti_ms", t3.get("tti", {}).get("median_ms"), wb.get("tti", {}).get("median_ms"))
        ratio("round_trip_median_ms", t3.get("round_trip", {}).get("median_ms"),
              wb.get("round_trip", {}).get("median_ms"))
    desk = results["targets"].get("t3_desktop", {})
    if wb and desk:
        ratio("desktop cold_start_ms", desk.get("cold_start_ms", {}).get("median_ms"),
              wb.get("cold_start_ms", {}).get("median_ms"))
        ratio("desktop pss_idle_onboarding_mb",
              desk.get("pss_idle_thread_open", {}).get("pss_mb"),
              wb.get("pss_idle_thread_open", {}).get("pss_mb"))
        ratio("desktop tti_ms", desk.get("tti", {}).get("median_ms"),
              wb.get("tti", {}).get("median_ms"))
        ratio("desktop round_trip_median_ms", desk.get("round_trip", {}).get("median_ms"),
              wb.get("round_trip", {}).get("median_ms"))
    wbd = results["targets"].get("workbench_desktop", {})
    if wb and wbd:
        ratio("wbdesktop cold_start_ms", wbd.get("cold_start_ms", {}).get("median_ms"),
              wb.get("cold_start_ms", {}).get("median_ms"))
        ratio("wbdesktop pss_idle_mb", wbd.get("pss_idle", {}).get("pss_mb"),
              wb.get("pss_idle_thread_open", {}).get("pss_mb"))
        ratio("wbdesktop pss_thread_open_mb", wbd.get("pss_thread_open", {}).get("pss_mb"),
              wb.get("pss_idle_thread_open", {}).get("pss_mb"))
    rt = results["targets"].get("roundtrip", {})
    if rt:
        ratio("roundtrip thread_list", rt.get("t3", {}).get("ws_subscribe_shell", {}).get("median_ms"),
              rt.get("workbench", {}).get("http_thread_list", {}).get("median_ms"))
        ratio("roundtrip cheap_ws_rpc", rt.get("t3", {}).get("ws_lifecycle", {}).get("median_ms"),
              rt.get("workbench", {}).get("ws_probe", {}).get("median_ms"))
    print(f"results written to {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
