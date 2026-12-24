#!/usr/bin/env python3
"""Compare Doozip's memory estimate with measured peak RSS. Usage: memtest.py DOOZIP DATA_DIR"""
import os, re, resource, subprocess, sys
B, DATA = os.path.abspath(sys.argv[1]), sys.argv[2]
cases = [(ds, m, t, blk) for ds in ["silesia_x5", "silesia", "mooncompiler"] for m, t, blk in
         [("fast", 1, None), ("fast", 4, None), ("normal", 1, None), ("normal", 4, None), ("max", 1, None), ("max", 4, None), ("max", 4, 16)]]
if len(sys.argv) > 3: cases = [c for c in cases if c[0] in sys.argv[3].split(",")]
print("| data | mode | threads | block | estimate MiB | measured MiB | ratio |\n|---|---|---:|---:|---:|---:|---:|")
for ds, m, t, blk in cases:
    args = [B, "c", "/tmp/mt.doz", ds, "-m", m, "-T", str(t), "-v"] + (["--block", str(blk)] if blk else [])
    code = ("import resource,subprocess,sys;p=subprocess.run(sys.argv[1:],capture_output=True,text=True);"
            "print(p.stderr);print('MAXRSS',resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)")
    out = subprocess.run([sys.executable, "-c", code] + args, cwd=DATA, capture_output=True, text=True).stdout
    est = re.search(r"memory   : about ([\d.]+) (MiB|GiB)", out)
    estm = float(est.group(1)) * (1024 if est.group(2) == "GiB" else 1)
    blkm = re.search(r"block (\d+) MiB", out).group(1)
    rss = int(re.search(r"MAXRSS (\d+)", out).group(1)) / 1024
    print(f"| {ds} | {m} | {t} | {blkm} | {estm:.0f} | {rss:.0f} | {rss/estm:.2f} |", flush=True)
