import math
from pathlib import Path

import pytest

from nomenklatura._core import PostingIndex


def test_postings(tmp_path: Path) -> None:
    path = tmp_path / "postings.redb"
    index = PostingIndex.create(path)
    index.add_batch([("name", "张", "a", 1.25), ("wd", "张", "b", 0.5)])
    index.add_batch([("name", "张", "c", 2.0)])
    index.close()
    with pytest.raises(ValueError, match="closed"):
        index.lookup("name", "张")

    with pytest.raises(OSError):
        PostingIndex.create(path)
    reopened = PostingIndex.open(path)
    assert reopened.lookup("name", "张") == [("a", 1.25), ("c", 2.0)]
    assert reopened.lookup("wd", "张") == [("b", 0.5)]
    assert reopened.lookup("name", "missing") == []
    reopened.close()


def test_open_missing_index(tmp_path: Path) -> None:
    path = tmp_path / "missing.redb"
    with pytest.raises(OSError):
        PostingIndex.open(path)
    assert not path.exists()


def test_candidates(tmp_path: Path) -> None:
    index = PostingIndex.create(tmp_path / "postings.redb")
    index.add_batch(
        [
            ("np", "lee", "a", 3.0),
            ("np", "ann", "a", 1.0),
            ("wd", "lee", "b", 5.0),
            ("np", "lee", "c", 2.0),
            ("np", "lee", "d", 3.0),
            ("date", "1998", "a", 2.0),
        ]
    )
    hits = index.candidates(
        "c", [("np", "lee", 2.0), ("np", "ann", 1.0), ("date", "1998", 2.0)]
    )
    # Two name terms contribute one field score, then the date adds its own.
    assert len(hits) == 1
    assert hits[0][0] == "a"
    assert hits[0][1] == pytest.approx(5 * (1 + math.log(2)) + 4)
    assert index.candidates("a", [("np", "lee", 3.0)]) == []
    index.close()
