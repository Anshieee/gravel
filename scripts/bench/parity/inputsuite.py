import sys, time, os, subprocess, tempfile, shutil, importlib.util, zlib, struct
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter()
D=dict(os.environ, DISPLAY=":192")
def xdo(*a): return subprocess.run(["xdotool",*a], env=D, capture_output=True, text=True)
def grab(win):
    g=meter._grab(win)
    if not g: return None
    w,h,bpl,px=g
    return w,h,bytes(bytearray(px))
def png(path,w,h,buf):
    out=bytearray()
    for y in range(h):
        out.append(0)
        row=buf[y*w*4:(y+1)*w*4]
        for x in range(w):
            o=x*4; out+=bytes((row[o+2],row[o+1],row[o],255))
    def ch(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+ch(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+ch(b'IDAT',zlib.compress(bytes(out),6))+ch(b'IEND',b''))
def region_diff(a,c,x0,y0,x1,y1,w):
    n=0
    for y in range(y0,y1):
        for x in range(x0,x1):
            o=(y*w+x)*4
            if max(abs(a[o]-c[o]),abs(a[o+1]-c[o+1]),abs(a[o+2]-c[o+2]))>8: n+=1
    return n
def focus(win):
    xdo("windowfocus","--sync",str(win)); xdo("windowactivate","--sync",str(win)); time.sleep(0.3)
def launch(extra_env=None, args=None):
    root=tempfile.mkdtemp(prefix="input")
    data=os.path.join(root,"data"); os.makedirs(data)
    for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
    if extra_env: env.update(extra_env)
    base=meter.window_ids(); t0=time.perf_counter()
    log=open(os.path.join(root,"stderr.log"),"w")
    p=subprocess.Popen(["/tmp/step1-target/release/workbench-desktop","--data-dir",data]+(args or []),
                       env=env, stdout=subprocess.DEVNULL, stderr=log, start_new_session=True)
    p._logpath=os.path.join(root,"stderr.log")
    win,_=b._poll_new_window(meter,base,t0,timeout=40)
    if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
    time.sleep(1.0)
    return p,win,root
results=[]
def rec(name, ok, detail=""):
    results.append((name,ok,detail)); print(f"  [{'PASS' if ok else 'FAIL'}] {name} {detail}")

p,win,root=launch()
print("window:",win)
focus(win)
before=grab(win)
w,h,_=before
# 1) type ASCII into the URL field (click it first: x=200,y=58)
xdo("mousemove","200","58"); xdo("click","1"); time.sleep(0.3)
xdo("type","--window",str(win),"--delay","40","hello world"); time.sleep(0.6)
after=grab(win)
d=region_diff(before[2],after,w,150,48,420,70)
rec("typing ASCII into a field", d>50, f"changed pixels in field region: {d}")
png("/tmp/cap/in-after-type.png",*after[:2],after[2])
# 2) select-all + copy, then paste into the token field
xdo("key","--window",str(win),"--clearmodifiers","ctrl+a"); time.sleep(0.2)
xdo("key","--window",str(win),"--clearmodifiers","ctrl+c"); time.sleep(0.4)
xdo("mousemove","800","58"); xdo("click","1"); time.sleep(0.3)
base2=grab(win)
xdo("key","--window",str(win),"--clearmodifiers","ctrl+v"); time.sleep(0.8)
after2=grab(win)
d2=region_diff(base2[2],after2,w,730,48,930,70)
rec("clipboard copy then paste", d2>30, f"changed pixels in token field: {d2}")
png("/tmp/cap/in-after-paste.png",*after2[:2],after2[2])
# 3) multi-byte input
xdo("mousemove","200","58"); xdo("click","1"); time.sleep(0.2)
xdo("key","--window",str(win),"--clearmodifiers","ctrl+a"); time.sleep(0.2)
xdo("type","--window",str(win),"--delay","60","hello 日本語 héllo"); time.sleep(0.8)
after3=grab(win)
d3=region_diff(after2[2],after3,w,150,48,420,70)
alive=p.poll() is None
rec("multi-byte input (no crash)", alive and d3>20, f"alive={alive} changed={d3}")
png("/tmp/cap/in-after-utf8.png",*after3[:2],after3[2])
# 4) resize
xdo("windowsize",str(win),"900","600"); time.sleep(1.0)
attrs=meter.attributes(win)
rec("resize to 900x600", attrs is not None and abs(attrs.width-900)<=4 and abs(attrs.height-600)<=40,
    f"window now {attrs.width}x{attrs.height}" if attrs else "no attrs")
r=grab(win)
if r: png("/tmp/cap/in-after-resize.png",*r[:2],r[2])
# 5) close window -> process must exit
xdo("windowclose",str(win)); time.sleep(2.0)
exited=p.poll() is not None
if not exited:
    time.sleep(3); exited=p.poll() is not None
tail=""
try: tail=open(p._logpath).read()[-600:]
except Exception: pass
rec("close window exits process cleanly", exited and p.poll()==0, f"exit={p.poll()} stderr_tail={tail!r}")
if not exited:
    try: os.killpg(p.pid,9)
    except Exception: pass
shutil.rmtree(root, ignore_errors=True)
print("\nSUMMARY:", " | ".join(f"{n}:{'PASS' if o else 'FAIL'}" for n,o,_ in results))
meter.close()
