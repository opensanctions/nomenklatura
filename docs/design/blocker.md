# Blocker design context

This page explains why the blocker exists, what it has to deliver, and why
memory and runtime are the forces that shape it. It describes goals and
constraints, not mechanisms. For the API, see the
[blocking index reference](../reference/blocker.md); for the component it
reads from, see the [store design context](store.md).

The main consumer is [zavod](https://zavod.opensanctions.org/), the
OpenSanctions ETL framework. The scenarios below are described by what they
ask of the blocker, not by where they live.

## Purpose

Deciding whether two entities are the same is done by a pairwise matcher,
followed by a rule or a person. Scoring every pair is quadratic: a scope of
four million entities has eight trillion pairs. The blocker picks the pairs
worth scoring. It proposes; the matcher decides.

## Goals and means

The goal is completeness. Any two entities in the data that are good
candidates for being the same should get compared. Everything else on this
page is either a way of getting there or a concession to limited resources,
and the two should not be confused with the goal.

- **Tokenization is a means.** Entities are turned into terms so that the
  right ones collide. For names that means colliding across scripts,
  spellings and word order. For everything else it means using secondary
  evidence that is not a name: identifiers, dates, addresses, phone numbers.
  Which tokens are used does not matter, only that entities that belong
  together end up sharing something.
- **Cutting frequent terms is a resource saver.** Ignoring terms that many
  entities share, by whatever name (stopwords, cost caps, budgets), exists
  only to keep memory and runtime in bounds. It has no value of its own. A
  pair lost to it is a cost that was accepted, not a result that was wanted.
- **Ranking only has to feed the next step.** Every candidate is scored
  again by the matcher, which does the real judging. Candidates do not need
  to be precise, clean or in exactly the right order. A ranking is good
  enough when the pairs worth scoring arrive within the budget.

## Model

- **Term**: a typed token derived from an entity, such as a name part, a
  normalized identifier or a date.
- **Posting list**: the entities that carry a term. Its length is the term's
  frequency.
- **Candidate**: an entity that shares at least one term with another.
- **Retrieval score**: a rough rank computed from shared terms, weighted by
  how rare they are. It orders candidates and is not a match probability.
- **Pair queue**: a bounded, ranked list of pairs for a whole scope.
- **Shortlist**: a bounded, ranked list of candidates for one entity.

The blocker works in two modes. A *self-join* finds pairs within one scope.
A *query* finds candidates in an index for entities that come from somewhere
else.

## Input

The blocker reads from a [store](store.md) view: clusters as the linker
currently groups them, restricted to matchable schemata. A cluster pools the
values of all its members, so a well-merged entity carries many names and
identifiers and collides with more of the index than a single source record.

What it uses of an entity is the evidence a person would use: names and
their parts, recognised name elements that are shared between scripts and
spellings, identifiers, dates, countries, phone numbers, email addresses,
address words and distinctive words from other text.

The property of this data that drives everything else is skew. Most terms
belong to one or a handful of entities and are cheap and decisive. A small
number belong to a large share of the scope: a common given name, a country,
a birth date in a scope of millions of people. Those few terms account for
nearly all the possible work.

Term frequencies have not been measured for this page. Scale is known from
the store: a published export has about four million entities, and the
registers that enrichment matches against are larger.

## Use scenarios

### Cross-referencing

One scope is matched against itself to find undecided duplicates. The index
is built once from the view, including external statements. The result is a
single queue of the best pairs across the whole scope, bounded to a multiple
of the number of suggestions wanted.

The queue is frozen once chosen, and the index is released before scoring
starts. The linker, the live view of the [resolver](resolver.md), is not
frozen: merges decided during the run change the
clusters, so each pair is read against the current state, and pairs that have
been decided or have collapsed into one cluster are skipped.

The run ends when enough suggestions have been made, when the queue is
empty, or when a long stretch of scored pairs has produced nothing.

### Local enrichment

Entities from subject datasets are matched against a large reference
dataset. The index is built over the target, the largest scope the blocker
sees. Subjects then arrive as a stream of queries, and each gets a shortlist
that the matcher scores.

Two things differ from cross-referencing. The work is per subject, so there
is no global ranking to wait for and results can stream. And confirmed
matches are not the blocker's job: targets with the same ID as a subject, or
already linked to it, are fetched directly, so that a decision once made
never depends on retrieval succeeding again.

### Command line and other stores

The same index serves `nk xref` over an entity file and any other store. It
is then built from assembled entities rather than from a projection of the
store.

## Quality requirements

Requirements are deliberately loose, in line with the goals above.

- **Recall is what counts.** A worthwhile pair must reach the matcher within
  the budget. Missing it is the only real failure.
- **Precision is not required.** A candidate that turns out to be nothing
  costs one matcher call.
- **The budget should go to undecided pairs.** Slots spent on pairs that
  already have a judgement produce nothing.
- **Both sides must be treated alike.** An index and the queries against it
  have to derive terms the same way, or they cannot collide.
- **Results should be reproducible.** The same data and decisions should
  give the same queue, so that runs can be compared.

Recall is currently given up in these places, each for a resource reason:

| Loss | What is missed | What it saves |
|---|---|---|
| Frequent terms do not retrieve | pairs that share only common terms, such as a common name and a birth date | the join over long posting lists |
| Shortlist cap per entity | counterparts beyond the cap for an entity with many plausible ones | memory and matcher calls per entity |
| Queue cap per run | everything ranked below the cap, until a later run | holding and scoring an unbounded queue |
| Queue chosen without judgements | undecided pairs displaced by decided ones that rank higher | consulting the linker during selection |
| Reduced evidence in the projected build | pairs that only collide on a name in another script, an address, a phone number or an email | assembling every entity to tokenize it |

The last row applies to cross-referencing from a store that can project
values without assembling entities. That build uses names as written,
identifiers and full dates. Names in different scripts collide only when an
entity already carries both forms.

## Resources

Memory and runtime are the central design problem of the blocker, not a
tuning concern. Most of its history is a history of running out of one or
the other.

### Why blocking is expensive

- **The quadratic case is still there.** A term carried by *n* entities
  implies *n²/2* pairs. Blocking removes the pairs that share nothing, but
  the pairs that share a common term remain, and there are enough of those
  to exhaust any machine.
- **Cost follows the most frequent terms, not the size of the scope.** One
  term shared by a hundred thousand entities costs more than the rest of the
  vocabulary together. A scope can double in size cheaply or become
  infeasible by gaining one such term.
- **A global ranking needs global information.** The best pairs of a scope
  cannot be known until all of it has been seen: term frequencies first, then
  every entity's candidates. Nothing can be emitted early, and whatever is
  accumulated on the way has to fit.
- **The index is as large as the data it is built from.** Vocabulary and
  postings grow with the number of entities times the terms each carries.
  Anything kept in memory per term or per entity grows with the scope.
- **Deriving terms is slow.** Name analysis is the expensive part of a
  build, and it runs once per entity. Assembling full entities just to
  tokenize them adds the store's most expensive step on top.

### The envelope

Runs are container jobs with fixed limits and no resume. In the deployment
this was written against, a cross-referencing run over the full collection
gets about 12 GB of memory, two cores and some 200 GB of scratch disk.
Enrichment jobs get between 5 and 12 GB, except for the largest registers,
which get about 50 GB and fifteen cores. Disk is the one resource that can
be had in quantity.

Within that, the blocker has to leave room for the store, the linker and the
Python process around it.

### What has been observed

These are the ways blocking has failed or come close, with the scale at
which it happened.

- **Frequent terms dominate.** On one enrichment index of a company
  register, the candidate rows implied by the most frequent terms were
  estimated at 5.3 billion, against 3.2 million for all the others.
- **Memory tracks the join, not the data.** Cross-referencing the full
  collection has peaked at 18 to 27 GB with different term selections, on a
  scope whose statements fit in a few gigabytes.
- **Term statistics alone can exhaust the budget.** Computing frequencies
  over a large register has run out of memory at a 4 GB engine limit, and
  needed more as threads were added.
- **Splitting a batch does not reduce the work.** Chunking queries staggers
  the memory peak and leaves the total join unchanged. On a small index it
  made no difference to results and was slightly slower.
- **Decided pairs pile up at the top.** In a scope that has been reviewed
  for years, hundreds of thousands of already-decided pairs outrank the
  first undecided one. A stopping rule or budget that counts them gives up
  before reaching anything new.
- **A weak ranking wastes the budget.** With term rarity left out of the
  score, a few percent of exact-name duplicates ranked below a million other
  pairs and were never reached. Ranking does not need to be precise, but it
  has to put obvious pairs within reach.
- **The largest targets are out of range.** The biggest registers are
  estimated to need tens of gigabytes of memory for an index that is held
  rather than spilled. Matching half a million subjects against a hundred
  million targets is the open scale target.

Peak memory and runtime of the current index at these scales are not
recorded on this page; the figures above come from earlier implementations
and are evidence for the forces, not a benchmark.

### What a design has to respect

- **Work per entity must be bounded.** Without a bound, a single entity made
  of common terms can cost as much as the rest of the run.
- **Memory must not grow with batch size times candidates.** Joining a whole
  batch of queries against the index at once multiplies the two.
- **A limit given to an embedded engine is not a limit on the process.** An
  engine's memory setting typically covers its buffers only. Its other
  allocations, its threads, and everything else in the process come on top,
  and more threads mean more memory.
- **The blocker never runs alone.** It shares the process with one or two
  stores, the linker and the consumer's own state, and during a build with
  the scan that feeds it.
- **Failure is total.** A process killed for memory loses the run. Nothing
  is resumable, so a design that is usually within its budget is not good
  enough.
- **Disk is available and temporary.** Staging on disk during a build, and
  discarding it afterwards, is the cheap resource.
- **Release early.** Once a pair queue is chosen the index is no longer
  needed, and scoring is the longest phase of a run.

## Lifecycle

An index is built from one view for one run and deleted when it is closed.
It is a snapshot: it reflects the clusters as they were when it was built
and is not updated as the linker changes. Consumers compensate by reading
entities from the store, which does follow the linker, at the moment a pair
is used.

## Forces and constraints

- Completeness is the goal; every cut is a resource concession and should be
  recognisable as one.
- The matcher is the judge, so the blocker can be approximate, but it cannot
  be forgetful.
- Cost is governed by the frequency of the commonest terms.
- Global ranking for cross-referencing and streaming shortlists for
  enrichment are different problems that share an index.
- The index is frozen while the linker moves.
- Build cost is paid on every run, and for enrichment it is paid over the
  largest scope there is.
- Memory is the hard limit, runtime the soft one, disk the cheap one.

## Non-goals

- Deciding matches, or producing a score that means anything outside the
  ranking.
- A clean candidate list. Noise is acceptable; omission is not.
- A persistent or incrementally updated index.
- Any particular tokenization, stopword list or ranking formula. These can
  change freely as long as the goals are met.
