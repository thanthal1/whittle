"""Compares the setups in a results file, each with the first one named.

Usage: compare.py results.jsonl setup...
"""
import json
import math
import statistics
import sys

MEASURES = {
    "light": ("Switch tabs, 3 open", statistics.mean),
    "heavy": ("Switch tabs, 20 open", statistics.mean),
    "worst": ("Slowest switch, 20 open", max),
    "opening": ("Open 20 tabs", sum),
    "second": ("Start Firefox after that", lambda v: v),
}


def t_quantile(p, df):
    """The value a Student t variable stays below with probability p. Integrated by steps."""
    scale = math.gamma((df + 1) / 2) / math.gamma(df / 2) / math.sqrt(df * math.pi)
    total, x, step = 0.5, 0.0, 0.0005
    while total < p:
        total += step * scale * (1 + (x + step / 2) ** 2 / df) ** (-(df + 1) / 2)
        x += step
    return x


runs = [json.loads(line) for line in open(sys.argv[1])]
setups = sys.argv[2:]
by_setup = {s: [r for r in runs if r["setup"] == s] for s in setups}
for setup, mine in by_setup.items():
    for failure in {r["failed"] for r in mine if "failed" in r}:
        print(f"{setup}: {sum(r.get('failed') == failure for r in mine)} of {len(mine)} stopped: {failure}")

first, *others = setups
# Many comparisons at once would make a lucky one likely, so each must clear a higher bar.
alpha = 0.05 / max(len(others) * len(MEASURES), 1)
for key, (name, boil_down) in MEASURES.items():
    source = "heavy" if key == "worst" else key
    values = {s: {r["round"]: boil_down(r[source]) for r in mine if source in r} for s, mine in by_setup.items()}
    print(f"\n{name}")
    for setup in setups:
        mine = values[setup]
        if not mine:
            print(f"  {setup:<12} no result")
            continue
        line = f"  {setup:<12}{statistics.median(mine.values()):8.2f} s"
        shared = sorted(mine.keys() & values[first].keys())
        if setup != first and shared:
            logs = [math.log(mine[n] / values[first][n]) for n in shared]
            middle = statistics.mean(logs)
            line += f"   {math.expm1(middle):+7.1%}"
            if len(logs) > 2:
                margin = t_quantile(1 - alpha / 2, len(logs) - 1) * statistics.stdev(logs) / math.sqrt(len(logs))
                low, high = math.expm1(middle - margin), math.expm1(middle + margin)
                sure = "" if low < 0 < high else "  sure"
                line += f"   ({low:+.0%} to {high:+.0%}){sure}"
        print(line)
if min(map(len, by_setup.values())) < 3:
    print("\nFewer than 3 rounds, so any of this could be chance.")
