"""Measure native retrieval and compare directed lists with the SQL reference."""

import argparse
import csv
import json
import random
import resource
from pathlib import Path
from time import perf_counter

import duckdb

from nomenklatura._core import BlockerIndex


def run(args):
    with duckdb.connect() as db:
        db.execute(
            "SET threads=1; SET memory_limit='256MB'; SET max_temp_directory_size='3GB'"
        )
        if args.subjects:
            source = str(args.subjects).replace("'", "''")
            db.execute(f"ATTACH '{source}' AS q (READ_ONLY)")
            subjects = db.execute(
                "select id,schema,list((field,token)) from q.matching group by id,schema order by id"
            ).fetchall()
            sample = args.subjects.parent / "sample.csv"
            if sample.exists():
                known = {r[0] for r in subjects}
                with sample.open() as fh:
                    subjects.extend(
                        (row["sid"], "Company", [])
                        for row in csv.DictReader(fh)
                        if row["sid"] not in known
                    )
        else:
            index = BlockerIndex.open(args.index, 64)
            subjects = index.ids(0, args.sample or index.stats()["entities"])
            index.close()
        if args.sample:
            subjects = subjects[: args.sample]
        if args.shuffle:
            random.Random(42).shuffle(subjects)
        start = perf_counter()
        i = BlockerIndex.open(args.index, args.cache, args.ram)
        opened = perf_counter()
        for iteration in range(args.repeat):
            begin = perf_counter()
            delay = None
            stats = i.stats()
            total = 0
            elapsed = 0
            output = args.output if iteration == 0 else None
            fh = output.open("x", newline="") if output else None
            if fh:
                writer = csv.writer(fh)
                writer.writerow(["subject", "target", "pos", "score"])
            for p in range(0, len(subjects), 512):
                batch = subjects[p : p + 512]
                fn = i.search_batch if args.subjects else i.neighbours_batch
                t = perf_counter()
                results = fn(batch, args.budget, 50, args.ranking)
                elapsed += perf_counter() - t
                if delay is None:
                    delay = perf_counter() - begin
                for query, matches in zip(batch, results, strict=True):
                    total += len(matches)
                    if fh:
                        sid = query[0] if args.subjects else query
                        writer.writerows(
                            (sid, tid, n, score)
                            for n, (tid, score) in enumerate(matches, 1)
                        )
            if fh:
                fh.close()
            counters = {
                k: v - stats.get(k, 0)
                for k, v in i.stats().items()
                if k not in ("entities", "terms", "postings")
            }
            print(
                json.dumps(
                    dict(
                        counters,
                        ranking=args.ranking,
                        returned=total,
                        budget=args.budget,
                        cache=args.cache,
                        ram=args.ram,
                        shuffled=args.shuffle,
                        iteration=iteration,
                        open_s=opened - start,
                        first_batch_s=delay,
                        search_s=elapsed,
                        qps=len(subjects) / elapsed,
                        rss=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
                    )
                ),
                flush=True,
            )
        i.close()
        if args.output:
            db.read_csv(
                str(args.output),
                columns={
                    "subject": "VARCHAR",
                    "target": "VARCHAR",
                    "pos": "INTEGER",
                    "score": "DOUBLE",
                },
            ).create_view("actual")
            if args.reference:
                db.read_parquet(str(args.reference)).create_view("reference")
                print(
                    "Different pairs, ranks, scores",
                    db.execute(
                        """
                    with expected as (select * from reference where method='rare' and budget=?)
                    select countif(a.pos is null or e.pos is null), countif(a.pos<>e.pos),countif(abs(a.score-e.score)>1e-10)
                    from actual a full outer join expected e using(subject,target)""",
                        [args.budget],
                    ).fetchone(),
                    flush=True,
                )
            if not args.subjects:
                db.execute(
                    """COPY (SELECT greatest(subject,target) AS left_id,least(subject,target) AS right_id,
                    max(score) AS score,min(pos) filter(where subject>target) AS left_rank,
                    min(pos) filter(where subject<target) AS right_rank
                    FROM actual GROUP BY 1,2 ORDER BY score DESC,left_id,right_id)
                    TO ? (FORMAT PARQUET)""",
                    [str(args.output.with_suffix(".parquet"))],
                )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("index", type=Path)
    parser.add_argument("--subjects", type=Path)
    parser.add_argument("--reference", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--cache", type=int, default=256)
    parser.add_argument("--ranking", default="cosine")
    parser.add_argument("--budget", type=int, default=100)
    parser.add_argument("--sample", type=int)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--ram", action="store_true")
    parser.add_argument("--shuffle", action="store_true")
    run(parser.parse_args())
