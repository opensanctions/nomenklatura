# nomenklatura

Nomenklatura de-duplicates and integrates different [Follow the Money](https://followthemoney.tech/) entities. It serves to clean up messy data and to find links between different datasets.

![screenshot](./docs/screenshot.png)

## Usage

You can install `nomenklatura` via PyPI:

```bash
$ pip install nomenklatura
```

### Command-line usage

Much of the functionality of `nomenklatura` can be used as a command-line tool. In the following example, we'll assume that you have a file containing [Follow the Money](https://followthemoney.tech/) entities in your local directory, named `entities.ijson`. If you just want try it out, you can use the file `tests/fixtures/donations.ijson` in this repository for testing (it contains German campaign finance data).

With the file in place, you will cross-reference the entities to generate de-duplication candidates, then run the interactive de-duplication UI in your console, and eventually apply the judgements to generate a new file with merged entities:

```bash
# generate merge candidates using an in-memory index:
$ nomenklatura xref entities.ijson
# note there is now a sqlite database, `nomenklatura.db` that contains de-duplication info.
$ nomenklatura dedupe entities.ijson
# will pop up a user interface.
$ nomenklatura apply entities.ijson -o merged.ijson
# de-duplicated data goes into `merged.ijson`:
$ cat entities.ijson | wc -l
474
$ cat merged.ijson | wc -l
468
```

The resolver graph database location can be customised by setting the environment variable `NOMENKLATURA_DB_URL`

### Programmatic usage

The command-line use of `nomenklatura` is targeted at small datasets which need to be de-duplicated. For more involved scenarios, the package also offers a Python API which can be used to control the semantics of de-duplication.

* `nomenklatura.Dataset` - implements a basic dataset for describing a set of entities.
* `nomenklatura.Store` - a general purpose access mechanism for entities. By default, a store is used to access entity data stored in files as an in-memory cache, but the store can be subclassed to work with entities from a database system.
* `nomenklatura.blocker.Index` - a cross-reference blocker for correlating entities inside of a dataset, or across different datasets.
* `nomenklatura.Resolver` - the core of the de-duplication process, the resolver is essentially a graph with edges made out of entity judgements. The resolver can be used to store judgements or get the canonical ID for a given entity.

All of the API classes have extensive type annotations, which should make their integration in any modern Python API simpler.

## Design

This package offers an implementation of a data deduplication framework centered around the FtM data model. The idea is the following workflow:

* Accept FtM-shaped entities from a given source (e.g. a JSON file, or a database)
* Build an inverted index of the entities for dedupe blocking
* Generate merge candidates using the blocking index and FtM compare
* Provide a SQL persistence abstraction for merge challenges and decisions
* Provide a text-based user interface to let users make merge decisions
* Export consolidated entities that cluster source entity data

The [Enrichment](nomenklatura/enrich/README.md) framework enables linking entities to records in other data sources, and enriching them with information from those records.

Later on, the following might be added:

* A web application to let users make merge decisions on the web

### Resolver graph

The Python `Resolver` writes judgements, history and suggestions to SQL.
Its `linker` property exposes a live Rust index of positive clusters and
negative or unsure decisions. Pass this handle wherever a store expects a
`Linker`. Keep the resolver for writes.

```python
from nomenklatura import Resolver
from nomenklatura.db import make_session

with make_session() as session:
    resolver = Resolver(session, create=True)
    resolver.load_into_memory()
    linker = resolver.linker
    canonical = linker.get_canonical("a")
    eligible = linker.check_candidate("a", "b")
```

A successful decision updates the same handle immediately. After a rollback
of pending decisions the next read reloads the graph. Use
`resolver.load_into_memory()` to pick up commits from other sessions.
Materialized store views still need their own updates after a merge.

All linkers use the Rust cluster index. Use `Linker()` for an empty
snapshot and `resolver.get_linker()` for an independent snapshot of
positive decisions. To share identifiers without sharing cluster state,
pass `pool=resolver.linker.pool`. Call `linker.add(left, right)` to load
pairs into a standalone linker. The constructor no longer accepts a
mapping and `get_linker()` no longer takes a backend argument. See the
[native linker measurements](plans/native-resolver.md).

## Reading

* https://dedupe.readthedocs.org/en/latest/
* https://github.com/OpenRefine/OpenRefine/wiki/Reconcilable-Data-Sources
* https://github.com/OpenRefine/OpenRefine/wiki/Clustering-In-Depth
* https://github.com/OpenRefine/OpenRefine/wiki/Reconciliation-Service-API


## Contact, contributions etc.

This codebase is licensed under the terms of an MIT license (see [LICENSE](/LICENSE)).

We're keen for any contributions, bug fixes and feature suggestions, please use the GitHub issue tracker for this repository.

Nomenklatura is currently developed thanks to a Prototypefund grant for [OpenSanctions](https://opensanctions.org). Previous iterations of the package were developed with support from [Knight-Mozilla OpenNews](http://opennews.org) and the [Open Knowledge Foundation Labs](http://okfnlabs.org).

### Developing the Rust extension

Source builds need Python 3.11+ and Rust 1.90+ with Cargo. In an activated
virtual environment, install the package and its development dependencies.

```bash
python -m pip install -e '.[dev]'
make develop-debug
make check
```

Maturin builds `nomenklatura._core` from `rust/`. Rebuild after changing Rust
code. Use `make rust-test` for standalone Rust tests and `make rust-fmt` to
format the sources. Use `make develop` for optimized builds before timing.

### Entity blocking

```bash
nk xref entities.ftm.json --limit 5000
```

Xref and local enrichment use the same Rust/redb index. It indexes a
snapshot of an FtM view, probes rare terms first and discounts repeated
evidence within a field. Retrieval scores can exceed one. The ER matcher
scores suggestions and drives automatic merges.

Xref keeps a bounded queue of up to `limit * limit_factor` pairs. It releases
the index before scoring, checks each pair against live resolver decisions
and stops after `limit` suggestions. For internal deduplication,
`index.pairs(max_pairs)` now yields `(left_entity, right_entity, retrieval_score)`.
The iterator reads each pair against the current graph so merges between
yields are visible. Pairs that already have a judgement when the queue is
chosen take no place in it.

The index derives its terms from property values in native code: names,
identifiers, phone numbers, email addresses, URLs, full dates and addresses.
With a redb store, xref reads those values without assembling entities;
other stores pass the values of assembled entities. Enrichment applies the
same rules to targets and subjects.

```python
from contextlib import closing
from pathlib import Path
from nomenklatura.blocker import Index

with closing(Index(target_view, Path("work"))) as index:
    index.build()
    for subject_id, matches in index.match_entities(subjects):
        for target_id, retrieval_score in matches:
            print(subject_id, target_id, retrieval_score)
```

Each matchable subject with an ID gets a group, including those with no
matches. Fetch direct IDs and confirmed aliases separately. Closing the
index removes its temporary files.

The previous DuckDB blocker options, backend and ranking selectors and
unscored xref mode have been removed. See the [enrichment benchmark](plans/enrichment-performance.md)
for resource measurements and limitations.

### Releasing

```bash
bump-my-version bump patch
git push && git push --tags
```
