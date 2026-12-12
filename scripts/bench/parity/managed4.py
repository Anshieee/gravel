import sys, time, os, subprocess, tempfile, shutil, importlib.util, zlib, struct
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
def desc(pid):
    try: return open(f'/proc/{pid}/cmdline').read().replace(chr(0),' ').strip()[:100]
    except OSError: return '?'
def png(path,w,h,buf):
    out=bytearray()
    for y in range(h):
        out.append(0); row=buf[y*w*4:(y+1)*w*4]
        for x in range(w):
            o=x*4; out+=bytes((row[o+2],row[o+1],row[o],255))
    def ch(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+ch(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+ch(b'IDAT',zlib.compress(bytes(out),6))+ch(b'IEND',b''))
root=tempfile.mkdtemp(prefix="m3"); data=os.path.join(root,"data"); os.makedirs(data)
for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
         XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
         XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
log=os.path.join(root,"stderr.log")
base=meter.window_ids(); t0=time.perf_counter()
p=subprocess.Popen(["/tmp/step1-target/release/workbench-desktop","--data-dir",data,"--managed-local","--server-bin","/home/t3code/.t3/projects/t3-rust/target/release/workbench"],
                   env=env, stdout=subprocess.DEVNULL, stderr=open(log,"w"), start_new_session=True)
win,_=b._poll_new_window(meter,base,t0,timeout=40)
if win: b._poll_mapped_frame(meter,win,t0,timeout=40)
time.sleep(1.5)
print("tree before:", [(x,desc(x)) for x in tree(p.pid)])
subprocess.run(["xdotool","windowfocus","--sync",str(win)], env=D, capture_output=True)
for (mx,my) in [(40,165),(520,141)]:
    subprocess.run(["xdotool","mousemove",str(mx),str(my)], env=D, capture_output=True)
    subprocess.run(["xdotool","click","1"], env=D, capture_output=True)
    time.sleep(3)
    t=tree(p.pid)
    print(f"after click ({mx},{my}):", [(x,desc(x)) for x in t])
    if len(t)>1: break
g=meter._grab(win)
if g: png("/tmp/cap/managed-after-click.png",g[0],g[1],bytes(bytearray(g[3])))
print("=== close ===")
subprocess.run(["xdotool","windowclose",str(win)], env=D, capture_output=True)
time.sleep(4)
print("app exit:", p.poll(), " tree after close:", [(x,desc(x)) for x in tree(p.pid)])
try: os.killpg(p.pid,9)
except Exception: pass
try: print("stderr tail:", open(log).read()[-400:].replace(chr(10),' '))
except Exception: pass
shutil.rmtree(root, ignore_errors=True)
meter.close()
