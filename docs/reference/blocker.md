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

## Retrieval

Each entity's shortlist is found by reading the posting lists of its rarest terms first, until a budget of 100 postings is used. The entities found are scored on all the terms they share with the query, and the best 50 of compatible schema are kept. Cross-referencing combines the shortlists of all entities into one queue of the best pairs.

## Interface

::: nomenklatura.blocker.Index
