import sys, time, subprocess, importlib.util, os, tempfile, shutil, re
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
BIN="/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop"
meter=b.X11Meter()
N=int(sys.argv[1]) if len(sys.argv)>1 else 5
print("run win_appear ctx_ready update1_end mapped frame")
for i in range(N):
    root=tempfile.mkdtemp(prefix="wbtrace")
    for sub in ("home","cfg","data","cache","rt"):
        os.makedirs(os.path.join(root,sub),exist_ok=True)
    os.chmod(os.path.join(root,"rt"),0o700)
    env=dict(os.environ, HOME=os.path.join(root,"home"), DISPLAY=os.environ.get("DISPLAY",":192"),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=os.path.join(root,"data"),
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=os.path.join(root,"rt"),
             WB_STARTUP_TRACE="1")
    base=meter.window_ids(); t0=time.perf_counter()
    log=open(os.path.join(root,"err.log"),"w")
    p=subprocess.Popen([BIN], env=env, stdout=subprocess.DEVNULL, stderr=log, start_new_session=True)
    win,win_ms=b._poll_new_window(meter,base,t0,timeout=30)
    mapped=frame=None
    if win is not None:
        mapped,frame=b._poll_mapped_frame(meter,win,t0,timeout=30)
    time.sleep(0.2)
    try: os.killpg(p.pid,15); p.wait(timeout=10)
    except Exception:
        try: os.killpg(p.pid,9)
        except Exception: pass
    log.close()
    txt=open(os.path.join(root,"err.log")).read()
    m={k:float(v) for k,v in re.findall(r"WBTRACE (\S+) ([\d.]+)", txt)}
    g=lambda k: m.get(k,-1.0)
    print(f"{i} {win_ms if win_ms else -1:9.1f} {g('creator_gl_context_ready'):8.1f} {g('update_1_end'):9.1f} {mapped if mapped else -1:7.1f} {frame if frame else -1:6.1f}")
    if i==0: print("   marks:", {k:round(v,1) for k,v in sorted(m.items(), key=lambda kv: kv[1])})
    shutil.rmtree(root, ignore_errors=True)
meter.close()
