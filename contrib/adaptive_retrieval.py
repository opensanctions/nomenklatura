"""Replay a KRS run or a sanctions self-join with bounded posting reads."""

from argparse import ArgumentParser
from pathlib import Path
from time import perf_counter

import duckdb


def run() -> None:
    ap = ArgumentParser(description=__doc__)
    ap.add_argument("index", type=Path, help="Directory containing index.duckdb")
    ap.add_argument("output", type=Path)
    ap.add_argument("--clusters", type=Path, help="Sanctions cluster labels (CSV)")
    ap.add_argument(
        "--pairs", type=Path, help="Current sorted sanctions pairs (Parquet)"
    )
    ap.add_argument("--budgets", type=int, nargs="+", default=[100, 1000, 10000])
    args = ap.parse_args()
    if bool(args.pairs) != bool(args.clusters):
        ap.error("Supply both --clusters and --pairs for internal deduplication")
    if min(args.budgets) <= 0:
        ap.error("Posting budgets must be positive")
    args.output.mkdir(parents=True, exist_ok=False)
    start = perf_counter()
    db = duckdb.connect()
    db.execute(
        "SET max_temp_directory_size='5GB'; SET threads=4; SET memory_limit='4GB'; SET preserve_insertion_order=false"
    )
    db.execute("SET temp_directory=?", [str(args.output / "spill")])
    index = str(args.index / "index.duckdb").replace("'", "''")
    db.execute(f"ATTACH '{index}' AS src (READ_ONLY)")
    db.execute("SET VARIABLE is_xref = ?", [bool(args.clusters)])
    db.execute(
        "CREATE TEMP TABLE budgets AS SELECT DISTINCT unnest(?)::INTEGER AS budget",
        [args.budgets],
    )
    db.execute("""CREATE TEMP TABLE targets AS
        SELECT id,schema,row_number() OVER (ORDER BY id)::INTEGER AS tid
        FROM (SELECT DISTINCT id,schema FROM src.entries)""")
    if args.clusters:
        db.execute("""CREATE TEMP TABLE subjects AS SELECT id,schema,tid AS sid FROM targets;
            CREATE TEMP VIEW query_terms AS FROM src.entries""")
        db.read_csv(str(args.clusters)).create_view("clusters")
        db.execute("""CREATE TEMP TABLE gold AS
            WITH linked AS (SELECT * FROM targets JOIN clusters USING(id))
            SELECT l.tid AS sid,r.tid,'sanctions' AS mode FROM linked l JOIN linked r USING(cluster)
            JOIN src.schemata c ON c.left=l.schema AND c.right=r.schema WHERE l.id<>r.id""")
    else:
        sample = args.index / "sample.csv"
        if sample.exists():
            db.read_csv(str(sample)).create_view("labels")
        else:
            db.read_csv(str(args.index / "results.csv")).create_view("results")
            db.execute(
                "CREATE TEMP VIEW labels AS SELECT sid,tid,'real' AS mode FROM results WHERE method='nk'"
            )
        db.execute("""CREATE TEMP TABLE subjects AS
            SELECT id,'Company' AS schema,row_number() OVER (ORDER BY id)::INTEGER AS sid
            FROM (SELECT id FROM src.matching UNION SELECT sid FROM labels);
            CREATE TEMP VIEW query_terms AS FROM src.matching;
            CREATE TEMP TABLE gold AS SELECT s.sid,t.tid,l.mode
            FROM labels l JOIN subjects s ON l.sid=s.id JOIN targets t ON l.tid=t.id""")
        assert db.execute(
            "SELECT (SELECT count(*) FROM labels)=(SELECT count(*) FROM gold)"
        ).fetchone()[0]
    for name in ["subjects", "targets"]:
        assert db.execute(f"SELECT count(*)=count(distinct id) FROM {name}").fetchone()[
            0
        ]
    for statement in db.extract_statements(
        Path(__file__).with_suffix(".sql").read_text()
    ):
        db.execute(statement)
        print(
            f"{perf_counter() - start:.2f}s",
            statement.query.strip().split(" AS")[0].splitlines()[-1],
            flush=True,
        )
    print(
        "index, pair postings, unique keys",
        db.execute(
            "select (select count(*) from docs),(select count(*) from paired),(select count(*) from pair_df)"
        ).fetchall(),
        flush=True,
    )
    if args.clusters:
        db.read_parquet(str(args.pairs)).create_view("old")
        db.execute("""CREATE TEMP TABLE base AS
            WITH edges AS (SELECT a.tid AS x,b.tid AS y,score FROM old
                JOIN targets a ON a.id=left_id JOIN targets b ON b.id=right_id)
            SELECT sid,tid,score FROM (SELECT x AS sid,y AS tid,score FROM edges
                UNION ALL SELECT y,x,score FROM edges)""")
        db.execute("""INSERT INTO costs
            SELECT 'nk',0,sid,coalesce(reads,0),coalesce(n,0) FROM subjects
            LEFT JOIN (SELECT sid,sum(df) AS reads FROM queries q JOIN vocab v USING(term,df)
                ANTI JOIN src.stopwords USING(token) GROUP BY sid) USING(sid)
            LEFT JOIN (SELECT sid,count(*) AS n FROM base GROUP BY sid) USING(sid);
            INSERT INTO lists SELECT sid,tid,0,'nk',score,
                row_number() OVER (PARTITION BY sid ORDER BY score DESC,tid) AS pos
                FROM base QUALIFY pos<=50""")
    else:
        db.read_csv(str(args.index / "baseline.csv")).create_view("old")
        db.execute("""INSERT INTO lists SELECT s.sid,t.tid,0,'nk',o.score,o.pos
            FROM old o JOIN subjects s ON s.id=o.sid JOIN targets t ON t.id=o.tid WHERE pos<=50""")
        db.execute(Path(__file__).with_name("adaptive_batches.sql").read_text())
    db.execute(Path(__file__).with_name("adaptive_metrics.sql").read_text())
    exports = ["summary", "breakdown", "ranks"]
    if args.clusters:
        exports.append("pairs_found")
    for name in exports:
        db.sql(f"SELECT * FROM {name}").write_csv(
            str(args.output / f"{name}.csv"), header=True
        )
    db.sql("select * from summary order by budget,method").show(max_width=190)
    if args.clusters:
        db.sql("select * from pairs_found order by budget,method").show(max_width=160)
    db.sql("""select method,budget,s.id as subject,t.id as target,pos,score
        from lists join subjects s using(sid) join targets t using(tid)""").write_parquet(
        str(args.output / "top50.parquet")
    )
    db.close()
    print(f"{perf_counter() - start:.2f}s total")


if __name__ == "__main__":
    run()
