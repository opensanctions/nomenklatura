-- Input views "registry" and "sanctions" contain Zavod statements.
-- No identifiers or resolver links enter the scoring tables.
CREATE TEMP TABLE subjects AS
    SELECT DISTINCT entity_id AS sid, value AS nm FROM sanctions
    WHERE schema='Company' AND prop='name' AND NOT external;
CREATE TEMP TABLE targets AS
    SELECT DISTINCT entity_id AS tid, value AS nm FROM registry
    WHERE schema IN ('Company','Organization','LegalEntity')
      AND prop='name' AND NOT external;

-- Use all name statements. Keep short words in adjacent pairs, even when
-- neither component can pass the unigram document frequency filter.
CREATE MACRO words(s) AS regexp_split_to_array(
    trim(regexp_replace(translate(strip_accents(lower(s)), 'ł','l'),
         '[^a-z0-9]+',' ','g')), ' ');
CREATE MACRO keys_for(w) AS list_concat(
    list_filter(w, lambda t: len(t) >= 3),
    list_transform(range(1, len(w)), lambda i: w[i] || ' ' || w[i+1]));
CREATE TEMP TABLE queries AS
    SELECT DISTINCT sid, unnest(keys_for(words(nm))) AS term FROM subjects;
CREATE TEMP TABLE docs AS
    SELECT tid, words(nm) AS w FROM targets;
CREATE TEMP TABLE lengths AS
    SELECT tid, sum(len(list_filter(w, lambda t: len(t)>=3))) AS dl
    FROM docs GROUP BY tid;
-- Store only the postings touched by this fixed workload. All registry
-- entities still contribute to document frequencies and mean name length.
CREATE TEMP TABLE postings AS
    SELECT tid, term, count(*) AS tf FROM (
        SELECT tid, unnest(keys_for(w)) AS term FROM docs
    ) WHERE term IN (SELECT term FROM queries)
    GROUP BY tid, term;
CREATE TEMP TABLE term_hits AS
    WITH freq AS (
        SELECT term, count(*) AS df FROM postings GROUP BY term
        HAVING count(*) <= 5000
    ), stats AS (
        SELECT count(*) AS n, avg(dl) AS avgdl FROM lengths
    )
    SELECT sid, tid, term, contains(term,' ') AS compound,
        ln(n / df) AS idf,
        ln(1 + (n - df + 0.5) / (df + 0.5))
            * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * dl / avgdl)) AS bm25
    FROM queries JOIN postings USING (term) JOIN freq USING (term)
    JOIN lengths USING (tid) CROSS JOIN stats WHERE sid <> tid;

CREATE TEMP TABLE alternative AS
    WITH scores AS (
        SELECT sid, tid,
            sum(idf ORDER BY term) FILTER (WHERE NOT compound) AS rare,
            sum(bm25 ORDER BY term) FILTER (WHERE NOT compound) AS bm25,
            sum(bm25 ORDER BY term) AS compound,
            -- Follow-up after inspecting legal suffix collisions. Require
            -- five characters across the two words, excluding the space.
            sum(bm25 ORDER BY term) FILTER (WHERE NOT compound OR len(term) >= 6) AS filtered
        FROM term_hits GROUP BY sid, tid
    ), methods AS (
        UNPIVOT scores ON rare, bm25, compound, filtered INTO NAME method VALUE score
    )
    SELECT method, sid, tid, score,
        row_number() OVER (PARTITION BY method, sid ORDER BY score DESC, tid) AS pos
    FROM methods QUALIFY pos <= 200;

-- Establish evaluation links only after ranking. The entity ID convention
-- comes from the KRS crawler. Verify it against an actual registration field.
CREATE TEMP TABLE labels AS
    WITH numbers AS (
        SELECT entity_id AS sid, value AS nr FROM sanctions
        WHERE schema='Company' AND prop='registrationNumber' AND NOT external
          AND regexp_full_match(value,'[0-9]{10}')
    ), pairs AS (
        SELECT DISTINCT sid, entity_id AS tid FROM numbers
        JOIN registry ON entity_id='oc-companies-pl-' || nr AND value=nr
        WHERE prop='registrationNumber' AND NOT external
          AND sid IN (SELECT sid FROM subjects) AND entity_id IN (SELECT tid FROM targets)
    ), tax AS (
        SELECT s.entity_id AS sid, t.entity_id AS tid FROM sanctions s
        JOIN registry t ON s.value=t.value
        WHERE s.prop='taxNumber' AND t.prop='taxNumber'
          AND NOT s.external AND NOT t.external
    )
    SELECT sid, tid, EXISTS(SELECT 1 FROM tax WHERE tax.sid=p.sid AND tax.tid=p.tid)
        AS tax_confirmed FROM pairs p;

CREATE TEMP TABLE ranked AS
    SELECT *, count(*) OVER tie_group AS ties_in_list,
        max(pos) OVER tie_group AS last_tied_pos
    FROM (
        SELECT 'nk' AS method, sid, tid, score, pos FROM baseline
        UNION ALL SELECT * FROM alternative
    ) WINDOW tie_group AS (PARTITION BY method,sid,score);
CREATE TEMP VIEW subject_names AS
    SELECT sid, string_agg(nm,' | ' ORDER BY nm) AS subject FROM subjects GROUP BY sid;
CREATE TEMP VIEW target_names AS
    SELECT tid, string_agg(nm,' | ' ORDER BY nm) AS target FROM targets GROUP BY tid;
CREATE TEMP TABLE results AS
    SELECT method, sid, tid, tax_confirmed, pos, score, ties_in_list, last_tied_pos
    FROM labels CROSS JOIN (VALUES ('nk'),('rare'),('bm25'),('compound'),('filtered')) m(method)
    LEFT JOIN ranked USING (method,sid,tid);

CREATE TEMP VIEW summary AS
    WITH budget AS (
        SELECT method, count(*) AS candidates, count(DISTINCT sid) AS with_hits,
            count(*) FILTER (WHERE pos<=10) AS candidates_at_10
        FROM ranked GROUP BY method
    )
    SELECT method, count(*) AS links,
        count(*) FILTER (WHERE pos=1 AND ties_in_list=1) AS unique_first,
        count(*) FILTER (WHERE pos=1) AS top1,
        count(*) FILTER (WHERE pos<=10) AS top10,
        count(*) FILTER (WHERE last_tied_pos<=10) AS top10_whole_tie,
        count(*) FILTER (WHERE pos<=50) AS top50,
        count(pos) AS top200,
        count(pos) FILTER (WHERE tax_confirmed) AS tax_top200,
        (SELECT count(*) FROM subject_names) - with_hits AS empty,
        candidates_at_10, candidates
    FROM results JOIN budget USING (method) GROUP BY ALL ORDER BY method;
