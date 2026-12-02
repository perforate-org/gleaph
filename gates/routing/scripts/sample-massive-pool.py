"""Draw the unlabelled question pool for the `assistant` gate graph type from MASSIVE.

Every sampled id is emitted twice, once per locale, so English and Japanese rows face the same
catalog. The draw is seeded and stratified by the source intent; the source intent is kept as
`source_label` for stratification and must be hidden from annotators.
Usage: sample-massive-pool.py <massive dir> <out pool.jsonl>
"""
import json, pathlib, random, sys

SRC, OUT = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
SEED = 20261116
# ids per source intent. Groups: requests the catalog may answer, commands in the same scenarios
# (near misses), requests that border the catalog, and unrelated requests.
QUOTA = {
    "calendar_query": 12, "email_query": 10, "email_querycontact": 8, "lists_query": 8, "alarm_query": 8,
    "calendar_set": 4, "calendar_remove": 3, "email_sendemail": 3, "email_addcontact": 2,
    "lists_createoradd": 3, "lists_remove": 2, "alarm_set": 3, "alarm_remove": 2,
    "recommendation_events": 4, "datetime_query": 4, "social_query": 2,
    "weather_query": 3, "qa_factoid": 3, "play_music": 2, "iot_hue_lightoff": 1, "news_query": 2,
    "general_quirky": 3, "transport_query": 2, "cooking_recipe": 2,
}
CITATION = ("FitzGerald et al. MASSIVE: A 1M-Example Multilingual Natural Language Understanding "
            "Dataset with 51 Typologically-Diverse Languages. ACL 2023.")


def load(locale: str) -> dict[str, dict]:
    return {r["id"]: r for r in map(json.loads, open(SRC / f"{locale}.jsonl"))}


def length(text: str, lang: str) -> str:
    n = len(text.split()) if lang == "en" else len(text)
    short, medium = (6, 15) if lang == "en" else (10, 25)
    return "short" if n <= short else "medium" if n <= medium else "long"


en, ja = load("en-US"), load("ja-JP")
rng = random.Random(SEED)
rows = []
for intent, quota in QUOTA.items():
    ids = sorted((i for i, r in en.items() if r["intent"] == intent and r["partition"] == "test"), key=int)
    for i in sorted(rng.sample(ids, quota), key=int):
        for lang, table, authoring in (("en", en, "crowd-roleplay"), ("ja", ja, "localized")):
            text = table[i]["utt"]
            rows.append({
                "question": text, "lang": lang,
                "source": "massive-1.1", "source_row": f"{table[i]['locale']}:{i}", "source_label": intent,
                "license": "CC BY 4.0", "citation": CITATION,
                "length": length(text, lang), "authoring": authoring,
            })
OUT.parent.mkdir(parents=True, exist_ok=True)
with open(OUT, "w") as f:
    for row in rows:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")
print(len(rows), "rows,", len(rows) // 2, "ids")
