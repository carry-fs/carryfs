#!/usr/bin/env python3
"""Compare the paired rounds that scripts/gcp-job.sh writes: DIR/base-N and DIR/carryfs-N."""

import csv
import math
from pathlib import Path
import statistics
import sys

HIGHER_IS_BETTER = ("MiB/s", "files/s", "entries/s")


def load(folder):
    with (folder / "results.tsv").open(newline="") as source:
        return {(row["label"], row["phase"], row["metric"], row["unit"]): float(row["value"])
                for row in csv.DictReader(source, delimiter="\t") if row["value"]}


def sign_test(wins, losses):
    """Two-sided probability of a split at least this uneven when nothing changed."""
    n = wins + losses
    tail = sum(math.comb(n, k) for k in range(max(wins, losses), n + 1)) / 2 ** n
    return min(1.0, 2 * tail)


def main():
    root = Path(sys.argv[1])
    pairs = [(load(root / f"base-{path.name[8:]}"), load(path)) for path in sorted(root.glob("carryfs-*"))]
    print("| Filesystem | Phase | Metric | Unit | Base | Candidate | Gain | Better in | p |")
    print("|---|---|---|---|---:|---:|---:|---:|---:|")
    for key in pairs[0][0]:
        both = [(base[key], new[key]) for base, new in pairs if base.get(key) and new.get(key)]
        if not both:
            continue
        better = key[3] in HIGHER_IS_BETTER
        gains = [(new / base if better else base / new) for base, new in both]
        wins, losses = sum(g > 1 for g in gains), sum(g < 1 for g in gains)
        base, new = (statistics.median(values) for values in zip(*both))
        print(f"| {' | '.join(key)} | {base:.4g} | {new:.4g} | {(statistics.median(gains) - 1) * 100:+.1f}% "
              f"| {wins}/{len(gains)} | {sign_test(wins, losses):.2f} |")


if __name__ == "__main__":
    main()
