#!/usr/bin/env python3
"""Calibrate RUSAGE_CHILDREN against sampled per-process CPU for one Anneal binary.

Usage: cpu_calibrate.py /abs/path/to/anneal. Prints per-step rusage CPU and a ps-sampled lower bound
(sum of the last sampled cumulative CPU of every process in the anneal tree).
"""
import sys, os, subprocess, time, resource
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
import workload
from run import BUILD_FILE, ANNEAL_FLAGS
from run import SCRATCH
import shutil
S=SCRATCH / 'cpucheck'; shutil.rmtree(S, ignore_errors=True); workload.generate(S/'ws')
(S/'ws/BUILD').write_text(BUILD_FILE)
env=dict(os.environ,CARGO_BUILD_JOBS='2',ANNEAL_STORE_DIR=str(S/'store'),XDG_CACHE_HOME=str(S/'xc'),XDG_CONFIG_HOME=str(S/'xg'))
subprocess.run(['cargo','generate-lockfile','--offline','-q'],cwd=S/'ws',env=env)
steps={s[0]:s[3] for s in workload.STEPS}
def tsec(t):
    m,s=t.split(':'); return int(m)*60+float(s)
for name in ['cold','leaf_edit','dep_edit','same_mtime']:
    if name!='cold': steps[name](S/'ws')
    c0=resource.getrusage(resource.RUSAGE_CHILDREN)
    p=subprocess.Popen([sys.argv[1],*ANNEAL_FLAGS],cwd=S/'ws',env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    seen={}
    while p.poll() is None:
        out=subprocess.run(['ps','-axwwo','pid=,ppid=,time=,command='],capture_output=True,text=True).stdout
        tab={}
        for l in out.splitlines():
            f=l.split(None,3)
            if len(f)==4: tab[int(f[0])]=f
        for pid,row in tab.items():
            q,chain=pid,[]
            while q in tab and q>1 and len(chain)<15: chain.append(q); q=int(tab[q][1])
            if p.pid in chain: seen[pid]=tsec(row[2])
        time.sleep(0.1)
    c1=resource.getrusage(resource.RUSAGE_CHILDREN)
    print(name,'rusage_children',round(c1.ru_utime+c1.ru_stime-c0.ru_utime-c0.ru_stime,2),'sampled_lower_bound',round(sum(seen.values()),2),'procs',len(seen),flush=True)
shutil.rmtree(S)
