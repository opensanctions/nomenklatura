"""Recount distinct corroborated links and inspect displaced xref pairs."""

import argparse
import csv
from collections import Counter
from pathlib import Path

# Restrict independent corroboration to the same fields as the earlier xref
# study. E.g. programId is reusable across unrelated subjects on a list.
IDENTIFIERS = {
    "registrationNumber",
    "taxNumber",
    "passportNumber",
    "idNumber",
    "innCode",
    "ogrnCode",
    "imoNumber",
    "leiCode",
}


def summarize(path, baseline):
    strict, expanded = {}, {}

    def root(parents, k):
        while k in parents:
            parents[k] = parents.get(parents[k], parents[k])
            k = parents[k]
        return k

    counts = Counter()
    ranks = {}
    with path.open() as fh:
        for i, row in enumerate(csv.DictReader(fh), 1):
            a, b = row["left"], row["right"]
            ranks[a, b] = i
            shared = bool(IDENTIFIERS.intersection(row["shared"].split()))
            conflict = row["dob"] == "conflict"
            counts["date_conflicts"] += conflict
            counts["disjoint_ids"] += bool(
                IDENTIFIERS.intersection(row["different"].split())
            )
            # This second check catches a blind spot of exact-name corroboration.
            alternate = (
                row["names"] == "0"
                and row["dob"] == "same"
                and "passportNumber" in row["shared"].split()
            )
            counts["passport_dob_without_name"] += alternate
            supported = (
                row["names"] == "1"
                and (shared or row["dob"] == "same")
                and not conflict
            )
            counts["supported"] += supported
            for parents, label, include in (
                (strict, "merges", supported),
                (expanded, "expanded", supported or alternate),
            ):
                if include:
                    left, right = root(parents, a), root(parents, b)
                    if left != right:
                        counts[label] += 1
                        parents[left] = right
            if i in (5000, 50000):
                print(path.stem, i, dict(counts))
    if baseline:
        for budget in (5000, 50000):

            def diff(a, b):
                return [
                    pair
                    for pair, r in a.items()
                    if r <= budget and b.get(pair, budget + 1) > budget
                ]

            for label, order, other in (
                ("gained", ranks, baseline),
                ("lost", baseline, ranks),
            ):
                pairs = diff(order, other)
                print(
                    label,
                    budget,
                    len(pairs),
                    [
                        (order[p], *p)
                        for p in (pairs[:2] + pairs[-2:] if len(pairs) > 4 else pairs)
                    ],
                )
    return ranks


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("variants", type=Path, nargs="+")
    args = parser.parse_args()
    base = summarize(args.baseline, None)
    for path in args.variants:
        summarize(path, base)
