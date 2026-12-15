"""One serial store run in a fresh process. KRS takes a frozen sid,tid sample."""

import argparse
import csv
import hashlib
import json
import resource
import sys
import time
from collections import Counter
from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory

from followthemoney import Dataset

from nomenklatura import Judgement, Resolver, duck
from nomenklatura.blocker.index import Index
from nomenklatura.db import make_session
from nomenklatura.matching import DefaultAlgorithm
from nomenklatura.resolver import NativeLinker
from nomenklatura.store.duckdb_batch import DuckDBBatchStore
from nomenklatura.store.redb import RedbStore, build_from_relation


def run(args, root, stack):
    db = stack.enter_context(duck.connect(root / "input.db", memory_mb=96, threads=1))
    report = Counter()
    digest = hashlib.sha256()

    def view(table, linker):
        scope = Dataset.make({"name": "bench"})
        for (ds,) in db.execute(f"SELECT DISTINCT dataset FROM {table}").fetchall():
            scope.children.add(Dataset.make({"name": ds}))
        start = time.perf_counter()
        if args.backend == "redb":
            path = root / (table + ".redb")
            build_from_relation(path, db, table, pool=linker.pool)
            store = RedbStore(scope, linker, path)
        else:
            store = DuckDBBatchStore(scope, linker, db, table)
        stack.callback(store.close)
        v = store.default_view()
        report["build_s"] += time.perf_counter() - start
        return v

    def phase(name):
        now = time.perf_counter()
        report[name] += now - phase.last
        phase.last = now

    config = DefaultAlgorithm.default_config()
    if args.replay:
        src = args.replay
        db.execute(
            "ATTACH '"
            + str(src.resolve() / "source.duckdb").replace("'", "''")
            + "' AS raw (READ_ONLY)"
        )
        db.execute(
            "CREATE VIEW subjects AS SELECT * REPLACE (first_seen::TIMESTAMP AS first_seen, last_seen::TIMESTAMP AS last_seen) FROM raw.statements WHERE NOT external"
        )
        session = make_session("sqlite:///:memory:")
        stack.callback(session.close)
        resolver = Resolver(session, create=True)
        resolver.load_into_memory()
        v = view("subjects", resolver.linker)
        with (src / "clusters.csv").open() as fh:
            clusters = dict(csv.reader(fh))
        queue = db.execute(
            "SELECT * FROM read_parquet(?) ORDER BY 3 LIMIT ?",
            [str(src / "global.parquet"), args.limit],
        ).fetchall()
        phase.last = time.perf_counter()
        for a, b, n in queue:
            x, y = map(resolver.linker.get_canonical, (a, b))
            if x == y or not resolver.linker.check_candidate(x, y):
                report["skips"] += 1
                phase("resolve_s")
                continue
            phase("resolve_s")
            if hasattr(v, "get_entities_aligned"):
                left, right = v.get_entities_aligned([x, y])
            else:
                left, right = v.get_entity(x), v.get_entity(y)
            phase("lookup_s")
            if not left or not right or not left.schema.can_match(right.schema):
                report["ineligible"] += 1
                continue
            score = DefaultAlgorithm.compare(left, right, config).score
            phase("score_s")
            report["calls"] += 1
            merge = score >= 0.01 and clusters.get(a, a) == clusters.get(b, b)
            digest.update(json.dumps([n, score, merge]).encode())
            if merge:
                canonical = resolver.decide(
                    x, y, Judgement.POSITIVE, score=score, user="offline"
                )
                v.store.update(canonical.id)
                report["merges"] += 1
            phase("decision_s")
    else:
        db.read_csv(str(args.pairs), all_varchar=True).create_view("pairs")
        for table, col, path in [
            ("subjects", "sid", args.subjects),
            ("targets", "tid", args.targets),
        ]:
            db.read_parquet(str(path)).create_view("raw_" + table)
            db.execute(
                f"CREATE TABLE {table} AS SELECT * FROM raw_{table} WHERE entity_id IN (SELECT {col} FROM pairs)"
            )
            if table == "targets":
                # Keep the owners of inbound references, so expansion does real work.
                db.execute(
                    "CREATE TABLE owners AS SELECT DISTINCT entity_id FROM raw_targets WHERE value IN (SELECT tid FROM pairs) AND entity_id NOT IN (SELECT tid FROM pairs)"
                )
                db.execute(
                    "INSERT INTO targets SELECT * FROM raw_targets WHERE entity_id IN (SELECT entity_id FROM owners)"
                )
        subject = view("subjects", NativeLinker())
        target = view("targets", NativeLinker())
        idx = Index(target, root / "index", {"memory": 128})
        stack.callback(idx.close)
        phase.last = time.perf_counter()
        idx.build()
        phase("index_s")
        subjects = {e.id: e for e in subject.entities() if e.schema.matchable}
        report["eligible"] = len(subjects)
        phase("scan_s")
        for key, matches in idx.match_entities(subjects.values()):
            phase("retrieval_s")
            report["returned"] += 1
            ids = [k.id for k, _ in matches]
            e = subjects[key.id]
            hits = (
                target.get_entities_aligned(ids)
                if hasattr(target, "get_entities_aligned")
                else [target.get_entity(k) for k in ids]
            )
            phase("lookup_s")
            for m in hits:
                if m is None or not e.schema.can_match(m.schema):
                    continue
                score = DefaultAlgorithm.compare(e, m, config).score
                report["calls"] += 1
                digest.update(json.dumps([key.id, m.id, score]).encode())
                phase("score_s")
                if score >= 0.5:
                    report["expanded"] += 1
                    report["edges"] += sum(1 for _ in target.get_adjacent(m))
                phase("expansion_s")
        phase("retrieval_s")
    return dict(
        report,
        backend=args.backend,
        digest=digest.hexdigest(),
        disk_bytes=sum(p.stat().st_size for p in root.rglob("*") if p.is_file()),
    )


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("backend", choices=["redb", "duckdb"])
    ap.add_argument("--replay", type=Path)
    ap.add_argument("--limit", type=int, default=100)
    for name in ["pairs", "subjects", "targets"]:
        ap.add_argument("--" + name, type=Path)
    args = ap.parse_args()
    if not args.replay and not all((args.pairs, args.subjects, args.targets)):
        ap.error("provide --replay or --pairs, --subjects and --targets")
    start = time.perf_counter()
    cpu = time.process_time()
    with TemporaryDirectory() as tmp, ExitStack() as stack:
        output = run(args, Path(tmp), stack)
    print(
        json.dumps(
            dict(
                output,
                wall_s=time.perf_counter() - start,
                cpu_s=time.process_time() - cpu,
                peak_mib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                / (1024**2 if sys.platform == "darwin" else 1024),
            )
        )
    )
