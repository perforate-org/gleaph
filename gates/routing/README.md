# Routing gates

Held-out graph types for the natural-language routing contract. Each directory is one graph type
that the routing model has not trained on, with questions taken from public sources rather than
written by the project. The gates back two routing proposals, a similarity feature for prepared routing and composed read
queries; the source survey is
`design/investigations/2026-11-16-routing-gate-question-sources.md`.

Status (2026-11-16): the layout, row format and source analyses exist, and one dev graph type
(`assistant/`) has a catalog, a question pool and the first annotator's labels (see its
`SOURCE.md`). **The second annotator has not labelled, nothing is adjudicated and no frozen
holdout exists yet.**

## Licence

The data in this directory is **not** covered by the repository's MIT/Apache licence. Every row
carries the licence and citation of its source. Rows derived from CC BY-SA sources (Spider, BIRD,
Schema-Guided Dialogue) stay under CC BY-SA 4.0, labels included. Do not ship this directory in a
package or a release artifact.

## Layout

One directory per graph type, in the same shape as `demo/<name>/` so that `gleaph prepared` and
`gleaph ask --eval` work unchanged:

```
gates/routing/<graph-type>/
  gleaph.toml         # CLI project file, as in a demo
  migrations/         # the graph type
  prepared/           # prepared-query sources (the catalog)
  seeds/              # only for gates that score executed results (composed reads)
  eval/
    pool.jsonl        # sampled questions before labelling
    dev.jsonl         # dev graph types only
    holdout.jsonl     # holdout graph types only
    holdout.jsonl.sha256
  SOURCE.md           # where the schema and the questions came from, and how they were selected
```

A graph type is either dev or holdout, never both: the split is by graph type.

## Row format

The fields `gleaph ask --eval` reads (`GoldenItem` in `crates/cli/src/ask.rs`) plus provenance and
strata. Unknown fields are ignored by the CLI.

| Field | Meaning |
| --- | --- |
| `question` | the question text, verbatim from the source |
| `expected_op` | the prepared operation that answers it, or `null` |
| `expect_abstain` | `true` when nothing in the catalog answers it |
| `expect_incomplete` | `true` when an operation matches but a required value is missing |
| `lang` | `en`, `ja` |
| `source`, `source_row` | the corpus and the row identifier in it |
| `license`, `citation` | of the source |
| `style` | `keyword`, `question`, `conversational`, `command` |
| `length` | English: `short` (up to 6 tokens), `medium` (7 to 15), `long` (16 or more). Japanese: up to 10 characters, 11 to 25, 26 or more |
| `authoring` | `organic`, `annotator`, `crowd-roleplay`, `localized`, `authored` |
| `label_note` | why the label is what it is, when it is not obvious |

Rules: no source above 30% of a gate; a minimum per `style` and per `lang`; results reported per
stratum beside the total. `gleaph ask --eval` slices by `lang` and `family` only today, so
per-stratum reporting needs either a CLI change or a report script here.

## Labelling

1. An annotator that sees only the catalog and the question labels every row.
2. A second annotator labels at least 30% without seeing the first labels.
3. Agreement is reported as Cohen's kappa. Below 0.6 the catalog is treated as ambiguous and is
   fixed before any row is relabelled.
4. Disagreements are adjudicated, and the rule that settled each kind is written into `SOURCE.md`.

## Freezing a holdout

1. Label and adjudicate.
2. Write `holdout.jsonl.sha256`.
3. Run the pinned routing artifact once and record that result as the baseline.
4. From then on the file is evaluation-only: it never enters training, and descriptions, cues and
   thresholds are never tuned on it.

## Scripts

Downloads go to `target/routing-gate-sources/`, which is git-ignored.

```bash
python3 gates/routing/scripts/fetch-spider.py target/routing-gate-sources/spider
python3 gates/routing/scripts/analyze-spider-shapes.py target/routing-gate-sources/spider
python3 gates/routing/scripts/fetch-dialogue-sources.py target/routing-gate-sources
python3 gates/routing/scripts/analyze-dialogue-sources.py target/routing-gate-sources
```

All four use the standard library only, and the fetch scripts are resumable.

- `fetch-spider.py` reads Spider's question and SQL rows from the Hugging Face datasets API.
  `analyze-spider-shapes.py` classifies each query against the proposed first composed-read grammar and reports
  how concentrated each database's questions are on its most frequent query templates.
- `fetch-dialogue-sources.py` downloads the dev and test parts of Schema-Guided Dialogue and
  MultiWOZ 2.2 (about 210 MB) and the en-US and ja-JP files of MASSIVE 1.1 from its release
  archive (40 MB download). `analyze-dialogue-sources.py` counts first user turns per service and
  intent, and MASSIVE utterances per scenario and intent.

- `sample-massive-pool.py` draws the seeded, stratified question pool for `assistant/` from
  MASSIVE, each id in English and Japanese.

Results are recorded in `design/investigations/2026-11-16-routing-gate-question-sources.md`.
