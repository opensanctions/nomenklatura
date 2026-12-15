"""Serial Zavod collection benchmark. Use a disposable ZAVOD_DATA_PATH."""

import argparse
import csv
import json
import os
import resource
import sys
import time
from collections import Counter
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import patch

from zavod import settings
from zavod.archive import MANIFEST_FILE, dataset_artifact_path
from zavod.exporters import export_dataset
from zavod.meta import get_catalog
from zavod.runtime.manifest import Manifest
from zavod.store import get_store

from nomenklatura.resolver import NativeLinker


class ReadProfile:
    """Optional probes. Timings include nested calls, so don't sum them."""

    def __init__(self):
        self.stats = Counter()
        self.sources = set()
        self.entities = set()

    def timed(self, name, method):
        def call(*args, **kwargs):
            start = time.perf_counter()
            result = method(*args, **kwargs)
            self.stats[name + "_s"] += time.perf_counter() - start
            self.stats[name + "_calls"] += 1
            return result

        return call

    def install(self, stack, store, view):
        from zavod.exporters import EXPORTERS, StatisticsExporter, fragment

        from nomenklatura.store import duckdb_batch, redb

        def probe(obj, attr, wrapper):
            stack.enter_context(patch.object(obj, attr, wrapper))

        for obj, attr in [
            (fragment, "consolidate_entity"),
            (store.linker, "get_canonical"),
            (store.linker, "get_referents"),
            (redb if isinstance(store, redb.RedbStore) else duckdb_batch, "Statement"),
            (view, "get_entity"),
        ]:
            probe(obj, attr, self.timed(attr, getattr(obj, attr)))

        for exporter in [StatisticsExporter, *EXPORTERS.values()]:
            for method in ("feed", "feed_unconsolidated", "finish"):
                if method in vars(exporter):
                    key = f"{exporter.__name__}.{method}"
                    probe(exporter, method, self.timed(key, getattr(exporter, method)))

        assemble = self.timed("assembly", store.assemble_resolved)

        def record(stmts):
            result = assemble(stmts)
            if result is not None:
                self.entities.add(result.id)
                self.stats["assembled"] += 1
                self.stats["materialized"] += len(stmts)
            return result

        probe(store, "assemble_resolved", record)
        adjacent = fragment.ViewFragment.get_adjacent

        def edges(*args, **kwargs):
            self.stats["adjacency_calls"] += 1
            for edge in adjacent(*args, **kwargs):
                self.stats["neighbours"] += 1
                yield edge

        probe(fragment.ViewFragment, "get_adjacent", edges)

        if isinstance(store, redb.RedbStore):
            index = store.index
            read = self.timed("native_read", index.read_clusters)

            class Reader:
                def __getattr__(reader, name):
                    return getattr(index, name)

                def read_clusters(reader, *args):
                    groups, discarded = read(*args)
                    self.stats["discarded"] += discarded
                    for group in groups:
                        for raw, rows in group:
                            self.sources.add(raw)
                            self.stats["sources"] += 1
                            self.stats["decoded"] += len(rows)
                            self.stats["references"] += sum(row[-1] for row in rows)
                    return groups, discarded

            proxy = Reader()
            proxy.owners = self.timed("owners", index.owners)
            probe(store, "index", proxy)

    def report(self):
        return dict(
            self.stats,
            unique_sources=len(self.sources),
            unique_entities=len(self.entities),
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument(
        "positives",
        type=Path,
        help="Headerless CSV of active positive source,target pairs",
    )
    parser.add_argument(
        "--datasets", nargs="+", help="Limit the run to selected leaves"
    )
    parser.add_argument("--duck-batch", type=int)

    parser.add_argument("--profile", action="store_true")
    args = parser.parse_args()
    if not os.environ.get("ZAVOD_DATA_PATH"):
        parser.error("set ZAVOD_DATA_PATH to a disposable benchmark directory")
    if args.duck_batch:
        from nomenklatura.store import duckdb_batch

        duckdb_batch.PREFETCH_BATCH = duckdb_batch.FETCH_SIZE = args.duck_batch

    spec = json.loads(args.manifest.read_text())
    name = spec["self"]["name"]
    catalog = get_catalog()
    for path in sorted(settings.DATASETS_PATH.rglob("*.yml")):
        if path.stem in spec["datasets"] or path.parent.name == "_collections":
            catalog.load_yaml(path, traverse_children=False)
    scope = catalog.require(name)
    version = settings.RUN_VERSION
    inputs = Manifest.from_json(scope, args.manifest.read_text()).datasets
    if args.datasets:
        inputs = {k: inputs[k] for k in args.datasets}
    manifest = Manifest(scope, version, inputs)
    assert set(inputs) <= scope.leaf_names
    dest = dataset_artifact_path(name, version, MANIFEST_FILE)
    dest.parent.mkdir(parents=True, exist_ok=False)
    manifest.save(dest)
    print("OUTPUT", dest.parent)
    start = time.perf_counter()
    cpu = time.process_time()
    linker = NativeLinker()
    with args.positives.open(newline="") as fh:
        for a, b in csv.reader(fh):
            linker.add(a, b)
    loaded = time.perf_counter()
    store = get_store(manifest, linker)
    try:
        view = store.view(scope)
        built = time.perf_counter()
        print("BUILD", built - loaded)
        state = dest.parents[2] / "_state"
        disk_bytes = sum(
            p.stat().st_size
            for p in state.rglob("*")
            if p.is_file()
            and (
                p.name.startswith("store.duckdb")
                if settings.STORE_BACKEND == "duckdb"
                else p.suffix == ".redb"
            )
        )
        with ExitStack() as stack:
            if args.profile:
                profile = ReadProfile()
                profile.install(stack, store, view)
            export_dataset(scope, version, view)
            if args.profile:
                print(json.dumps(profile.report()))
        stop = time.perf_counter()
        print(
            json.dumps(
                dict(
                    store_bytes=disk_bytes,
                    backend=settings.STORE_BACKEND,
                    version=version.id,
                    linker=loaded - start,
                    build=built - loaded,
                    export=stop - built,
                    cpu=time.process_time() - cpu,
                    peak_mib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                    / (1024**2 if sys.platform == "darwin" else 1024),
                )
            )
        )
    finally:
        store.close()


if __name__ == "__main__":
    main()
