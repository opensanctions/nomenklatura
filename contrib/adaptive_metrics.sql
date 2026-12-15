SELECT CASE WHEN count(*)>0 THEN error('Exceeded retrieval budget') ELSE 1 END
FROM costs WHERE budget>0 AND (reads>budget OR compared>reads);
CREATE TEMP TABLE positions AS
    SELECT *, count(*) OVER (PARTITION BY sid,method,budget,score) AS ties FROM lists;
CREATE TEMP TABLE ranks AS
    SELECT mode,c.method,c.budget,c.sid,g.tid,pos,ties
    FROM costs c JOIN gold g USING(sid) LEFT JOIN positions USING(method,budget,sid,tid);
CREATE TEMP TABLE breakdown AS
    SELECT method,budget,mode,count(*) AS links,countif(pos=1 AND ties=1) AS unique_first,
        countif(pos=1) AS top1,countif(pos<=10) AS top10,count(pos) AS top50
    FROM ranks GROUP BY method,budget,mode;
CREATE TEMP TABLE summary AS
    WITH queries AS (
        SELECT method,budget,count(*) AS n,sum(reads) AS postings,
            quantile_disc(reads,0.95) AS p95,max(reads) AS peak,sum(compared) AS scored,
            countif(compared=0) AS empty FROM costs GROUP BY method,budget
    )
    SELECT method,budget,n,postings,p95,peak,scored,empty,
        sum(links) AS links,sum(unique_first) AS unique_first,
        sum(top1) AS top1,sum(top10) AS top10,sum(top50) AS top50
    FROM queries JOIN breakdown USING(method,budget) GROUP BY ALL;
-- In xref both directions share an ID space. Enrichment pairs remain directed.
CREATE TEMP TABLE pairs_found AS
    WITH endpoints AS (
        SELECT method,budget,least(sid,tid) AS l,greatest(sid,tid) AS r,min(pos) AS best
        FROM lists WHERE getvariable('is_xref') GROUP BY 1,2,3,4
    ), linked AS (
        SELECT sid AS l,tid AS r FROM gold WHERE sid<tid AND getvariable('is_xref')
    )
    SELECT method,budget,(SELECT count(*) FROM linked) AS links,
        countif(best<=10) AS pairs10, count(*) AS pairs50,
        countif(best=1 AND g.l IS NOT NULL) AS top1,
        countif(best<=10 AND g.l IS NOT NULL) AS top10,
        count(g.l) AS top50
    FROM endpoints LEFT JOIN linked g USING(l,r) GROUP BY method,budget;
