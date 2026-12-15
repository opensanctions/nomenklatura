"""Measure directed retrieval from native_bench against known or synthetic links."""

import argparse
import csv
import json
from collections import Counter
from pathlib import Path


def summarize(links, matches):
    # Each query in the KRS fixtures has one expected target. Keep queries
    # without any matches in the denominator and ignore unlabelled subjects.
    truth = {
        row["sid"]: (row["tid"], row.get("mode", "real"))
        for row in links
        if row.get("method", "nk") == "nk"
    }
    if not truth:
        raise ValueError("No expected targets")
    ranks = {}
    for row in matches:
        subject = row["subject"]
        if subject in truth and row["target"] == truth[subject][0]:
            ranks[subject] = int(row["pos"])
    recovered = Counter(truth[s][1] for s, rank in ranks.items() if rank <= 10)
    return {
        "queries": len(truth),
        "hits": {k: sum(r <= k for r in ranks.values()) for k in (1, 5, 10, 50)},
        "mrr": sum(1 / r for r in ranks.values()) / len(truth),
        "top10_by_mode": recovered,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("links", type=Path)
    parser.add_argument("matches", type=Path)
    args = parser.parse_args()
    with args.links.open() as links, args.matches.open() as matches:
        print(json.dumps(summarize(csv.DictReader(links), csv.DictReader(matches))))
