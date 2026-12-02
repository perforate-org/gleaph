# What `WITH POSITIONS` costs on real corpora (2026-12-02)

Scope: whether phrase positions should stay opt-in (`CREATE TEXT INDEX … WITH POSITIONS`) or
become the default. Feeds [text index](../index/text-index.md) and the
`text_phrase_score` contract in [extension syntax](../gql/extension-syntax.md).

## Method

`crates/text-canister/src/state/positions_cost.rs` (an ignored test) builds the production
store natively over in-memory stable memory: the default `multilingual` analyzer with the
Japanese dictionary (ipadic via morph-dict), every document ingested in batches of 1,000,
sealed by flush steps and merged as the upkeep timer would. It is built twice, once without
positions and once with, and reports the live segment image bytes (the stable-memory pages
in use, without free pages), the build time, and the mean time of `search` and
`search_phrase` with k = 10. Native x86-64 release build, one thread; times are relative
only (the canister runs wasm and pays per instruction).

Corpora (BEIR layout, title and text joined):

- miracl-ja: 100,000 Japanese Wikipedia passages, 43.9 MB; 860 real queries.
- fiqa: 57,638 English financial forum posts, 44.3 MB; 648 real queries.

Phrases: 300 per corpus, spans sampled from random documents with a fixed seed (Japanese:
3, 4 or 6 consecutive kana/kanji characters; English: 2 or 3 consecutive words), so each
holds in at least one document.

## Results

| | miracl-ja, no positions | miracl-ja, positions | fiqa, no positions | fiqa, positions |
|---|---|---|---|---|
| Segment images | 40.9 MB (0.93× raw) | 76.2 MB (1.74× raw) | 14.0 MB (0.32× raw) | 33.1 MB (0.75× raw) |
| Growth | | **+86 %** | | **+136 %** |
| Build | 26.1 s | 29.8 s (+14 %) | 6.7 s | 7.7 s (+15 %) |
| `text_score`, real queries | 6.62 ms | 6.62 ms | 8.23 ms | 8.28 ms |
| `text_score`, sampled phrases | 0.71 ms | 0.70 ms | 1.24 ms | 1.24 ms |
| `text_phrase_score`, sampled phrases | | 0.38 ms, 295/300 found | | 1.17 ms, 293/300 found |
| `text_phrase_score`, real queries | | 0.27 ms, 5/860 found | | 0.46 ms, 14/648 found |

## Reading

- Positions roughly double the index on real text (+86 % Japanese, +136 % English), more
  than the +49 % the synthetic corpus showed in concorde #19. English pays more relative to
  its smaller term-only index; a likely cause (not measured separately) is that a Porter stem
  differing from its word is a second term that keeps the same positions.
- Term search does not slow down with positions kept: the position lists are read only by
  phrase queries.
- Phrase search was no slower than term search over the same sampled text.
- A sampled span sometimes does not match its own document (5 and 7 of 300): the span cuts a
  word, and the analyzer segments the fragment differently from the word in context. A real
  user's phrase is whole words, so this is a property of the sampling, not a recall loss.
- Natural-language questions almost never hold as phrases (under 2 % found), so phrase
  search is a separate operator, not a replacement for ranked term search.

Decision input: positions stay opt-in per index. Doubling every text index for an operator
most queries do not use contradicts the "heavy features are per-field options" rule.
