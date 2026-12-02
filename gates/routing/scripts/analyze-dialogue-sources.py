"""Measure how often a request shape repeats in the dialogue corpora and in MASSIVE.

A "shape" here is the (service, intent) a request is labelled with in its source. For the dialogue
corpora only the first user turn of each dialogue is counted: later turns depend on context.
Usage: analyze-dialogue-sources.py <dir written by fetch-dialogue-sources.py>
"""
import collections, json, pathlib, statistics, sys

SRC = pathlib.Path(sys.argv[1])


def tokens(text: str) -> int:
    return len(text.split())


def dialogue_corpus(name: str, splits: tuple[str, ...]) -> None:
    schemas = {}
    for path in sorted((SRC / name).rglob("schema.json")):
        for service in json.loads(path.read_text()):
            schemas[service["service_name"]] = {
                intent["name"]: intent.get("is_transactional", False) for intent in service["intents"]}
    first = []  # (service, intent, utterance, slots filled)
    dialogues = 0
    for split in splits:
        for path in sorted((SRC / name / split).glob("dialogues_*.json")):
            for dialogue in json.loads(path.read_text()):
                dialogues += 1
                turn = next(t for t in dialogue["turns"] if t["speaker"] == "USER")
                frames = [f for f in turn["frames"] if f.get("state", {}).get("active_intent", "NONE") != "NONE"]
                if not frames:
                    first.append((None, None, turn["utterance"], 0))
                    continue
                frame = frames[0]
                first.append((frame["service"], frame["state"]["active_intent"], turn["utterance"],
                              len(frame["state"].get("slot_values", {}))))
    labelled = [f for f in first if f[0]]
    by_service = collections.defaultdict(lambda: collections.Counter())
    for service, intent, _, _ in labelled:
        by_service[service][intent] += 1
    read = sum(1 for s, i, _, _ in labelled if not schemas.get(s, {}).get(i, False))
    unique = len({u.strip().lower() for _, _, u, _ in first})
    lengths = [tokens(u) for _, _, u, _ in first]
    with_slot = sum(1 for f in labelled if f[3] > 0)
    print(f"\n== {name}: {dialogues} dialogues ({'+'.join(splits)}), first user turns")
    print(f"  labelled with an intent: {len(labelled)}; no active intent: {len(first) - len(labelled)}")
    print(f"  unique utterances: {unique} ({100 * unique / len(first):.1f}%)")
    print(f"  tokens: median {statistics.median(lengths)}, p10 {sorted(lengths)[len(lengths) // 10]}, p90 {sorted(lengths)[9 * len(lengths) // 10]}")
    print(f"  read (non-transactional) intents: {read} ({100 * read / len(labelled):.1f}%); with at least one slot value: {with_slot} ({100 * with_slot / len(labelled):.1f}%)")
    per_intent = [c for counter in by_service.values() for c in counter.values()]
    print(f"  services: {len(by_service)}; (service, intent) shapes: {len(per_intent)}; first turns per shape: median {statistics.median(per_intent)}, min {min(per_intent)}, max {max(per_intent)}")
    print(f"  {'service':24s} {'n':>5s} {'intents':>7s}  intents (count, * = transactional)")
    for service, counter in sorted(by_service.items(), key=lambda kv: -sum(kv[1].values())):
        detail = ", ".join(f"{i}{'*' if schemas.get(service, {}).get(i) else ''} {c}" for i, c in counter.most_common())
        print(f"  {service:24s} {sum(counter.values()):5d} {len(counter):7d}  {detail}")


def massive() -> None:
    rows = {}
    for locale in ("en-US", "ja-JP"):
        rows[locale] = [json.loads(line) for line in open(SRC / "massive" / f"{locale}.jsonl")]
    en = rows["en-US"]
    by_scenario = collections.defaultdict(collections.Counter)
    for row in en:
        by_scenario[row["scenario"]][row["intent"]] += 1
    def query_like(intent: str) -> bool:
        return intent.endswith("_query") or intent.startswith(("qa_", "recommendation_"))
    total = len(en)
    q = sum(c for counter in by_scenario.values() for i, c in counter.items() if query_like(i))
    print(f"\n== massive: {total} utterances per locale, {len(by_scenario)} scenarios, {sum(len(c) for c in by_scenario.values())} intents")
    print(f"  query-like intents (*_query, qa_*, recommendation_*): {q} utterances ({100 * q / total:.1f}%)")
    for locale in ("en-US", "ja-JP"):
        texts = [r["utt"] for r in rows[locale]]
        unique = len(set(texts))
        if locale == "en-US":
            lengths = [tokens(t) for t in texts]
            print(f"  {locale}: unique {100 * unique / len(texts):.1f}%; tokens median {statistics.median(lengths)}, p90 {sorted(lengths)[9 * len(lengths) // 10]}")
        else:
            lengths = [len(t) for t in texts]
            print(f"  {locale}: unique {100 * unique / len(texts):.1f}%; characters median {statistics.median(lengths)}, p90 {sorted(lengths)[9 * len(lengths) // 10]}")
    same = sum(1 for a, b in zip(rows["en-US"], rows["ja-JP"]) if a["id"] == b["id"] and a["intent"] == b["intent"])
    print(f"  en-US and ja-JP rows aligned by id with the same intent: {same} of {total}")
    print(f"  {'scenario':16s} {'n':>5s} {'query-like':>10s}  intents (count, ? = query-like)")
    for scenario, counter in sorted(by_scenario.items(), key=lambda kv: -sum(kv[1].values())):
        n = sum(counter.values())
        ql = sum(c for i, c in counter.items() if query_like(i))
        detail = ", ".join(f"{i}{'?' if query_like(i) else ''} {c}" for i, c in counter.most_common())
        print(f"  {scenario:16s} {n:5d} {ql:10d}  {detail}")


dialogue_corpus("sgd", ("dev", "test"))
dialogue_corpus("multiwoz", ("dev", "test"))
massive()
