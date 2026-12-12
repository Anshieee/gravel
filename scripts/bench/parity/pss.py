import os, time, subprocess, shutil
def tree_pids(root):
    pids=[root]; changed=True
    while changed:
        changed=False
        for p in os.listdir('/proc'):
            if not p.isdigit(): continue
            try: st=open(f'/proc/{p}/stat').read().split()
            except OSError: continue
            if int(st[3]) in pids and int(p) not in pids:
                pids.append(int(p)); changed=True
    return pids
def pss_mb(pids):
    tot=0
    for p in pids:
        try:
            for line in open(f'/proc/{p}/smaps_rollup'):
                if line.startswith('Pss:'): tot+=int(line.split()[1]); break
        except OSError: pass
    return tot/1024.0
def cpu_ticks(pids):
    t=0
    for p in pids:
        try:
            st=open(f'/proc/{p}/stat').read().split(); t+=int(st[13])+int(st[14])
        except OSError: pass
    return t
def run(binpath, tag):
    data="/tmp/capdata"; shutil.rmtree(data, ignore_errors=True); os.makedirs(data)
    p=subprocess.Popen([binpath,"--data-dir",data], env=dict(os.environ, DISPLAY=":192"),
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(4)
    pids=tree_pids(p.pid); rss=pss_mb(pids)
    t0=cpu_ticks(pids); w0=time.time(); time.sleep(10)
    t1=cpu_ticks(pids); w1=time.time()
    cpu=100.0*(t1-t0)/os.sysconf('SC_CLK_TCK')/(w1-w0)
    print(f"{tag}: pss {rss:.1f} MB  procs {len(pids)}  idle cpu {cpu:.2f}%")
    try: os.killpg(p.pid,15); p.wait(timeout=10)
    except Exception:
        try: os.killpg(p.pid,9)
        except Exception: pass
run("/tmp/step1-target/release/workbench-desktop","software")
run("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop","glow")
