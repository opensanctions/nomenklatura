"""Compare entity and target records, ignoring traversal and property order."""

import argparse
import csv
import hashlib
import sys
from pathlib import Path

import orjson


def normalize(value):
    if isinstance(value, dict):
        return {key: normalize(v) for key, v in value.items()}
    if isinstance(value, list):
        return sorted(
            (normalize(v) for v in value),
            key=lambda v: orjson.dumps(v, option=orjson.OPT_SORT_KEYS),
        )
    return value


def records(path):
    if path.suffix == ".csv":
        csv.field_size_limit(sys.maxsize)
        with path.open(newline="") as fh:
            for row in csv.DictReader(fh):
                yield row["id"], row
    else:
        with path.open("rb") as fh:
            for line in fh:
                record = orjson.loads(line)
                yield record["id"], normalize(record)


def hashes(path):
    result = {}
    for key, record in records(path):
        if key in result:
            raise ValueError(f"duplicate {key} in {path}")
        result[key] = hashlib.blake2b(
            orjson.dumps(record, option=orjson.OPT_SORT_KEYS), digest_size=16
        ).digest()
    return result


def compare(first, second):
    a = hashes(first)
    b = hashes(second)
    changed = [key for key in a if key in b and a[key] != b[key]]
    missing = a.keys() - b.keys()
    added = b.keys() - a.keys()
    print(
        first.name,
        len(a),
        "missing",
        len(missing),
        "added",
        len(added),
        "changed",
        len(changed),
        changed[:3],
    )
    return not (missing or added or changed)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("first", type=Path)
    parser.add_argument("second", type=Path)
    args = parser.parse_args()
    checks = [
        compare(args.first / name, args.second / name)
        for name in ("entities.ftm.json", "targets.nested.json", "targets.simple.csv")
    ]
    sys.exit(0 if all(checks) else 1)
