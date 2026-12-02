"""Draw the blind sheet for a second annotator from a question pool.

Samples a fixed share of the pool, stratified by language and source label, and writes a TSV with
empty label columns. It never reads another annotator's labels.
Usage: make-annotator-sheet.py <pool.jsonl> <out.tsv> [share=0.3]
"""
import collections, json, math, random, sys

pool, out = sys.argv[1], sys.argv[2]
share = float(sys.argv[3]) if len(sys.argv) > 3 else 0.3
rows = [json.loads(line) for line in open(pool)]
rng = random.Random(20261116)
strata = collections.defaultdict(list)
for row in rows:
    strata[(row["lang"], row.get("source_label"))].append(row)
picked = []
carry = 0.0
for key in sorted(strata, key=str):
    want = len(strata[key]) * share + carry
    take = min(len(strata[key]), math.floor(want + 0.5))
    carry = want - take
    picked += rng.sample(strata[key], take)
rng.shuffle(picked)
with open(out, "w") as f:
    f.write("row\tlang\tquestion\texpected_op\tincomplete\talt_op\tnote\n")
    for row in picked:
        f.write(f"{row['source_row']}\t{row['lang']}\t{row['question']}\t\t\t\t\n")
print(len(picked), "of", len(rows), "rows")
