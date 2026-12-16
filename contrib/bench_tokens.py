"""One serial sanctions xref experiment. Inputs stay frozen across workers."""

import argparse
import csv
import hashlib
import json
import os
import sys
import time
from collections import Counter
from itertools import islice
from pathlib import Path

from contrib.bench_enrich import supervisor


def prepare(work, snapshot):
    import duckdb

    from nomenklatura.store.redb import build_from_relation

    config = {
        "threads": 1,
        "memory_limit": "384MB",
        "temp_directory": os.environ["TMPDIR"],
        "preserve_insertion_order": False,
    }
    with duckdb.connect(str(snapshot), read_only=True, config=config) as db:
        names = [
            r[0] for r in db.sql("select distinct dataset from statements").fetchall()
        ]
        build_from_relation(work / "entities.redb", db, "statements")
        with (work / "datasets.json").open("x") as fh:
            json.dump(sorted(names), fh)


def evidence(entity):
    from collections import defaultdict

    fields = defaultdict(set)
    for prop, value in entity.itervalues():
        if (
            prop.name in ("name", "alias", "birthDate")
            or prop.type.name == "identifier"
        ):
            fields[prop.name].add(" ".join(value.casefold().split()))
    return fields


def support(a, b):
    x, y = evidence(a), evidence(b)
    names = bool((x["name"] | x["alias"]) & (y["name"] | y["alias"]))
    fields = (x.keys() & y.keys()) - {"name", "alias", "birthDate", "wikidataId"}
    shared = sorted(k for k in fields if x[k] & y[k])
    different = sorted(k for k in fields if not x[k] & y[k])
    u, v = ({d for d in z["birthDate"] if len(d) == 10} for z in (x, y))
    dob = "same" if u & v else "conflict" if u and v else ""
    return names, shared, different, dob


def worker(args):
    from followthemoney import Dataset, model
    from rigour.ids.wikidata import is_qid

    from nomenklatura._core import BlockerIndex
    from nomenklatura.blocker.index import Index, rows
    from nomenklatura.blocker.projection import XrefProjection
    from nomenklatura.matching import DefaultAlgorithm
    from nomenklatura.resolver import LiveLinker
    from nomenklatura.store.redb import RedbStore

    root = Path(os.environ["TMPDIR"])
    dataset = Dataset.make({"name": "replay"})
    for n in json.loads((args.work / "datasets.json").read_text()):
        dataset.children.add(Dataset.make({"name": n}))
    linker = LiveLinker()
    store = RedbStore(dataset, linker, args.work / "entities.redb")
    view = store.default_view(external=False)
    index = Index(view, root)
    schemas = sorted(model.matchable_schemata(), key=lambda s: s.name)
    times = Counter()

    def phase(name):
        (root / "phase").write_text(name)
        return time.perf_counter(), time.process_time()

    t, c = phase("build")
    idx = BlockerIndex.create(
        root / "index.redb",
        [(s.name, o.name) for s in schemas for o in s.matchable_schemata],
    )
    index._index = idx
    if args.variant == "python":
        entities = view.entities(include_schemata=schemas)
        while True:
            start = time.perf_counter()
            batch = list(islice(entities, 5000))
            times["read"] += time.perf_counter() - start
            if not batch:
                break
            start = time.perf_counter()
            terms = list(rows(batch))
            times["tokenize"] += time.perf_counter() - start
            start = time.perf_counter()
            idx.add_batch(terms)
            times["insert"] += time.perf_counter() - start
        del entities, batch
    else:
        projection = XrefProjection()

        def consume(batch):
            start = time.perf_counter()
            terms = projection.tokenize(batch)
            times["tokenize"] += time.perf_counter() - start
            start = time.perf_counter()
            idx.add_batch(terms)
            times["insert"] += time.perf_counter() - start

        start = time.perf_counter()
        projection.scan(view, linker, consume)
        elapsed = time.perf_counter() - start
        times["read"] = elapsed - times["tokenize"] - times["insert"]
    start = time.perf_counter()
    idx.finalize()
    times["finalize"] = time.perf_counter() - start
    times["build"] = time.perf_counter() - t
    times["build_cpu"] = time.process_time() - c
    stats = idx.stats()
    ids = hashlib.sha256()
    for offset in range(0, stats["entities"], 5000):
        for entity_id in idx.ids(offset, 5000):
            ids.update(entity_id.encode() + b"\0")
    print(args.variant, stats, dict(times), flush=True)
    t, c = phase("rank")
    if args.ids:
        pairs = idx.top_pairs(125000)
        index.close()

        def resolved():
            for a, b, score in pairs:
                counts["raw"] += 1
                a, b = linker.get_canonical(a), linker.get_canonical(b)
                if linker.check_candidate(a, b):
                    left, right = view.get_entities_aligned([a, b])
                    if left is not None and right is not None:
                        yield left, right, score

        iterator = resolved()
    else:
        queue = index._queue(125000)
        iterator = index._resolve(queue)
    times["rank"] = time.perf_counter() - t
    times["rank_cpu"] = time.process_time() - c
    print("rank", times["rank"], flush=True)
    config = DefaultAlgorithm.default_config()
    output = args.work / (args.variant + ("-ids" if args.ids else "") + ".csv")
    counts = Counter()
    digest = hashlib.sha256()
    t, c = phase("consume")
    with output.open("x", newline="") as out:
        writer = csv.writer(out)
        writer.writerow("left right score er names shared different dob".split())
        while counts["pairs"] < 50000:
            start = time.perf_counter()
            pair = next(iterator, None)
            times["resolve_assemble"] += time.perf_counter() - start
            if pair is None:
                break
            a, b, score = pair
            if (
                (is_qid(a.id) and is_qid(b.id))
                or not a.schema.can_match(b.schema)
                or (a.external and b.external)
            ):
                continue
            counts["pairs"] += 1
            start = time.perf_counter()
            er = DefaultAlgorithm.compare(a, b, config).score
            times["er"] += time.perf_counter() - start
            names, shared, different, dob = support(a, b)
            writer.writerow(
                [
                    a.id,
                    b.id,
                    score,
                    er,
                    int(names),
                    " ".join(shared),
                    " ".join(different),
                    dob,
                ]
            )
            digest.update(repr((a.id, b.id, score)).encode())

    if not args.ids:
        times["checks"], times["reads"] = queue.timings()
        counts["raw"] = queue.consumed
    times["consume"] = time.perf_counter() - t
    times["consume_cpu"] = time.process_time() - c
    print(
        json.dumps(
            dict(
                times=times,
                counts=counts,
                digest=digest.hexdigest(),
                stats=stats,
                ids=ids.hexdigest(),
            )
        ),
        flush=True,
    )
    store.close()


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("work", type=Path)
    p.add_argument("variant", nargs="?", choices=("python", "hybrid"))
    p.add_argument(
        "--prepare", type=Path, help="Pack the frozen sanctions DuckDB table once"
    )
    p.add_argument("--ids", action="store_true")
    p.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = p.parse_args()
    if (args.variant is None) == (args.prepare is None):
        p.error("Supply either a variant or --prepare SNAPSHOT")
    args.rss = 4096
    if args.worker:
        if (
            os.environ.get("TMPDIR") != os.environ.get("OPENSANCTIONS_DATA_PATH")
            or "TMPDIR" not in os.environ
        ):
            p.error("Use the supervisor for a disposable work directory")
        if args.prepare is not None:
            prepare(args.work, args.prepare)
        else:
            worker(args)
    else:
        sys.exit(supervisor(args))
