"""Agreement between two annotators on the operation label (Cohen's kappa).

Usage: agreement.py <annotator-1.jsonl> <annotator-2.tsv>
The first file has one JSON object per row with `source_row`, `expected_op`, `expect_incomplete`.
The second is the filled blind sheet; an empty `expected_op` cell means "no operation answers it".
Rows the second annotator left entirely untouched cannot be told apart from abstentions, so fill
`-` in `expected_op` for an abstention and leave unjudged rows empty.
"""
import collections, csv, json, sys

first = {r["source_row"]: r for r in map(json.loads, open(sys.argv[1]))}
pairs, disagreements, incomplete_same = [], [], 0
for row in csv.DictReader(open(sys.argv[2]), delimiter="\t"):
    cell = (row["expected_op"] or "").strip()
    if not cell:
        continue  # not judged
    b = None if cell == "-" else cell
    a = first[row["row"]]["expected_op"]
    pairs.append((a, b))
    b_incomplete = (row["incomplete"] or "").strip().lower() in ("y", "yes", "true", "1")
    if a == b and bool(first[row["row"]]["expect_incomplete"]) == b_incomplete:
        incomplete_same += 1
    if a != b:
        disagreements.append((row["row"], row["question"], a, b))
n = len(pairs)
if n == 0:
    raise SystemExit("no judged rows in the sheet")
observed = sum(a == b for a, b in pairs) / n
ca, cb = collections.Counter(a for a, _ in pairs), collections.Counter(b for _, b in pairs)
expected = sum(ca[k] * cb[k] for k in set(ca) | set(cb)) / (n * n)
kappa = (observed - expected) / (1 - expected) if expected < 1 else 1.0
in_scope = [(a, b) for a, b in pairs if a is not None or b is not None]
scope = sum((a is None) == (b is None) for a, b in pairs) / n
print(f"rows judged by both: {n}")
print(f"operation agreement: {observed:.3f}   Cohen's kappa: {kappa:.3f}")
print(f"in-scope/out-of-scope agreement: {scope:.3f}")
print(f"operation and incomplete flag both equal: {incomplete_same / n:.3f}")
print(f"disagreements: {len(disagreements)}")
for row, question, a, b in disagreements:
    print(f"  {row}\t{a} | {b}\t{question}")
