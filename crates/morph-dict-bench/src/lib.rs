//! canbench benchmarks for dictionary analysis (morph-dict) over stable memory.
//!
//! Each benchmark opens one dictionary the way the Text Index canister does (a morph-dict
//! container read through `ic-morph-dict`'s stable-memory image) and measures one batch of
//! documents through the production pipeline:
//!
//! - Japanese (`WITH DICTIONARY ipadic`, analyzer 2) analyzes each document whole;
//! - Korean and Thai (`WITH DICTIONARY korean` / `thai`) go through the multilingual analyzer,
//!   which hands the dictionary one script run at a time: here, each maximal run of Hangul or
//!   Thai characters.
//!
//! Every document goes through the shared pre-pass and unit folding, and one
//! [`morph_dict::Workspace`] serves the whole batch, as one thread's does in the canister.
//! `short` is the first 100 documents of the MIRACL corpus of the language, `long` the first 3
//! of MLDR (long Wikipedia articles), as in the concorde evaluation.
//!
//! The corpora and dictionaries are not in the repository. Build the stable-memory image from
//! the compiled dictionaries and the evaluation datasets, then run canbench from this crate:
//!
//! ```sh
//! cargo run --release -p gleaph-morph-dict-bench --example stable_memory -- \
//!     --ipadic DIR --ko-dic DIR --thai DIR --corpora DIR \
//!     --out target/morph-dict-bench/stable_memory.bin
//! cd crates/morph-dict-bench && canbench
//! ```
//!
//! `--corpora` holds `miracl-ja/corpus.jsonl`, `mldr-ja/corpus.jsonl` and the like (concorde's
//! `target/eval-datasets`).

#![expect(
    clippy::expect_used,
    reason = "a benchmark whose fixture is missing fails loudly"
)]

#[expect(
    dead_code,
    reason = "the image builder's half of the layout is used by the example"
)]
mod layout;

use std::hint::black_box;
use std::sync::Arc;

use canbench_rs::{BenchResult, bench, bench_fn};
use ic_morph_dict::CanisterStableImage;
use ic_stable_structures::{DefaultMemoryImpl, Memory};
use morph_dict::{Analyzer, ByteImage, DictionaryProfile, Workspace, normalize};

/// Bytes per stable-memory page.
const WASM_PAGE_SIZE: u64 = 64 * 1024;

/// A window of stable memory, addressed from zero: one section of the image.
#[derive(Clone)]
struct Window {
    base: u64,
    len: u64,
}

impl Memory for Window {
    fn size(&self) -> u64 {
        self.len.div_ceil(WASM_PAGE_SIZE)
    }

    fn grow(&self, _pages: u64) -> i64 {
        -1
    }

    fn read(&self, offset: u64, dst: &mut [u8]) {
        DefaultMemoryImpl::default().read(self.base.saturating_add(offset), dst);
    }

    fn write(&self, offset: u64, src: &[u8]) {
        DefaultMemoryImpl::default().write(self.base.saturating_add(offset), src);
    }
}

/// The section named `name`, as a window.
fn section(name: &str) -> Window {
    let sections = layout::directory(|offset, buf| DefaultMemoryImpl::default().read(offset, buf))
        .expect("stable memory holds the benchmark image (see the crate documentation)");
    let section = layout::find(&sections, name).expect("the image has every section");
    Window {
        base: section.offset(),
        len: section.len(),
    }
}

/// The analyzer over the dictionary section `name`, opened as the canister opens it.
fn open(name: &str, profile: DictionaryProfile) -> Analyzer {
    let window = section(name);
    let len = window.len;
    let image: Arc<dyn ByteImage> = Arc::new(CanisterStableImage::new(window, len));
    Analyzer::open(&image, profile).expect("the dictionary opens")
}

/// The documents of the text section `name`.
fn documents(name: &str) -> Vec<String> {
    let window = section(name);
    let mut bytes = vec![0; usize::try_from(window.len).expect("fits")];
    window.read(0, &mut bytes);
    layout::documents(&bytes).expect("the text section decodes")
}

/// Analyzer 2's pipeline: the pre-pass, the whole document, unit folding.
fn whole(analyzer: &Analyzer, workspace: &mut Workspace, text: &str) -> Vec<String> {
    prepassed(analyzer, workspace, &normalize::prepass(text))
}

/// [`whole`] with each unit located in `text`: what the Text Index canister's snippets and
/// highlights run on the values a query returns.
fn located(analyzer: &Analyzer, workspace: &mut Workspace, text: &str) -> Vec<String> {
    let prepassed = normalize::prepass_located(text);
    analyzer
        .analyze_located_in(prepassed.text(), workspace)
        .expect("analysis succeeds")
        .into_iter()
        .map(|unit| {
            black_box(prepassed.source_span(unit.span()));
            let mut unit = unit.into_unit();
            normalize::fold_unit(&mut unit);
            unit
        })
        .collect()
}

/// Analysis and unit folding of pre-passed text.
fn prepassed(analyzer: &Analyzer, workspace: &mut Workspace, text: &str) -> Vec<String> {
    let mut units = analyzer
        .analyze_in(text, workspace)
        .expect("analysis succeeds");
    normalize::fold_units(&mut units);
    units
}

/// The multilingual pipeline's dictionary layer: each maximal run of `script` analyzed alone.
/// The runs are cut from pre-passed text; without a variation selector in the document they
/// are not pre-passed again (the Text Index canister's `Input::Prepassed`).
fn by_run(
    analyzer: &Analyzer,
    workspace: &mut Workspace,
    text: &str,
    script: fn(char) -> bool,
) -> Vec<String> {
    let again = text.chars().any(normalize::is_variation_selector);
    let normalized = normalize::prepass(text);
    let mut out = Vec::new();
    for run in normalized
        .split(|c: char| !script(c))
        .filter(|run| !run.is_empty())
    {
        out.extend(if again {
            whole(analyzer, workspace, run)
        } else {
            prepassed(analyzer, workspace, run)
        });
    }
    out
}

fn hangul(c: char) -> bool {
    matches!(c, '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}')
}

fn thai(c: char) -> bool {
    matches!(c, '\u{0E00}'..='\u{0E7F}')
}

/// Measures one batch: `documents` analyzed one by one with one workspace.
fn batch(
    analyzer: &Analyzer,
    documents: &[String],
    analyze: impl Fn(&Analyzer, &mut Workspace, &str) -> Vec<String>,
) -> BenchResult {
    let mut workspace = Workspace::new();
    bench_fn(|| {
        for document in documents {
            black_box(analyze(analyzer, &mut workspace, black_box(document)));
        }
    })
}

#[bench(raw)]
fn open_ipadic() -> BenchResult {
    bench_fn(|| black_box(open("dict/ipadic", DictionaryProfile::japanese_ipadic())))
}

#[bench(raw)]
fn open_ko_dic() -> BenchResult {
    bench_fn(|| {
        black_box(open(
            "dict/ko-dic",
            DictionaryProfile::korean_mecab_ko_dic(),
        ))
    })
}

#[bench(raw)]
fn open_thai() -> BenchResult {
    bench_fn(|| black_box(open("dict/thai", DictionaryProfile::thai())))
}

#[bench(raw)]
fn analyze_ja_short() -> BenchResult {
    let analyzer = open("dict/ipadic", DictionaryProfile::japanese_ipadic());
    batch(&analyzer, &documents("text/miracl-ja"), whole)
}

#[bench(raw)]
fn analyze_ja_long() -> BenchResult {
    let analyzer = open("dict/ipadic", DictionaryProfile::japanese_ipadic());
    batch(&analyzer, &documents("text/mldr-ja"), whole)
}

/// The located counterpart of [`analyze_ja_long`]: the cost of snippets over long values.
#[bench(raw)]
fn locate_ja_long() -> BenchResult {
    let analyzer = open("dict/ipadic", DictionaryProfile::japanese_ipadic());
    batch(&analyzer, &documents("text/mldr-ja"), located)
}

#[bench(raw)]
fn analyze_ko_short() -> BenchResult {
    let analyzer = open("dict/ko-dic", DictionaryProfile::korean_mecab_ko_dic());
    batch(&analyzer, &documents("text/miracl-ko"), |a, w, t| {
        by_run(a, w, t, hangul)
    })
}

#[bench(raw)]
fn analyze_ko_long() -> BenchResult {
    let analyzer = open("dict/ko-dic", DictionaryProfile::korean_mecab_ko_dic());
    batch(&analyzer, &documents("text/mldr-ko"), |a, w, t| {
        by_run(a, w, t, hangul)
    })
}

#[bench(raw)]
fn analyze_th_short() -> BenchResult {
    let analyzer = open("dict/thai", DictionaryProfile::thai());
    batch(&analyzer, &documents("text/miracl-th"), |a, w, t| {
        by_run(a, w, t, thai)
    })
}

#[bench(raw)]
fn analyze_th_long() -> BenchResult {
    let analyzer = open("dict/thai", DictionaryProfile::thai());
    batch(&analyzer, &documents("text/mldr-th"), |a, w, t| {
        by_run(a, w, t, thai)
    })
}
