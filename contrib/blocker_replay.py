"""Offline xref replay against a frozen pair file and disposable resolver."""

import csv
import json
import sqlite3
import tempfile
from argparse import ArgumentParser
from collections import Counter
from contextlib import ExitStack
from pathlib import Path
from time import perf_counter

import duckdb
import orjson
from followthemoney import Dataset, Statement

from nomenklatura import Judgement
from nomenklatura.db import make_session
from nomenklatura.matching import DedupeAlgorithm, DefaultAlgorithm, get_algorithm
from nomenklatura.resolver import Resolver
from nomenklatura.store.base import Store


def prepare(db, pairs, output):
    db.read_parquet(str(pairs)).create_view("edges")
    db.execute("""CREATE TEMP TABLE ordered AS
        SELECT left_id AS a,right_id AS b,row_number() OVER (ORDER BY score DESC,left_id,right_id) AS n
        FROM edges""")
    db.execute(
        "COPY (FROM ordered ORDER BY n) TO ? (FORMAT PARQUET)",
        [str(output / "global.parquet")],
    )
    db.execute(
        """COPY (WITH firsts AS (
        SELECT min(n) AS n FROM (SELECT a AS id,n FROM ordered UNION ALL SELECT b,n FROM ordered) GROUP BY id
        ) SELECT a,b,n FROM ordered LEFT JOIN (SELECT DISTINCT n,true AS fresh FROM firsts) USING(n)
        ORDER BY fresh DESC NULLS LAST,n) TO ? (FORMAT PARQUET)""",
        [str(output / "unseen.parquet")],
    )


def materialize(db, source, path):
    """Stream source groups to the chosen point-lookup index."""
    if path.exists():
        raise FileExistsError(path)
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        flat = Path(tmp) / "groups.csv"
        source_path = str(source).replace("'", "''")
        db.execute(f"ATTACH '{source_path}' AS raw (READ_ONLY)")
        db.execute("SET temp_directory=?", [str(Path(tmp) / "spill")])
        db.execute(
            """COPY (SELECT entity_id,to_json([prop,schema,value,dataset,lang,original_value,
            cast(first_seen AS VARCHAR),id,cast(last_seen AS VARCHAR),origin])
            FROM raw.statements WHERE NOT external ORDER BY entity_id,id)
            TO ? (FORMAT CSV,HEADER false)""",
            [str(flat)],
        )
        csv.field_size_limit(32 * 1024 * 1024)
        with flat.open(newline="") as fh:
            if path.suffix == ".redb":
                from nomenklatura.store.redb import build

                build(
                    path, (decode(raw, payload, raw) for raw, payload in csv.reader(fh))
                )
                return
            sql = sqlite3.connect(path)
            try:
                sql.execute("CREATE TABLE entities(id TEXT, payload TEXT)")
                sql.executemany("INSERT INTO entities VALUES (?,?)", csv.reader(fh))
                sql.execute("PRAGMA temp_store=FILE")
                sql.execute("CREATE INDEX lookup ON entities(id)")
                sql.commit()
            finally:
                sql.close()


def decode(raw, payload, canonical):
    prop, schema, value, ds, lang, original, first, stmt_id, last, origin = (
        orjson.loads(payload)
    )
    return Statement(
        raw,
        prop,
        schema,
        value,
        ds,
        lang,
        original,
        first,
        id=stmt_id,
        last_seen=last,
        origin=origin,
        canonical_id=canonical,
    )


class ReplayStore(Store):
    """Resolve clusters and references on every read from immutable raw statements."""

    def __init__(self, dataset, resolver, entities):
        super().__init__(dataset, resolver)
        self.entities = entities

    def get_entity(self, canonical):
        statements = []
        for raw in sorted(self.linker.get_referents(canonical) | {canonical}):
            for row in self.entities.execute(
                "SELECT payload FROM entities WHERE id=?", (raw,)
            ):
                statements.append(decode(raw, row[0], canonical))
        return self.assemble(statements)


def replay(db, queue, entities, labels, output, merge, limit, algorithm):
    with ExitStack() as stack:
        return _replay(
            stack, db, queue, entities, labels, output, merge, limit, algorithm
        )


def _replay(stack, db, queue, entities, labels, output, merge, limit, algorithm):
    start = perf_counter()
    session = make_session("sqlite:///:memory:")
    resolver = Resolver(session, create=True)
    resolver.load_into_memory()
    dataset = Dataset.make({"name": "replay"})
    stack.callback(session.close)
    if entities.suffix == ".redb":
        from nomenklatura.store.redb import RedbStore

        store = RedbStore(dataset, resolver.linker, entities)
        stack.callback(store.close)
    else:
        conn = sqlite3.connect(entities.resolve().as_uri() + "?mode=ro", uri=True)
        stack.callback(conn.close)
        store = ReplayStore(dataset, resolver.linker, conn)
    with (labels / "clusters.csv").open() as fh:
        clusters = {k: v for k, v in csv.reader(fh) if k != v}
    with (labels / "negative.csv").open() as fh:
        negatives = set(map(tuple, csv.reader(fh)))
    counts = Counter()
    reached = set()
    config = algorithm.default_config()
    if queue.suffix == ".csv":
        ranked = csv.reader(stack.enter_context(queue.open()))
        rows = ((a, b, n) for n, (a, b, _) in enumerate(ranked, 1))
    else:
        results = db.execute("FROM read_parquet(?)", [str(queue)])
        rows = (
            row for batch in iter(lambda: results.fetchmany(5000), []) for row in batch
        )
    with output.open("x", newline="") as fh:
        out = csv.writer(fh)
        out.writerow(["left_id", "right_id", "rank", "score", "history"])
        for a, b, n in rows:
            if counts["calls"] >= limit:
                break
            counts["visited"] += 1
            x, y = (
                resolver.linker.get_canonical(a),
                resolver.linker.get_canonical(b),
            )
            if x == y or not resolver.linker.check_candidate(x, y):
                counts["decided"] += 1
                continue
            left, right = store.get_entity(x), store.get_entity(y)
            if (
                left is None
                or right is None
                or not left.schema.can_match(right.schema)
                or (left.external and right.external)
            ):
                counts["ineligible"] += 1
                continue
            score = algorithm.compare(left, right, config).score
            counts["calls"] += 1
            ca, cb = clusters.get(a, a), clusters.get(b, b)
            history = (
                "positive"
                if ca == cb
                else "negative"
                if tuple(sorted((ca, cb))) in negatives
                else "unknown"
            )
            counts[history] += 1
            out.writerow([a, b, n, score, history])
            if score >= 0.01:
                counts["suggestions"] += 1
                if history == "positive":
                    reached.add(ca)
                    if merge:
                        resolver.decide(
                            x, y, Judgement.POSITIVE, score=score, user="offline"
                        )
                        # Subsequent lookups read the resolver directly.
                        counts["merges"] += 1
            if counts["calls"] % 5000 == 0:
                print(counts, round(perf_counter() - start, 1), flush=True)
    counts["clusters"] = len(reached)
    stats = dict(
        counts, algorithm=algorithm.NAME, seconds=round(perf_counter() - start, 2)
    )
    output.with_suffix(".json").write_text(json.dumps(stats, indent=2))
    print(stats)


def main():
    ap = ArgumentParser(description=__doc__)
    ap.add_argument("work", type=Path)
    ap.add_argument("--pack", type=Path)
    ap.add_argument(
        "--redb", action="store_true", help="Pack into entities.redb or replay from it"
    )
    ap.add_argument("--pairs", type=Path)
    ap.add_argument("--labels", type=Path)
    ap.add_argument(
        "--entities", type=Path, help="Use a .redb path for the native store"
    )
    ap.add_argument(
        "--ranked", type=Path, help="Native ranked CSV of left ID, right ID and score"
    )
    ap.add_argument("--queue", choices=["global", "unseen"])
    ap.add_argument("--merge", action="store_true")
    ap.add_argument("--limit", type=int, default=50000)
    ap.add_argument(
        "--algorithm",
        choices=[DefaultAlgorithm.NAME, DedupeAlgorithm.NAME],
        default=DefaultAlgorithm.NAME,
        help="Use er-unstable to match the xref CLI",
    )
    args = ap.parse_args()
    algorithm = get_algorithm(args.algorithm)
    assert algorithm is not None
    if args.redb and args.entities and args.entities.suffix != ".redb":
        ap.error("--redb requires an --entities path ending in .redb")
    entities = args.entities or args.work / (
        "entities.redb" if args.redb else "entities.sqlite3"
    )
    db = duckdb.connect()
    db.execute(
        "SET threads=1; SET memory_limit='128MB'; SET max_temp_directory_size='2GB'"
    )
    if args.pack:
        args.work.mkdir(exist_ok=True, parents=True)
        db.execute("SET memory_limit='128MB'; SET preserve_insertion_order=false")
        materialize(db, args.pack, entities)
        return
    if args.pairs:
        args.work.mkdir(exist_ok=False)
        prepare(db, args.pairs, args.work)
        return
    if bool(args.queue) == bool(args.ranked) or not args.labels:
        ap.error("Replay requires --labels and either --queue or --ranked")
    name = (args.queue or args.ranked.stem) + ("-merge" if args.merge else "-control")
    if entities.suffix == ".redb":
        name += "-redb"
    try:
        replay(
            db,
            args.ranked or args.work / (args.queue + ".parquet"),
            entities,
            args.labels,
            args.work / (name + ".csv"),
            args.merge,
            args.limit,
            algorithm,
        )
    finally:
        db.close()


if __name__ == "__main__":
    main()
