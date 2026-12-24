#!/usr/bin/env python3
"""Compress/extract benchmark: doozip vs 7-Zip (zip, 7z) vs tar+zstd. Usage: bench.py DATA_DIR DOOZIP_BIN OUT_JSON"""
import json, os, shutil, statistics, subprocess, sys, time

DATA, DOOZIP, OUT = sys.argv[1], os.path.abspath(sys.argv[2]), sys.argv[3]
T = os.environ.get("THREADS", "4")
WORK = os.path.abspath(os.environ.get("WORK", "/home/user/bench_work"))
SETS = os.environ.get("SETS", "silesia,source,backup").split(",")
ONLY = os.environ.get("TOOLS")

def tools():
    return [
        # name, archive ext, compress cmd(dir, arc), extract cmd(arc, outdir)
        ("ZIP Deflate (7-Zip -mx5, multi-thread)", "zip",
         lambda d, a: f"7z a -bd -bso0 -tzip -mx5 -mmt={T} {a} {d}", lambda a, o: f"7z x -bd -bso0 -mmt={T} -o{o} {a}"),
        ("ZIP Deflate -6 (Info-ZIP, 1 thread)", "zip",
         lambda d, a: f"zip -q -r -6 {a} {d}", lambda a, o: f"7z x -bd -bso0 -mmt={T} -o{o} {a}"),
        ("7Z LZMA2 normal (7-Zip -mx5)", "7z",
         lambda d, a: f"7z a -bd -bso0 -t7z -mx5 -mmt={T} {a} {d}", lambda a, o: f"7z x -bd -bso0 -mmt={T} -o{o} {a}"),
        ("7Z LZMA2 ultra (7-Zip -mx9)", "7z",
         lambda d, a: f"7z a -bd -bso0 -t7z -mx9 -mmt={T} {a} {d}", lambda a, o: f"7z x -bd -bso0 -mmt={T} -o{o} {a}"),
        ("tar + zstd -3", "tar.zst",
         lambda d, a: f"tar cf - {d} | zstd -q -T{T} -3 -o {a}", lambda a, o: f"mkdir -p {o} && zstd -q -d -c {a} | tar xf - -C {o}"),
        ("tar + zstd -19 --long", "tar.zst",
         lambda d, a: f"tar cf - {d} | zstd -q -T{T} -19 --long=27 -o {a}", lambda a, o: f"mkdir -p {o} && zstd -q -d --long=27 -c {a} | tar xf - -C {o}"),
        ("doozip fast --no-dedup", "doz",
         lambda d, a: f"{DOOZIP} c {a} {d} -m fast --no-dedup -T {T}", lambda a, o: f"{DOOZIP} x {a} -o {o} -T {T}"),
        ("doozip fast", "doz",
         lambda d, a: f"{DOOZIP} c {a} {d} -m fast -T {T}", lambda a, o: f"{DOOZIP} x {a} -o {o} -T {T}"),
        ("doozip normal", "doz",
         lambda d, a: f"{DOOZIP} c {a} {d} -m normal -T {T}", lambda a, o: f"{DOOZIP} x {a} -o {o} -T {T}"),
        ("doozip max", "doz",
         lambda d, a: f"{DOOZIP} c {a} {d} -m max -T {T}", lambda a, o: f"{DOOZIP} x {a} -o {o} -T {T}"),
    ]

def timed(cmd, cwd):
    t = time.perf_counter()
    subprocess.run(cmd, shell=True, cwd=cwd, check=True, stderr=subprocess.DEVNULL)
    return time.perf_counter() - t

def measure(cmd, cwd, before=None):
    runs = []
    for i in range(3):
        if before: before()
        runs.append(timed(cmd, cwd))
        if runs[0] > 10: break
    return statistics.median(runs), runs

results = []
for ds in SETS:
    src_parent = os.path.abspath(DATA)
    size_in = int(subprocess.check_output(["du", "-sb", os.path.join(src_parent, ds)]).split()[0])
    nfiles = int(subprocess.check_output(f"find {os.path.join(src_parent, ds)} -type f | wc -l", shell=True))
    for name, ext, comp, ext_cmd in tools():
        if ONLY and name not in ONLY.split(";"): continue
        shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
        arc = os.path.join(WORK, f"{ds}.{ext}")
        out = os.path.join(WORK, "out")
        rm_arc = lambda: os.path.exists(arc) and os.remove(arc)
        ct, cruns = measure(comp(ds, arc), src_parent, rm_arc)
        size = os.path.getsize(arc)
        rm_out = lambda: shutil.rmtree(out, ignore_errors=True)
        dt, druns = measure(ext_cmd(arc, out), WORK, rm_out)
        ok = subprocess.run(["diff", "-r", "--no-dereference", "-q", os.path.join(src_parent, ds), os.path.join(out, ds)],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
        r = dict(dataset=ds, files=nfiles, input=size_in, tool=name, size=size, ratio=size / size_in,
                 compress_s=round(ct, 3), extract_s=round(dt, 3), compress_runs=[round(x, 3) for x in cruns],
                 extract_runs=[round(x, 3) for x in druns], identical=ok)
        results.append(r)
        print(json.dumps(r, ensure_ascii=False), flush=True)
        json.dump(results, open(OUT, "w"), ensure_ascii=False, indent=1)
shutil.rmtree(WORK, ignore_errors=True)
