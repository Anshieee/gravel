import sys, time, subprocess, importlib.util, os, tempfile, shutil, statistics, zlib, struct
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter()

def png_write(path, w, h, rgba):
    raw=bytearray()
    for y in range(h):
        raw.append(0); raw += rgba[y*w*4:(y+1)*w*4]
    def chunk(t,d):
        c=struct.pack('>I',len(d))+t+d
        return c+struct.pack('>I', zlib.crc32(t+d)&0xffffffff)
    hdr=struct.pack('>IIBBBBB', w,h,8,6,0,0,0)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',hdr)+chunk(b'IDAT',zlib.compress(bytes(raw),6))+chunk(b'IEND',b''))

def run(binpath, runs, tag):
    mapped=[]; frame=[]; last=None
    for i in range(runs):
        root=tempfile.mkdtemp(prefix=f"cap-{tag}")
        data="/tmp/capdata"
        shutil.rmtree(data, ignore_errors=True); os.makedirs(data,exist_ok=True)
        os.chmod(root,0o700)
        env=dict(os.environ, DISPLAY=os.environ.get("DISPLAY",":192"), HOME=os.path.join(root,"home"),
                 XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=os.path.join(root,"data"),
                 XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root, WB_STARTUP_TRACE="1", **({"WB_NO_TRIS_TO_RECTS":"1"} if os.environ.get("NOTRIS") else {}))
        os.makedirs(env["HOME"],exist_ok=True); os.makedirs(env["XDG_CONFIG_HOME"],exist_ok=True)
        os.makedirs(env["XDG_DATA_HOME"],exist_ok=True); os.makedirs(env["XDG_CACHE_HOME"],exist_ok=True)
        subprocess.run(["xdotool","mousemove","0","0"], env=dict(os.environ,DISPLAY=os.environ.get("DISPLAY",":192")), capture_output=True)
        base=meter.window_ids(); t0=time.perf_counter()
        p=subprocess.Popen([binpath,"--data-dir",data], env=env, stdout=subprocess.DEVNULL,
                           stderr=open(os.path.join(root,"err.log"),"w"), start_new_session=True)
        win,_=b._poll_new_window(meter,base,t0,timeout=40)
        m=f=None
        if win:
            m,f=b._poll_mapped_frame(meter,win,t0,timeout=40)
        subprocess.run(["xdotool","mousemove","0","0"], env=dict(os.environ,DISPLAY=os.environ.get("DISPLAY",":192")), capture_output=True)
        time.sleep(1.2)
        if win and i==runs-1:
            g=meter._grab(win)
            if g:
                w,h,bpl,data_px=g
                buf=bytearray()
                for y in range(h):
                    row=data_px[y*bpl:y*bpl+w*4]
                    for x in range(w):
                        o=x*4
                        buf += bytes((row[o+2],row[o+1],row[o],255))  # BGRX -> RGBA
                last=(w,h,bytes(buf))
                png_write(f"/tmp/cap/{tag}.png", w,h, buf)
        try: os.killpg(p.pid,15); p.wait(timeout=10)
        except Exception:
            try: os.killpg(p.pid,9)
            except Exception: pass
        if m: mapped.append(m)
        if f: frame.append(f)
        shutil.rmtree(root, ignore_errors=True)
    print(f"{tag}: mapped {statistics.median(mapped):.1f} (n={len(mapped)}) frame {statistics.median(frame):.1f} (n={len(frame)})")
    return last

sw=run("/tmp/step1-target/release/workbench-desktop", 4, "software")
gl=run("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop", 4, "glow")
if sw and gl:
    w1,h1,a=sw; w2,h2,c=gl
    print("dims:", (w1,h1), (w2,h2))
    if (w1,h1)==(w2,h2):
        maxd=0; over=0; diffpx=0; total=w1*h1
        for i in range(0,len(a),4):
            d=max(abs(a[i]-c[i]),abs(a[i+1]-c[i+1]),abs(a[i+2]-c[i+2]))
            if d: diffpx+=1
            if d>maxd: maxd=d
            if d>2: over+=1
        print(f"pixels differing: {diffpx}/{total} ({100.0*diffpx/total:.3f}%)  max channel diff: {maxd}  pixels over 2/255: {over}")
    else:
        print("WINDOW SIZE MISMATCH - cannot compare")
meter.close()
