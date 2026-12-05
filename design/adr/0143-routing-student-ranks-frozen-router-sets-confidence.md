# The routing student ranks the operations and the frozen router sets the confidence

The general route (ADR 0114) now chooses the operation with `glev-student`, the frozen router's 29 features plus a hashed character/word n-gram match between the question and each operation card. On the routing fixture's test splits it raises top-1 from 83.3% to 94.4% on the real gate schemas, from 91.7% to 100% on the held-out ones and from 83.3% to 100% on the synthetic held-out schemas, with no suite lower. On its own, though, the student is confident on out-of-scope questions the rule misses ("What's the population of Paris?" against a cities graph: 0.66, where the frozen router gives 0.197). At the default per-graph threshold of 0.2 the gate suite's out-of-scope abstention would fall from 100% to 50%. So the inference canister answers with the hybrid (`glev_student::frozen_hybrid`): the frozen router's probabilities, sorted, given to the operations in the student's order, with later ranks lowered by 1e-12 where the frozen router ties so that the student, not the id, picks among tied operations. The top probability, which the per-graph `abstain_threshold` and `gleaph ask --calibrate` read, is bit-for-bit the frozen router's. Stored thresholds therefore keep their meaning, abstention and coverage are unchanged on every suite, and only the chosen operation moves. `model_version` is 2.

Both models share one feature extraction. The canister verifies and decodes the embedded artifacts in `init` and `post_upgrade`, since a query's heap writes are discarded and would otherwise redo the 1 MiB checksum on every call. Measured with the PocketIC bench (6 to 50 operations, 32 to 256 tokens): 48M to 168M instructions, against 50M to 265M before. The wasm grows from 2.2 MB to 3.3 MB.

## Considered Options
- The student alone with recalibrated thresholds: per-suite calibrated thresholds rise to 0.75 to 0.93 on gate and vary by seed, a single default either answers out-of-scope questions or abstains on half the knowledge suite, and every stored graph threshold would need recalibrating.
- Uniform targets for the out-of-scope training questions (outlier exposure): with the 25 available questions it did not lower the student's confidence on the gate and holdout out-of-scope questions.
- Distilling the Clef 27B teacher: every mix of its distributions made the dev splits worse, because it reads several generated phrasings as a different operation than their templates. The student is trained on the expected operations only (glev PR #3).

## Consequences
- Calibration of the reported top probability is the frozen router's, so it is underconfident now that the chosen operation is right more often (gate ECE 0.07 to 0.19).
- A better confidence model can replace the frozen router's role without touching stored thresholds only if it keeps their scale; otherwise graphs are recalibrated.
- Training, selection and scores live in glev (`crates/glev-student`, `glev-eval --hybrid`, `baselines/hybrid-v2.*`).

## Update (2026-12-05): hybrid v3 adds a static-embedding tie-breaker

glev `add82b8` (perforate-org/glev#6) ships `glev-hybrid` v3, and `routing_model_version` is now 3. The ranking is the student's log-probability plus 6 × the cosine between the question and each card. The cosine uses static word vectors: `static-similarity-mrl-multilingual-v1`, Apache-2.0, cut to 128 dimensions and stored as int8, with glev's own WordPiece tokenizer. Confidence is still the frozen router's, so thresholds keep their meaning.

Measured on glev's evaluation, against v2 on the same questions:

- pooled/test top-1 rose from 93.4% to 95.0% (+1.6, 95% CI +0.6 to +2.6).
- blind/test rose from 92.8% to 94.4%.

Costs:

- Per question, about 6M instructions with card vectors cached, or 9M without. Query calls do not keep heap changes, so on mainnet a query pays the uncached cost.
- Loading the embeddings takes 0.99B instructions in `init`/`post_upgrade`.
- The wasm is about 14.8 MB; it installs through the chunked artifact catalog.

## Update (2026-12-05): hybrid v4 fine-tunes the static embedding table

glev `3ec232c` (perforate-org/glev#7) ships `glev-hybrid` v4, and `routing_model_version` is now 4. The embedding table was trained so that synthetic training questions land nearest their operation's card, and the cosine weight is 16. Shape, format and size are unchanged, so the costs above still hold, and confidence is still the frozen router's.

Measured on glev's evaluation, against v3 on the same questions:

- pooled/test top-1 rose from 95.0% to 96.7% (4 lost, 16 gained, exact McNemar p = 0.01).
- blind/test rose from 94.4% to 97.9%.
- wild fell from 88.8% to 86.2% (2 rows).

## Update (2026-12-05): hybrid v5 adds a "none of these" card

glev `9549b17` (perforate-org/glev#8) ships `glev-hybrid` v5, and `routing_model_version` is now 5. The embedding is trained on more question wordings, and also on out-of-scope questions that must land nearest a "none of these" card text. `Hybrid::route` reports when a question is nearer that card than every operation card by more than 0.1 in cosine. The canister now abstains on that too, alongside the rule and the per-graph threshold. Confidence is still the frozen router's, so thresholds keep their meaning.

Measured on glev's evaluation, against v4:

- Out-of-scope questions without any of the rule's cue words (new probe suite) are abstained on 88.1% of the time, up from 77.4% (test split). In-scope questions abstained on rose from 5.6% to 5.9% (pooled/test).
- pooled/test top-1 rose from 96.6% to 97.0%, and blind/dev from 86.9% to 96.8%.

Costs: one more card vector per context (cached like the others). Table size and format are unchanged.

## Update (2026-12-05): hybrid v6 learns reach and shortest-path questions

glev `f7964d4` (perforate-org/glev#9) ships `glev-hybrid` v6, and `routing_model_version` is now 6. The training catalogs had one reach card and no shortest-path card, so on catalogs with two reach cards (for example CITES and RELATED_TO) and a shortest-path card, v5 sent "follow citations two levels" to the wrong reach card and shortest-path questions elsewhere. The embedding is now also trained on reach and shortest-path questions over catalogs with a second reach card and a shortest-path card. Nothing else changes: same table format and size, same none-card margin, and confidence is still the frozen router's.

Measured on glev's evaluation, against v5:

- wild top-1 rose from 86.2% to 95.0% (all five shortest-path questions and both citation-reach questions), and pooled/test from 97.0% to 97.8%.
- blind/dev fell from 96.8% to 94.2%, mostly seed noise in v5's favour (over three training seeds: 95.7% vs 94.5% on average). Short Japanese questions such as "Xが好きな人に合う…" now sometimes go to the access card.
- In-scope abstention 2.5% → 2.2%; cue-free out-of-scope abstention unchanged (88.1% on the probe test split).
