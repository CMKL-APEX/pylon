#!/usr/bin/env python3
"""Summarises a condensed sweep-interval matrix: ROOT/sw<ns>/rep<n>/<scenario>."""
import re
import statistics as st
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(sys.argv[1])
SCEN = ["independent", "spinlock", "barrier", "pipes", "noisy"]


def guest(run, vm):
    p = run / f"guest{vm}.txt"
    t = p.read_text(errors="replace") if p.exists() else ""
    m = re.search(r"PYLONBENCH (\w+) result (.*)", t)
    return dict(kv.split("=") for kv in m.group(2).split()) if m else {}


def hist(run, name):
    """Merged cumulative buckets of both VMs: [(le, count)]."""
    p = run / "metrics.txt"
    if not p.exists():
        return []
    b = defaultdict(int)
    for m in re.finditer(rf'^{name}_bucket{{vm_id="\d+",le="([^"]+)"}} (\d+)', p.read_text(), re.M):
        le = float("inf") if m.group(1) == "+Inf" else float(m.group(1))
        b[le] += int(m.group(2))
    return sorted(b.items())


def pct(h, q):
    if not h or h[-1][1] == 0:
        return None
    n = h[-1][1] * q
    for le, c in h:
        if c >= n:
            return le
    return None


def engine(run):
    p = run / "engine.log"
    rows = []
    for line in p.read_text(errors="replace").splitlines() if p.exists() else []:
        if "ENGINE-STATS" not in line:
            continue
        kv = dict(x.split("=", 1) for x in line.split("ENGINE-STATS ")[1].split())
        q = {}
        for item in kv["quiet_ge_us"].split(","):
            e, v = item.split(":")
            q[int(e)] = float(v.split("%")[0])
        rows.append(dict(w=int(kv["window_us"]), active=int(kv["active"]),
                         inflight=int(kv["in_flight"]), sweeps=int(kv["sweeps"]),
                         poll=int(kv["poll_ns_avg"]), q=q))
    # The loads run from about 40 s after boot; keep windows while both are busy.
    busy = [r for r in rows if r["active"] > 0]
    return busy[2:-1] if len(busy) > 4 else busy


def mean(xs):
    xs = [x for x in xs if x is not None and x == x]  # drops NaN
    return st.mean(xs) if xs else None


def f(x, d=0):
    return "-" if x is None else f"{x:.{d}f}"


sweeps = sorted(int(p.name[2:]) for p in ROOT.glob("sw*"))
data = {}
for sw in sweeps:
    for sc in SCEN:
        runs = [r for r in (ROOT / f"sw{sw}").glob(f"rep*/{sc}") if (r / "result.txt").exists()]
        if not runs:
            continue
        d = {}
        d["n"] = len(runs)
        d["vm1"] = mean([float(guest(r, 1).get("ops_per_s", "nan")) for r in runs])
        d["vm2"] = mean([float(guest(r, 2).get("ops_per_s", "nan")) for r in runs])
        g1 = [guest(r, 1) for r in runs]
        for k in ("p50_us", "p99_us", "p999_us"):
            d[k] = mean([float(g[k]) for g in g1 if k in g])
        for name, key in (("pylon_vm_handoff_latency_microseconds", "ho"),
                          ("pylon_vm_wake_latency_microseconds", "wk"),
                          ("pylon_vm_park_latency_microseconds", "pk")):
            hs = [hist(r, name) for r in runs]
            d[key + "50"] = mean([pct(h, 0.5) for h in hs])
            d[key + "99"] = mean([pct(h, 0.99) for h in hs])
            d[key + "n"] = mean([h[-1][1] if h else None for h in hs])
        e = [w for r in runs for w in engine(r)]
        if e:
            d["act_s"] = mean([w["active"] * 1e6 / w["w"] for w in e])
            d["infl"] = mean([w["inflight"] * 100 / w["sweeps"] for w in e])
            for edge in (50, 100, 1000):
                d[f"q{edge}"] = mean([w["q"][edge] for w in e])
            d["poll"] = mean([w["poll"] for w in e])
        data[(sw, sc)] = d

print("## Engine activity (default sweep, 333 ns)\n")
print("| Scenario | Active sweeps/s | Sweeps in flight | Time quiet in stretches ≥50 µs | ≥100 µs | ≥1 ms | Sweep cost |")
print("|---|---|---|---|---|---|---|")
for sc in SCEN:
    d = data.get((sweeps[0], sc)) if sweeps else None
    if d and "act_s" in d:
        print(f"| {sc} | {f(d['act_s'])} | {f(d['infl'], 1)}% | {f(d['q50'], 1)}% | {f(d['q100'], 1)}% | {f(d['q1000'], 1)}% | {f(d['poll'])} ns |")

print("\n## Work per second against the 333 ns sweep (mean of both VMs)\n")
print("| Scenario | " + " | ".join(f"{s / 1000:g} µs" for s in sweeps) + " |")
print("|---|" + "---|" * len(sweeps))
for sc in SCEN:
    base = data.get((sweeps[0], sc))
    cells = []
    for sw in sweeps:
        d = data.get((sw, sc))
        if not d or not base or not base["vm1"] or not d["vm1"]:
            cells.append("-")
            continue
        r1, r2 = d["vm1"] / base["vm1"], d["vm2"] / base["vm2"]
        cells.append(f"{(r1 + r2) / 2 * 100:.1f}% (n={d['n']})")
    print(f"| {sc} | " + " | ".join(cells) + " |")

print("\n## noisy: VM 1 round trip, µs (p50 / p99 / p99.9)\n")
for sw in sweeps:
    d = data.get((sw, "noisy"))
    if d:
        print(f"- {sw / 1000:g} µs: {f(d['p50_us'], 1)} / {f(d['p99_us'], 1)} / {f(d['p999_us'], 1)}")

print("\n## pylond's histograms, µs (p50 / p99; count)\n")
print("| Scenario | Sweep | Handoff | Wake | Park |")
print("|---|---|---|---|---|")
for sc in SCEN:
    for sw in sweeps:
        d = data.get((sw, sc))
        if d:
            print(f"| {sc} | {sw / 1000:g} µs | {f(d['ho50'])} / {f(d['ho99'])}; {f(d['hon'])} | "
                  f"{f(d['wk50'])} / {f(d['wk99'])}; {f(d['wkn'])} | {f(d['pk50'])} / {f(d['pk99'])}; {f(d['pkn'])} |")
