"""Measure nonredundant supported links at fixed scoring and review budgets."""

import argparse
import csv
import json
from collections import Counter
from pathlib import Path


def summarize(rows, budget):
    parent = {}
    seen = set()
    counts = Counter()

    def root(key):
        while key in parent:
            key = parent[key]
        return key

    for r in rows[:budget]:
        a, b = r["left_id"], r["right_id"]
        seen.update((a, b))
        name = r["shared_name"] == "True"
        identifier = bool(r["shared_identifier_fields"])
        dob = r["full_dob"]
        counts["conflicts"] += dob == "conflict"
        counts["addresses"] += r["address_pair"] == "True"
        counts["city_only"] += r["same_city_only"] == "True"
        counts["identifier_only"] += identifier and not name
        counts["historical_negative"] += r["history"] == "negative"
        counts["sparse"] += r["sparse"] == "True"
        if name and (identifier or dob == "same") and dob != "conflict":
            counts["supported"] += 1
            x, y = root(a), root(b)
            if x != y:
                parent[x] = y
                counts["merges"] += 1
    components = Counter(root(k) for k in seen)
    return dict(
        counts,
        endpoints=len(seen),
        largest=max(components.values(), default=0),
        clusters=sum(c > 1 for c in components.values()),
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("audit", type=Path)
    args = parser.parse_args()
    with args.audit.open() as fh:
        rows = list(csv.DictReader(fh))
    suggestions = [r for r in rows if float(r["er_score"]) >= 0.01]
    review = sorted(
        suggestions,
        key=lambda r: (-float(r["er_score"]), r["left_id"], r["right_id"]),
    )
    # xref stops once it has enough suggestions. Ranking the entire run
    # for review can expose very different pairs at the same budget.
    for mode, items in (
        ("scored", rows),
        ("suggested", suggestions),
        ("review", review),
    ):
        for budget in (1000, 5000, 10000, 50000):
            print(
                json.dumps(
                    dict(
                        mode=mode,
                        budget=budget,
                        actual=min(len(items), budget),
                        **summarize(items, budget),
                    )
                )
            )
