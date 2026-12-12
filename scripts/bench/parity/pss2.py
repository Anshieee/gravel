import os, time, subprocess, shutil, tempfile
def stat_fields(pid):
    d=open(f'/proc/{pid}/stat').read(); i=d.rfind(')')
    return d[i+2:].split()
def tree_pids(root):
    pids=[root]; changed=True
    while changed:
        changed=False
        for p in os.listdir('/proc'):
            if not p.isdigit(): continue
            try: f=stat_fields(p)
            except OSError: continue
            if int(f[1]) in pids and int(p) not in pids:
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
        try: f=stat_fields(p); t+=int(f[11])+int(f[12])
        except OSError: pass
    return t
def run(binpath, tag):
    root=tempfile.mkdtemp(prefix="pss"); data=os.path.join(root,"data"); os.makedirs(data)
    for k in ("home","cfg","cache"): os.makedirs(os.path.join(root,k),exist_ok=True)
    env=dict(os.environ, DISPLAY=":192", HOME=os.path.join(root,"home"),
             XDG_CONFIG_HOME=os.path.join(root,"cfg"), XDG_DATA_HOME=data,
             XDG_CACHE_HOME=os.path.join(root,"cache"), XDG_RUNTIME_DIR=root)
    p=subprocess.Popen([binpath,"--data-dir",data], env=env, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(5)
    pids=tree_pids(p.pid); rss=pss_mb(pids)
    t0=cpu_ticks(pids); w0=time.time(); time.sleep(10)
    t1=cpu_ticks(pids); w1=time.time()
    cpu=100.0*(t1-t0)/os.sysconf('SC_CLK_TCK')/(w1-w0)
    print(f"{tag}: PSS {rss:.1f} MB  procs {len(pids)}  idle CPU {cpu:.2f}%")
    try: os.killpg(p.pid,15); p.wait(timeout=10)
    except Exception:
        try: os.killpg(p.pid,9)
        except Exception: pass
    shutil.rmtree(root, ignore_errors=True)
run("/tmp/step1-target/release/workbench-desktop","software 0.34")
run("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop","glow 0.33")
