import sys, time, os, importlib.util, statistics
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
APP="/home/t3code/workbench-terminal-verification/t3-desktop/T3-Code-arm64.AppImage"
ROOT="/tmp/t3warm"
for sub in ("home","xdg-config","xdg-data","xdg-cache","xdg-runtime","t3home"):
    os.makedirs(os.path.join(ROOT,sub),exist_ok=True)
os.chmod(os.path.join(ROOT,"xdg-runtime"),0o700)
env=dict(os.environ, HOME=os.path.join(ROOT,"home"), DISPLAY=os.environ.get("DISPLAY",":192"),
         XDG_CONFIG_HOME=os.path.join(ROOT,"xdg-config"), XDG_DATA_HOME=os.path.join(ROOT,"xdg-data"),
         XDG_CACHE_HOME=os.path.join(ROOT,"xdg-cache"), XDG_RUNTIME_DIR=os.path.join(ROOT,"xdg-runtime"),
         ELECTRON_DISABLE_SANDBOX="1", T3CODE_HOME=os.path.join(ROOT,"t3home"))
meter=b.X11Meter()
mapped=[]; frame=[]
for i in range(6):
    cache=b._mesa_cache_state(__import__("pathlib").Path(env["HOME"]))
    base=meter.window_ids(); t0=time.perf_counter()
    p=b.spawn([APP], env=env, log_path=__import__("pathlib").Path(f"/tmp/t3warm-{i}.log"))
    win,_=b._poll_new_window(meter,base,t0,timeout=60)
    m=f=None
    if win: m,f=b._poll_mapped_frame(meter,win,t0,timeout=60)
    b.kill_tree(p, timeout=10)
    tag="PRIME(cold)" if i==0 else f"warm{i}"
    print(f"{tag:11s} cache={cache:9s} mapped={m if m else -1:8.1f} frame={f if f else -1:8.1f}")
    if i>0:
        if m: mapped.append(m)
        if f: frame.append(f)
    time.sleep(1)
print("warm medians: mapped", round(statistics.median(mapped),1) if mapped else None,
      "frame", round(statistics.median(frame),1) if frame else None, f"n={len(frame)}")
meter.close()
