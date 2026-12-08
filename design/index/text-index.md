# Text index

A Text Index is an optional derived search service over one labeled vertex property, created by
`CREATE TEXT INDEX` and queried through the `text_score(prop, query)` scalar
([extension-syntax.md](../gql/extension-syntax.md)). Each definition gets its own text canister.
The engine decision, its alternatives and the measurements behind it are
[ADR 0077](../adr/0077-text-index-engine.md).

## Ownership

| Concern | Owner |
| --- | --- |
| Definitions, analyzer choice, readiness | Router catalog |
| Canonical property values | Graph shards (the text index is derived) |
| Tokenization and normalization | Text canister. The GQL crates never contain analyzer logic. |
| Segments, deletions, merges, scoring | Text canister |
| Fan-out and result merge | Router |

## Semantics a user relies on

- **Ranking is BM25 with fixed parameters**, returned to GQL as fractional scores. Results are
  ordered by score descending, then key ascending, so repeated reads are stable.
- **Scores can shift after a merge.** Collection statistics include deleted documents until a merge
  drops them, so a merge can change scores without any document changing. Deleted documents never
  appear as hits.
- **Writes become searchable at the next flush.** Until then, a new document is missing and a
  deleted one can still rank. See [derived-state-query-semantics.md](derived-state-query-semantics.md).
- **An index is visible only once its build has converged.** Before that, `text_score` fails
  closed. A dropped index is invisible from the moment the drop starts, and its name and
  `(label, property)` stay taken until the drop finishes.
- **A graph with more than one live shard rejects `text_score`.** It does not return a partial
  ranking.
- **Query modes.** Top-k (`ORDER BY text_score(...) DESC LIMIT k`) and threshold
  (`WHERE text_score(...) > t`) both run. When both halves use the same variable, property and
  query, they fuse into one scan: the threshold applies first, then the limit. A result clamped by
  the canister's search window carries a truncation marker.
- **Phrase queries.** `text_phrase_score`, and a double-quoted run inside a `text_score` query,
  match the words adjacent and in order, over an index created `WITH POSITIONS`; over one without
  positions they fail closed rather than falling back to term matching. See
  [extension-syntax.md](../gql/extension-syntax.md).
- **Prefix and typo operators.** Inside a `text_score` query, `word*` matches the words starting
  with `word` and `word~` the nearest words within a few typos, over any index; the expansion
  walks each segment's dictionary at query time, so no index option is needed. See
  [extension-syntax.md](../gql/extension-syntax.md) and ADR 0144.
- **Fusion across indexes.** A prepared query can declare `/// @text-fusion body,title` in its
  leading doc comment. The Router then runs the leading text scan against each listed property's
  own index, sums the scores per document and ranks the sum. The first listed property must be the
  scanned one, and a missing index fails closed.

## Long values

- **A value of any length up to the index's limit is indexed whole.** `MAX DOCUMENT BYTES <n>`,
  the last clause of `CREATE TEXT INDEX`, sets the limit, at most and by default 8 MiB. Every
  word of a long value is searchable, a phrase may span any point of it, and BM25 sees its
  whole length.
- **A longer value is left out, not truncated.** The index drops any earlier value of the same
  vertex, counts the value in `left_out_docs`, and delivery goes on: one value never holds back
  the writes behind it. A value with more analyzed units than `MAX_UNITS_PER_DOC` (what 8 MiB of
  one-letter words yields) is left out the same way.
- **How a long value travels.** Graph shards (the derived-index outbox) and the backfill export
  cut a value into parts of at most `MAX_TEXT_PART_BYTES` (256 KiB), at a line break, else a
  space, else a sentence end, and send them in order, as many to a call as the inter-canister
  payload allows. Each part is analyzed in the call that brings it and staged per writer and
  vertex; the last part assembles the document and queues it for the next flush. A part that
  does not follow the one before (another value's, or one after a lost call) is refused, and the
  writer sends the value again from its first part, which always starts afresh. A new value or a
  delete of the vertex drops what was staged for it.
- **Retries.** An index that is not ready, or a part out of sequence, is retried. A call the
  index refuses as malformed is not: the outbox parks the batch instead of resending it forever.
- **Cost.** The heaviest messages are the call that brings the last part and the flush that seals
  the document; at 8 MiB of one-letter words with positions they take 5.9B and 8.7B instructions
  of the 40B a message may take (`bench_long_document_max_units`). A flush step takes its first
  op whatever its size, then only ops that keep it within `FLUSH_UNITS_BUDGET` units.

## Analyzers

The analyzer, its dictionaries and its language are fixed when the index is created
(`ANALYZER <name>`, `WITH DICTIONARY <kind>, ...` and `LANGUAGE <name> [WITHOUT STOP WORDS]`). Index and query text go
through the same pipeline, so normalization always matches on both sides.

| Analyzer | Dictionary | Use for |
| --- | --- | --- |
| `multilingual` (default) | none, or one of `japanese`, `korean`, `thai` and `chinese` | Mixed-script content. Each script run gets its own layer: Japanese through the dictionary when loaded (otherwise bigrams), Han through the Chinese dictionary when loaded, plus bigrams, Hangul through the Korean dictionary when loaded (otherwise syllable bigrams), Thai through the Thai dictionary when loaded (otherwise grapheme bigrams), Lao, Khmer and Myanmar through grapheme bigrams, and every other script (Latin, Cyrillic, Arabic, Devanagari and so on) as whole UAX #29 words, numbers included, with no stemming. CJK runs also add bigrams in a separate term space; measured, lemmas plus bigrams beat either alone on Japanese retrieval. |
| `unicode_bigram` | none | Bigrams for CJK runs, whole words for the rest, with no stemming. `running` does not match `run`. |
| `japanese` | `japanese` (required) | Japanese only. Its lexicon splits Chinese words wrongly and drops Hangul entirely. |
| `korean` | `korean` (required) | Korean (`학교에서` matches `학교`). |

The `thai` dictionary has no analyzer of its own: `ANALYZER multilingual WITH DICTIONARY thai`
segments Thai runs into words with morph-dict's Thai dictionary (built by its `just thai` from
PyThaiNLP's word list and Thai National Corpus frequencies, about 7 MB). Measured with BM25 against
the grapheme bigrams, it gained 0.005 nDCG@10 on MIRACL-th and 0.063 on MLDR-th with a smaller index
(0.45x and 0.81x) and faster queries (p50 0.15x and 0.53x). Bigrams beside the words gained 0.02 on
MIRACL-th but lost the whole gain on MLDR-th, so the Thai layer emits the words alone.

The `chinese` dictionary likewise rides `multilingual` only: `WITH DICTIONARY chinese` segments
runs of ideographs without kana into words with morph-dict's Chinese dictionary (built by its
`just chinese` from jieba 0.42.1's word list with counts, MIT, Simplified and Traditional, about
583,000 words, 34 MB), and the bigrams stay beside the words as for Japanese. A run with kana
keeps its bigrams. Measured with BM25 (nDCG@10, bigrams / words / words plus bigrams): MLDR-zh
0.722 / 0.681 / 0.737, MIRACL-zh 0.370 / 0.364 / 0.389, at about twice the query latency and 1.3
to 1.4 times the index. One index loads one dictionary, so `chinese` and `japanese` do not mix.

`LANGUAGE <name>` (only with `multilingual`) adds that language's Snowball stem of each word
as a separate term beside the surface word, so `running` matches `run` while the exact form still
scores. The names are `arabic`, `catalan`, `croatian`, `czech`, `danish`, `dutch`, `english`,
`estonian`, `finnish`, `french`, `german`, `greek`, `hindi`, `hungarian`, `indonesian`, `italian`,
`lithuanian`, `norwegian`, `persian`, `polish`, `portuguese`, `romanian`, `russian`, `serbian`,
`spanish`, `swedish`, `tamil`, `turkish` and `ukrainian`, each with Snowball 3.2's stemmer
(`snowball_stemmers_rs`; `croatian` uses the Serbian one, which reads Latin and Cyrillic). On
MIRACL-id stem plus surface took nDCG@10 from 0.575 to 0.603; on WebFAQ (FAQ questions over
answers, the same shape in every language) Polish +0.071, Czech +0.064, Ukrainian +0.071, Serbian
+0.068, Croatian +0.067, Lithuanian +0.103, Estonian +0.051, Catalan +0.018, Hindi +0.024 and
Persian +0.012. Against `rust-stemmers`' older versions, Snowball 3.2 scored the same or higher
in every language both have (French +0.011, Dutch +0.009, MLDR-ru +0.009). `WITHOUT STOP WORDS`
needs a stop list, which Catalan has and the other languages Snowball 3 added do not; the DDL
refuses it for those. Languages Snowball lacks take each word's first four characters as its
stem: `albanian`, `azerbaijani`, `bengali`, `bulgarian`, `georgian`, `icelandic`, `kazakh`,
`latvian`, `marathi`, `slovak`, `slovenian`, `telugu` and `uzbek`. On WebFAQ (MIRACL for Telugu
and Bengali) that gained 0.04 to 0.11 nDCG@10 (Slovak +0.083, Slovenian +0.099, Bulgarian
+0.076, Latvian +0.072, Telugu +0.114), and lemma tables (simplemma) or Lucene's Bulgarian
rules did no better. Hebrew gained under 0.02 with any of those, since its words vary at the
front (proclitic letters for and, the, in, to, from, that, as); `hebrew` instead takes up to three
of those letters and a plural ending (ים, ות) off while three letters remain (`concorde-stem`),
which gained on all six Hebrew sets tried, 0.421 to 0.468 nDCG@10 on average (WebFAQ +0.054,
Belebele +0.092, BEIR translated: SciFact +0.052, NFCorpus +0.032, FiQA +0.024, ArguAna
+0.028), with the stop words left out of queries as for the other languages. Phrases match
surface words only. Measured on BEIR, MLDR and
MIRACL, stem plus surface gained 0.01 to 0.06 nDCG@10 (worst case French, -0.005) at about twice
the index size, while the stem alone lost on French, Italian and Arabic, so stemming is an opt-in
rather than the default. Diacritic folding gave nothing and is not offered.

`LANGUAGE french` and `LANGUAGE italian` also drop an elided article in front of a word
(`l'homme` and `l’homme` become `homme`, `dell'anno` becomes `anno`), with the lists of Lucene's
French and Italian analyzers; UAX #29 otherwise keeps it in the word, so `homme` never finds
`l'homme`. Over stem plus surface it gained 0.011 to 0.024 nDCG@10 on MLDR-fr, MLDR-it and
MIRACL-fr (French now gains from its LANGUAGE, +0.005 on MLDR-fr) and shrank the index by 4 to
6%, at the same query speed.

`LANGUAGE <name> WITHOUT STOP WORDS` also leaves out the words of that language's Snowball stop
list (the lists PostgreSQL and NLTK ship; 179 English words), in documents and queries alike,
surface and stem. A dropped word still takes its position, so a phrase across it matches any word
in its place (`"theory of everything"` also finds "theory for everything"), and a query made only
of stop words finds nothing. Measured over the stem-plus-surface pipeline on 6 BEIR sets, 5 MLDR
languages and 2 MIRACL languages, nDCG@10 moved by -0.011 to +0.019 (mean +0.0004), query p50 fell
to about 0.3x and the index to about 0.88x. The much larger Stopwords ISO list (1,298 English words,
`computer` and `research` among them) lost 0.06 on short questions and is not used.

Without `WITHOUT STOP WORDS`, an index with a language keeps its stop words, and a query leaves
them out by default (`concorde_segment::Word::Weak` with a share of 0): they count only when the
query is stop words alone, so "The Who" still finds its documents. A unit a meant word of the
query shares (a stem, or a four-character prefix) still counts. The index is unchanged; only the
query is. Over 44 sets (6 BEIR, 8 MLDR, 5 MIRACL, 25 WebFAQ; segment scoring, the Gleaph engine)
nDCG@10 averaged 0.6472 kept, 0.6504 left out of queries and 0.6528 dropped from the index, with
query p50 (geometric mean) at 0.39x and 0.33x of keeping them and the index at 1.0x and 0.86x.
Leaving them out of queries rose over keeping them on WebFAQ (+0.007) and BEIR (+0.001) and fell
on MIRACL (-0.006, worst MIRACL-id -0.015).

Script classification is a pure function of code-point ranges, with no statistical language
detection, so every replica analyzes the same text the same way. Choosing two dictionary kinds is
accepted by the DDL but fails when the canister is provisioned, until a layout for two dictionaries
in one canister is decided.

All pipelines apply NFKC, lowercase and a variation-selector strip before tokenizing. Without the
strip, a name written with an ideographic variation selector would not match the dictionary. The
Japanese path folds ヶ and ヵ to ケ in the emitted terms only, never in the input, because the
dictionary itself contains ヶ (茅ヶ崎). Known gaps: the hiragana counter in 3か月 is not folded
(folding か in general would merge the particle か), and other variant-character equivalences are
not handled.

Dictionaries are not in the Wasm. Provision relays them into stable memory in frames, each under
the 2 MiB cross-subnet payload limit, and decodes each frame on arrival so no single call carries
the whole decompression.

## Determinism

Flushes and merges are replicated work, so they must be deterministic: there is no iteration in
hash order, sort keys include ids, the same sequence of operations writes byte-identical segment
images, and timers run under consensus.

## Open

- Proximity (slop) operators, fuzzy matching, trigram substring indexes.
- Text indexes on edge properties.
- Text fan-out across several shards.
- Per-index BM25 parameters, once the definition catalog owns them.
- A layout for two dictionaries in one canister.
- Analyzer speed, only if analysis comes to dominate ingest cost (it is a few percent today) or a
  UniDic-class dictionary is adopted. Candidate levers: a trie over code points instead of UTF-8
  bytes, a persistent scratch arena for the lattice, and connection-matrix ids reordered by
  frequency (worthwhile only with a large matrix).
