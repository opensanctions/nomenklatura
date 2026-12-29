# Resolver design context

This page explains what the resolver records, what is derived from it, how
it changes over time, and what that does to the [store](store.md) and the
[blocker](blocker.md). It describes semantics and forces, not mechanisms.
For the API, see the [resolver reference](../reference/resolver.md).

The main consumer is [zavod](https://zavod.opensanctions.org/), the
OpenSanctions ETL framework, together with an internal layer that makes
decisions with language models. Figures on this page come from a copy of the
OpenSanctions resolver taken in December 2026 and are rounded.

## Purpose

The resolver is the record of which entities are the same and which are not.

Everything else in the system is regenerated. Datasets are crawled again,
stores are rebuilt for every run, a blocking index lives for minutes. The
resolver is the one thing that accumulates. It holds five years of decisions,
a large part of them made by people, and none of them can be recomputed from
the data.

That makes it the place where mistakes last. A wrong value in a dataset is
gone at the next crawl. A wrong merge stays until someone finds it.

## What is recorded: a graph of pairs

The resolver stores edges between identifiers. An edge says one thing about
one pair: these two are the same, they are not, someone could not tell, or
somebody should look. It also says who made it and when.

- **Identifiers are opaque.** The resolver knows IDs, not entities. It does
  not know which dataset an ID comes from, what kind of thing it names, or
  whether it still exists in any dataset.
- **One live edge per pair.** A new decision about a pair replaces the old
  one.
- **Replaced edges are kept.** They are marked as deleted rather than
  removed, so the record is also a history. About half of all rows ever
  written are of this kind.

Everything below is derived from these edges. Nothing else is stored: no
clusters, no canonical IDs, no entity data.

## What is derived: entities

### Clusters

Positive edges are transitive. If *a* is *b* and *b* is *c*, then *a* is *c*
without anyone having said so. A cluster is therefore a connected component
of positive edges, and one cluster is read as one entity.

Transitivity is what makes a few decisions go a long way, and it is also
where the risk is:

- A judgement about two records becomes a statement about everything
  already merged with either of them. Whoever decided saw two entities as
  they were at that moment, not the cluster that results.
- One edge can join two large clusters. No single decision in the chain
  need be wrong for the result to be.
- Membership is a property of the whole graph. No edge says that *a* and
  *c* are the same, so no edge can be removed to make them different.

In the copy examined there are about 570,000 clusters over 1.7 million
identifiers. Most are small: the median cluster has two identifiers, one in
a hundred has fourteen or more, and the largest has about 250.

### Canonical identifiers

A cluster needs one name, so that it can be published and referenced. There
are three kinds of identifier, in rising order of preference:

| Kind | Example | Where it comes from |
|---|---|---|
| Source ID | `us-ofac-1234` | assigned by a crawler to a record in one dataset |
| Minted ID | `NK-…` | created by the resolver when two entities without a preferred ID are merged |
| Wikidata QID | `Q7747` | assigned by Wikidata; a source ID in Wikidata-derived datasets and a public name everywhere |

The canonical ID of a cluster is its most preferred member, with ties broken
by the ID string. A QID outranks a minted ID because it means something
outside the system. About a quarter of clusters are named by a QID and the
rest by a minted ID.

Consumers want this name to be stable: across runs, and ideally across
merges and splits. It can only partly be had.

- **A cluster is renamed when a more preferred ID joins it.** A minted
  cluster that is matched to Wikidata takes the QID from then on.
- **Merging two named clusters retires one name.** The losing ID stays in
  the cluster as a member, so old references still resolve.
- **A split cannot keep the name for both halves**, and an identifier that
  falls out of every cluster resolves to itself again.
- **Names change upstream.** When Wikidata redirects one item to another,
  the old QID has to be rewritten throughout the graph.

Two QIDs are never the same entity. This is a rule, not a recorded edge: a
pair of distinct QIDs reads as negative whether or not anyone decided it.
The few clusters that nonetheless contain more than one QID, about 280, were
built from edges that each looked acceptable.

Identifiers can also be linked for a reason that is not deduplication. When
a crawler changes the way it builds IDs, the old ID is recorded as the same
as the new one, so that earlier decisions carry over. The resolver is then
serving as an alias table, and a cluster can contain IDs that no dataset
holds any more.

## What is derived: distinctions

### Negative

A negative edge records that two identifiers are different entities. It is
stored between the two identifiers it was decided for and read between the
clusters they belong to now: if any member of one cluster has a negative
edge to any member of another, the two clusters are held apart.

Negative is not transitive. *a* differs from *b* and *b* differs from *c*
says nothing about *a* and *c*. What it does is veto: the pair is not
proposed again, and merging it requires an explicit override.

About 740,000 pairs of clusters are held apart this way, nearly all by a
single edge. Half of the negative edges connect two identifiers that are not
in any cluster.

### Contradictions

Positive and negative edges are recorded independently, so they can
disagree.

- **A negative inside a cluster.** Two identifiers that are connected
  through positive edges and also have a negative edge between them. The
  cluster wins: the pair reads as the same, and the negative has no effect.
  About a hundred such edges exist.
- **Deciding a pair negative does not separate it.** If the two are
  connected through other identifiers, typically through their shared
  canonical ID, the negative edge is recorded and nothing changes.
- **A positive decision overrides distinctions it was not shown.** Merging
  two clusters succeeds even when other members of the two are marked as
  different. Those edges remain in the record, now inside one cluster.
- **Several edges between two clusters can disagree with each other**, one
  negative and one unsure. The reading is then decided by which identifiers
  the edges touch, not by a rule about the judgements. A few hundred pairs
  of clusters are in this state.

### Unsure

`unsure` is the third thing that can stand between two clusters, and its
meaning has not been settled. What follows is what it does today.

- It is stored like a decision, and like a negative it is read between
  clusters.
- It stops a pair from being proposed again. Cross-referencing, review and
  enrichment all skip a pair that is unsure, exactly as they skip a negative
  one.
- It does not hold a merge back as firmly. A manual merge that would be
  refused for a negative pair removes an unsure edge without being asked to.
- When judgements are used as training data it is either dropped or counted
  as negative, depending on the model.
- The model layer can answer "unsure", and is told to when in doubt, but
  never stores it. Its unsure means no decision this time: the pair stays a
  candidate and is discarded at the end of the run.
- A person who answers "unsure" does store it. About 16,000 pairs are in
  this state, three quarters of them put there by people and the rest by an
  earlier automated process.

So the same word means "ask again later" in one place and "do not ask again"
in another. See [Open questions](#open-questions).

## How the record changes: the life of a pair

### Proposed

Cross-referencing finds a pair, scores it, and stores it as `no_judgement`
with the score. Despite the name and the shared table this is not a
judgement. It is a queue of work: the hand-over between the process that
finds candidates and whoever decides them.

- It has no effect on clusters and is not loaded with the decisions.
- It is the only kind of edge that carries a score. The score is dropped
  when the pair is decided.
- It is short-lived. An automated run writes its candidates, decides what it
  can, and deletes the rest. Candidates left for people stay until they are
  reviewed or cleared out. The copy examined holds none.
- Keeping the queue beside the decisions means one transaction covers both,
  and that bulk writing and deleting of candidates happens in the table that
  holds the durable record.

### Decided

Three kinds of decider turn a candidate into a judgement.

- **A threshold.** Cross-referencing merges a pair outright when the
  matcher's score is high enough. It also applies a few fixed rules that can
  decide either way, such as merging ships with the same registration number
  and name.
- **A model layer.** An internal component reads the candidates in order of
  score, shows each pair to a language model with a second model able to
  veto, and records positive or negative. It runs per configured scope of
  datasets.
- **People**, in the review interface, who can also revisit and change
  recent decisions.

Each decision carries the name of its decider, which is how the three can be
told apart afterwards. Of the live decisions in the copy examined, people
made about a third, the model layer a little under half, and thresholds and
rules the rest. People made most of the merges; the model layer made most of
the distinctions. The balance has shifted quickly: the model layer is less
than a year old in this copy.

Most decisions are therefore made in bulk and unattended. Combined with
transitivity, that means a wrong merge can propagate without anyone having
looked at the result.

### Stale

Between the moment a pair is proposed and the moment it is decided, the
graph moves. Earlier decisions in the same run may have merged the two
already, marked them as different, or grown one of them into something that
can no longer sensibly be compared with the other. Every decider has to
check a pair against the current graph before acting on it, and to look at
the entities as they are now.

### Revised and undone

A decision about a pair can be replaced by another, and the old one is kept
as history.

Undoing a merge is harder than making one, because a merge is not a single
fact. The ways to do it are:

- **Replace the edge.** This separates the two only if nothing else connects
  them, which once a canonical ID is involved is rarely the case.
- **Detach an identifier**, removing all its edges, when one record was
  wrongly attached to an otherwise sound cluster.
- **Dissolve the cluster.** Every edge touching any member is removed, and
  the members become separate entities to be matched again from scratch.
  This is the tool that reliably works. It also discards the distinctions
  recorded for those members, so pairs that were ruled out will be proposed
  again.

De-merging has to be possible, because mistakes are certain and upstream
data changes. It is the weakest part of the model: there is no operation
that says "these two are different, separate them", only ones that remove
the evidence that they were the same.

### Compacted

The graph is tidied periodically. Leftover candidates are deleted. Merges
are rewritten to point at the current canonical ID, and old canonical IDs
that have themselves been merged are folded into their successor.

This keeps clusters shallow, and it rewrites history. After compaction the
record shows that an identifier belongs to a cluster, but no longer which
pair was actually compared, or by whom, to put it there. Much of the churn
in the table is compaction, not changes of mind, and the two cannot be told
apart afterwards.

## How it reaches the rest of the system

Other components do not read the resolver. They read a *linker*: the
clusters and distinctions derived from it, held in memory. A frozen linker
is a snapshot of the clusters only. A live linker follows the resolver, and
also answers whether a pair has been decided.

### The store

The [store](store.md) keeps source entities and asks the linker how to group
them each time it reads.

- A merge or a split changes what the store returns without changing what
  it contains.
- A reference from one entity to another is stored as a source ID and
  resolved through the linker on read, so the same reference can point at a
  different entity tomorrow.
- A cluster can contain identifiers the store has never seen. These are
  simply absent.
- The store cannot tell a correct cluster from a wrong one. A cluster
  joining two kinds of thing that cannot be combined fails when it is
  assembled, which is one of the few places a bad merge becomes visible.

### The blocker

The [blocker](blocker.md) and the resolver form a loop: the blocker
proposes, the resolver records the proposal, a decider turns it into a
judgement, and the judgement changes what the blocker should propose next.

- Clusters pool the names and identifiers of their members, so each merge
  makes an entity collide with more of the index.
- A decided pair should not be proposed again. This is what negative and
  unsure edges are for, and why discarding them has a cost.
- The blocker's index is a snapshot. Decisions made after it was built are
  not in it, so its output has to be checked against the live linker.
- The graph is the blocker's memory. Without recorded distinctions, the same
  pairs would come up on every run.

## Scale and lifecycle

- **Long-lived and shared.** One resolver serves every dataset and every
  run, in a database that several processes write to. Decisions are made
  inside transactions, so a failed run leaves no partial result.
- **Loaded whole.** A process that needs the graph loads all live decisions
  into memory: about 1.1 million positive, 0.7 million negative and 16,000
  unsure edges. It has to reload to see what other processes have decided.
- **Reloaded on a split.** Adding a positive edge updates the clusters in
  place. Removing one means working out the components again.
- **Growing, mostly by automation.** Nearly half of the live decisions come
  from the model layer, the most recent of the deciders. Dates in the record
  are a poor guide to growth, because compaction gives rewritten edges a new
  one.

## Forces and constraints

- The record is the only thing that cannot be regenerated, so losing or
  corrupting it costs more than any failure elsewhere.
- Transitivity gives leverage and takes away locality: effects of a decision
  are not confined to the pair it was made for.
- Decisions are made against a snapshot and applied to a moving graph.
- Merging is one edge. Separating is a question about the whole component.
- Distinctions are as valuable as merges. They are what stops the same
  question from being asked again, and they are easier to lose.
- Automated deciders dominate by volume, so attribution, review and
  reversal are requirements, not conveniences.
- A canonical ID is a promise of stability that cannot be kept in every
  case.
- Tidying the graph and keeping its history pull in opposite directions.

## Non-goals

- Holding entity data, or knowing which identifiers currently exist.
- Deciding. The resolver records judgements; matchers, models and people
  make them.
- Explaining a decision. Who and when are recorded; the evidence, the score
  and the reasoning are not.
- Grading certainty. A judgement is one of four states, with no confidence
  attached.

## Open questions

- **What does `unsure` mean?** Candidates are: *defer*, the pair should come
  back when the data has changed; *insufficient evidence*, a standing
  finding that the data cannot settle it; or *needs someone else*, a request
  for a second opinion. Each implies different behaviour. Deferral should
  not block the pair for ever. A standing finding should perhaps be as firm
  as a negative. A request for review needs a queue. Today it is stored as
  if it were the second and described to the model layer as if it were the
  first.
- **What should a negative between two members of a cluster do?** At present
  nothing. It could instead be an instruction to separate them, or a flag
  that the cluster needs review.
- **How should conflicting edges between two clusters be read?** A rule for
  combining judgements exists and is not the one in use.
- **Should a merge be allowed to override distinctions it was not shown?**
- **Should candidates live with decisions?** They differ in lifetime, volume
  and value.
- **What is a cluster with one member?** About four in ten clusters named by
  a minted ID contain a single source ID. Some are aliases left by ID
  changes and some are probably what remains of a merge whose other records
  have gone. The resolver cannot tell which, because it does not know which
  identifiers still exist.
- **Should the reason for a decision be kept?** The score is dropped on
  decision, and compaction removes the original pair.
