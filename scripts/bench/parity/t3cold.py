import sys, time, os, importlib.util, statistics, tempfile, shutil
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
APP="/home/t3code/workbench-terminal-verification/t3-desktop/T3-Code-arm64.AppImage"
meter=b.X11Meter()
from ctypes import CFUNCTYPE, c_void_p, c_int
_ERRH = CFUNCTYPE(c_int, c_void_p, c_void_p)
def _ignore(dpy, ev): return 0
_keep = _ERRH(_ignore)
meter.lib.XSetErrorHandler.argtypes=[_ERRH]; meter.lib.XSetErrorHandler.restype=c_void_p
meter.lib.XSetErrorHandler(_keep)
mapped=[]; frame=[]; loads=[]
for i in range(5):
    root=tempfile.mkdtemp(prefix="t3cold")
    for sub in ("home","xdg-config","xdg-data","xdg-cache","xdg-runtime","t3home"):
        os.makedirs(os.path.join(root,sub),exist_ok=True)
    os.chmod(os.path.join(root,"xdg-runtime"),0o700)
    env=dict(os.environ, HOME=os.path.join(root,"home"), DISPLAY=":192",
             XDG_CONFIG_HOME=os.path.join(root,"xdg-config"), XDG_DATA_HOME=os.path.join(root,"xdg-data"),
             XDG_CACHE_HOME=os.path.join(root,"xdg-cache"), XDG_RUNTIME_DIR=os.path.join(root,"xdg-runtime"),
             ELECTRON_DISABLE_SANDBOX="1", T3CODE_HOME=os.path.join(root,"t3home"))
    L=float(open('/proc/loadavg').read().split()[0])
    base=meter.window_ids(); t0=time.perf_counter()
    p=b.spawn([APP], env=env, log_path=__import__("pathlib").Path(f"/tmp/t3cold-{i}.log"))
    win,_=b._poll_new_window(meter,base,t0,timeout=60)
    m=f=None
    if win: m,f=b._poll_mapped_frame(meter,win,t0,timeout=60)
    b.kill_tree(p, timeout=10)
    if m: mapped.append(m)
    if f: frame.append(f)
    loads.append(L)
    print(f"  t3cold run{i}: mapped={m if m else -1:8.1f} frame={f if f else -1:8.1f} load={L:.2f}")
    shutil.rmtree(root, ignore_errors=True)
print(f"T3 COLD median mapped {statistics.median(mapped):.1f} (min {min(mapped):.1f} max {max(mapped):.1f}) frame {statistics.median(frame):.1f}  loads {loads}")
meter.close()
