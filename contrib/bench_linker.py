"""Measure one in-memory backend per fresh process against a live-edge dump."""

import argparse
import gc
import hashlib
import json
import os
import resource
import subprocess
import sys
from collections import Counter
from itertools import islice
from pathlib import Path
from time import perf_counter

import orjson

from nomenklatura import Judgement, Linker
from nomenklatura.resolver import LiveLinker, NativeLinker


def rss():
    # Both macOS and Linux ps report KiB, unlike getrusage.
    return (
        int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(os.getpid())]))
        * 1024
    )


def decisions(args, counts):
    with args.path.open("rb") as fh:
        for line in islice(fh, args.limit):
            target, source, value, *_ = orjson.loads(line)
            counts[value] += 1
            if value != "no_judgement":
                yield target, source, Judgement(value)


def eligibility(linker, probes):
    times = {}
    for kind, pairs in probes.items():
        if not pairs:
            continue
        start = perf_counter()
        accepted = 0
        for _ in range(10):
            for a, b in pairs:
                accepted += linker.check_candidate(a, b)
        assert not accepted, (kind, accepted)
        times[f"{kind}_eligibility_us"] = round(
            (perf_counter() - start) * 1e5 / len(pairs), 3
        )
    return times


def measure(args):
    counts = Counter()
    gc.collect()
    baseline = rss()
    start = perf_counter()
    if args.backend == "resolver":
        # Load the same native state as Resolver without the SQL storage costs.
        linker = LiveLinker.from_judgements(decisions(args, counts))
    else:
        linker = NativeLinker() if args.backend == "native" else Linker({})
        for target, source, decision in decisions(args, counts):
            if decision == Judgement.POSITIVE:
                linker.add(source, target)
    elapsed = perf_counter() - start
    gc.collect()
    steady = rss()
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if sys.platform != "darwin":
        peak *= 1024
    stats = linker.stats() if isinstance(linker, NativeLinker) else {}
    # Do diagnostics after measuring RSS. Do not retain a second copy of the graph.
    samples = []
    sizes = Counter()
    linked = 0
    digest = 0
    for member, head in linker.mappings():
        linked += 1
        pair = orjson.dumps((member, head))
        digest ^= int.from_bytes(hashlib.blake2b(pair, digest_size=16).digest(), "big")
        if member == head:
            sizes[len(linker.connected_ids(member))] += 1
    # Probe raw positives and blocking edges through alternate cluster members.
    probes = {"positive": [], "blocked": []}
    for a, b, decision in decisions(args, Counter()):
        if decision == Judgement.POSITIVE:
            if len(probes["positive"]) < 1000:
                probes["positive"].append((a, b))
        elif isinstance(linker, LiveLinker) and len(probes["blocked"]) < 1000:
            x = next((key for key in linker.connected_ids(a) if key != a), a)
            y = next((key for key in linker.connected_ids(b) if key != b), b)
            if (x, y) != (a, b) and linker.get_judgement(x, y) in (
                Judgement.NEGATIVE,
                Judgement.UNSURE,
            ):
                probes["blocked"].append((x, y))
        if len(probes["positive"]) == 1000 and (
            not isinstance(linker, LiveLinker) or len(probes["blocked"]) == 1000
        ):
            break
    samples = [b for a, b in probes["positive"]]
    times = eligibility(linker, probes) if isinstance(linker, LiveLinker) else {}
    if samples:
        for method in (linker.get_canonical, linker.get_referents):
            start = perf_counter()
            for _ in range(10):
                for key in samples:
                    method(key)
            times[method.__name__ + "_us"] = round(
                (perf_counter() - start) * 1e5 / len(samples), 3
            )
    if samples and not isinstance(linker, LiveLinker):
        start = perf_counter()
        for i, key in enumerate(samples):
            linker.add(key, f"benchmark-new-{i}")
        times["merge_us"] = round((perf_counter() - start) * 1e6 / len(samples), 3)
    n = stats.get("pool_ids", linked)
    return dict(
        backend=args.backend,
        probes={key: len(rows) for key, rows in probes.items()},
        rows=sum(counts.values()),
        edges=counts,
        linked=linked,
        unique_ids=n,
        clusters=sum(sizes.values()),
        sizes=sizes,
        mapping_digest=f"{digest:032x}",
        baseline_rss=baseline,
        steady_rss=steady,
        peak_rss=peak,
        delta=steady - baseline,
        bytes_per_id=round((steady - baseline) / n, 1) if n else None,
        load_seconds=round(elapsed, 3),
        **times,
        **stats,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    parser.add_argument("backend", choices=("python", "resolver", "native"))
    limit = parser.add_mutually_exclusive_group()
    limit.add_argument("--limit", type=int, default=10_000)
    limit.add_argument("--all", action="store_const", const=None, dest="limit")
    print(json.dumps(measure(parser.parse_args())))
