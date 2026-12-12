import sys, time, subprocess, importlib.util, os, tempfile, shutil, statistics
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter()
def load1():
    return float(open('/proc/loadavg').read().split()[0])
def one(binpath, env_home, env_data, run_idx, warm):
    root=env_home
    if not warm:
        root=tempfile.mkdtemp(prefix="var")
        for k in ("home","cfg","data","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    data=os.path.join(root,"data"); os.makedirs(data,exist_ok=True)
    env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
    base=meter.window_ids(); t0=time.perf_counter(); L=load1()
    p=subprocess.Popen([binpath,"--data-dir",data], env=env, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, start_new_session=True)
    win,_=b._poll_new_window(meter,base,t0,timeout=40)
    m=f=None
    if win: m,f=b._poll_mapped_frame(meter,win,t0,timeout=40)
    try: os.killpg(p.pid,15); p.wait(timeout=10)
    except Exception:
        try: os.killpg(p.pid,9)
        except Exception: pass
    if not warm: shutil.rmtree(root, ignore_errors=True)
    return m,f,L
def series(binpath, warm, n=5, tag=""):
    root=None
    if warm:
        root=tempfile.mkdtemp(prefix="warm")
        for k in ("home","cfg","data","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    rows=[]
    for i in range(n):
        m,f,L=one(binpath, root, None, i, warm)
        rows.append((m,f,L))
        print(f"  {tag} run{i}: mapped={m if m else -1:7.1f} frame={f if f else -1:7.1f} load={L:.2f}")
    if root: shutil.rmtree(root, ignore_errors=True)
    ms=[r[0] for r in rows if r[0]]; fs=[r[1] for r in rows if r[1]]
    print(f"  {tag} median mapped {statistics.median(ms):.1f} frame {statistics.median(fs):.1f}  (min mapped {min(ms):.1f}, max {max(ms):.1f})")
    return rows
print("== SOFTWARE (egui 0.34, software backend) ==")
print(" COLD (fresh profile each run)"); series("/tmp/step1-target/release/workbench-desktop", False, 5, "cold")
print(" WARM (one persistent profile)"); series("/tmp/step1-target/release/workbench-desktop", True, 5, "warm")
print("== GLOW 0.33 reference ==")
print(" COLD"); series("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop", False, 5, "cold")
print(" WARM"); series("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop", True, 5, "warm")
meter.close()
