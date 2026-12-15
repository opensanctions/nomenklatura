import getpass
import logging
from collections.abc import Generator, Iterable
from datetime import timedelta
from typing import Any, Generic, Literal

from followthemoney import SE, Statement, ValueEntity
from followthemoney.util import PathLike
from rigour.time import utc_now
from sqlalchemy import (
    Column,
    Float,
    Index,
    Integer,
    MetaData,
    Table,
    Unicode,
    or_,
    select,
    text,
)
from sqlalchemy.sql.expression import delete, insert, update

from nomenklatura.db import Session
from nomenklatura.judgement import Judgement
from nomenklatura.resolver.edge import Edge
from nomenklatura.resolver.identifier import Identifier, Pair, StrIdent
from nomenklatura.resolver.linker import Linker
from nomenklatura.resolver.native import (
    DecisionRow,
    IdentifierPool,
    LiveLinker,
    NativeLinker,
)

log = logging.getLogger(__name__)


def timestamp() -> str:
    return utc_now().isoformat()[:28]


class Resolver(Generic[SE]):
    """Store judgements about which entities are the same and derive a canonical
    identifier for each cluster of merged entities.

    Positive judgements are transitive: clusters are the connected components of
    the judgement graph. Decisions persist in a SQL table, so they survive
    re-runs and can be shared between processes. For read-only bulk application
    of the decisions, use the leaner `Linker` returned by `get_linker()`.
    """

    UNDECIDED = (Judgement.NO_JUDGEMENT, Judgement.UNSURE)

    def __init__(
        self,
        session: Session,
        create: bool = False,
        table_name: str = "resolver",
        *,
        pool: IdentifierPool | None = None,
    ) -> None:
        self._session = session
        self._linker = LiveLinker[SE](pool)
        self._loaded = False

        unique_kw: dict[str, Any] = {"unique": True}
        if session.is_sqlite:
            unique_kw["sqlite_where"] = text("deleted_at IS NULL")
        if session.is_postgres:
            unique_kw["postgresql_where"] = text("deleted_at IS NULL")
        unique_pair = Index(
            f"{table_name}_source_target_uniq",
            text("source"),
            text("target"),
            **unique_kw,
        )
        # Backs the candidate scan: NO_JUDGEMENT suggestions ordered by score.
        suggested = Index(
            f"{table_name}_judgement_score",
            text("judgement"),
            text("score"),
        )
        self._table = Table(
            table_name,
            MetaData(),
            Column("id", Integer(), primary_key=True),
            Column("target", Unicode(512), index=True),
            Column("source", Unicode(512), index=True),
            Column("judgement", Unicode(14), nullable=False),
            Column("score", Float, nullable=True),
            Column("user", Unicode(512), nullable=False),
            Column("created_at", Unicode(28), index=True),
            Column("deleted_at", Unicode(28), nullable=True, index=True),
            unique_pair,
            suggested,
        )
        if create:
            session.create(self._table)

    @property
    def linker(self) -> LiveLinker[SE]:
        """The same handle survives all reloads, merges and splits."""
        return self._linker

    def _invalidate(self) -> None:
        # Never open SQL transactions during rollback or session teardown.
        self._loaded = False
        self.linker._invalidate(self.load_into_memory)

    def load_into_memory(self) -> None:
        """Atomically refresh the live graph, including other sessions' commits."""
        table = self._table.c
        stmt = (
            select(table.target, table.source, table.judgement)
            .where(
                table.deleted_at.is_(None),
                table.judgement != Judgement.NO_JUDGEMENT.value,
            )
            .execution_options(yield_per=4096)
        )
        cursor = self._session.execute(stmt)
        try:
            self.linker._replace((a, b, Judgement(label)) for a, b, label in cursor)
            self._session.on_rollback(self._invalidate, observed=True)
            self._loaded = True
        finally:
            cursor.close()

    def _refresh_after_write(self) -> None:
        self._session.on_rollback(self._invalidate)
        self.load_into_memory()

    def get_linker(
        self,
        *,
        backend: Literal["python", "native"] = "python",
        pool: IdentifierPool | None = None,
    ) -> Linker[SE]:
        """Load a snapshot of positive clusters, optionally sharing native IDs.

        Each snapshot has independent cluster membership, even with a shared pool.
        """
        linker: Linker[SE]
        if backend == "native":
            linker = NativeLinker(pool)
        elif backend == "python" and pool is None:
            linker = Linker({})
        else:
            raise ValueError(
                "Choose 'python' or 'native'. Only 'native' accepts a pool."
            )
        table = self._table.c
        stmt = select(table.source, table.target).where(
            table.judgement == Judgement.POSITIVE.value, table.deleted_at.is_(None)
        )
        cursor = self._session.execute(stmt.execution_options(yield_per=4096))
        try:
            for row in cursor:
                linker.add(row.source, row.target)
        finally:
            cursor.close()
        return linker

    def get_edge(self, left_id: StrIdent, right_id: StrIdent) -> Edge | None:
        (target, source) = Identifier.pair(left_id, right_id)
        stmt = self._table.select()
        stmt = stmt.where(self._table.c.target == target.id)
        stmt = stmt.where(self._table.c.source == source.id)
        stmt = stmt.where(self._table.c.deleted_at.is_(None))
        row = self._session.execute(stmt).first()
        if row is None:
            return None
        return Edge.from_dict(row._mapping)

    # Compatibility for callers that previously used Resolver as a Linker.
    def connected(self, node: Identifier) -> set[Identifier]:
        return self.linker.connected(node)

    def connected_ids(self, entity_id: str) -> tuple[str, ...]:
        return self.linker.connected_ids(entity_id)

    def get_canonical(self, entity_id: str) -> str:
        return self.linker.get_canonical(entity_id)

    def canonicals(self) -> Generator[Identifier, None, None]:
        return self.linker.canonicals()

    def mappings(self) -> Generator[tuple[str, str], None, None]:
        return self.linker.mappings()

    def get_referents(self, canonical_id: str, canonicals: bool = True) -> set[str]:
        return self.linker.get_referents(canonical_id, canonicals)

    def apply(self, proxy: SE) -> SE:
        return self.linker.apply(proxy)

    def apply_stream(self, proxy: ValueEntity) -> ValueEntity:
        return self.linker.apply_stream(proxy)

    def apply_properties(self, proxy: SE) -> SE:
        return self.linker.apply_properties(proxy)

    def apply_statement(self, stmt: Statement) -> Statement:
        return self.linker.apply_statement(stmt)

    def get_resolved_edge(self, left_id: StrIdent, right_id: StrIdent) -> Edge | None:
        """
        Return _some_ edge that connects the two entities, if it exists.
        """
        (left, right) = Identifier.pair(left_id, right_id)
        left_connected = self.connected(left)
        right_connected = self.connected(right)
        for e in left_connected:
            for o in right_connected:
                if e == o:
                    continue
                edge = self.get_edge(e, o)
                if edge is not None:
                    return edge
        return None

    def get_judgement(self, entity_id: StrIdent, other_id: StrIdent) -> Judgement:
        return self.linker.get_judgement(entity_id, other_id)

    def check_candidate(self, left: StrIdent, right: StrIdent) -> bool:
        return self.linker.check_candidate(left, right)

    def get_judgements(self, limit: int | None = None) -> Generator[Edge, None, None]:
        """Get most recently updated edges other than NO_JUDGEMENT."""
        stmt = self._table.select()
        stmt = stmt.where(self._table.c.judgement != Judgement.NO_JUDGEMENT.value)
        stmt = stmt.where(self._table.c.deleted_at.is_(None))
        stmt = stmt.order_by(self._table.c.created_at.desc())
        if limit is not None:
            stmt = stmt.limit(limit)
        cursor = self._session.execute(stmt)
        while batch := cursor.fetchmany(25):
            for row in batch:
                yield Edge.from_dict(row._mapping)
        cursor.close()

    def _get_suggested(self) -> list[Edge]:
        """Get all NO_JUDGEMENT edges in descending order of score."""
        stmt = self._table.select()
        stmt = stmt.where(self._table.c.judgement == Judgement.NO_JUDGEMENT.value)
        stmt = stmt.where(self._table.c.deleted_at.is_(None))
        stmt = stmt.order_by(self._table.c.score.desc().nulls_last())
        cursor = self._session.execute(stmt)
        edges = [Edge.from_dict(row._mapping) for row in cursor]
        cursor.close()
        return edges

    def get_candidates(
        self, limit: int | None = None
    ) -> Generator[tuple[str, str, float | None], None, None]:
        returned = 0
        for edge in self._get_suggested():
            if not self.check_candidate(edge.source, edge.target):
                continue
            yield edge.target.id, edge.source.id, edge.score
            returned += 1
            if limit is not None and returned >= limit:
                break

    def suggest(
        self,
        left_id: StrIdent,
        right_id: StrIdent,
        score: float,
        user: str | None = None,
    ) -> Identifier:
        """Make a NO_JUDGEMENT link between two identifiers to suggest that a user
        should make a decision about whether they are the same or not."""
        edge = Edge(left_id, right_id, judgement=Judgement.NO_JUDGEMENT)
        edge.created_at = timestamp()
        edge.user = user or getpass.getuser()
        edge.score = score

        stmt = self._session.insert(self._table).values(edge.to_dict())
        stmt = stmt.on_conflict_do_update(
            index_elements=[self._table.c.source, self._table.c.target],
            index_where=self._table.c.deleted_at.is_(None),
            set_={"score": stmt.excluded.score},
            where=self._table.c.judgement == Judgement.NO_JUDGEMENT.value,
        )
        self._session.execute(stmt)
        return edge.target

    def decide(
        self,
        left_id: StrIdent,
        right_id: StrIdent,
        judgement: Judgement,
        user: str | None = None,
        score: float | None = None,
    ) -> Identifier:
        """Write a decision, then publish the resulting changes to the live linker."""
        if not self._loaded:
            self.load_into_memory()
        previous = self.get_edge(left_id, right_id)
        edge = previous or Edge(left_id, right_id)
        was_positive = edge.judgement == Judgement.POSITIVE
        changes: list[DecisionRow] = []
        target = edge.target
        writes = [edge]
        if judgement == Judgement.POSITIVE:
            # Give an otherwise source-only component a fresh public canonical.
            left = self.get_canonical(edge.source.id)
            right = self.get_canonical(edge.target.id)
            if not (Identifier.get(left).canonical or Identifier.get(right).canonical):
                target = Identifier.make()
                self._remove_edge(edge)
                changes.append((edge.target.id, edge.source.id, Judgement.NO_JUDGEMENT))
                writes = [Edge(edge.source, target), Edge(edge.target, target)]

        for row in writes:
            row.judgement = judgement
            row.created_at = timestamp()
            row.user = user or getpass.getuser()
            row.score = score or row.score
            self._register(row)
            changes.append((row.target.id, row.source.id, judgement))

        self._session.on_rollback(self._invalidate)
        if was_positive and (judgement != Judgement.POSITIVE or len(writes) > 1):
            self.load_into_memory()
        else:
            self.linker._update(changes)
        return target

    def _register(self, edge: Edge) -> None:
        """Write the edge to the table, superseding any live edge for the pair."""
        if edge.judgement != Judgement.NO_JUDGEMENT:
            edge.score = None

        ustmt = update(self._table)
        ustmt = ustmt.values({"deleted_at": edge.created_at})
        ustmt = ustmt.where(self._table.c.source == edge.source.id)
        ustmt = ustmt.where(self._table.c.target == edge.target.id)
        ustmt = ustmt.where(self._table.c.deleted_at.is_(None))
        self._session.execute(ustmt)

        stmt = insert(self._table).values(edge.to_dict())
        self._session.execute(stmt)

    def _remove_edge(self, edge: Edge) -> None:
        """Soft-delete the live row for the edge's pair, if any."""
        edge.deleted_at = timestamp()
        stmt = update(self._table)
        stmt = stmt.values({"deleted_at": edge.deleted_at})
        stmt = stmt.where(self._table.c.target == edge.target.id)
        stmt = stmt.where(self._table.c.source == edge.source.id)
        stmt = stmt.where(self._table.c.deleted_at.is_(None))
        self._session.execute(stmt)

    def _remove_node(self, node: Identifier) -> None:
        """Soft-delete every live edge touching the node."""
        deleted_at = timestamp()
        stmt = update(self._table)
        stmt = stmt.values({"deleted_at": deleted_at})
        cond = or_(
            self._table.c.source == node.id,
            self._table.c.target == node.id,
        )
        stmt = stmt.where(cond)
        stmt = stmt.where(self._table.c.deleted_at.is_(None))
        self._session.execute(stmt)

    def remove(self, node_id: StrIdent) -> None:
        """Remove all edges linking to the given node from the graph."""
        node = Identifier.get(node_id)
        self._remove_node(node)
        self._refresh_after_write()

    def rename_node(self, old_id: StrIdent, new_id: StrIdent) -> int:
        """Rewrite every live edge touching an identifier to its replacement.

        Use this when an external identifier has been merged upstream, for
        example when Wikidata redirects one QID to another and downstream
        resolver state should pretend the old QID never existed.
        """
        old = Identifier.get(old_id)
        new = Identifier.get(new_id)
        if old == new:
            return 0

        now = timestamp()
        touching = or_(
            self._table.c.source == old.id,
            self._table.c.target == old.id,
        )
        changed = 0
        for edge in self._live_edges(touching):
            left = new if edge.target == old else edge.target
            right = new if edge.source == old else edge.source
            self._remove_edge(edge)
            if left == right:
                changed += 1
                continue
            self._register(
                Edge(
                    left_id=left,
                    right_id=right,
                    judgement=edge.judgement,
                    score=edge.score,
                    user=edge.user,
                    created_at=now,
                )
            )
            changed += 1
        self._refresh_after_write()
        return changed

    def explode(self, node_id: StrIdent) -> set[str]:
        """Dissolve all edges linked to the cluster to which the node belongs.
        This is the hard way to make sure we re-do context once we realise
        there's been a mistake."""
        node = Identifier.get(node_id)
        affected: set[str] = set()
        for part in self.connected(node):
            affected.add(str(part))
            self._remove_node(part)
        self._refresh_after_write()
        return affected

    def prune(
        self,
        cleanup_after: timedelta = timedelta(days=6 * 30),
        user: str | None = None,
    ) -> None:
        """Drop suggestions and simplify the merge graph.

        Rewrites preserve cluster membership, allowing one refresh after all
        pruning passes complete.
        """
        self._prune_suggestions(user=user)
        self._prune_noncanonical_targets()
        cutoff_ts = (utc_now() - cleanup_after).isoformat()[:28]
        self._prune_intermediate_merges(cutoff_ts)
        self._refresh_after_write()

    def _live_edges(self, *conditions: Any) -> list[Edge]:
        """Materialise the live edges matching the given column conditions."""
        stmt = self._table.select().where(self._table.c.deleted_at.is_(None))
        for condition in conditions:
            stmt = stmt.where(condition)
        cursor = self._session.execute(stmt)
        edges = [Edge.from_dict(row._mapping) for row in cursor]
        cursor.close()
        return edges

    def _prune_suggestions(self, user: str | None = None) -> None:
        """Hard-delete NO_JUDGEMENT suggestions (optionally for one user)."""
        stmt = delete(self._table)
        stmt = stmt.where(self._table.c.judgement == Judgement.NO_JUDGEMENT.value)
        if user is not None:
            stmt = stmt.where(self._table.c.user == user)
        self._session.execute(stmt)

    def _prune_noncanonical_targets(self) -> None:
        """Replace raw positive merge links with canonical links.

        Attach both endpoints to avoid splitting a cluster when one already
        resolves to the winning canonical.
        """
        now = timestamp()
        positive = self._table.c.judgement == Judgement.POSITIVE.value
        for edge in self._live_edges(positive):
            if edge.target.canonical:
                continue
            canonical = Identifier.get(self.get_canonical(edge.target.id))
            if not canonical.canonical:
                log.warning("Invalid target: %s -> %s" % (edge.source, edge.target))
                continue
            log.info(
                "Rewriting edge: %s = %s -> %s" % (edge.target, edge.source, canonical)
            )
            self._remove_edge(edge)
            for member in (edge.source, edge.target):
                self._register(
                    Edge(
                        left_id=member,
                        right_id=canonical,
                        judgement=Judgement.POSITIVE,
                        user=edge.user,
                        created_at=now,
                    )
                )

    def _prune_intermediate_merges(self, cutoff_ts: str) -> None:
        """Collapse old canonical-to-canonical merges onto the final canonical."""
        now = timestamp()
        positive = self._table.c.judgement == Judgement.POSITIVE.value
        old = self._table.c.created_at < cutoff_ts
        removed: set[Pair] = set()
        for edge in self._live_edges(positive, old):
            if edge.key in removed:
                continue
            if not (edge.source.canonical and edge.target.canonical):
                continue
            canonical = Identifier.get(self.get_canonical(edge.source.id))
            log.info(
                "Removing intermediate merge: %s -> %s (%s)"
                % (edge.source, edge.target, canonical)
            )
            touching = or_(
                self._table.c.source == edge.source.id,
                self._table.c.target == edge.source.id,
            )
            for linked_edge in self._live_edges(touching):
                if linked_edge.key == edge.key or linked_edge.key in removed:
                    continue
                if linked_edge.other(edge.source) == canonical:
                    log.warning(" -> Skipping self-referential edge: %s" % linked_edge)
                else:
                    log.info(
                        " -> Rewriting edge: %s <-> %s -> %s (%s)"
                        % (
                            edge.source,
                            linked_edge.other(edge.source),
                            canonical,
                            linked_edge.judgement,
                        )
                    )
                    nu_edge = Edge(
                        left_id=linked_edge.other(edge.source),
                        right_id=canonical,
                        judgement=linked_edge.judgement,
                        user=linked_edge.user,
                        created_at=now,
                    )
                    self._register(nu_edge)
                self._remove_edge(linked_edge)
                removed.add(linked_edge.key)
            self._remove_edge(edge)
            removed.add(edge.key)

    def all_edges(
        self,
        include_deleted: bool = False,
        include_suggestions: bool = False,
    ) -> Generator[Edge, None, None]:
        """Iterate the resolver's edges in chronological order.

        Use this to export decisions in a format of your choosing (cf.
        `dump()` for the JSON lines version). The chronological order makes
        the stream safe to feed back via `load_edges()`: later edges supersede
        earlier ones for the same pair.

        By default only live, judged edges are returned; soft-deleted edges
        and NO_JUDGEMENT suggestions can be opted in via the flags."""
        stmt = self._table.select()
        if not include_deleted:
            stmt = stmt.where(self._table.c.deleted_at.is_(None))
        if not include_suggestions:
            stmt = stmt.where(self._table.c.judgement != Judgement.NO_JUDGEMENT.value)
        stmt = stmt.order_by(self._table.c.created_at.asc())
        cursor = self._session.execute(stmt)
        for row in cursor.yield_per(20000):
            yield Edge.from_dict(row._mapping)

    def load_edges(self, edges: Iterable[Edge]) -> None:
        """Write a stream of edges into the database, superseding any live
        edge for the same pair. Counterpart to `all_edges()`."""
        edge_count = 0
        for edge in edges:
            self._register(edge)
            edge_count += 1
            if edge_count % 10000 == 0:
                log.info("Loaded %s edges." % edge_count)
        log.info("Done. Loaded %s edges." % edge_count)
        self._refresh_after_write()

    def dump(self, path: PathLike) -> None:
        """Store the resolver adjacency list to a plain text JSON list.

        Only live edges are exported: the line format has no deletion field,
        so including soft-deleted edges would resurrect them on load."""
        with open(path, "w") as fh:
            fh.writelines(edge.to_line() for edge in self.all_edges())

    def load(self, path: PathLike) -> None:
        """Load edges directly into the database"""

        def _read_edges() -> Generator[Edge, None, None]:
            with open(path) as fh:
                for line in fh:
                    yield Edge.from_line(line)

        self.load_edges(_read_edges())

    def __repr__(self) -> str:
        parts = self._session.engine.url
        url = f"{parts.drivername}://{parts.host or ''}/{parts.database}/{self._table.name}"
        return f"<Resolver({url})>"
