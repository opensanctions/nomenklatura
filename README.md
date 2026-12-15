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

For an independent positive-only export snapshot, use `resolver.get_linker()`
or `resolver.get_linker(backend="native")`. See the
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

### Native entity blocking

DuckDB is the default. To try the Rust blocker on a short review queue,
select the native backend and normalized ranking explicitly.

```bash
nk xref entities.ftm.json --blocker native --ranking normalized --limit 5000
```

In Python pass `blocker_options={"backend": "native", "ranking": "normalized"}`
to `xref()`. The default posting budget is 100 per query. Each endpoint can
nominate up to 50 neighbours. Set `posting_budget` and `max_candidates` in
the options to change those limits. The temporary index lives under the
xref index directory. It closes before scoring. The pair queue keeps up
to `limit * limit_factor` entries in memory, including candidates the live
resolver may later skip. Xref stops at `limit` suggestions. On sanctions,
normalized ranking found more corroborated identities in a short run.
Cosine covered more identities over 50,000 comparisons.

For enrichment, build a snapshot from an eligible target view once and
query it with a stream of subjects. Use a fresh path when the data,
resolution or tokenizer changes.

```python
from pathlib import Path
from nomenklatura.blocker import native

path = Path("targets.redb")
native.build(path, target_view.entities())
with native.open_index(path, memory=64) as index:
    for subject_id, matches in native.match_entities(index, subjects):
        for target_id, retrieval_score in matches:
            print(subject_id, target_id, retrieval_score)
```

The cache size is in MiB. Keep a single handle open for repeated queries.
Each matchable subject with an ID gets a result, including empty lists.
Same-ID matches and confirmed links should be retrieved separately.

Native xref defaults to `cosine` and `native.match_entities` defaults to
`normalized`. Pass `ranking="cosine"` to recover the prior enrichment order.
Both modes support `cosine`, `idf`, `saturated` and `normalized`. The latter
three are unbounded retrieval scores and require ER scoring in xref. Only
the ER scorer should drive automatic merges. A token shared by every
record contributes zero weight, so tiny uniform collections can return
empty lists. See [evaluation and rollout](plans/blocker-ranking.md).

### Releasing

```bash
bump-my-version bump patch
git push && git push --tags
```
