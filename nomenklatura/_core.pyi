from collections.abc import Callable, Iterable, Sequence
from os import PathLike

# ID, schema and property values, then whether the entity is external.
IndexRow = (
    tuple[str, str, list[tuple[str, str]]]
    | tuple[str, str, list[tuple[str, str]], bool]
)

class PairQueue:
    def __init__(self, pairs: list[tuple[str, str, float]]) -> None: ...
    @property
    def consumed(self) -> int: ...
    def __iter__(self) -> PairQueue: ...
    def __next__(self) -> tuple[str, str, float]: ...
    def read_pair(
        self,
        store: EntityIndex,
        linker: ClusterIndex,
        live: bool,
        external: bool,
        scope: bytes,
    ) -> tuple[str, EntityGroup, str, EntityGroup, float] | None: ...
    def stats(self) -> dict[str, int]: ...
    def close(self) -> None: ...

class BlockerIndex:
    """Immutable rare-first index.

    A row may end with a flag saying the entity consists of external
    statements only; without it, it does not.
    """

    @staticmethod
    def create(
        path: str | PathLike[str],
        compatibility: list[tuple[str, str]],
        fields: dict[str, dict[str, str]],
        cache_mb: int = 64,
        range: list[str] | None = None,
        posting_budget: int | None = None,
    ) -> BlockerIndex: ...
    def add_batch(self, rows: Sequence[IndexRow]) -> None: ...
    def finalize(self) -> None: ...
    def ids(self, start: int, count: int) -> list[str]: ...
    def stats(self) -> dict[str, int]: ...
    def search_batch(
        self, subjects: Sequence[IndexRow]
    ) -> list[list[tuple[str, float]]]: ...
    def queue(
        self,
        max_pairs: int,
        linker: ClusterIndex,
        live: bool,
        skip_qids: bool = False,
        neighbours: int | None = None,
        sort_mb: int = 256,
    ) -> PairQueue: ...
    def close(self) -> None: ...

EntityRow = tuple[
    str,
    str,
    str,
    str,
    str | None,
    str | None,
    str | None,
    bool,
    str,
    str | None,
    str | None,
    bool,
]

EntityGroup = list[tuple[str, list[EntityRow]]]

# ID, schema and property values, then whether the cluster is external.
ProjectedRow = tuple[str, str, list[tuple[str, str]], bool]

class EntityIndex:
    """Immutable source statements, indexed by entity, schema and reference."""
    @staticmethod
    def build(
        path: str | PathLike[str],
        references: list[tuple[str, str]],
        external: bool,
        feed: Iterable[tuple[str, list[tuple[object, ...]]]],
    ) -> int: ...
    @staticmethod
    def open(path: str | PathLike[str], cache_mb: int = 16) -> EntityIndex: ...
    @property
    def external(self) -> bool: ...
    def scope(self, datasets: list[str]) -> bytes: ...
    def _project(
        self,
        linker: ClusterIndex,
        live: bool,
        external: bool,
        scope: bytes,
        matchable: set[str],
        ancestors: dict[str, list[str]],
        properties: set[str],
        consume: Callable[[list[ProjectedRow]], None],
    ) -> None: ...
    def read_clusters(
        self,
        ids: list[str],
        linker: ClusterIndex,
        live: bool,
        external: bool,
        scope: bytes | None = None,
    ) -> list[EntityGroup]: ...
    def scan(
        self,
        start: int,
        schemata: list[str] | None,
        linker: ClusterIndex,
        live: bool,
        external: bool,
        scope: bytes | None = None,
    ) -> tuple[list[tuple[str, EntityGroup]], int | None]: ...
    def owners(
        self, targets: list[str], pos: int, start: int, scope: bytes | None = None
    ) -> tuple[int, int, list[str]]: ...
    def close(self) -> None: ...

class IdentifierPool:
    """Append-only integer IDs, valid within this pool's lifetime."""
    def __len__(self) -> int: ...
    def intern(self, key: str) -> int: ...
    def intern_many(self, keys: list[str]) -> list[int]: ...
    def lookup(self, key: str) -> int | None: ...
    def lookup_many(self, keys: list[str]) -> list[int | None]: ...
    def resolve(self, index: int) -> str: ...
    def resolve_many(self, ids: list[int]) -> list[str]: ...
    def stats(self) -> dict[str, int]: ...

class ClusterIndex:
    def __init__(self, pool: IdentifierPool) -> None: ...
    def add(
        self, left: str, left_weight: int, right: str, right_weight: int
    ) -> str: ...
    def apply_batch(self, rows: list[tuple[str, int, str, int, str]]) -> None: ...
    def judgement(self, left: str, right: str, both_qids: bool) -> str: ...
    def check_candidate(self, left: str, right: str, both_qids: bool) -> bool: ...
    def live_canonical(self, key: str) -> str | None: ...
    def canonical(self, key: str) -> str | None: ...
    def members(self, key: str) -> tuple[str, ...]: ...
    def referents(self, key: str, canonicals: bool) -> set[str]: ...
    def slots(self) -> int: ...
    def mappings(self, start: int, count: int) -> list[tuple[str, str]]: ...
    def stats(self) -> dict[str, int]: ...
