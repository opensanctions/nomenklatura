-- All KRS subjects are companies, compatible with every target in this index.
-- Recompute the baseline in groups of 100 and per-subject. Compare the
-- full-batch calculation with the actual NK output before using the replay.
CREATE TEMP TABLE opened AS
    WITH sizes AS (
        SELECT method,sid,term,df,count(*) OVER (PARTITION BY method,term,(sid-1)//batch_size) AS n
        FROM queries CROSS JOIN (VALUES ('nk',1000000),('nk_100',100),('nk_1',1)) m(method,batch_size)
    )
    SELECT method,sid,term,df FROM sizes WHERE df*n<=3600;
CREATE TEMP TABLE nk_scores AS
    WITH fields AS (
        SELECT method,sid,t.tid,f.field,max(f.weight)*(1+ln(count(*))) AS mass
        FROM opened JOIN vocab USING(term)
        JOIN src.term_frequencies_all f ON f.token=vocab.token AND f.field=vocab.field
        JOIN targets t ON t.id=f.id GROUP BY method,sid,t.tid,f.field
    )
    SELECT method,sid,tid,sum(mass ORDER BY field) AS score FROM fields GROUP BY method,sid,tid;
INSERT INTO costs
    WITH batches AS (
        SELECT sid,method FROM subjects CROSS JOIN (VALUES ('nk'),('nk_100'),('nk_1')) m(method)
    )
    SELECT method,0,sid,coalesce(reads,0),coalesce(n,0) FROM batches
    LEFT JOIN (SELECT method,sid,sum(df) AS reads FROM opened GROUP BY method,sid)
        USING (method,sid)
    LEFT JOIN (SELECT method,sid,count(*) AS n FROM nk_scores GROUP BY method,sid)
        USING (method,sid);
CREATE TEMP TABLE nk_lists AS
    SELECT sid,tid,0 AS budget,method,score,
        row_number() OVER (PARTITION BY method,sid ORDER BY score DESC,tid) AS pos
    FROM nk_scores QUALIFY pos<=50 AND score>=0.1*max(score) OVER (PARTITION BY method,sid);
SELECT CASE WHEN count(*)>0 THEN error('NK replay differs from actual results') ELSE 1 END
FROM (SELECT sid,tid FROM nk_lists WHERE method='nk') a FULL JOIN
     (SELECT sid,tid FROM lists WHERE method='nk') b USING (sid,tid)
WHERE a.sid IS NULL OR b.sid IS NULL;
INSERT INTO lists SELECT * FROM nk_lists WHERE method<>'nk';
