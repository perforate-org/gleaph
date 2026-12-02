"""Fetch the dev/test parts of Schema-Guided Dialogue and MultiWOZ 2.2, and MASSIVE en-US / ja-JP.

Standard library only, resumable: a file that already exists is skipped.
Usage: fetch-dialogue-sources.py <out-dir>
"""
import json, pathlib, sys, time, urllib.error, urllib.request

OUT = pathlib.Path(sys.argv[1])
UA = {"User-Agent": "dataset-fetch/1.0"}


def get(url: str) -> bytes | None:
    err = None
    for attempt in range(8):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=UA), timeout=120) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            err = e
        except Exception as e:  # network errors: back off and retry
            err = e
        time.sleep(5 + 10 * attempt)
    raise SystemExit(f"failed: {url}: {err!r}")


def numbered(base: str, dest: pathlib.Path) -> int:
    """Download dialogues_001.json, 002, ... until the first missing number."""
    dest.mkdir(parents=True, exist_ok=True)
    n = 0
    for i in range(1, 400):
        name = f"dialogues_{i:03d}.json"
        path = dest / name
        if not path.exists():
            body = get(f"{base}/{name}")
            if body is None:
                break
            path.write_bytes(body)
            time.sleep(0.2)
        n += 1
    return n


SGD = "https://raw.githubusercontent.com/google-research-datasets/dstc8-schema-guided-dialogue/master"
MWOZ = "https://raw.githubusercontent.com/budzianowski/multiwoz/master/data/MultiWOZ_2.2"
for name, base, splits in (("sgd", SGD, ("dev", "test")), ("multiwoz", MWOZ, ("dev", "test"))):
    for split in splits:
        print(name, split, numbered(f"{base}/{split}", OUT / name / split), "files", flush=True)
    for schema in ([f"{s}/schema.json" for s in splits] if name == "sgd" else ["schema.json"]):
        path = OUT / name / schema
        if not path.exists():
            body = get(f"{base}/{schema}")
            if body is not None:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(body)

# MASSIVE: the Hugging Face repository is script-based and is not served by the datasets API, so
# read the two locales out of the official release archive.
MASSIVE = "https://amazon-massive-nlu-dataset.s3.amazonaws.com/amazon-massive-dataset-1.1.tar.gz"
KEEP = ("id", "locale", "partition", "scenario", "intent", "utt", "annot_utt")
dest = OUT / "massive"
dest.mkdir(parents=True, exist_ok=True)
wanted = {f"{locale}.jsonl": dest / f"{locale}.jsonl" for locale in ("en-US", "ja-JP")}
if not all(p.exists() for p in wanted.values()):
    import io, tarfile
    body = get(MASSIVE)
    if body is None:
        raise SystemExit("MASSIVE archive not found")
    with tarfile.open(fileobj=io.BytesIO(body), mode="r:gz") as tar:
        for member in tar:
            name = pathlib.PurePosixPath(member.name).name
            if member.isfile() and name in wanted:
                rows = tar.extractfile(member).read().decode("utf-8").splitlines()
                with open(wanted[name], "w") as f:
                    for line in rows:
                        row = json.loads(line)
                        f.write(json.dumps({k: row.get(k) for k in KEEP}, ensure_ascii=False) + "\n")
for name, path in wanted.items():
    print("massive", name, sum(1 for _ in open(path)), "rows", flush=True)
