"""Generate one frozen native xref queue for ranking comparisons."""

import argparse
import csv
import time
from pathlib import Path

from nomenklatura._core import BlockerIndex

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("index", type=Path)
    parser.add_argument("ranking")
    parser.add_argument("output", type=Path)
    parser.add_argument("--limit", type=int, default=125000)
    args = parser.parse_args()
    idx = BlockerIndex.open(args.index, cache_mb=64)
    try:
        start = time.perf_counter()
        pairs = idx.top_pairs(args.limit, ranking=args.ranking)
        print(args.ranking, len(pairs), time.perf_counter() - start, idx.stats())
        with args.output.open("x", newline="") as fh:
            csv.writer(fh).writerows(pairs)
    finally:
        idx.close()
