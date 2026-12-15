"""Generate xref candidates from a blocker database with filtered term_frequencies."""

import csv
from argparse import ArgumentParser
from collections.abc import Iterator
from itertools import groupby
from operator import itemgetter
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter

import duckdb

from nomenklatura._core import PostingIndex


def subjects(
    conn: duckdb.DuckDBPyConnection,
) -> Iterator[tuple[str, list[tuple[str, str, float]]]]:
    # Keep one entity's terms together across DuckDB fetch boundaries.
    result = conn.execute(
        "SELECT id, field, token, weight FROM term_frequencies ORDER BY id"
    )
    rows = (
        row for batch in iter(lambda: result.fetchmany(50_000), []) for row in batch
    )
    for entity_id, group in groupby(rows, key=itemgetter(0)):
        yield entity_id, [(row[1], row[2], row[3]) for row in group]


def generate(conn: duckdb.DuckDBPyConnection, work: Path, output: Path) -> None:
    start = perf_counter()
    compatible = set(conn.execute('SELECT "left", "right" FROM schemata').fetchall())
    schemas = dict(
        conn.execute("SELECT DISTINCT id, schema FROM term_frequencies").fetchall()
    )
    path = work / "postings.redb"
    index = PostingIndex.create(path)
    terms = conn.execute("SELECT field, token, id, weight FROM term_frequencies")
    while batch := terms.fetchmany(50_000):
        index.add_batch(batch)
    index.close()
    print(
        f"Built postings for {len(schemas):,} entities in {perf_counter() - start:.2f}s",
        flush=True,
    )

    # Keep the entire distribution for review, including the lowest scores.
    pairs = work / "pairs.csv"
    index = PostingIndex.open(path)
    started = perf_counter()
    count = 0
    with pairs.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.writer(fh)
        writer.writerow(["left_id", "right_id", "score"])
        for left, fields in subjects(conn):
            schema = schemas[left]
            for right, score in index.candidates(left, fields):
                if (schema, schemas[right]) in compatible:
                    writer.writerow([left, right, score])
                    count += 1
    index.close()
    print(f"Generated {count:,} pairs in {perf_counter() - started:.2f}s", flush=True)
    conn.execute(
        """
        COPY (SELECT * FROM read_csv($src, header=true,
                  columns={'left_id':'VARCHAR', 'right_id':'VARCHAR', 'score':'DOUBLE'})
              ORDER BY score DESC, left_id, right_id)
        TO $dest (FORMAT PARQUET, COMPRESSION ZSTD)
    """,
        {"src": str(pairs), "dest": str(output)},
    )
    print(f"Wrote {output} in {perf_counter() - start:.2f}s total")


def main() -> None:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path)
    parser.add_argument("output", type=Path, help="Ranked pairs in Parquet format")
    args = parser.parse_args()
    if args.output.exists():
        parser.error("output already exists")
    with TemporaryDirectory() as directory:
        with duckdb.connect(str(args.database), read_only=True) as conn:
            conn.execute("SET temp_directory = ?", [str(Path(directory) / "spill")])
            conn.execute("SET memory_limit = '1GB'")
            conn.execute("SET threads = 2")
            generate(conn, Path(directory), args.output)


if __name__ == "__main__":
    main()
