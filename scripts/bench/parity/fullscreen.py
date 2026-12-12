import sys, time, os, subprocess, tempfile, shutil, importlib.util, zlib, struct
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter(); D=dict(os.environ, DISPLAY=":192")
def xdo(*a): return subprocess.run(["xdotool",*a], env=D, capture_output=True, text=True)
def png(path,w,h,buf):
    out=bytearray()
    for y in range(h):
        out.append(0); row=buf[y*w*4:(y+1)*w*4]
        for x in range(w):
            o=x*4; out+=bytes((row[o+2],row[o+1],row[o],255))
    def ch(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+ch(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+ch(b'IDAT',zlib.compress(bytes(out),6))+ch(b'IEND',b''))
def shot(win,name):
    g=meter._grab(win)
    if g: png(f"/tmp/cap/{name}.png",g[0],g[1],bytes(bytearray(g[3]))); return g
    return None
root=tempfile.mkdtemp(prefix="fs"); data=os.path.join(root,"data"); os.makedirs(data)
for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
         XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
         XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
base=meter.window_ids(); t0=time.perf_counter()
p=subprocess.Popen(["/tmp/step1-target/release/workbench-desktop","--data-dir",data],
                   env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
win,_=b._poll_new_window(meter,base,t0,timeout=40)
if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
time.sleep(1.2)
a=meter.attributes(win); print("initial window:", a.width, "x", a.height)
xdo("windowfocus","--sync",str(win)); time.sleep(0.3)
xdo("mousemove","46","7"); xdo("click","1"); time.sleep(0.6)
shot(win,"fs-menu-open")
xdo("mousemove","70","35"); time.sleep(0.2); xdo("click","1"); time.sleep(1.5)
a2=meter.attributes(win); print("after fullscreen click:", (a2.width if a2 else None), "x", (a2.height if a2 else None))
shot(win,"fs-on")
print("screen-sized:", bool(a2 and a2.width>=1270 and a2.height>=1000))
xdo("mousemove","46","7"); xdo("click","1"); time.sleep(0.6)
xdo("mousemove","70","35"); time.sleep(0.2); xdo("click","1"); time.sleep(1.5)
a3=meter.attributes(win); print("after toggle back:", (a3.width if a3 else None), "x", (a3.height if a3 else None))
shot(win,"fs-off")
try: os.killpg(p.pid,15)
except Exception: pass
time.sleep(0.5)
try: os.killpg(p.pid,9)
except Exception: pass
shutil.rmtree(root, ignore_errors=True)
meter.close()
