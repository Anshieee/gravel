import sys, time, subprocess, importlib.util, os, tempfile, shutil, zlib, struct, statistics
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter()
def png_write(path,w,h,rgba):
    raw=bytearray()
    for y in range(h):
        raw.append(0); raw+=rgba[y*w*4:(y+1)*w*4]
    def chunk(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+chunk(b'IDAT',zlib.compress(bytes(raw),6))+chunk(b'IEND',b''))
def cap(binpath, tag, runs=2):
    last=None; mapped=[]; frame=[]
    for i in range(runs):
        root=tempfile.mkdtemp(prefix=f"3w-{tag}")
        data="/tmp/capdata"; shutil.rmtree(data, ignore_errors=True); os.makedirs(data)
        env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"))
        for k in ("home","cfg","data","cache"):
            os.makedirs(os.path.join(root,k),exist_ok=True)
        env.update(XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=os.path.join(root,"data"),
                   XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
        subprocess.run(["xdotool","mousemove","0","0"], env=dict(os.environ,DISPLAY=":192"), capture_output=True)
        base=meter.window_ids(); t0=time.perf_counter()
        p=subprocess.Popen([binpath,"--data-dir",data], env=env, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, start_new_session=True)
        win,_=b._poll_new_window(meter,base,t0,timeout=40)
        m=f=None
        if win: m,f=b._poll_mapped_frame(meter,win,t0,timeout=40)
        subprocess.run(["xdotool","mousemove","0","0"], env=dict(os.environ,DISPLAY=":192"), capture_output=True)
        time.sleep(1.5)
        if win and i==runs-1:
            g=meter._grab(win)
            if g:
                w,h,bpl,dpx=g; buf=bytearray()
                for y in range(h):
                    row=dpx[y*bpl:y*bpl+w*4]
                    for x in range(w):
                        o=x*4; buf+=bytes((row[o+2],row[o+1],row[o],255))
                last=(w,h,bytes(buf)); png_write(f"/tmp/cap/{tag}.png",w,h,buf)
        if m: mapped.append(m)
        if f: frame.append(f)
        try: os.killpg(p.pid,15); p.wait(timeout=10)
        except Exception:
            try: os.killpg(p.pid,9)
            except Exception: pass
        shutil.rmtree(root, ignore_errors=True)
    print(f"{tag}: mapped {statistics.median(mapped) if mapped else -1:.1f} frame {statistics.median(frame) if frame else -1:.1f}")
    return last
A=cap("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop","glow033")
B=cap("/tmp/step2-target/release/workbench-desktop","glow034")
C=cap("/tmp/step1-target/release/workbench-desktop","sw034")
def diff(x,y,label):
    if not x or not y: print(label,"missing"); return
    w,h,a=x; _,_,c=y
    over=0; dp=0; mx=0
    for i in range(0,len(a),4):
        d=max(abs(a[i]-c[i]),abs(a[i+1]-c[i+1]),abs(a[i+2]-c[i+2]))
        if d: dp+=1
        if d>2: over+=1
        if d>mx: mx=d
    print(f"{label}: differing {dp} ({100.0*dp/(w*h):.3f}%)  over2 {over}  max {mx}")
diff(A,B,"glow033 vs glow034 (version effect)")
diff(B,C,"glow034 vs sw034   (renderer effect)")
diff(A,C,"glow033 vs sw034   (the old comparison)")
meter.close()
