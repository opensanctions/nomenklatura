# Blocking index

The blocking index finds candidate duplicate pairs by shared terms, so that only a small fraction of all possible entity pairs needs to be scored.

Comparing every entity against every other entity is quadratic: a dataset of one million entities has half a trillion pairs. Blocking cuts this down by deriving terms from each entity and only pairing entities that share at least one. Each candidate pair gets a rough similarity score that weighs shared terms by their rarity across the index. That score ranks candidates for the more expensive [matching](matching.md) stage; it is not itself a match decision.

The index is a temporary [redb](https://www.redb.org/) file, built for one run and deleted when it is closed. The `nk xref` command builds it under its data path (`nomenklatura.data/xref-index` by default) and feeds the resulting candidate pairs to a scoring algorithm. See the [deduplication tutorial](../tutorial.md) for the full workflow.

## Terms

Terms are derived from the values of matchable properties, by the same native code for indexed entities and for the entities matched against them. The type of a property decides how its values are read:

| Kind | Property types | Terms |
|---|---|---|
| name | name | each word of three or more characters (two or more outside ASCII), and its transliteration to ASCII; the sorted ASCII words of the name as one fingerprint; the consonant skeleton of each word; each sorted pair of skeletons, for names with two to eight of them |
| identifier | identifier, phone, email, url, ip | the value in uppercase, reduced to ASCII letters and digits, if three or more remain |
| date | date | the full day; a year or a month yields nothing |
| address | address | each word of three or more characters, transliterated to ASCII |

- **Words of a name** are lowercased and split on whitespace and punctuation. Apostrophes, and the soft and hard signs that transliteration writes as quotes, are removed without splitting the word, so `O'Brien` is `obrien` and `Ольга` is `olga`.
- **A skeleton** is an ASCII word without `a e i o u y w` and with doubled letters collapsed, of at least two letters: `Mohammed` and `Muhamad` are both `mhmd`.
- **URLs** lose their scheme and a leading `www.` before the identifier rule applies.

The kind is also the category of evidence in the score: several shared terms of one kind count for less than the same number spread over kinds.

## Build

A term is stored as a 64-bit hash, so the index keeps no vocabulary. Entities are added in batches; their postings go to a sort buffer of fixed size (64 MB) that is written to a temporary file next to the index whenever it is full. Finalizing merges those files twice: once by term, to write each term's list of entities, and once by entity, to write each entity's terms together with how many entities carry them. Memory during a build is therefore the sort buffer plus redb's cache, whatever the number of entities or distinct terms. The temporary files take about as much disk as the postings themselves and are gone when the build ends.

The redb index used by xref and local enrichment has its own setting:

- `NOMENKLATURA_BLOCKER_CACHE` — page cache in megabytes for the index, while it is built and searched (default `64`). `Index` also takes it as `cache_mb`. This is a cache size, not a memory limit: the process grows by two to three times any increase.

## Shortlists

For enrichment, each subject gets a shortlist of the indexed entities that share terms with it. The posting lists of its rarest terms are read first, until a budget of postings is used: a term whose list no longer fits in what is left ends the search. A term is rarer the fewer entities carry it; for an entity that is not itself in the index, that count is the length of the term's list. The entities found are scored on all the terms they share with the subject, and the best 50 of compatible schema are kept.

## Pair queue

Cross-referencing does not search entity by entity. It reads every posting list once, and each list that is no longer than the budget yields all the pairs of its entities. A pair is therefore a candidate if its two entities share at least one term that few enough entities carry, however many pairs either of them is in. The pairs are sorted on disk, scored, sorted again by score and read back best first as the caller consumes them, so only the pairs that are consumed are ever resolved to entities.

A candidate pair is scored on all the terms it shares, including those of lists too long to yield pairs, exactly as a shortlist scores it.

The queue can be as long as the scope's short lists make it: `pairs` and `xref` stop reading after the number of pairs they are asked for, but nothing shorter is chosen in advance. What that costs is temporary disk next to the index, 10 bytes for every term a candidate pair shares through a short list and 16 bytes per scored pair, and time in proportion. Memory does not grow with the number of pairs: it is the sort buffer (`sort_mb`, 256 MB by default), about 40 bytes per entity, four bytes for each posting of a list over the budget, and the pairs of clusters the linker holds a judgement between.

A pair that could not become a suggestion takes no place in the queue. These are never written out:

- pairs of schemata that cannot match;
- pairs of two entities that consist of external statements only: two unverified suggestions have nothing to anchor to each other;
- pairs in which neither entity is of the `range` schema, when xref is given one;
- pairs of two Wikidata items, when the caller asks for it, as `xref` does.

Pairs the linker has already merged or judged, as of the moment the queue is made, are dropped before the queue is ordered.

Entities of the schemata passed to xref as `exclude_schemata`, and of schemata that descend from them, are not indexed at all, so they appear in no pair. Some schemata, such as Address, consist of short near-identical records that would otherwise crowd the queue.

Decisions made while the queue is being consumed are checked again when each pair is read. Shortlists for enrichment apply none of these.

With the `neighbour_limit` option, a pair is passed over while the queue is read if either of its entities has already been returned in that many pairs. It is off by default: an entity with many good counterparts keeps all of them, at the price of a queue in which one large group of near-identical records can take many places.

## Posting budget

The budget is 150 unless the `posting_budget` option of the index says otherwise (`xref` takes it in `blocker_options`). For the pair queue it is the longest list that is paired up, and it cannot exceed 16,383. For a shortlist it is the number of postings one search may read. It is the main lever on cost: a larger budget reaches candidates that only share more common terms, and since a list of *n* entities holds *n²/2* pairs, the pair queue's disk and time grow much faster than the budget.

## Queue order

The score of a pair's shared terms is a sum, so it grows with the number of terms a record has: two organisations whose long names are given in several scripts share more than two persons with the same name and birth date ever can. Ordered by that score, the queue would mostly hold term-rich records that resemble each other, ahead of short records that agree completely.

The queue is therefore ordered by a score between 0 and 1 that asks how much of what the two entities could share they do share:

- the score of the pair's shared terms is divided by the geometric mean of the scores each entity would have against a copy of itself;
- the result is multiplied by `s / (s + 10)`, where `s` is the score of the shared terms, so that full agreement on very little — two records that consist of one common word — stays behind agreement on more.

This is the score returned with each pair. Pairs of equal score are ordered by their entity IDs, so the same data and decisions give the same queue. Enrichment results carry the plain score of the shared terms.

## Interface

::: nomenklatura.blocker.Index
