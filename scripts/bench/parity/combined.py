import os, time, subprocess, shutil, tempfile, socket, urllib.request
def stat_fields(pid):
    d=open(f'/proc/{pid}/stat').read(); i=d.rfind(')'); return d[i+2:].split()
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
    t=0
    for p in pids:
        try:
            for line in open(f'/proc/{p}/smaps_rollup'):
                if line.startswith('Pss:'): t+=int(line.split()[1]); break
        except OSError: pass
    return t/1024.0
def free_port():
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p
def run(desktop_bin, tag):
    root=tempfile.mkdtemp(prefix="comb")
    sdata=os.path.join(root,"server"); ddata=os.path.join(root,"desk")
    for d in (sdata,ddata,"home","cfg","cache"): os.makedirs(os.path.join(root,d) if d!="home" else os.path.join(root,"home"),exist_ok=True)
    port=free_port()
    env=dict(os.environ, HOME=os.path.join(root,"home"), XDG_CONFIG_HOME=os.path.join(root,"cfg"),
             XDG_DATA_HOME=os.path.join(root,"data"), XDG_CACHE_HOME=os.path.join(root,"cache"),
             XDG_RUNTIME_DIR=root, DISPLAY=":192")
    srv=subprocess.Popen(["/home/t3code/.t3/projects/t3-rust/target/release/workbench","serve",
                          "--data-dir",sdata,"--listen",f"127.0.0.1:{port}"],
                         env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    ok=False
    for _ in range(60):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=1); ok=True; break
        except Exception: time.sleep(0.25)
    print(f"  server up: {ok} on port {port}")
    dsk=subprocess.Popen([desktop_bin,"--data-dir",ddata,"--url",f"http://127.0.0.1:{port}"],
                         env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(6)
    sp=tree_pids(srv.pid); dp=tree_pids(dsk.pid)
    s_pss=pss_mb(sp); d_pss=pss_mb(dp)
    print(f"{tag}: server {s_pss:.1f} MB ({len(sp)} procs) + desktop {d_pss:.1f} MB ({len(dp)} procs) = COMBINED {s_pss+d_pss:.1f} MB")
    for p in (dsk,srv):
        try: os.killpg(p.pid,15); p.wait(timeout=10)
        except Exception:
            try: os.killpg(p.pid,9)
            except Exception: pass
    shutil.rmtree(root, ignore_errors=True)
run("/tmp/step1-target/release/workbench-desktop","software 0.34 combined")
run("/home/t3code/.t3/projects/t3-rust/target/release/workbench-desktop","glow 0.33 combined")
