#!/usr/bin/env python3
"""Compare vg-bench runs of a baseline and a new build made on the same machine.

    bench-compare.py --base base-1.json base-2.json ... --new new-1.json new-2.json ...
                     [--threshold 1.10] [--title TEXT] [--summary FILE]
    bench-compare.py --self-test

Each file is `vg-bench run --json` output (smaller is better). The best (smallest) value over the
rounds stands for a build, so a burst of noise in one round does not count. Exits 1 when a metric
is above threshold x baseline, or when a baseline metric is missing from the new build.
"""
import argparse
import json
import math
import sys


def best(runs):
    """Smallest value of each metric over the runs: {name: (value, unit)}."""
    out = {}
    for run in runs:
        for m in run:
            v = float(m["value"])
            if not math.isfinite(v):
                raise ValueError(f"{m['name']}: {v} is not a number")
            if m["name"] not in out or v < out[m["name"]][0]:
                out[m["name"]] = (v, m["unit"])
    return out


def compare(base, new, threshold):
    """Markdown table rows and the names of the failing metrics."""
    rows, bad = [], []
    for name, (b, unit) in base.items():
        if name not in new:
            rows.append(f"| {name} | {b:.3f} {unit} | missing | | :x: |")
            bad.append(name)
            continue
        n = new[name][0]
        ratio = n / b if b > 0 else (1.0 if n <= 0 else math.inf)
        worse = ratio > threshold
        if worse:
            bad.append(name)
        rows.append(
            f"| {name} | {b:.3f} {unit} | {n:.3f} {unit} | {ratio:.2f}x | {':x:' if worse else 'ok'} |"
        )
    for name, (n, unit) in new.items():
        if name not in base:
            rows.append(f"| {name} | new | {n:.3f} {unit} | | ok |")
    return rows, bad


def self_test():
    def run(**kw):
        return [{"name": k, "unit": "s", "value": v} for k, v in kw.items()]

    base = best([run(a=1.0, b=5.0), run(a=3.0, b=4.0)])
    assert base == {"a": (1.0, "s"), "b": (4.0, "s")}
    assert compare(base, best([run(a=1.09, b=4.0)]), 1.1)[1] == []
    assert compare(base, best([run(a=1.2, b=4.0)]), 1.1)[1] == ["a"]
    # One noisy round is not a regression; a metric that disappeared is.
    assert compare(base, best([run(a=9.0, b=4.0), run(a=1.0, b=9.0)]), 1.1)[1] == []
    assert compare(base, best([run(a=1.0)]), 1.1)[1] == ["b"]
    assert compare(base, best([run(a=1.0, b=4.0, c=1.0)]), 1.1)[1] == []
    print("self-test ok")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--base", nargs="+")
    p.add_argument("--new", nargs="+")
    p.add_argument("--threshold", type=float, default=1.10)
    p.add_argument("--title", default="the baseline build")
    p.add_argument("--summary")
    p.add_argument("--self-test", action="store_true")
    a = p.parse_args()
    if a.self_test:
        return self_test()
    if not a.base or not a.new:
        p.error("--base and --new are required")

    def load(paths):
        runs = []
        for path in paths:
            with open(path, encoding="utf-8") as f:
                runs.append(json.load(f))
        return best(runs)

    base = load(a.base)
    if not base:
        sys.exit("the baseline has no metrics")
    rows, bad = compare(base, load(a.new), a.threshold)
    table = "\n".join(
        ["| metric | baseline | this build | ratio | |", "|---|---|---|---|---|", *rows]
    )
    print(f"Against {a.title}:\n{table}")
    if a.summary:
        with open(a.summary, "a", encoding="utf-8") as f:
            f.write(f"### Benchmark against {a.title}\n\n{table}\n\n")
    if bad:
        limit = f"{(a.threshold - 1) * 100:.0f}%"
        print(f"::error::regression over {limit}: {', '.join(bad)}")
        sys.exit(1)


if __name__ == "__main__":
    main()
