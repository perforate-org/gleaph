"""Classify Spider SQL by shape against the proposed first composed-read grammar and measure per-database template concentration."""
import json, sys, collections, pathlib
src = pathlib.Path(sys.argv[1])
rows = []
for split in ("train", "validation"):
    for line in open(src / f"{split}.jsonl"):
        r = json.loads(line); r["split"] = split; rows.append(r)
AGG = {"count", "sum", "avg", "min", "max"}
def feats(toks):
    t = [x.lower() for x in toks]
    f = {}
    f["selects"] = t.count("select")
    f["setop"] = any(x in t for x in ("intersect", "union", "except"))
    f["joins"] = t.count("join")
    f["group"] = "group" in t
    f["having"] = "having" in t
    f["order"] = "order" in t
    f["limit"] = "limit" in t
    f["or"] = "or" in t
    f["like"] = "like" in t
    f["in"] = "in" in t
    f["not"] = "not" in t
    f["neq"] = "!=" in t
    aggs = [x for x in t if x in AGG]
    f["aggs"] = aggs
    f["where"] = "where" in t
    # order by on an aggregate (e.g. order by count(*) desc limit 1)
    if f["order"]:
        i = t.index("order"); tail = t[i:]
        f["order_agg"] = any(x in AGG for x in tail)
    else:
        f["order_agg"] = False
    return f
def klass(f):
    """Smallest grammar tier that expresses the query."""
    if f["selects"] > 1 or f["setop"]: return "nested_or_setop"
    if f["group"] or f["having"] or f["order_agg"]: return "group_by"
    if f["joins"] > 2: return "joins_gt2"
    if f["or"] or f["neq"] or f["not"] or f["in"]: return "or_neg_in"
    if f["aggs"]:
        if set(f["aggs"]) == {"count"}: return "count_only"
        return "other_aggregate"
    if f["like"]: return "base_plus_like"
    return "base"
ORDER = ["base", "base_plus_like", "count_only", "other_aggregate", "or_neg_in", "joins_gt2", "group_by", "nested_or_setop"]
for r in rows:
    r["f"] = feats(r["query_toks_no_value"]); r["k"] = klass(r["f"])
    r["tpl"] = " ".join(x.lower() for x in r["query_toks_no_value"])
def table(name, rs):
    c = collections.Counter(r["k"] for r in rs); n = len(rs); cum = 0
    print(f"\n== {name}: {n} questions, {len({r['db_id'] for r in rs})} databases")
    for k in ORDER:
        cum += c[k]; print(f"  {k:18s} {c[k]:5d} {100*c[k]/n:5.1f}%   cumulative {100*cum/n:5.1f}%")
table("all", rows)
table("validation", [r for r in rows if r["split"] == "validation"])
base = [r for r in rows if r["k"] in ("base", "base_plus_like")]
j = collections.Counter(r["f"]["joins"] for r in base)
print("\njoins within base tier:", dict(sorted(j.items())))
print("base tier with ORDER BY:", sum(r["f"]["order"] for r in base), " with LIMIT:", sum(r["f"]["limit"] for r in base), " with WHERE:", sum(r["f"]["where"] for r in base))
# per-database concentration
by = collections.defaultdict(list)
for r in rows: by[r["db_id"]].append(r)
stats = []
for db, rs in by.items():
    tc = collections.Counter(r["tpl"] for r in rs)
    top10 = sum(c for _, c in tc.most_common(10))
    kc = collections.Counter(r["k"] for r in rs)
    in_base = kc["base"] + kc["base_plus_like"]
    stats.append((db, rs[0]["split"], len(rs), len(tc), top10 / len(rs), in_base / len(rs), (in_base + kc["count_only"]) / len(rs), max(r["f"]["joins"] for r in rs)))
import statistics
print("\nper-database: questions per db median", statistics.median(s[2] for s in stats),
      " distinct templates median", statistics.median(s[3] for s in stats),
      " top-10 template coverage median %.2f" % statistics.median(s[4] for s in stats))
print("databases with >=40 questions:", sum(s[2] >= 40 for s in stats), " with >=80:", sum(s[2] >= 80 for s in stats))
print("\ncandidates (>=40 questions), sorted by top-10 template coverage:")
print(f"{'db':32s} {'split':10s} {'n':>4s} {'tpl':>4s} {'top10':>6s} {'base':>6s} {'+count':>6s} {'maxjoin':>7s}")
for s in sorted([s for s in stats if s[2] >= 40], key=lambda s: -s[4])[:14]:
    print(f"{s[0]:32s} {s[1]:10s} {s[2]:4d} {s[3]:4d} {s[4]:6.2f} {s[5]:6.2f} {s[6]:6.2f} {s[7]:7d}")
print("...lowest:")
for s in sorted([s for s in stats if s[2] >= 40], key=lambda s: s[4])[:6]:
    print(f"{s[0]:32s} {s[1]:10s} {s[2]:4d} {s[3]:4d} {s[4]:6.2f} {s[5]:6.2f} {s[6]:6.2f} {s[7]:7d}")
json.dump([dict(zip(("db","split","n","templates","top10","base","base_count","maxjoin"), s)) for s in stats], open(src / "per-db-stats.json", "w"), indent=1)
