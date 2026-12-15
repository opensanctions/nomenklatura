from contrib.rank_enrichment import summarize as enrichment
from contrib.rank_report import summarize as xref


def test_supported_merges_count_independent_links():
    def pair(left, right, dob="same"):
        return dict(
            left_id=left,
            right_id=right,
            shared_name="True",
            shared_identifier_fields="passportNumber",
            full_dob=dob,
            history="unknown",
            address_pair="False",
            same_city_only="False",
            sparse="False",
        )

    rows = [pair("a", "b"), pair("b", "c"), pair("a", "c"), pair("a", "d", "conflict")]
    result = xref(rows, 4)
    assert result["supported"] == 3
    assert result["merges"] == 2
    assert result["conflicts"] == 1
    assert xref(rows, 1)["merges"] == 1


def test_enrichment_includes_misses_and_skips_unlabelled_queries():
    links = [dict(sid="a", tid="x", mode="typo"), dict(sid="b", tid="y", mode="drop")]
    matches = [
        dict(subject="a", target="x", pos="2"),
        dict(subject="unknown", target="x", pos="1"),
    ]
    result = enrichment(links, matches)
    assert result["hits"] == {1: 0, 5: 1, 10: 1, 50: 1}
    assert result["mrr"] == 0.25
    assert result["top10_by_mode"] == {"typo": 1}
