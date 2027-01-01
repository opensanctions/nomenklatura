"""Compare redb and DuckDB on one dataset in a local statements database."""

import argparse
import hashlib
import json
import resource
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter

from followthemoney import Dataset

from contrib.redb_input import build_from_relation
from nomenklatura import duck
from nomenklatura.resolver import LiveLinker
from nomenklatura.store.duckdb_batch import DuckDBBatchStore
from nomenklatura.store.redb import RedbStore


def benchmark(source: Path, dataset: str, backend: str, work: Path) -> dict:
    db = duck.connect(work / "bench.duckdb", memory_mb=96, threads=1)
    db.execute("SET max_temp_directory_size='1GB'")
    db.execute(f"""ATTACH '{str(source).replace("'", "''")}' AS raw (READ_ONLY)""")
    db.table("raw.statements").filter(duckdb_filter(dataset)).create_view("input")
    scope = Dataset.make({"name": dataset})
    linker = LiveLinker()
    report = {"backend": backend, "dataset": dataset}
    path = work / "entities.redb"
    start = perf_counter()
    if backend == "redb":
        build_from_relation(path, db, "input")
        store = RedbStore(scope, linker, path)
    else:
        store = DuckDBBatchStore(scope, linker, db, "input")
    view = store.default_view()
    report["build_s"] = round(perf_counter() - start, 3)
    if backend == "redb":
        report["file_bytes"] = path.stat().st_size
    start = perf_counter()
    count = digest = 0
    for entity in view.entities():
        item = [entity.id, entity.schema.name, sorted(s.id for s in entity.statements)]
        digest ^= int.from_bytes(
            hashlib.blake2b(json.dumps(item).encode(), digest_size=16).digest(), "big"
        )
        count += 1
    report.update(
        scan_s=round(perf_counter() - start, 3), entities=count, digest=f"{digest:032x}"
    )
    ids = [
        row[0]
        for row in db.execute(
            "SELECT DISTINCT entity_id FROM input WHERE NOT external ORDER BY entity_id LIMIT 100"
        ).fetchall()
    ]
    start = perf_counter()
    entities = [view.get_entity(key) for key in ids]
    report["lookup_s"] = round(perf_counter() - start, 3)
    start = perf_counter()
    edges = sorted(
        (e.id, p.name, n.id)
        for e in entities
        if e is not None
        for p, n in view.get_adjacent(e)
    )
    report.update(
        adjacency_s=round(perf_counter() - start, 3),
        roots=len(ids),
        edges=len(edges),
        edge_digest=hashlib.sha256(json.dumps(edges).encode()).hexdigest()[:16],
    )
    store.close()
    db.close()
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    report["peak_mib"] = round(
        peak / (1024**2 if sys.platform == "darwin" else 1024), 1
    )
    return report


def duckdb_filter(dataset: str) -> str:
    return "dataset = '" + dataset.replace("'", "''") + "'"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("dataset")
    parser.add_argument("backend", choices=["duckdb", "redb"])
    args = parser.parse_args()
    with TemporaryDirectory() as work:
        print(
            json.dumps(benchmark(args.source, args.dataset, args.backend, Path(work)))
        )
