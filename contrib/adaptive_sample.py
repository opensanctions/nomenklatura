"""Generate degraded KRS names and run the NK baseline on a private index copy."""

import csv
import logging
import random
import re
import shutil
from argparse import ArgumentParser
from pathlib import Path

import duckdb
from followthemoney import Dataset, StatementEntity

from nomenklatura.blocker.index import Index

# Keep legal endings apart so that negative controls really change the name stem.
ENDING = re.compile(
    r"\s+(SPÓŁKA Z OGRANICZONĄ ODPOWIEDZIALNOŚCIĄ|SPÓŁKA AKCYJNA|SPÓŁKA JAWNA|"
    r"SPÓŁKA KOMANDYTOWA)(?: W LIKWIDACJI)?$",
    re.IGNORECASE,
)


def corrupt(name: str, mode: str, rng: random.Random) -> str | None:
    match = ENDING.search(name)
    stem = name[: match.start()] if match else name
    suffix = name[len(stem) :]
    words = list(re.finditer(r"[^\W\d_]+", stem))
    if mode == "suffix":
        if not match:
            return None
        return (
            stem
            + " "
            + {
                "SPÓŁKA Z OGRANICZONĄ ODPOWIEDZIALNOŚCIĄ": "Sp. z o.o.",
                "SPÓŁKA AKCYJNA": "S.A.",
                "SPÓŁKA JAWNA": "Sp. j.",
                "SPÓŁKA KOMANDYTOWA": "Sp. k.",
            }[match[1].upper()]
        )
    choices = [w for w in words if len(w[0]) >= 3]
    if not choices or (mode == "drop" and len(choices) < 2):
        return None
    w = rng.choice(choices)
    replacement = ""
    if mode == "initial":
        replacement = w[0][0] + "."
    elif mode == "typo":
        # Delete an interior letter so that even a repeated-letter name changes.
        i = rng.randrange(1, len(w[0]) - 1)
        replacement = w[0][:i] + w[0][i + 1 :]
    return (stem[: w.start()] + replacement + stem[w.end() :] + suffix).strip()


def main() -> None:
    ap = ArgumentParser(description=__doc__)
    ap.add_argument("registry", type=Path)
    ap.add_argument("krs_run", type=Path)
    ap.add_argument("output", type=Path)
    args = ap.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    logging.basicConfig(level=logging.INFO)
    rng = random.Random(20261215)
    modes = ["suffix", "initial", "typo", "drop"] * 2500
    rng.shuffle(modes)
    entities = []
    dataset = Dataset.make({"name": "krs_synthetic"})
    with (
        duckdb.connect() as con,
        (args.output / "sample.csv").open("w", newline="") as fh,
    ):
        con.execute("SET threads=3")
        con.execute("SET memory_limit='2GB'")
        names = con.execute(
            """
            SELECT entity_id, min(value) FROM read_parquet(?)
            WHERE schema='Company' AND prop='name' AND NOT external
            GROUP BY entity_id ORDER BY md5('krs-20261215-' || entity_id)
        """,
            [str(args.registry)],
        )
        writer = csv.writer(fh)
        writer.writerow(["sid", "tid", "mode", "original", "query"])
        while modes:
            row = names.fetchone()
            if row is None:
                raise RuntimeError("Not enough eligible companies")
            tid, name = row
            query = corrupt(name, modes[-1], rng)
            if not query or query == name:
                continue
            sid = f"synthetic-{len(entities):05d}"
            writer.writerow([sid, tid, modes.pop(), name, query])
            entities.append(
                StatementEntity.from_data(
                    dataset,
                    {"schema": "Company", "id": sid, "properties": {"name": [query]}},
                )
            )
    shutil.copyfile(args.krs_run / "index.duckdb", args.output / "index.duckdb")
    idx = Index(None, args.output, {"memory": 3000, "max_candidates": 200})
    try:
        idx.con.execute("SET threads=3")
        with (args.output / "baseline.csv").open("w", newline="") as fh:
            writer = csv.writer(fh)
            writer.writerow(["sid", "tid", "pos", "score"])
            for subject, candidates in idx.match_entities(entities):
                for pos, (target, score) in enumerate(candidates, 1):
                    writer.writerow([subject.id, target.id, pos, score])
    finally:
        idx.close()


if __name__ == "__main__":
    main()
