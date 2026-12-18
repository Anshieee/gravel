import os, sys, time, subprocess, importlib.util, zlib, struct, tempfile
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec); sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
def png(path,w,h,buf):
    raw=bytearray()
    for y in range(h):
        raw.append(0); raw+=buf[y*w*4:(y+1)*w*4]
    def ch(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+ch(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+ch(b'IDAT',zlib.compress(bytes(raw),6))+ch(b'IEND',b''))

ACCENT=(216,78,27); SWAPPED=(27,78,216)
def assert_colour_order(w,h,buf,label):
    """Gate: the frame must contain the palette accent as RGB, and must not
    contain it with red and blue swapped. This is the check that would have
    caught the BGRA/RGBA swap on the first frame."""
    seen_accent=seen_swapped=0
    for i in range(0, w*h*4, 4):
        px=(buf[i],buf[i+1],buf[i+2])
        if px==ACCENT: seen_accent+=1
        elif px==SWAPPED: seen_swapped+=1
    print('colour-gate', label, 'accent_px', seen_accent, 'swapped_px', seen_swapped)
    if seen_swapped and not seen_accent:
        print('COLOUR GATE FAILED: red and blue are swapped')
        raise SystemExit(2)
    if seen_accent==0:
        print('colour-gate: no accent pixel in this frame (not a colour test frame)')
    return seen_accent, seen_swapped

meter=b.X11Meter()
D=dict(os.environ, DISPLAY=":192")
def xdo(*a): return subprocess.run(["xdotool",*a], env=D, capture_output=True, text=True)
root=tempfile.mkdtemp(prefix="ourcap")
for sub in ("home","cfg","data","cache"):
    os.makedirs(os.path.join(root,sub),exist_ok=True)
env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
         XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=os.path.join(root,"data"),
         XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
base=meter.window_ids(); t0=time.perf_counter()
import os as _os
_root = "/home/t3code/.t3/projects/t3-rust/target/release"
BIN = next(
    (_os.path.join(_root, name) for name in ("gravel", "workbench-desktop")
     if _os.path.exists(_os.path.join(_root, name))),
    _os.path.join(_root, "workbench-desktop"),
)
p=subprocess.Popen([BIN,"--data-dir","/tmp/popdesk","--url","http://127.0.0.1:54499","--token-file","/tmp/popdesk/access-token"], env=env, stdout=subprocess.DEVNULL,
                   stderr=open(root+"/err.log","w"), start_new_session=True)
win,_=b._poll_new_window(meter,base,t0,timeout=60)
print("win",win)
time.sleep(3)
xdo("windowsize",str(win),"1100","780"); time.sleep(2.5)
g=meter._grab(win)
if g:
    w,h,bpl,buf=g; assert_colour_order(w,h,buf,"ourcap"); png("/tmp/cap/chip5.png",w,h,buf); print("shot",w,h)
else:
    print("grab failed")
p.terminate()
