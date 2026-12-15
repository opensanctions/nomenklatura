"""Offline KRS name retrieval experiment. Inputs are two Zavod statement Parquets."""

import csv
import logging
from argparse import ArgumentParser
from collections.abc import Iterator
from pathlib import Path
from time import perf_counter
from typing import Any

from followthemoney import Dataset, StatementEntity

from nomenklatura import duck
from nomenklatura.blocker.index import Index


class NameView:
    """Expose only names to the production blocker, without resolver merges."""

    def __init__(self, path: Path, dataset: str, targets: bool):
        self.path = path
        self.dataset = Dataset.make({"name": dataset})
        self.targets = targets

    def entities(self, include_schemata: Any = None) -> Iterator[StatementEntity]:
        schemas = (
            ["Company", "LegalEntity", "Organization"] if self.targets else ["Company"]
        )
        with duck.connect(memory_mb=1600, threads=3) as db:
            rows = db.execute(
                """
                -- A generic LegalEntity reference can add a second name to
                -- a Company or Organization. Tokenize the public ID once.
                SELECT entity_id,
                    CASE WHEN bool_or(schema='Company') THEN 'Company'
                         WHEN bool_or(schema='Organization') THEN 'Organization'
                         ELSE 'LegalEntity' END,
                    list(DISTINCT value ORDER BY value)
                FROM read_parquet(?)
                WHERE prop = 'name' AND NOT external AND schema IN (SELECT unnest(?))
                GROUP BY entity_id
            """,
                [str(self.path), schemas],
            )
            while batch := rows.fetchmany(5000):
                for key, schema, names in batch:
                    yield StatementEntity.from_data(
                        self.dataset,
                        {"id": key, "schema": schema, "properties": {"name": names}},
                    )


def baseline(target: Path, subject: Path, output: Path) -> None:
    idx = Index(
        NameView(target, "pl_krs", True),
        output,
        {"memory": 3000, "max_candidates": 200},
    )
    idx.con.execute("SET threads=3")
    try:
        start = perf_counter()
        idx.build()
        built = perf_counter()
        print(f"Built NK index in {built - start:.3f}s")
        queries = NameView(subject, "pl_mswia_sanctions", False)
        with (output / "baseline.csv").open("w", newline="") as fh:
            writer = csv.writer(fh)
            writer.writerow(["sid", "tid", "pos", "score"])
            for subject_id, matches in idx.match_entities(queries.entities()):
                for rank, (target_id, score) in enumerate(matches, 1):
                    writer.writerow([subject_id.id, target_id.id, rank, score])
        print(f"Queried NK index in {perf_counter() - built:.3f}s")
    finally:
        idx.close()


def evaluate(target: Path, subject: Path, output: Path) -> None:
    start = perf_counter()
    with duck.connect(memory_mb=3000, threads=3) as db:
        db.read_parquet(str(target)).create_view("registry")
        db.read_parquet(str(subject)).create_view("sanctions")
        db.read_csv(str(output / "baseline.csv")).create_view("baseline")
        db.execute(Path(__file__).with_suffix(".sql").read_text())
        print(f"SQL alternatives and labels in {perf_counter() - start:.3f}s")
        db.sql("SELECT * FROM summary").show(max_width=180)
        db.sql("""
            SELECT count(*) AS links, sum(tax_confirmed) AS corroborated,
                (SELECT count(*) FROM subject_names) AS subjects,
                (SELECT count(*) FROM lengths) AS targets
            FROM labels
        """).show()
        db.sql("""
            SELECT compound, count(*) AS hits, count(*) FILTER (WHERE len(term)>=6) AS long_hits
            FROM term_hits GROUP BY compound
        """).show()
        db.sql("""
            SELECT term, count(*) AS hits FROM term_hits WHERE compound
            GROUP BY term ORDER BY hits DESC LIMIT 10
        """).show()
        for check in (
            "SELECT sid,tid FROM ranked GROUP BY method,sid,tid HAVING count(*)>1",
            "SELECT sid FROM ranked GROUP BY method,sid HAVING max(pos)>200 OR count(*)<>max(pos)",
            "SELECT sid FROM labels GROUP BY sid HAVING count(*)>1",
            "SELECT sid FROM results GROUP BY sid HAVING count(*)<>5",
        ):
            if db.execute(check).fetchall():
                raise ValueError(f"Unexpected result for {check}")
        db.sql("SELECT * FROM summary").write_csv(
            str(output / "summary.csv"), header=True
        )
        for table in ("ranked", "results"):
            db.sql(f"""
                SELECT method, sid, subject, tid, target, pos, score, ties_in_list,
                       tax_confirmed
                FROM {table}
                JOIN subject_names USING (sid) JOIN target_names USING (tid)
                {"LEFT JOIN labels USING (sid,tid)" if table == "ranked" else ""}
                ORDER BY sid, method, pos
            """).write_csv(str(output / f"{table}.csv"), header=True)


def main() -> None:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("target", type=Path)
    parser.add_argument("subject", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s")
    args.output.mkdir(parents=True, exist_ok=False)
    baseline(args.target, args.subject, args.output)
    evaluate(args.target, args.subject, args.output)


if __name__ == "__main__":
    main()
