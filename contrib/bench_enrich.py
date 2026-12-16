"""Measure Zavod LocalEnricher with frozen local KRS and sanctions inputs on macOS or Linux."""

import argparse
import hashlib
import json
import os
import resource
import shutil
import signal
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory


def supervisor(args):
    def pressure():
        if sys.platform != "darwin":
            return 0
        return int(
            subprocess.check_output(
                ["sysctl", "-n", "kern.memorystatus_vm_pressure_level"]
            )
        )

    def swap():
        if sys.platform != "darwin":
            info = Path("/proc/meminfo").read_text().splitlines()
            return (
                sum(
                    int(line.split()[1]) * (1 if line.startswith("SwapTotal") else -1)
                    for line in info
                    if line.startswith(("SwapTotal:", "SwapFree:"))
                )
                / 1024
            )
        return float(
            subprocess.check_output(["sysctl", "vm.swapusage"], text=True)
            .split("used =")[1]
            .split("M")[0]
        )

    initial = swap()
    began = time.monotonic()
    if pressure() > 2:
        raise SystemExit("critical memory pressure")
    with TemporaryDirectory(dir=args.work) as tmp:
        root = Path(tmp)
        env = dict(
            os.environ,
            OPENSANCTIONS_DATA_PATH=tmp,
            OPENSANCTIONS_DATABASE_URI="sqlite:///:memory:",
            ZAVOD_STORE_BACKEND="redb",
            ZAVOD_STORE_DUCKDB_MEMORY="384",
            NOMENKLATURA_DUCKDB_THREADS="1",
            TMPDIR=tmp,
            OPENBLAS_NUM_THREADS="1",
            OMP_NUM_THREADS="1",
            RAYON_NUM_THREADS="1",
            PYTHONHASHSEED="0",
        )
        command = [sys.executable, *sys.argv, "--worker"]
        usage = root / "usage.txt"
        if sys.platform == "darwin":
            command = ["/usr/bin/time", "-l", "-o", str(usage), *command]
        p = subprocess.Popen(command, env=env, start_new_session=True)
        peaks = {}
        phase = "startup"
        try:
            while p.poll() is None:
                rows = subprocess.check_output(
                    ["ps", "-Ao", "pgid,rss"], text=True
                ).splitlines()[1:]
                rss = (
                    sum(int(r.split()[1]) for r in rows if r.split()[0] == str(p.pid))
                    / 1024
                )
                phase = (
                    (root / "phase").read_text()
                    if (root / "phase").exists()
                    else "startup"
                ) or phase
                disk = 0
                for path in root.rglob("*"):
                    try:
                        disk += path.stat().st_blocks * 512
                    except FileNotFoundError:
                        pass
                m = peaks.setdefault(phase, dict(rss_mib=0, disk_mib=0))
                m["rss_mib"] = max(m["rss_mib"], round(rss, 1))
                m["disk_mib"] = max(m["disk_mib"], round(disk / 2**20, 1))
                if (
                    pressure() > 2
                    or rss > args.rss
                    or shutil.disk_usage(root).free < 10 * 2**30
                ):
                    raise SystemExit(f"stopped in {phase}: {rss=}")
                time.sleep(0.2)
        finally:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGTERM)
                p.wait()
            footprint = None
            if usage.exists():
                for line in usage.read_text().splitlines():
                    if "peak memory footprint" in line:
                        footprint = round(int(line.split()[0]) / 2**20, 1)
            print(
                json.dumps(
                    dict(
                        sampled=peaks,
                        peak_footprint_mib=footprint,
                        swap_change=round(swap() - initial, 1),
                        wall_s=round(time.monotonic() - began, 2),
                        worker_exit=p.returncode,
                    )
                ),
                flush=True,
            )
        return p.returncode


def worker(args):
    import duckdb
    import yaml
    from zavod import settings, store
    from zavod.context import Context
    from zavod.meta import Dataset, get_catalog
    from zavod.runner import local_enricher as runner
    from zavod.runtime.manifest import Manifest

    from nomenklatura import Judgement
    from nomenklatura.matching import get_algorithm
    from nomenklatura.store.redb import RedbView

    root = settings.DATA_PATH
    start = time.monotonic()
    cpu = time.process_time()

    def phase(name, **stats):
        (root / "phase").write_text(name)
        print(
            json.dumps(
                dict(
                    phase=name,
                    elapsed=round(time.monotonic() - start, 3),
                    cpu=round(time.process_time() - cpu, 3),
                    peak_mib=round(
                        resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                        / (2**20 if sys.platform == "darwin" else 1024),
                        1,
                    ),
                    **stats,
                )
            ),
            flush=True,
        )

    phase(
        "resolver", duckdb=duckdb.__version__, python=sys.version, budget_mib=args.rss
    )
    data = args.data.resolve()
    target = max(data.glob("datasets/pl_krs/_artifacts/*/statements.parquet"))
    sanctions = data / "_bench/materialize_sanctions.duckdb"
    catalog = get_catalog()
    catalog.load_yaml(
        settings.DATASETS_PATH / "pl/krs/pl_krs.yml", traverse_children=False
    )
    spec = yaml.safe_load(
        (settings.DATASETS_PATH / "_externals/ext_pl_krs.yml").read_text()
    )
    spec.update(name="ext_pl_krs", inputs=["sanctions"])
    dataset = Dataset(spec)
    scope = Dataset.make({"name": "sanctions", "title": "Sanctions"})
    with duckdb.connect(
        str(sanctions), read_only=True, config={"threads": 1, "memory_limit": "64MB"}
    ) as db:
        for (name,) in db.execute("SELECT DISTINCT dataset FROM statements").fetchall():
            scope.children.add(Dataset.make({"name": name, "title": name}))
    catalog.add(scope)
    ctx = Context(dataset, settings.RUN_VERSION)
    ctx._writer_path.parent.mkdir(exist_ok=True, parents=True)
    linker = ctx.resolver.linker
    with (data / "resolve.ijson").open() as fh:
        linker._replace(
            (a, b, Judgement(d))
            for a, b, d, *_ in map(json.loads, fh)
            if d != "no_judgement"
        )
    phase(
        "target_store",
        linker=linker.stats(),
        snapshot=str(target),
        percent=args.percent,
    )

    def inputs(conn, manifest):
        if manifest.scope.name == "pl_krs":
            relation = conn.read_parquet(str(target))
            if args.percent < 100:
                relation = relation.filter(
                    f"hash(entity_id)%10000 < {int(args.percent * 100)}"
                )
            relation.create_view("raw_input")
        else:
            conn.execute(
                "ATTACH '"
                + str(sanctions).replace("'", "''")
                + "' AS frozen (READ_ONLY)"
            )
            conn.execute("CREATE VIEW raw_input AS SELECT * FROM frozen.statements")
        return "raw_input"

    store.manifest_statements_view = inputs
    runner.Manifest.get_transient = lambda scope: Manifest(
        scope,
        settings.RUN_VERSION,
        {ds.name: settings.RUN_VERSION for ds in scope.datasets},
    )
    real_store = runner.get_store

    def disk_snapshot():
        return {
            str(p.relative_to(root)): round(p.stat().st_blocks / 2048, 2)
            for p in root.rglob("*.redb")
            if p.is_file()
        }

    def open_store(manifest, linker):
        result = real_store(manifest, linker)
        phase(
            "blocker" if manifest.scope.name == "pl_krs" else "matching",
            pool=linker.pool.stats(),
            files_mib=disk_snapshot(),
        )
        return result

    runner.get_store = open_store
    real_build = runner.Index.build

    def build(index):
        real_build(index)
        phase("subject_store", index=index.stats(), files_mib=disk_snapshot())

    runner.Index.build = build
    counts = Counter()
    times = Counter()
    digest = hashlib.sha256()
    output = hashlib.sha256()
    real_candidates = runner.LocalEnricher.candidates

    def candidates(self, subjects):
        it = real_candidates(self, subjects)
        seen = set()
        while True:
            t = time.monotonic()
            row = next(it, None)
            times["discovery"] += time.monotonic() - t
            if row is None:
                return
            if counts["queries"] and counts["queries"] % 5000 == 0:
                phase("matching", counts=counts, seconds=times)
            if counts["queries"] % 128 == 0:
                seen.clear()
            for key, _ in row[1]:
                if key.id in seen:
                    counts["repeated_in_batch"] += 1
                seen.add(key.id)
            counts["queries"] += 1
            counts["candidates"] += len(row[1])
            digest.update(
                repr((row[0].id, [(key.id, v) for key, v in row[1]])).encode()
            )
            yield row

    runner.LocalEnricher.candidates = candidates

    def timed(obj, key):
        fn = getattr(obj, key)

        def wrapper(*a, **kw):
            t = time.monotonic()
            try:
                return fn(*a, **kw)
            finally:
                times[key] += time.monotonic() - t
                counts[key] += 1

        setattr(obj, key, wrapper)

    timed(get_algorithm(dataset.config["algorithm"]), "compare")
    timed(runner, "save_match")
    timed(RedbView, "get_entities_aligned")
    emit = ctx.emit

    def record(entity, external=False, origin=None):
        output.update(
            repr(
                (
                    entity.id,
                    external,
                    sorted((s.prop, s.value) for s in entity.statements),
                )
            ).encode()
        )
        emit(entity, external, origin)

    ctx.emit = record
    try:
        runner.enrich(ctx)
        phase(
            "flush",
            counts=counts,
            seconds=times,
            entities=ctx.stats.entities,
            statements=ctx.stats.statements,
            candidates_sha=digest.hexdigest(),
            output_sha=output.hexdigest(),
        )
        ctx.finalize_statements()
    finally:
        ctx.close()
    phase("done", output_bytes=ctx._writer_path.stat().st_size)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path)
    parser.add_argument("work", type=Path)
    parser.add_argument("percent", type=float)
    parser.add_argument("--rss", type=int, default=4096)
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not 0.01 <= args.percent <= 100:
        parser.error("percent must be 0.01 to 100")
    if args.worker:
        if os.environ.get(
            "OPENSANCTIONS_DATABASE_URI"
        ) != "sqlite:///:memory:" or os.environ.get(
            "OPENSANCTIONS_DATA_PATH"
        ) != os.environ.get("TMPDIR"):
            parser.error("Use the supervisor to isolate the worker")
        worker(args)
    else:
        sys.exit(supervisor(args))
