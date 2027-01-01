# Store design context

This page explains why the store exists, what reads from it, and which
constraints shape its design. It describes forces, not mechanisms: table
layouts, codecs and tuning live in the code. For the API, see the
[store reference](../reference/store.md).

The main consumer is [zavod](https://zavod.opensanctions.org/), the
OpenSanctions ETL framework. The scenarios below are taken from how it uses
the store, but are described by what they do to the store rather than by
where they live.

## Purpose

Data arrives as statements: one row per value an entity has, tagged with the
dataset that asserted it. Deduplication decisions live elsewhere, in the
resolver. The store is where the two meet. Statements about source entities
go in; entities merged along the resolver's clusters come out, restricted to
the datasets a reader asked for.

Everything that needs whole entities reads them through the store: exporters,
the blocking index, the matcher, enrichers and the review tools.

## Model

- **Statement**: one property value of one entity in one dataset, with a
  stable ID, language, original value, origin and first/last seen times.
- **Source entity**: the statements that share an `entity_id`. This is the ID
  a data source or crawler assigned.
- **Cluster and canonical entity**: the resolver groups source IDs that refer
  to the same thing. A cluster is read as one entity under its canonical ID.
- **Linker**: the read-only view of the [resolver](resolver.md) that maps any ID to its
  canonical ID and a canonical ID to its members. A *frozen* linker is a
  snapshot. A *live* linker follows the resolver as judgements are made.
- **Scope and view**: a store is bound to a dataset (often a collection of
  many). A view narrows that to a scope; statements from datasets outside the
  scope are invisible, and an entity with no visible statements does not
  exist in that view.
- **External statements**: enrichment candidates that have not been accepted
  into a dataset. A view either includes or excludes them. An entity made
  only of external statements is absent from a view that excludes them.
- **References and reverse edges**: an entity-typed value points at another
  entity. Following it outward needs a lookup by ID. Finding who points at an
  entity needs a reverse edge, which the store has to maintain.

## Input

The store is built from statement relations with a fixed set of twelve
columns (see `nomenklatura/duck.py`). In practice these are parquet
artifacts, one per dataset version.

- **Order.** Each artifact is sorted by `(entity_id, prop, id)`, so an entity
  is one contiguous run within an artifact. A scope of several artifacts is
  several sorted runs with overlapping keys. Roughly a quarter of entity IDs
  occur in more than one dataset, mostly shared identifiers such as Wikidata
  QIDs.
- **Record size.** Entities are small: a median of 6 to 14 statements, and
  values with a median length of 10 to 13 characters. The tail is long. A few
  entities have hundreds of statements and a few values run to tens of
  kilobytes; the format allows values of megabytes.
- **Repetition.** Schema, property, dataset, language and origin take few
  distinct values, and property values repeat heavily: about a quarter of
  rows carry a distinct value. The statement ID is the exception. It is a
  40-character hash, does not compress, and accounts for about two thirds of
  an artifact's compressed bytes.
- **Edges.** A large share of entities are relationships (occupancies,
  sanctions, ownerships, directorships), and more than a tenth of all rows
  are references to other entities.
- **Skew.** Datasets range from a few dozen rows to tens of millions. The
  median dataset has a few thousand.

These figures come from one small dataset artifact and from a 38 million row
published export of about 500 datasets. In the full collection, about half
of all statements are external. Not measured: the largest company registers
that enrichment matches against, which are larger than anything in that
export.

## Use scenarios

### Nested traversal (export)

Every entity in the scope is read once, in any order, fully assembled. For
almost every one, the reader then builds a nested picture of it: the entities
it references, and the entities that reference it, such as the sanctions,
addresses and ownerships attached to a company. Some of those neighbours are
read again when they come up as entities in their own right.

The linker is frozen and external statements are excluded. What matters is a
fast sequential scan, fast reverse edges, and cheap repeated reads of the
same small neighbourhoods.

### Blocker building

The [blocking index](blocker.md) needs one pass over the matchable entities
of a scope.
For cross-referencing a scope against itself it needs only the name,
identifier and date values of each cluster, and whether the cluster consists
of external statements only, and can skip entity assembly entirely. For enrichment the index is built from assembled entities, because
it shares a tokenizer with the query side.

Either way this is a full scan that touches a subset of schemata and a subset
of properties, and uses no reverse edges.

### Blocker querying and pair scoring

Cross-referencing takes a ranked queue of candidate pairs from the blocker
and reads both sides of each pair to score them. These are random reads of
clusters by ID, in the tens to hundreds of thousands per run.

The linker is live. A merge decided in the middle of a run has to be visible
to the very next read, and a pair that has been decided in the meantime
should be skipped before any entity is assembled. External statements are
included.

### Local enrichment

Enrichment matches the entities of some subject datasets against a large
reference dataset, such as a company register. Two stores are open at once.

The *target* store holds the reference dataset. It is a single dataset, the
largest scope any scenario builds, and uses a frozen linker. It is scanned
once to build a blocking index, then read by batched lookup for the
candidates of each subject. Reverse edges are followed only from confirmed
matches, to bring along their officers, owners and addresses.

The *subject* store spans several datasets and uses a live linker. It is
scanned by schema to produce queries, and its entities are fetched again by
ID when they have candidates.

Remote enrichers use only the subject half: one scan, external statements
included.

### Interactive review

The dedupe interface, edge deduplication and reconciliation tools read a
handful of entities at a time, with their neighbours, against a live linker
that changes with every decision. Volume is low and latency matters more
than throughput.

### Comparison

| Scenario | Scope | Linker | External | Full scan | Random reads | Reverse edges |
|---|---|---|---|---|---|---|
| Nested traversal | one dataset or a collection | frozen | excluded | yes, assembled | neighbours | nearly every entity |
| Blocker building | any | either | either | yes, partly without assembly | no | no |
| Pair scoring | large collection | live | included | no | many, in pairs | no |
| Enrichment target | one very large dataset | frozen | excluded | once | batched | confirmed matches only |
| Enrichment subject | several datasets | live | optional | by schema | batched | no |
| Interactive review | any | live | included | no | few | yes |

## Lifecycle

A store is built for one fixed set of dataset versions, used by one process
for one run, and thrown away. Its contents never change after the build. The
only thing that changes during a run is the linker, and with it the grouping
of source entities into clusters.

A run that fails is restarted from the artifacts, so a half-built store has
no value and needs no recovery.

## Resources

Memory and runtime are a primary design consideration for the store, not a
tuning concern. Much of its history is a history of exceeding one or the
other, and the same is true of the [blocker](blocker.md) that reads from it.

### The envelope

Runs are container jobs with fixed limits and no resume: a job killed for
memory starts again from the artifacts. In the deployment this was written
against, an ordinary dataset job has about 2 GB of memory, less than two
cores and 9 GB of scratch disk. Exporting the full collection has 11 GB and
two cores. Cross-referencing has about 12 GB. A handful of register jobs
have about 50 GB and fifteen cores. Disk can be raised to hundreds of
gigabytes; memory cannot be raised much further.

The store never has that memory to itself. Depending on the scenario it
shares the process with a second store, a blocking index, the linker, a
second database used to compute deltas, and the Python process that
assembles and exports entities.

### Where time and memory go

On the full collection, about four million entities and tens of millions of
statements, measured on a development machine:

| Phase | Time | Note |
|---|---|---|
| Build | minutes | |
| Full scan with assembly | a minute or two | |
| Nested traversal of every entity | ten minutes to an hour | dominated by reverse edges |

- **Ordering the input sets the memory peak, where the input is ordered.**
  A store that keeps one record per entity has to sort all statements of a
  multi-dataset scope, and the sort takes whatever memory it is given:
  several gigabytes, or less with as much temporary disk instead. A store
  that keeps statements as they arrive needs no sort, and its build memory
  stays in the hundreds of megabytes whatever the scope.
- **Traversal sets the runtime.** Following reverse edges for every entity
  takes several times longer than scanning them.
- **A few entities are pathological.** A position held by thousands of
  people, or an organisation referenced thousands of times, has a
  neighbourhood thousands of entities wide. In one backend fewer than a
  hundred such entities, out of four million, took half of the traversal
  time.

### What has been observed

- **A sort that does not spill.** Ordering directly over a union of many
  artifact scans runs out of memory on a large collection, where sorting a
  staged table spills to disk without trouble.
- **Cost per input file.** A filter or join applied to each artifact of a
  scope separately multiplies its memory by the number of artifacts, which
  is in the hundreds.
- **Lookups one entity at a time.** A consumer that fetches entities
  singly ran at a few thousand entities a minute, which is most of a day for
  the full collection.
- **Batch size against round trips.** Prefetching neighbours in batches of
  ten thousand rather than one thousand cut a traversal to a third of its
  time, at the price of holding the larger batch.
- **A limit on an engine is not a limit on the process.** An embedded
  engine's memory setting covers its buffers. Its other allocations, its
  threads and the surrounding process come on top, and more threads need
  more memory. Jobs have been killed while the engine was within its
  setting.
- **Small budgets fail on fixed costs.** Derived from a 2 GB job, a store's
  share can be a few hundred megabytes, which has been too little to build
  an index or deduplicate the input of even a mid-sized collection.
- **Disk fills too.** Scratch space is cheap but finite, and jobs have been
  evicted for exceeding it while converting or sorting the largest inputs.

A register of tens of millions of statements builds in minutes, and an
enrichment run with two stores and a blocking index open stays within a few
gigabytes. Not measured: the largest registers, which are larger still.

## Forces and constraints

- **Build cost is paid on every run.** Nothing is reused, so time spent
  organising the data competes directly with the reads it speeds up. A
  scenario that reads a small part of the store still pays for all of it.
- **Input order is only partly given.** A single artifact arrives grouped by
  entity. Several artifacts do not, and the same entity ID can appear in
  more than one. A store that needs each entity contiguous has to sort; one
  that keeps statements does not.
- **Cluster membership is resolved on read.** A live linker rules out
  storing merged entities. The store keeps source entities and combines them
  when asked.
- **Reverse edges follow the clusters.** An edge recorded at build time
  points at a source ID. Which canonical entity that is, and whether the
  edge is visible in a given scope, is only known at read time.
- **Scans and random reads both matter.** No scenario does only one, and the
  largest stores see both.
- **Reverse edges are not needed by everyone.** Traversal depends on them
  for almost every entity; pair scoring never uses them. Their build cost
  falls on both.
- **Assembly is the expensive step.** Turning statements into an entity
  costs more than fetching them. Readers that only need a few values, or
  that may discard a candidate, benefit from deciding before assembly.
- **Memory is the hard limit, runtime the soft one, disk the cheap one.**
  See [Resources](#resources). A design that is usually within its memory
  budget is not good enough, because exceeding it loses the run.
- **Neighbourhoods are unbounded.** Work per entity has to be capped or
  streamed, since a single entity can be referenced by thousands.
- **Scopes filter at read time.** One store serves views of different
  scopes, so scope cannot be decided at build time. External statements can
  be left out at build time only when no reader of that store will ask for
  them, as in an export.
- **Statement order within an entity is not given.** Two source statements
  can resolve to the same statement ID once their references are resolved,
  and assembly keeps the first one read. Which one that is depends on the
  order a backend reads in.

## Non-goals

- A durable database. Artifacts are the durable form.
- Incremental updates to stored statements.
- Sharing a store between processes or runs.
- Ad hoc queries. Readers scan, look up by ID, or follow an edge.

## Backends

The `Store` and `View` interface in `nomenklatura/store/base.py` is shared by
several implementations: `MemoryStore` for file-based command line use,
`SQLStore` and `LevelStore` for persistent statement storage,
`DuckDBBatchStore` for reading statement relations through DuckDB, and
`RedbStore`, which is built in bulk from statement files and read through
the Rust core. The scenarios on this page are the ones the last two
are designed for.
