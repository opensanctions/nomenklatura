-- Targets, subjects, gold, query_terms and budgets are supplied by the driver.
-- Unit of retrieval work = one target ID in a posting list, before schema checks.
-- Precompute intersections on the target alone, so query batching cannot change them.
CREATE TEMP TABLE vocab AS
    SELECT token, field, count(*)::INTEGER AS df,
        row_number() OVER (ORDER BY token)::INTEGER AS term,
        ln((SELECT count(*) FROM targets)::DOUBLE/count(*)) AS idf
    FROM src.entries GROUP BY token, field;
CREATE TEMP TABLE docs AS
    SELECT tid, term, df, field, idf
    FROM src.entries JOIN targets USING (id) JOIN vocab USING(token,field);
CREATE TEMP TABLE queries AS
    SELECT DISTINCT sid, term, df, field, idf
    FROM query_terms JOIN subjects USING(id) JOIN vocab USING(token,field);

-- A pair of common name/symbol keys can itself be selective. Store the
-- intersections as additional inverted lists. Charge their build separately.
CREATE TEMP TABLE common AS
    SELECT tid,term FROM docs WHERE df>100 AND field IN ('np','sy');
CREATE TEMP TABLE paired AS
    SELECT l.tid, l.term AS a, r.term AS b
    FROM common l JOIN common r ON l.tid=r.tid AND l.term<r.term;
CREATE TEMP TABLE pair_df AS
    SELECT a,b,count(*)::INTEGER AS df FROM paired GROUP BY a,b;

-- Both plans spend the same first slice on the cheapest complete single lists.
CREATE TEMP TABLE singles AS
    WITH ordered AS (
        SELECT sid,term,df,sum(df) OVER (PARTITION BY sid ORDER BY df,term) AS cost
        FROM queries WHERE df <= (SELECT max(budget) FROM budgets)
    )
    SELECT budget,sid,term,df,cost FROM ordered JOIN budgets ON cost<=budget;
CREATE TEMP TABLE spent AS
    SELECT sid, budget, max(cost)::INTEGER AS reads FROM singles GROUP BY sid,budget;

-- Spend the remainder on the smallest intersections whose component terms
-- were both skipped. An intersection with an expanded term adds no new IDs.
CREATE TEMP TABLE additions AS
    WITH unused AS (
        SELECT q.sid,budget,q.term, budget-coalesce(reads,0) AS remaining
        FROM queries q CROSS JOIN budgets LEFT JOIN spent USING (sid,budget)
        ANTI JOIN singles USING (sid,budget,term)
        WHERE field IN ('np','sy') AND q.df>100 AND budget>coalesce(reads,0)
    ), options AS (
        SELECT l.sid,l.budget,l.remaining,p.a,p.b,p.df
        FROM unused l JOIN unused r ON l.sid=r.sid AND l.budget=r.budget AND l.term<r.term
        JOIN pair_df p ON p.a=l.term AND p.b=r.term
        WHERE p.df<=l.remaining
    )
    SELECT sid,budget,a,b,df FROM options
    QUALIFY sum(df) OVER (PARTITION BY sid,budget ORDER BY df,a,b) <= remaining;
CREATE TEMP TABLE work AS
    SELECT s.sid,budget,coalesce(reads,0) AS rare,
        coalesce(reads,0)+coalesce(extra,0) AS adaptive
    FROM subjects s CROSS JOIN budgets LEFT JOIN spent USING(sid,budget)
    LEFT JOIN (SELECT sid,budget,sum(df) AS extra FROM additions GROUP BY sid,budget)
        USING (sid,budget);

-- Separate discovery from ranking. Compute a single all-term score for
-- every discovered pair and reuse it across plans and budgets.
CREATE TEMP TABLE raw_hits AS
    SELECT sid,tid,budget,true AS single_hit FROM singles JOIN docs USING(term)
    UNION ALL
    SELECT sid,tid,budget,false FROM additions JOIN paired USING (a,b);
CREATE TEMP TABLE hits AS
    SELECT sid,tid,budget,bool_or(single_hit) AS rare
    FROM raw_hits JOIN subjects s USING(sid) JOIN targets t USING(tid)
    JOIN src.schemata c ON c.left=s.schema AND c.right=t.schema
    WHERE s.id<>t.id GROUP BY sid,tid,budget;
DROP TABLE raw_hits;
CREATE TEMP TABLE pool AS SELECT DISTINCT sid,tid FROM hits;

-- Cosine on binary term presence, with IDF as the shared mass. The common
-- terms are still present even when they were never used to open a list.
CREATE TEMP TABLE lengths AS SELECT tid,sum(idf ORDER BY term) AS mass FROM docs GROUP BY tid;
CREATE TEMP TABLE qlengths AS SELECT sid,sum(idf ORDER BY term) AS qmass FROM queries GROUP BY sid;
-- Join the bounded pool first. Joining the two vocabularies before
-- applying the pool expands universal terms into a Cartesian product.
SET disabled_optimizers='join_order,build_side_probe_side';
CREATE TEMP TABLE scores AS
    WITH shared AS (
        SELECT p.sid,p.tid,sum(q.idf) AS overlap_mass
        FROM pool p JOIN docs d ON p.tid=d.tid
        JOIN queries q ON q.sid=p.sid AND q.term=d.term GROUP BY p.sid,p.tid
    )
    SELECT sid,tid,round(overlap_mass / nullif(sqrt(mass*qmass),0),12) AS score
    FROM shared JOIN lengths USING (tid) JOIN qlengths USING (sid);
SET disabled_optimizers='';
CREATE TEMP TABLE choices AS
    SELECT sid,tid,budget,method,score
    FROM hits JOIN scores USING (sid,tid)
    CROSS JOIN (VALUES ('rare'),('adaptive')) m(method)
    WHERE method='adaptive' OR rare;
CREATE TEMP TABLE lists AS
    SELECT *,row_number() OVER (PARTITION BY method,budget,sid ORDER BY score DESC,tid) AS pos
    FROM choices QUALIFY pos<=50;
CREATE TEMP TABLE costs AS
    WITH reads AS (UNPIVOT work ON rare,adaptive INTO NAME method VALUE reads)
    SELECT method,budget,sid,reads,coalesce(n,0) AS compared
    FROM reads LEFT JOIN (
        SELECT method,budget,sid,count(*) AS n FROM choices GROUP BY method,budget,sid
    ) USING(method,budget,sid);
