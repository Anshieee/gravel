import sys, time, subprocess, importlib.util, os
spec=importlib.util.spec_from_file_location("b","/home/t3code/.t3/projects/t3-rust/scripts/bench/bench.py")
b=importlib.util.module_from_spec(spec)
sys.argv=["bench.py"]
try: spec.loader.exec_module(b)
except SystemExit: pass
meter=b.X11Meter()
print("delay_ms trial bias_mapped bias_frame  (positive = meter reports late)")
for d1 in (150,):
    for trial in range(3):
        out=f"/tmp/rulercheck/out-{d1}-{trial}.txt"
        if os.path.exists(out): os.remove(out)
        base=meter.window_ids()
        t0=time.perf_counter()
        p=subprocess.Popen([sys.executable,"/tmp/rulercheck/probe_child.py",str(d1),"20",out],
                           env=dict(os.environ,DISPLAY=os.environ.get("DISPLAY",":192")))
        win,mapped_ms=b._poll_new_window(meter,base,t0,timeout=20)
        if win is None: print(d1,trial,"NO WINDOW"); p.kill(); continue
        mapped,frame=b._poll_mapped_frame(meter,win,t0,timeout=20)
        p.wait(timeout=10)
        tm,tp=[float(x) for x in open(out).read().split()]
        print(f"{d1:4d} {trial}   {(t0+mapped/1000-tm)*1000:+8.2f} {(t0+frame/1000-tp)*1000:+8.2f}")
meter.close()
