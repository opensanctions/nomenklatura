import logging
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Generic

from followthemoney import DS, SE, Dataset, StatementEntity, registry
from rigour.ids.wikidata import is_qid
from rigour.territories import get_territory_by_qid

from nomenklatura.db import Session
from nomenklatura.judgement import Judgement
from nomenklatura.matching import ScoringAlgorithm
from nomenklatura.matching.types import ScoringConfig
from nomenklatura.resolver import Resolver
from nomenklatura.store import Store, View
from nomenklatura.wikidata.client import WikidataClient
from nomenklatura.wikidata.lang import LangText
from nomenklatura.wikidata.model import Item
from nomenklatura.wikidata.propose import (
    PositionClaim,
    propose_create,
    propose_enrich,
)
from nomenklatura.wikidata.props import PROPS_DIRECT, PROPS_QUALIFIED, PROPS_TOPICS
from nomenklatura.wikidata.qualified import qualify_value
from nomenklatura.wikidata.util import entity_qid
from nomenklatura.wikidata.value import clean_wikidata_name, is_alias_strong
from nomenklatura.wikidata.wikipedia import item_wikipedia_summaries, preferred_langs
from nomenklatura.wikidata.write import QSCommand

log = logging.getLogger(__name__)

# Bound cache loss when a long reconciliation is interrupted.
CACHE_INTERVAL = 10

# Summaries are display-only, so fetch them only for likely candidates.
REVIEW_SUMMARY_CANDIDATES = 5


def candidate_proxy(dataset: Dataset, item: Item) -> StatementEntity | None:
    """Project a Wikidata item into a Person proxy for matching and display.

    Reach for this in the reconciliation loop to score and show a search hit
    against an OpenSanctions person. It mirrors the enricher's `item_proxy`
    single-entity projection — names, aliases, the full direct-property set,
    citizenship via territory, description and Wikipedia link — so the matcher
    sees the same evidence the enricher would, and the reviewer sees enough to
    judge. (It duplicates `item_proxy` for now rather than coupling to the
    enricher; the relationship graph is deliberately left out.) Returns None for
    a non-human item, which isn't a person match.
    """
    if item.modified is None:
        return None
    proxy = StatementEntity.from_data(dataset, {"schema": "Person", "id": item.id})
    proxy.add("wikidataId", item.id)
    names: set[str] = set()
    for label in item.sorted_labels:
        if label.text is None:
            continue
        ltext = label.text.casefold()
        if ltext in names:
            continue
        label.apply(proxy, "name", clean=clean_wikidata_name)
        names.add(ltext)
    if item.description is not None:
        item.description.apply(proxy, "notes")
    for alias in item.sorted_aliases:
        if alias.text is None:
            continue
        ltext = alias.text.casefold()
        if ltext in names:
            continue
        if is_alias_strong(alias.text, names):
            alias.apply(proxy, "alias", clean=clean_wikidata_name)
            names.add(ltext)
        else:
            alias.apply(proxy, "weakAlias", clean=clean_wikidata_name)

    if not item.is_instance("Q5"):
        log.debug("Item is not a human [%s]: %s", item.id, item.labels)
        return None

    names_concat = " ".join(names)
    for claim in item.claims:
        if claim.property is None:
            continue
        ftm_prop = PROPS_DIRECT.get(claim.property)
        if ftm_prop is None or ftm_prop not in proxy.schema.properties:
            continue
        ftm_prop_ = proxy.schema.get(ftm_prop)
        if ftm_prop_ is None:
            continue
        if ftm_prop_.type == registry.country:
            territory = get_territory_by_qid(claim.qid)
            if territory is None or territory.ftm_country is None:
                continue
            value = LangText(territory.ftm_country, original=claim.qid)
        else:
            value = claim.text

        # Sanity check that the name parts are in any of the full names:
        if ftm_prop in ("firstName", "lastName", "fatherName"):
            if value.text is None or value.text.lower() not in names_concat:
                continue
        # Make sure the aliases look like the main name, else mark them weak:
        if ftm_prop == "alias":
            if value.text is None or value.text.lower() in names:
                continue
            _strong = is_alias_strong(value.text, names)
            ftm_prop = "alias" if _strong else "weakAlias"
        if ftm_prop in PROPS_QUALIFIED:
            value = qualify_value(value, claim)
        if ftm_prop == "topics":
            topic = PROPS_TOPICS.get(claim.qid or "")
            if topic is None:
                continue
            value = LangText(topic, original=claim.qid)
        value.apply(proxy, ftm_prop)

    for wikilink in item.wikilinks:
        if wikilink.url is not None:
            proxy.add("wikipediaUrl", wikilink.url, lang=wikilink.lang)
    return proxy


def create_preview(dataset: Dataset, person: SE) -> StatementEntity:
    """A placeholder entity standing in for the new item in the comparison.

    We deliberately don't project the person's values: the new item's contents
    are whatever `propose_create` emits, and a populated preview would imply a
    fidelity we don't promise. Just a labelled stub so the "create" option
    renders in the same comparison table as a candidate.
    """
    proxy = StatementEntity.from_data(dataset, {"schema": "Person", "id": "QNEW"})
    proxy.add("name", "[NEW ITEM]")
    return proxy


def _first(entity: SE, prop: str) -> str | None:
    values = entity.get(prop, quiet=True)
    return values[0] if values else None


def position_claims(view: View[DS, SE], person: SE) -> list[PositionClaim]:
    """Resolve a person's QID-bearing positions into P39 enrichment input.

    Reach for this before enriching a linked/confirmed person: it walks holder →
    Occupancy → post → Position and keeps only positions that already carry a
    Wikidata QID (the new PEP crawlers key Position ids by QID, so this is
    reliable), pairing each with curated tenure dates — P580 from
    `startDate ?? periodStart`, P582 from `endDate ?? periodEnd`. Positions
    without a QID are skipped; we never look one up. Store-coupled, so it stays
    out of the pure emitter.
    """
    if person.id is None:
        return []
    claims: list[PositionClaim] = []
    for prop, occupancy in view.get_inverted(person.id):
        if prop.name != "positionOccupancies":
            continue
        for post_id in occupancy.get("post", quiet=True):
            position = view.get_entity(post_id)
            if position is None:
                continue
            qid = entity_qid(position)
            if qid is None:
                continue
            start = _first(occupancy, "startDate") or _first(occupancy, "periodStart")
            end = _first(occupancy, "endDate") or _first(occupancy, "periodEnd")
            claims.append(PositionClaim(qid=qid, start=start, end=end))
    return claims


def rank_candidates(
    client: WikidataClient,
    dataset: Dataset,
    algorithm: type[ScoringAlgorithm],
    config: ScoringConfig,
    entity: SE,
    aliases: bool = False,
    limit: int = 10,
) -> list[tuple[Item, float, StatementEntity]]:
    """Search Wikidata for an entity and return its candidates, best first.

    Shared by the headless and interactive reconcile paths: it runs the search,
    fetches each hit, projects it with `candidate_proxy`, scores it against the
    entity, and returns `(item, score, proxy)` triples sorted by descending
    score. The proxy is returned so callers (the review prep) don't rebuild it.
    Items that aren't human (no proxy) are dropped. `limit` is the per-name search
    cap (default 10, a touch above the API's 7, for better reconciliation recall).
    """
    scored: list[tuple[Item, float, StatementEntity]] = []
    for qid in client.search_items(entity, aliases=aliases, limit=limit):
        item = client.fetch_item(qid)
        if item is None:
            continue
        candidate = candidate_proxy(dataset, item)
        if candidate is None:
            continue
        score = algorithm.compare(entity, candidate, config).score
        scored.append((item, score, candidate))
    scored.sort(key=lambda triple: triple[1], reverse=True)
    return scored


def iter_persons(
    resolver: Resolver[SE],
    session: Session,
    store: Store[DS, SE],
    client: WikidataClient,
    dataset: Dataset,
    algorithm: type[ScoringAlgorithm],
    aliases: bool = False,
) -> Iterator[tuple[SE, Item | None, list[tuple[Item, float, StatementEntity]]]]:
    """Yield linked items or ranked candidates for each person."""
    config = algorithm.default_config()
    view = store.default_view()
    for index, entity in enumerate(view.entities()):
        if index and index % CACHE_INTERVAL == 0:
            session.checkpoint()
        if not entity.schema.is_a("Person") or entity.id is None:
            continue
        current = resolver.linker.get_canonical(entity.id)
        linked = current if is_qid(current) else entity_qid(entity)
        if linked is not None:
            item = client.fetch_item(linked)
            if item is not None:
                yield entity, item, []
            continue
        candidates: list[tuple[Item, float, StatementEntity]] = []
        for cand_item, score, proxy in rank_candidates(
            client, dataset, algorithm, config, entity, aliases
        ):
            if cand_item.id is None:
                continue
            if not resolver.linker.check_candidate(current, cand_item.id):
                continue
            candidates.append((cand_item, score, proxy))
        yield entity, None, candidates


@dataclass
class ReviewItem(Generic[SE]):
    """One person and its ranked Wikidata candidates, prepared for review."""

    person: SE
    candidates: list[tuple[Item, float, StatementEntity]]

    @property
    def top_score(self) -> float:
        """Best candidate score; -inf when there are none, so it sorts last."""
        return self.candidates[0][1] if self.candidates else float("-inf")


def prepare_review(
    resolver: Resolver[SE],
    session: Session,
    store: Store[DS, SE],
    client: WikidataClient,
    dataset: Dataset,
    algorithm: type[ScoringAlgorithm],
    aliases: bool = False,
    retrieved: str | None = None,
    source_url: str | None = None,
) -> tuple[list["ReviewItem[SE]"], list[QSCommand]]:
    """Prepare ranked candidates and linked-person enrichments for review."""
    resolver.load_into_memory()
    view = store.default_view()
    items: list[ReviewItem[SE]] = []
    commands: list[QSCommand] = []
    seen, linked_count = 0, 0
    for entity, linked_item, candidates in iter_persons(
        resolver, session, store, client, dataset, algorithm, aliases
    ):
        if linked_item is not None:
            positions = position_claims(view, entity)
            commands.extend(
                propose_enrich(entity, linked_item, retrieved, source_url, positions)
            )
            linked_count += 1
            continue
        seen += 1
        langs = preferred_langs(entity)
        for cand_item, _, proxy in candidates[:REVIEW_SUMMARY_CANDIDATES]:
            for summary in item_wikipedia_summaries(
                client.cache, client.session, cand_item, langs
            ):
                summary.apply(proxy, "summary")
        items.append(ReviewItem(entity, candidates))
        best = " (best %.3f)" % candidates[0][1] if candidates else ""
        log.info(
            "[%d] %s — %d candidate(s)%s", seen, entity.caption, len(candidates), best
        )
    session.checkpoint()
    items.sort(key=lambda review: review.top_score, reverse=True)
    log.info(
        "Prepared %d person(s) for review; %d already linked.", len(items), linked_count
    )
    return items, commands


def reconcile(
    resolver: Resolver[SE],
    session: Session,
    store: Store[DS, SE],
    client: WikidataClient,
    dataset: Dataset,
    algorithm: type[ScoringAlgorithm],
    threshold: float,
    aliases: bool = False,
    create: bool = True,
    user: str | None = None,
    retrieved: str | None = None,
    source_url: str | None = None,
) -> list[QSCommand]:
    """Reconcile persons automatically and return QuickStatements commands."""
    resolver.load_into_memory()
    view = store.default_view()
    commands: list[QSCommand] = []
    seen, merged = 0, 0
    for entity, linked_item, candidates in iter_persons(
        resolver, session, store, client, dataset, algorithm, aliases
    ):
        if linked_item is not None:
            positions = position_claims(view, entity)
            commands.extend(
                propose_enrich(entity, linked_item, retrieved, source_url, positions)
            )
            continue
        seen += 1
        best_item: Item | None = None
        best_score = 0.0
        if candidates:
            best_item, best_score, _ = candidates[0]
        if best_item is not None and best_score > threshold:
            # Only established links are trusted as sources for Wikidata edits.
            log.info("Auto-merge [%.3f]: %s <> %s", best_score, entity.id, best_item.id)
            assert entity.id is not None  # iter_persons never yields id-less entities
            canonical = resolver.decide(
                entity.id, best_item.id, Judgement.POSITIVE, user=user, score=best_score
            )
            store.update(canonical.id)
            merged += 1
        elif create:
            commands.extend(propose_create(entity, retrieved, source_url))
    session.checkpoint()
    log.info("Reconciled %d of %d unlinked persons to Wikidata.", merged, seen)
    return commands
