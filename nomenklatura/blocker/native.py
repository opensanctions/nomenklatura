"""Native blocking for frozen FtM snapshots and directed enrichment queries."""

import csv
import logging
from collections.abc import Iterable, Iterator
from contextlib import closing, contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

from followthemoney import DS, SE, StatementEntity, model
from rigour.reset import reset_caches

from nomenklatura import duck
from nomenklatura._core import BlockerIndex
from nomenklatura.blocker.index import BlockingMatches, batched
from nomenklatura.blocker.tokenizer import tokenize_entity
from nomenklatura.resolver import Identifier
from nomenklatura.store.base import View

log = logging.getLogger(__name__)

RANKINGS = ("cosine", "idf", "saturated", "normalized")


def validate_ranking(ranking: str) -> None:
    if ranking not in RANKINGS:
        raise ValueError(f"Unknown blocker ranking: {ranking!r}")


@contextmanager
def open_index(path: Path, *, memory: int = 64) -> Iterator[BlockerIndex]:
    """Open a completed snapshot with a redb cache size in MiB."""
    if memory <= 0:
        raise ValueError("memory must be positive")
    index = BlockerIndex.open(path, cache_mb=memory)
    try:
        yield index
    finally:
        index.close()


Row = tuple[str, str, list[tuple[str, str]]]


def rows(entities: Iterable[StatementEntity]) -> Iterator[Row]:
    for entity in entities:
        if entity.id is not None and entity.schema.matchable:
            terms = {(field, token[:40]) for field, token in tokenize_entity(entity)}
            yield entity.id, entity.schema.name, sorted(terms)


def build(path: Path, entities: Iterable[StatementEntity]) -> None:
    """Stream a single target view into a new snapshot. Never overwrite an index."""
    compatibility = [
        (s.name, t.name)
        for s in model.matchable_schemata()
        for t in s.matchable_schemata
    ]
    index = BlockerIndex.create(path, compatibility)
    try:
        with closing(index):
            for batch in batched(rows(entities), 5000):
                index.add_batch(list(batch))
            index.finalize()
    except BaseException:
        # create() succeeded exclusively. A failed build can be retried here.
        path.unlink(missing_ok=True)
        raise


def match_entities(
    index: BlockerIndex,
    subjects: Iterable[StatementEntity],
    posting_budget: int = 100,
    limit: int = 50,
    ranking: str = "normalized",
) -> Iterator[tuple[Identifier, BlockingMatches]]:
    """Rank each subject independently, including those with no candidates.

    Scores order the shortlist and can exceed one. Use the ER matcher for
    confidence. Direct ID and confirmed matches belong to the caller.
    """
    validate_ranking(ranking)
    if posting_budget <= 0 or limit <= 0:
        raise ValueError("posting_budget and limit must be positive")
    for batch in batched(rows(subjects), 512):
        results = index.search_batch(list(batch), posting_budget, limit, ranking)
        for (sid, _, _), matches in zip(batch, results, strict=True):
            yield (
                Identifier.get(sid),
                [(Identifier.get(tid), score) for tid, score in matches],
            )


def xref_pairs(
    view: View[DS, SE],
    index_dir: Path,
    max_pairs: int,
    *,
    posting_budget: int = 100,
    max_candidates: int = 50,
    memory: int = 64,
    ranking: str = "cosine",
) -> Iterator[tuple[tuple[Identifier, Identifier], float]]:
    """Freeze a bounded queue and release the entire index before scoring."""
    validate_ranking(ranking)
    if min(posting_budget, max_candidates, memory) <= 0:
        raise ValueError("posting_budget, max_candidates and memory must be positive")
    index_dir.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=index_dir) as work:
        path = Path(work) / "blocker.redb"
        schemata = list(model.matchable_schemata())
        build(path, view.entities(include_schemata=schemata))
        reset_caches()
        with open_index(path, memory=memory) as index:
            pairs = index.top_pairs(max_pairs, posting_budget, max_candidates, ranking)
            log.info(
                "Native xref selected %d pairs using %s: %s",
                len(pairs),
                ranking,
                index.stats(),
            )
    for left, right, score in pairs:
        yield (Identifier.get(left), Identifier.get(right)), score


def write_pairs(
    index: BlockerIndex,
    output: Path,
    posting_budget: int = 100,
    limit: int = 50,
    ranking: str = "cosine",
) -> None:
    """Union both directions after retrieval. Missing ranks mean one-sided hits."""
    validate_ranking(ranking)
    if output.exists():
        raise FileExistsError(output)
    with TemporaryDirectory(dir=output.parent) as tmp:
        path = Path(tmp) / "directed.csv"
        with path.open("w", newline="", encoding="utf-8") as fh:
            writer = csv.writer(fh)
            writer.writerow(["subject", "target", "pos", "score"])
            for start in range(0, index.stats()["entities"], 512):
                ids = index.ids(start, 512)
                results = index.neighbours_batch(ids, posting_budget, limit, ranking)
                for subject, matches in zip(ids, results, strict=True):
                    writer.writerows(
                        (subject, target, pos, score)
                        for pos, (target, score) in enumerate(matches, 1)
                    )
        with duck.connect(
            memory_mb=256, threads=1, temp_directory=Path(tmp) / "spill"
        ) as db:
            db.read_csv(
                str(path),
                columns={
                    "subject": "VARCHAR",
                    "target": "VARCHAR",
                    "pos": "INTEGER",
                    "score": "DOUBLE",
                },
            ).create_view("directed")
            db.execute(
                """COPY (SELECT greatest(subject,target) AS left_id,least(subject,target) AS right_id,
                max(score) AS score,min(pos) filter(where subject>target) AS left_rank,
                min(pos) filter(where subject<target) AS right_rank
                FROM directed GROUP BY 1,2 ORDER BY score DESC,left_id,right_id)
                TO ? (FORMAT PARQUET)""",
                [str(output)],
            )
