#!/usr/bin/env python3
"""Cut an MLDR (BEIR layout) dataset down to every judged document plus random others.

    python3 scripts/mldr-subset.py SRC_DIR DST_DIR [--docs 2000] [--seed 20261206]

SRC_DIR holds corpus.jsonl, queries.jsonl and qrels/test.tsv. DST_DIR gets the same files with
the corpus cut to `--docs` documents: every document a query judges relevant, then others drawn
with a fixed seed, kept in the source order. Queries and qrels are copied unchanged.

The subset feeds both sides of the ADR 0152 check: concorde's longdoc.py (FP32 baseline) and the
PocketIC test `adr0152_mldr_passages` (the production path), so both rank the same documents.
"""

from __future__ import annotations

import argparse
import csv
import json
import random
import shutil
import sys
from pathlib import Path


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("src", type=Path)
    p.add_argument("dst", type=Path)
    p.add_argument("--docs", type=int, default=2000)
    p.add_argument("--seed", type=int, default=20261206)
    args = p.parse_args()

    relevant = set()
    with open(args.src / "qrels" / "test.tsv", encoding="utf-8") as f:
        reader = csv.reader(f, delimiter="\t")
        next(reader, None)
        for _qid, doc, grade in reader:
            if int(grade) > 0:
                relevant.add(doc)

    # Not splitlines(): document texts hold U+2028 and other line separators.
    lines = (args.src / "corpus.jsonl").read_text(encoding="utf-8").rstrip("\n").split("\n")
    ids = [json.loads(line)["_id"] for line in lines]
    relevant &= set(ids)
    if len(relevant) > args.docs:
        print(f"{len(relevant)} judged documents exceed --docs {args.docs}", file=sys.stderr)
        return 1
    rest = sorted(d for d in ids if d not in relevant)
    keep = relevant | set(random.Random(args.seed).sample(rest, args.docs - len(relevant)))

    (args.dst / "qrels").mkdir(parents=True, exist_ok=True)
    with open(args.dst / "corpus.jsonl", "w", encoding="utf-8") as f:
        for doc, line in zip(ids, lines):
            if doc in keep:
                f.write(line + "\n")
    shutil.copy(args.src / "queries.jsonl", args.dst / "queries.jsonl")
    shutil.copy(args.src / "qrels" / "test.tsv", args.dst / "qrels" / "test.tsv")
    meta = {"source": str(args.src), "documents": len(keep), "judged": len(relevant),
            "seed": args.seed}
    (args.dst / "meta.json").write_text(json.dumps(meta, indent=1) + "\n")
    print(json.dumps(meta))
    return 0


if __name__ == "__main__":
    sys.exit(main())
