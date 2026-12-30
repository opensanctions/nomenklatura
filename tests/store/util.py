from collections.abc import Iterable
from pathlib import Path

import duckdb
from followthemoney import Statement

from nomenklatura import duck
from nomenklatura.store.redb import build_from_files

STATEMENT_DDL = ", ".join(
    f'"{name}" {type_}' for name, type_ in duck.STATEMENT_COLUMNS.items()
)


def write_statement_files(
    directory: Path, statements: Iterable[Statement]
) -> list[tuple[str, Path]]:
    """Write one statement parquet file per dataset, keeping the given order."""
    directory.mkdir(parents=True, exist_ok=True)
    rows = [
        (
            n,
            s.id or s.generate_key(),
            s.entity_id,
            s.schema,
            s.prop,
            s.value,
            s.dataset,
            s.lang,
            s.original_value,
            s.origin,
            s.external,
            s.first_seen,
            s.last_seen,
        )
        for n, s in enumerate(statements)
    ]
    files: list[tuple[str, Path]] = []
    with duckdb.connect() as conn:
        conn.execute(f"CREATE TABLE statements (seq INTEGER, {STATEMENT_DDL})")
        if rows:
            marks = ", ".join("?" * len(rows[0]))
            conn.executemany(f"INSERT INTO statements VALUES ({marks})", rows)
        for dataset in dict.fromkeys(row[6] for row in rows):
            path = directory / f"{dataset}.parquet"
            conn.execute(
                "COPY (SELECT * EXCLUDE (seq) FROM statements WHERE dataset = ? "
                "ORDER BY seq) TO ? (FORMAT PARQUET, COMPRESSION zstd)",
                [dataset, str(path)],
            )
            files.append((dataset, path))
    return files


def build(path: Path, statements: Iterable[Statement], external: bool = True) -> None:
    """Build a redb store from statements, one input file per dataset."""
    files = write_statement_files(path.with_suffix(".input"), statements)
    build_from_files(path, files, external=external)
