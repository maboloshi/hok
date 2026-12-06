"""Benchmark shim implementations.

Measures execution time of whoami.exe (console app) launched through
various shim implementations: mean, median, min, and overhead vs direct
execution, plus the on-disk size.

Usage:
    python scripts/benchmark_shims.py

Preparation:
    - Build hok-shim: cargo build -p hok-shim --release
    - The Scoop reference shims are read from the sibling checkout
      (`../Scoop/supporting/shims/...`); entries are skipped when absent.
      Override the roots with SCOOP_SHIMS and SHIM_TEST when the checkout is
      not a direct sibling (e.g. inside `.agents/worktrees/<name>`).
    - Optional: set HOK_SHIM_PREV to an older hok-shim.exe to include it.
"""
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

WHOAMI = r"C:\Windows\System32\whoami.exe"
HOK_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCOOP_SHIMS = os.environ.get(
    "SCOOP_SHIMS", os.path.join(HOK_ROOT, "..", "Scoop", "supporting", "shims")
)
SHIM_TEST = os.environ.get("SHIM_TEST", os.path.join(HOK_ROOT, "shim_test"))

SHIMS = {
    "Direct": None,
    "hok-shim": os.path.join(HOK_ROOT, "target", "release", "hok-shim.exe"),
    # Scoop develop's bundled template (0.6.1), and the deprecated lanes.
    "Scoop 0.6.1": os.path.join(SCOOP_SHIMS, "x64", "shim.exe"),
    "kiennq 3.1.2": os.path.join(SCOOP_SHIMS, "kiennq", "shim.exe"),
    "scoopcs 1.1.0": os.path.join(SCOOP_SHIMS, "scoopcs", "shim.exe"),
    "shim 71": os.path.join(SCOOP_SHIMS, "71", "shim.exe"),
    "Rust 0.1.1": os.path.join(SHIM_TEST, "Rust_Shim_v0.1.1", "shim.exe"),
    "Zig 0.1.2": os.path.join(SHIM_TEST, "Zig_Shim_v0.1.2", "shim.exe"),
    "C++ 0.1.1": os.path.join(SHIM_TEST, "C++_Shim_v0.1.1", "shim.exe"),
    "C# 0.1.1": os.path.join(SHIM_TEST, "C#_Shim_v0.1.1", "shim.exe"),
}
PREV = os.environ.get("HOK_SHIM_PREV")
if PREV:
    SHIMS["hok-shim prev"] = PREV

RUNS = 80
WARMUP = 8


def run(cmd):
    start = time.perf_counter()
    # DEVNULL instead of pipes: the shim's job is process creation, and pipe
    # setup on the parent side would add noise to every sample alike.
    subprocess.run(
        cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10
    )
    return (time.perf_counter() - start) * 1000


def prepare(path):
    """Return the executable to time, plus a cleanup callback."""
    if path is None:
        return WHOAMI, lambda: None
    tmp = tempfile.mkdtemp(prefix="shim_")
    shutil.copy(path, os.path.join(tmp, "test.exe"))
    with open(os.path.join(tmp, "test.shim"), "w", encoding="utf-8") as f:
        f.write(f"path = {WHOAMI}\n")
    return os.path.join(tmp, "test.exe"), lambda: shutil.rmtree(tmp, ignore_errors=True)


# Prepare every probe up front so file copies / AV scans do not land inside
# the measurement window, then interleave the samples round-robin: wall-clock
# drift (defender scans, scheduler wake-ups) hits every implementation alike.
executables = {}
cleanups = []
for name, path in SHIMS.items():
    if path is not None and not os.path.exists(path):
        print(f"{name:>14}: SKIPPED (not found: {path})")
        continue
    exe, cleanup = prepare(path)
    executables[name] = exe
    cleanups.append(cleanup)

order = list(executables)
samples = {name: [] for name in order}

for name in order:
    for _ in range(WARMUP):
        try:
            run(executables[name])
        except Exception:
            pass

for _ in range(RUNS):
    for name in order:
        try:
            samples[name].append(run(executables[name]))
        except Exception as e:
            sys.stderr.write(f"ERROR {name}: {e}\n")

for cleanup in cleanups:
    cleanup()

results = {}
for name in order:
    times = samples[name]
    if not times:
        continue
    results[name] = (statistics.mean(times), statistics.median(times), min(times))
    avg, med, mn = results[name]
    print(f"{name:>14}: avg={avg:7.1f}  median={med:7.1f}  min={mn:6.1f} ms")

base = results["Direct"][1]
print()
print(f"{'Name':>14} | {'median':>7} | {'avg':>7} | {'min':>7} | {'overhead':>9} | {'size':>7}")
print("-" * 70)
for name in SHIMS:
    if name not in results:
        continue
    avg, med, mn = results[name]
    if name == "Direct":
        size = "—"
    else:
        size = f"{os.path.getsize(SHIMS[name]) / 1024:.1f} KB"
    overhead = "—" if name == "Direct" else f"+{med - base:5.1f} ms"
    print(f"{name:>14} | {med:7.1f} | {avg:7.1f} | {mn:7.1f} | {overhead:>9} | {size:>7}")
