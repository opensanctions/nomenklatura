"""Feed the redb store from a DuckDB relation in benchmarks."""

from pathlib import Path

from duckdb import DuckDBPyConnection

from nomenklatura import duck
from nomenklatura.store.redb import build_from_files


def build_from_relation(path: Path, conn: DuckDBPyConnection, relation: str) -> None:
    """Build a redb store from a statement relation.

    The store reads parquet files, one per dataset, so the relation is
    exported first. Benchmarks that start from a DuckDB table or view use
    this to keep comparing both stores on the same input."""
    duck.validate_statement_relation(conn, relation)
    inputs = path.with_suffix(".input")
    inputs.mkdir()
    files: list[tuple[str, Path]] = []
    datasets = conn.execute(f"SELECT DISTINCT dataset FROM {relation} ORDER BY 1")
    for n, (dataset,) in enumerate(datasets.fetchall()):
        source = inputs / f"{n}.parquet"
        conn.execute(
            f"COPY (SELECT * FROM {relation} WHERE dataset = ? ORDER BY entity_id) "
            "TO ? (FORMAT PARQUET, COMPRESSION zstd)",
            [dataset, str(source)],
        )
        files.append((dataset, source))
    build_from_files(path, files)
