import sys, time, os, subprocess, tempfile, shutil, importlib.util
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter(); D=dict(os.environ, DISPLAY=":192")
def stat_fields(pid):
    d=open(f'/proc/{pid}/stat').read(); i=d.rfind(')'); return d[i+2:].split()
def tree(root):
    pids=[root]; ch=True
    while ch:
        ch=False
        for p in os.listdir('/proc'):
            if not p.isdigit(): continue
            try: f=stat_fields(p)
            except OSError: continue
            if int(f[1]) in pids and int(p) not in pids: pids.append(int(p)); ch=True
    return pids
def names(pids):
    out=[]
    for p in pids:
        try: out.append(open(f'/proc/{p}/comm').read().strip())
        except OSError: pass
    return out
root=tempfile.mkdtemp(prefix="managed"); data=os.path.join(root,"data"); os.makedirs(data)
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
time.sleep(4)
pids=tree(p.pid)
print("process tree before close:", names(pids))
srv_before=[n for n in names(pids) if "workbench" in n]
print("managed server present:", len(srv_before)>1, srv_before)
# graceful close request
subprocess.run(["xdotool","windowclose",str(win)], env=D, capture_output=True)
time.sleep(3)
print("app exit code:", p.poll())
pids2=tree(p.pid)
alive=[n for n in names(pids2)]
print("process tree after close:", alive)
try: print("stderr tail:", open(log).read()[-200:].replace(chr(10)," "))
except Exception: pass
try: os.killpg(p.pid,9)
except Exception: pass
time.sleep(1)
shutil.rmtree(root, ignore_errors=True)
meter.close()
