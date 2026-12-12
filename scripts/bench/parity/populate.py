import os, sys, time, json, sqlite3, subprocess, tempfile, shutil, socket, urllib.request
WB="/home/t3code/.t3/projects/t3-rust/target/release/workbench"
root="/tmp/popdata"; shutil.rmtree(root, ignore_errors=True); os.makedirs(root)
proj=os.path.join(root,"proj"); os.makedirs(proj)
open(os.path.join(proj,"README.md"),"w").write("# fixture\n")
def free_port():
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p
port=free_port()
env=dict(os.environ)
srv=subprocess.Popen([WB,"serve","--data-dir",root,"--listen",f"127.0.0.1:{port}"],
                     env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
for _ in range(80):
    try: urllib.request.urlopen(f"http://127.0.0.1:{port}/",timeout=1); break
    except Exception: time.sleep(0.25)
url=f"http://127.0.0.1:{port}"
ap=subprocess.run([WB,"add-project","--data-dir",root,"--url",url,proj],capture_output=True,text=True,env=env)
print("add-project:", ap.returncode, ap.stdout.strip()[:200], ap.stderr.strip()[:200])
pid=None
try: pid=json.loads(ap.stdout)["project"]["id"] if "project" in ap.stdout else json.loads(ap.stdout).get("id")
except Exception:
    import re
    m=re.search(r'"id":\s*(\d+)', ap.stdout); pid=int(m.group(1)) if m else None
print("project id:", pid)
nt=subprocess.run([WB,"new-thread","--data-dir",root,"--url",url,str(pid),"Markdown parity"],capture_output=True,text=True,env=env)
print("new-thread:", nt.returncode, nt.stdout.strip()[:200], nt.stderr.strip()[:200])
tid=None
import re
m=re.search(r'"id":\s*(\d+)', nt.stdout)
if m: tid=int(m.group(1))
print("thread id:", tid)
# stop server, seed transcript, restart
subprocess.run(["pkill","-f",f"workbench serve --data-dir {root}"]); time.sleep(1.5)
dbs=[f for f in os.listdir(root) if f.endswith(('.sqlite','.db','.sqlite3'))]
print("db files:", dbs)
db=os.path.join(root, dbs[0]) if dbs else None
if db and tid:
    con=sqlite3.connect(db); cur=con.cursor()
    print("tables:", [r[0] for r in cur.execute("SELECT name FROM sqlite_master WHERE type='table'")][:12])
    msgs=[
      ("user","# Heading one\n\nA paragraph with **bold**, *italic* and `inline code`.\n\n## Heading two\n\n- first item\n- second item with a [link](https://example.com)\n\n```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n"),
      ("assistant","### Table\n\n| col a | col b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\n1. ordered one\n2. ordered two\n\n> a quote line\n\nTrailing paragraph to exercise wrapping across a longer line of text that should wrap at the panel edge rather than overflow.\n"),
    ]
    for role,text in msgs:
        cur.execute("INSERT INTO messages (thread_id, role, text, created_at) VALUES (?,?,?,?)",
                    (tid, role, text, int(time.time())))
    con.commit(); con.close(); print("seeded", len(msgs), "messages")
srv=subprocess.Popen([WB,"serve","--data-dir",root,"--listen",f"127.0.0.1:{port}"],
                     env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
for _ in range(80):
    try: urllib.request.urlopen(url+"/",timeout=1); break
    except Exception: time.sleep(0.25)
print("server restarted on", url)
open("/tmp/popdata/url.txt","w").write(url)
