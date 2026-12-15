"""Round-trip weighted DuckDB blocker terms through redb in batches."""

from argparse import ArgumentParser
from collections.abc import Iterator
from itertools import groupby
from operator import itemgetter
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter

import duckdb

from nomenklatura._core import PostingIndex

Term = tuple[str, str, str, float]


def terms(conn: duckdb.DuckDBPyConnection, batch_size: int) -> Iterator[Term]:
    result = conn.execute("SELECT * FROM sample ORDER BY field, token, id")
    while rows := result.fetchmany(batch_size):
        yield from rows


def benchmark(conn: duckdb.DuckDBPyConnection, path: Path, batch_size: int) -> None:
    start = perf_counter()
    index = PostingIndex.create(path)
    count = 0
    write = 0.0
    result = conn.execute("SELECT * FROM sample")
    while rows := result.fetchmany(batch_size):
        before = perf_counter()
        index.add_batch(rows)
        write += perf_counter() - before
        count += len(rows)
    index.close()
    if not count:
        raise ValueError("term_frequencies_all is empty")
    print(
        f"Built {count:,} rows in {perf_counter() - start:.4f}s "
        f"({write:.4f}s in add_batch), file: {path.stat().st_size:,} bytes",
        flush=True,
    )

    # Group across batch boundaries so even a common token is checked in full.
    index = PostingIndex.open(path)
    lookup = 0.0
    lists = 0
    verified = 0
    for key, group in groupby(terms(conn, batch_size), key=itemgetter(0, 1)):
        expected = [(row[2], row[3]) for row in group]
        before = perf_counter()
        actual = index.lookup(*key)
        lookup += perf_counter() - before
        if actual != expected:
            raise AssertionError(f"Different postings for {key!r}")
        verified += len(actual)
        lists += 1
    index.close()
    if verified != count:
        raise AssertionError(f"Verified {verified:,} of {count:,} rows")
    print(f"Verified {verified:,} rows across {lists:,} posting lists")
    print(
        f"Lookups: {lookup:.4f}s, total including verification: {perf_counter() - start:.4f}s"
    )


def main() -> None:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path, help="Existing blocker index.duckdb")
    size = parser.add_mutually_exclusive_group()
    size.add_argument("--limit", type=int, default=10_000)
    size.add_argument("--all", action="store_true", help="Use every term")
    parser.add_argument("--batch-size", type=int, default=50_000)
    args = parser.parse_args()
    if args.limit < 1 or args.batch_size < 1:
        parser.error("--limit and --batch-size must be positive")

    with TemporaryDirectory() as directory:
        with duckdb.connect(str(args.database), read_only=True) as conn:
            conn.execute("SET temp_directory = ?", [directory])
            conn.execute("SET memory_limit = '512MB'")
            conn.execute("SET threads = 2")
            query = "SELECT field, token, id, weight FROM term_frequencies_all"
            if args.all:
                conn.execute(f"CREATE TEMP VIEW sample AS {query}")
            else:
                # Fix the sample so both passes operate on exactly the same rows.
                conn.execute(
                    f"CREATE TEMP TABLE sample AS {query} LIMIT ?", [args.limit]
                )
            benchmark(conn, Path(directory) / "postings.redb", args.batch_size)


if __name__ == "__main__":
    main()
