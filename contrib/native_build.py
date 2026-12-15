"""Build the native blocker from unfiltered NK entries."""

import argparse
import csv
import json
import resource
from itertools import groupby
from operator import itemgetter
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter

import duckdb

from nomenklatura._core import BlockerIndex
from nomenklatura.blocker.index import batched


def batches(db, directory):
    # GROUP BY with list() holds all entities in memory. Spill the sort instead.
    flat = directory / "terms.csv"
    db.execute(
        """COPY (SELECT id,schema,field,token FROM entries ORDER BY id,schema)
        TO ? (FORMAT CSV,HEADER false)""",
        [str(flat)],
    )
    with flat.open(encoding="utf-8", newline="") as fh:
        groups = groupby(csv.reader(fh), itemgetter(0, 1))
        rows = (
            (key, schema, [(r[2], r[3]) for r in group])
            for (key, schema), group in groups
        )
        for batch in batched(rows, 5000):
            yield list(batch)


def build(source: Path, path: Path) -> None:
    start = perf_counter()
    with (
        TemporaryDirectory(dir=path.parent) as tmp,
        duckdb.connect(str(source), read_only=True) as db,
    ):
        db.execute(
            "SET threads=1; SET memory_limit='160MB'; SET max_temp_directory_size='3GB'"
        )
        compatibility = db.execute('SELECT "left","right" FROM schemata').fetchall()
        index = BlockerIndex.create(path, compatibility)
        db.execute("SET temp_directory=?", [str(Path(tmp) / "spill")])
        peak = 0
        count = 0
        try:
            for batch in batches(db, Path(tmp)):
                index.add_batch(batch)
                count += len(batch)
                peak = max(
                    peak,
                    sum(f.stat().st_size for f in path.parent.glob(".tmp*/stage.redb")),
                )
                if count % 100000 == 0:
                    print(count, round(perf_counter() - start, 2), flush=True)
            ingest = perf_counter()
            index.finalize()
            stats = index.stats()
        finally:
            index.close()
    print(
        json.dumps(
            dict(
                stats,
                load_seconds=ingest - start,
                total_seconds=perf_counter() - start,
                stage_bytes=peak,
                file_bytes=path.stat().st_size,
                rss=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
            )
        )
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    build(args.source, args.output)
