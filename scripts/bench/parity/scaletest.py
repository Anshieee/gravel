import sys, time, os, subprocess, tempfile, shutil, importlib.util, zlib, struct
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter(); D=dict(os.environ, DISPLAY=":192")
url=open("/tmp/popdata/url.txt").read().strip()
def xdo(*a): return subprocess.run(["xdotool",*a], env=D, capture_output=True, text=True)
def png(path,w,h,buf):
    out=bytearray()
    for y in range(h):
        out.append(0); row=buf[y*w*4:(y+1)*w*4]
        for x in range(w):
            o=x*4; out+=bytes((row[o+2],row[o+1],row[o],255))
    def ch(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+ch(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+ch(b'IDAT',zlib.compress(bytes(out),6))+ch(b'IEND',b''))
def cap(binpath, tag, size, lang=None):
    root=tempfile.mkdtemp(prefix="sz"); data="/tmp/szdesk"; shutil.rmtree(data, ignore_errors=True); os.makedirs(data)
    for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"), **({"WINIT_X11_SCALE_FACTOR":os.environ["SCALE"]} if os.environ.get("SCALE") else {}),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
    args=[binpath,"--data-dir",data,"--url",url]
    if lang: args += ["--language", lang]
    base=meter.window_ids(); t0=time.perf_counter()
    p=subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    win,_=b._poll_new_window(meter,base,t0,timeout=40)
    if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
    time.sleep(2.0)
    if win: xdo("windowsize",str(win),str(size[0]),str(size[1])); time.sleep(1.0)
    xdo("mousemove","0","0"); time.sleep(0.4)
    g=meter._grab(win) if win else None
    res=None
    if g:
        png(f"/tmp/cap/{tag}.png",g[0],g[1],bytes(bytearray(g[3]))); res=(g[0],g[1],bytes(bytearray(g[3])))
    try: os.killpg(p.pid,15)
    except Exception: pass
    time.sleep(0.3)
    try: os.killpg(p.pid,9)
    except Exception: pass
    shutil.rmtree(root, ignore_errors=True)
    return res
def diff(a,c,label):
    if not a or not c: print(f"{label}: MISSING"); return
    w,h,x=a; w2,h2,y=c
    if (w,h)!=(w2,h2): print(f"{label}: SIZE MISMATCH {w}x{h} vs {w2}x{h2}"); return
    over=0; dp=0; mx=0
    for i in range(0,len(x),4):
        d=max(abs(x[i]-y[i]),abs(x[i+1]-y[i+1]),abs(x[i+2]-y[i+2]))
        if d: dp+=1
        if d>2: over+=1
        if d>mx: mx=d
    print(f"{label}: {w}x{h} differing {dp} ({100.0*dp/(w*h):.3f}%)  over2 {over}  max {mx}")
sc=os.environ.get("SCALE","1.0")
A=cap("/tmp/step2-target/release/workbench-desktop",f"scale-glow-{sc}",(1280,800))
B=cap("/tmp/step1-target/release/workbench-desktop",f"scale-sw-{sc}",(1280,800))
diff(A,B,f"scale {sc} glow034 vs sw034 @1280x800")
meter.close()
