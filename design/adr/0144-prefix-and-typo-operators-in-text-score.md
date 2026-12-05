# Prefix and typo tolerance are operators in the text_score query string

A search box needs to match a word the user has not finished typing and a word they mistyped. Both are written inside the `text_score` query string, the way quotes already mark phrases: `data*` asks for the words that start with `data`, `databse~` for the words nearest to `databse` within the typos its length allows (none up to 2 characters, 1 up to 5, 2 beyond, as Lucene's and Elasticsearch's `AUTO`), and `~0`, `~1` and `~2` set the number. Only the text canister parses them, so every `text_score` form, `SEARCH ... TEXT INDEX` and the candidate-scoped search accept them, and a stray `*` or `~` stays punctuation, as an unclosed quote does.

Each expansion is a BM25 term whose weight is the idf of the commonest expansion of the word, shared out by document frequency (`df / max df`), and a typo's term is further scaled by `(n − e) / n`; a fuzzy word expands only to its nearest terms, itself when the index has it. At most ten terms are kept per word. The expansion walks the segment dictionary in order (concorde-segment `Word::Prefix` and `Word::Fuzzy`, a Levenshtein automaton that seeks past every key no term within the edits can start with), so no index option or format change is needed.

## Considered Options
- Functions beside `text_score` (`text_prefix_score`, `text_fuzzy_score`), like `text_phrase_score`: one query string could not mix a finished word, a half-typed one and a phrase, and every function multiplies the planner's fusion rules.
- Typo tolerance on every word by default (as Algolia and Meilisearch do): a correctly spelled word asks only for itself, so it would cost little, but it changes what an existing query matches; it can be added as an index or query option later.
- Summing full weights over every term within the edits or every completion (Lucene's rewrite): on BEIR with one typo per query, nearest-only beat it (fiqa nDCG@10 0.228 against 0.179) and was twenty times faster natively, because a known word expands to nothing; full weights over fifty completions ranked cut-off queries below not expanding at all.
- Fifty expansions per word (Lucene's fuzzy limit): ten and fifty rank BEIR's cut-off queries alike (nDCG@10 and recall@100 within 0.001), and a one-letter prefix over 10,000 documents costs 15 M instructions with ten and 42 M with fifty.
- An n-gram or edge-n-gram index (`WITH PREFIXES`): faster for one- and two-letter prefixes but a heavier index for every document; the dictionary walk serves both operators from the index as it is. It remains the option if short prefixes need to be cheaper.

## Consequences
- Operators apply to words of scripts written with spaces. In a CJK, Hangul or Thai run, `*` asks for the units that start with the run's last character and `~` asks for nothing more, since bigrams and dictionary words do not hold typos the way spelled words do. A typo walk ends before U+2E80, where CJK begins (kana, ideographs and Hangul syllables sort after it): their thousands of first characters would each cost a dictionary seek.
- With ten expansions, a filtered query (`search_candidates`) misses candidates that hold only rarer completions of a short prefix.
- Expansions are per word and per query: every segment's dictionary is walked, and the terms found anywhere are ranked together, so segment layout does not change the result.
- Measured with concorde-eval `--expand` and `--perturb` (BEIR scifact, nfcorpus, fiqa, scidocs) and the text canister's canbench (`bench_query_prefix_*`, `bench_query_fuzzy_*`).
