"""Inspect xref suggestions against raw evidence in a packed replay store."""

import csv
import json
import sqlite3
from argparse import ArgumentParser
from collections import Counter, defaultdict
from pathlib import Path


def evidence(db, key):
    props = defaultdict(set)
    for (row,) in db.execute("SELECT payload FROM entities WHERE id=?", (key,)):
        prop, schema, value, dataset, *_ = json.loads(row)
        props["_schemas"].add(schema)
        props[prop].add(" ".join(value.casefold().split()))
        props["_sources"].add(dataset)
    return props


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("entities", type=Path)
    parser.add_argument("pairs", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--all", action="store_true", help="Include every pair regardless of judgement"
    )
    args = parser.parse_args()
    db = sqlite3.connect(args.entities.resolve().as_uri() + "?mode=ro", uri=True)
    identifiers = (
        "registrationNumber",
        "taxNumber",
        "passportNumber",
        "idNumber",
        "innCode",
        "ogrnCode",
        "imoNumber",
        "leiCode",
    )
    counts = Counter()
    with args.pairs.open() as src, args.output.open("x", newline="") as out:
        writer = csv.writer(out)
        writer.writerow(
            [
                "position",
                "left_id",
                "right_id",
                "left_name",
                "right_name",
                "history",
                "er_score",
                "shared_name",
                "shared_identifier_fields",
                "full_dob",
                "shared_address",
                "common_source",
                "address_pair",
                "same_city_only",
                "sparse",
            ]
        )
        for n, r in enumerate(csv.DictReader(src), 1):
            if not args.all and r["history"] != "unknown":
                continue
            a, b = (evidence(db, r[k]) for k in ("left_id", "right_id"))
            sparse = any(
                len(set(p) - {"id", "_schemas", "_sources"}) <= 2 for p in (a, b)
            )
            name = bool((a["name"] | a["alias"]) & (b["name"] | b["alias"]))
            shared = [k for k in identifiers if a[k] & b[k]]
            x, y = ({v for v in p["birthDate"] if len(v) == 10} for p in (a, b))
            dob = "missing" if not x or not y else "same" if x & y else "conflict"
            address = any(a[k] & b[k] for k in ("address", "full"))
            overlap = bool(a["_sources"] & b["_sources"])
            addresses = "Address" in (a["_schemas"] & b["_schemas"])
            city_only = (
                addresses
                and bool(a["city"] & b["city"])
                and all(
                    p["full"] == p["city"] and not (p["street"] or p["postalCode"])
                    for p in (a, b)
                )
            )
            counts["pairs"] += 1
            counts["address_pair"] += addresses
            counts["same_city_only"] += city_only
            counts["name"] += name
            counts["id"] += bool(shared)
            counts["name_and_id_or_dob"] += name and (bool(shared) or dob == "same")
            counts["name_and_dob_conflict"] += name and dob == "conflict"
            counts["name_and_address"] += name and address
            counts["no_common_source"] += not overlap
            writer.writerow(
                [
                    n,
                    r["left_id"],
                    r["right_id"],
                    min(a["name"], default=""),
                    min(b["name"], default=""),
                    r["history"],
                    r["score"],
                    name,
                    " ".join(shared),
                    dob,
                    address,
                    overlap,
                    addresses,
                    city_only,
                    sparse,
                ]
            )
    db.close()
    print(counts)


if __name__ == "__main__":
    main()
