import sys, time, os, subprocess, tempfile, shutil, importlib.util
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter(); D=dict(os.environ, DISPLAY=":192")
def xdo(*a): return subprocess.run(["xdotool",*a], env=D, capture_output=True, text=True)
def grab(win):
    g=meter._grab(win)
    if not g: return None
    w,h,bpl,px=g; return w,h,bytes(bytearray(px))
def rdiff(a,c,x0,y0,x1,y1,w,thr=8):
    n=0
    for y in range(y0,y1):
        for x in range(x0,x1):
            o=(y*w+x)*4
            if max(abs(a[o]-c[o]),abs(a[o+1]-c[o+1]),abs(a[o+2]-c[o+2]))>thr: n+=1
    return n
def launch(binpath):
    root=tempfile.mkdtemp(prefix="in2"); data=os.path.join(root,"data"); os.makedirs(data)
    for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
    log=os.path.join(root,"stderr.log")
    base=meter.window_ids(); t0=time.perf_counter()
    p=subprocess.Popen([binpath,"--data-dir",data], env=env, stdout=subprocess.DEVNULL,
                       stderr=open(log,"w"), start_new_session=True)
    win,_=b._poll_new_window(meter,base,t0,timeout=40)
    if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
    time.sleep(1.0)
    return p,win,root,log
print("== A. typing with XTEST (focus via windowfocus, no --window) ==")
p,win,root,log=launch("/tmp/step1-target/release/workbench-desktop")
xdo("windowfocus","--sync",str(win)); time.sleep(0.3)
xdo("mousemove","200","58"); xdo("click","1"); time.sleep(0.4)
before=grab(win); w,h,_=before
xdo("type","--delay","50","hello"); time.sleep(0.8)
after=grab(win)
print("  changed in field region:", rdiff(before[2],after[2],150,48,420,70,w))
print("  changed anywhere:", rdiff(before[2],after[2],0,0,w,h,w))
print("  focused window:", xdo("getwindowfocus").stdout.strip())
xdo("windowclose",str(win)); time.sleep(2.5)
print("  software close exit:", p.poll())
try: print("  stderr:", open(log).read()[-300:].replace(chr(10)," ")[:300])
except Exception: pass
try: os.killpg(p.pid,9)
except Exception: pass
shutil.rmtree(root, ignore_errors=True)
print("== B. control: glow 0.33 close ==")
p2,win2,root2,log2=launch("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop")
xdo("windowclose",str(win2)); time.sleep(2.5)
print("  glow close exit:", p2.poll())
try: print("  glow stderr:", open(log2).read()[-300:].replace(chr(10)," ")[:300])
except Exception: pass
try: os.killpg(p2.pid,9)
except Exception: pass
shutil.rmtree(root2, ignore_errors=True)
meter.close()
