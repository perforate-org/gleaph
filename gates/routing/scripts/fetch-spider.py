"""Fetch Spider question/SQL rows through the Hugging Face datasets-server JSON API (stdlib only).
Resumable: each split appends to <split>.jsonl and continues from the number of lines present."""
import json, sys, time, urllib.request, urllib.parse, pathlib
out = pathlib.Path(sys.argv[1]); out.mkdir(parents=True, exist_ok=True)
BASE = "https://datasets-server.huggingface.co/rows"
KEEP = ("db_id", "question", "query", "query_toks_no_value")
for split in ("train", "validation"):
    path = out / f"{split}.jsonl"
    offset = sum(1 for _ in open(path)) if path.exists() else 0
    total = None
    with open(path, "a") as f:
        while total is None or offset < total:
            url = BASE + "?" + urllib.parse.urlencode(
                {"dataset": "xlangai/spider", "config": "spider", "split": split, "offset": offset, "length": 100})
            err = None
            for attempt in range(8):
                try:
                    req = urllib.request.Request(url, headers={"User-Agent": "dataset-fetch/1.0"})
                    with urllib.request.urlopen(req, timeout=60) as r:
                        data = json.load(r)
                    break
                except Exception as e:
                    err = e; time.sleep(5 + 10 * attempt)
            else:
                raise SystemExit(f"failed at {split} offset {offset}: {err!r}")
            total = data["num_rows_total"]
            for item in data["rows"]:
                row = item["row"]
                f.write(json.dumps({"row_idx": item["row_idx"], **{k: row.get(k) for k in KEEP}}, ensure_ascii=False) + "\n")
            f.flush()
            offset += len(data["rows"])
            time.sleep(0.4)
    print(split, offset, "of", total, flush=True)
