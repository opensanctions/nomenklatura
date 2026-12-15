"""Run xref against a packed redb store, recording all scored pairs for review."""

import csv
import json
import logging
from argparse import ArgumentParser
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter

from followthemoney import Dataset

from nomenklatura import Resolver
from nomenklatura.db import make_session
from nomenklatura.matching import DefaultAlgorithm
from nomenklatura.store.redb import RedbStore
from nomenklatura.xref import xref


def run(args):
    dataset = Dataset.make({"name": "replay"})
    for name in json.loads(args.datasets.read_text()):
        dataset.children.add(Dataset.make({"name": name}))

    with make_session("sqlite:///:memory:") as session, TemporaryDirectory() as work:
        resolver = Resolver(session, create=True)
        store = RedbStore(dataset, resolver.linker, args.entities)
        try:
            with args.output.open("x", newline="") as fh:
                writer = csv.writer(fh)
                writer.writerow(["left_id", "right_id", "rank", "score", "history"])
                calls = 0

                def record(resolver, left, right, score):
                    nonlocal calls
                    calls += 1
                    writer.writerow([left.id, right.id, calls, score, ""])
                    return score

                xref(
                    resolver,
                    session,
                    store,
                    Path(work),
                    limit=args.limit,
                    limit_factor=1,
                    external=False,
                    algorithm=DefaultAlgorithm,
                    config=DefaultAlgorithm.default_config(),
                    min_threshold=0,
                    discount_internal=1,
                    blocker_options={"backend": args.backend, "memory": args.memory},
                    heuristic=record,
                )
                return calls
        finally:
            store.close()


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=["native", "duckdb"])
    parser.add_argument("entities", type=Path, help="Packed redb statements")
    parser.add_argument(
        "datasets", type=Path, help="JSON array of source dataset names"
    )
    parser.add_argument("output", type=Path)
    parser.add_argument("--limit", type=int, default=50_000, help="Raw pair budget")
    parser.add_argument("--memory", type=int, default=64, help="Blocker cache in MB")
    args = parser.parse_args()
    logging.basicConfig(level=logging.INFO)
    start = perf_counter()
    count = run(args)
    print(json.dumps({"calls": count, "seconds": perf_counter() - start}))
