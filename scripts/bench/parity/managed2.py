import sys, time, os, subprocess, tempfile, shutil, importlib.util
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter(); D=dict(os.environ, DISPLAY=":192")
def cmdline(pid):
    try: return open(f'/proc/{pid}/cmdline').read().replace(chr(0),' ').strip()[:120]
    except OSError: return None
def all_workbench():
    out=[]
    for p in os.listdir('/proc'):
        if not p.isdigit(): continue
        c=cmdline(p)
        if c and 'workbench' in c and int(p)!=os.getpid():
            out.append((int(p),c))
    return out
root=tempfile.mkdtemp(prefix="managed2"); data=os.path.join(root,"data"); os.makedirs(data)
for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
         XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
         XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
log=os.path.join(root,"stderr.log")
base=meter.window_ids(); t0=time.perf_counter()
p=subprocess.Popen(["/tmp/step1-target/release/workbench-desktop","--data-dir",data,"--managed-local"],
                   env=env, stdout=subprocess.DEVNULL, stderr=open(log,"w"), start_new_session=True)
win,_=b._poll_new_window(meter,base,t0,timeout=40)
if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
time.sleep(1.5)
subprocess.run(["xdotool","windowfocus","--sync",str(win)], env=D, capture_output=True)
print("before click:", all_workbench())
subprocess.run(["xdotool","mousemove","520","141"], env=D, capture_output=True)
subprocess.run(["xdotool","click","1"], env=D, capture_output=True)
found=False
for i in range(24):
    time.sleep(1)
    procs=all_workbench()
    if len(procs)>1:
        print(f"server appeared after ~{i+1}s:", procs); found=True; break
if not found:
    print("no managed server appeared in 24s:", all_workbench())
    try: print("stderr:", open(log).read()[-500:].replace(chr(10),' '))
    except Exception: pass
print("=== closing desktop window ===")
subprocess.run(["xdotool","windowclose",str(win)], env=D, capture_output=True)
time.sleep(4)
print("app exit:", p.poll())
print("survivors after close:", all_workbench())
try: os.killpg(p.pid,9)
except Exception: pass
for pid,c in all_workbench():
    try: os.kill(pid,9)
    except Exception: pass
shutil.rmtree(root, ignore_errors=True)
meter.close()
