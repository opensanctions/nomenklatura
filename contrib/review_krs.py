"""Write local evidence for every returned, additional and displaced KRS pair."""

from argparse import ArgumentParser
from pathlib import Path

import duckdb


def main():
    parser = ArgumentParser(description=__doc__)
    for name in ("registry", "sanctions", "baseline", "native", "output"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    with duckdb.connect() as db:
        db.execute(
            "SET threads=1; SET memory_limit='192MB'; SET max_temp_directory_size='1GB'"
        )
        db.read_parquet(str(args.registry)).create_view("registry")
        db.read_parquet(str(args.sanctions)).create_view("sanctions")
        db.read_csv(str(args.native)).create_view("native")
        db.read_csv(str(args.baseline / "baseline.csv")).create_view("old")
        db.read_csv(str(args.baseline / "results.csv")).create_view("prior")
        db.execute("""CREATE TEMP TABLE candidates AS
            SELECT coalesce(n.subject,o.sid) sid,coalesce(n.target,o.tid) tid,
                n.pos AS native_rank,o.pos AS old_rank,n.score
            FROM native n FULL JOIN old o ON n.subject=o.sid AND n.target=o.tid""")
        for table, key in (("registry", "tid"), ("sanctions", "sid")):
            db.execute(f"""CREATE TEMP TABLE {table}_info AS
                SELECT entity_id AS {key},
                  string_agg(DISTINCT value,' | ' ORDER BY value) FILTER(WHERE prop='name') AS names,
                  string_agg(DISTINCT value,' | ' ORDER BY value) FILTER(WHERE prop='address') AS addresses,
                  list(DISTINCT value) FILTER(WHERE prop='registrationNumber') AS registration,
                  list(DISTINCT value) FILTER(WHERE prop='taxNumber') AS tax,
                  list(DISTINCT regexp_replace(upper(value),'^KRS[ :.-]*',''))
                    FILTER(WHERE prop='registrationNumber') AS normalized
                FROM {table} WHERE NOT external AND prop IN ('name','address','registrationNumber','taxNumber')
                  AND entity_id IN (SELECT {key} FROM candidates)
                GROUP BY entity_id""")
        db.execute(
            """COPY (SELECT sid,tid,native_rank,old_rank,score,
                    s.names AS source_name,t.names AS target_name,
                    s.addresses AS source_address,t.addresses AS target_address,
                    s.registration AS source_reg,t.registration AS target_reg,
                    s.tax AS source_tax,t.tax AS target_tax,
                    list_intersect(s.normalized,t.normalized) AS shared_registration,
                    list_intersect(s.tax,t.tax) AS shared_tax,
                    p.method IS NOT NULL AS prior_link
                FROM candidates JOIN sanctions_info s USING(sid) JOIN registry_info t USING(tid)
                LEFT JOIN (SELECT sid,tid,method FROM prior WHERE method='nk') p USING(sid,tid)
                ORDER BY sid,native_rank,old_rank) TO ? (FORMAT CSV,HEADER true)""",
            [str(args.output)],
        )


if __name__ == "__main__":
    main()
