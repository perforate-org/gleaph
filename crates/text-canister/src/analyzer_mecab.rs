//! Dictionary-analyzer engine (plan 0330 decision B, plan 0333 proof, plan 0334
//! landing; plan 0341 widens to id 3): MeCab-format Viterbi lemma units over the
//! `morph-dict` engine with the `ic-morph-dict` stable-memory adapter. Id 2 runs the
//! ipadic profile; id 3 (`ANALYZER_KOREAN`) runs the mecab-ko-dic profile — the profile
//! is bound once at load (`profile_for_kind`), the resident `Analyzer` carries it, and
//! dispatch needs no per-call branch.
//!
//! Pipeline: whole-text pre-pass (the shared [`morph_dict::normalize`] module: NFKC +
//! Unicode lowercase + variation-selector strip — the v1 analyzer's normalization order,
//! applied to the whole text so word adjacency survives for the dictionary; the strip is
//! safe pre-tokenization because no ipadic surface contains a variation selector, pinned
//! by the dictionary field-scan test below), then per-line Viterbi tokenization, emitting
//! the Japanese `DictionaryProfile` lemma (ipadic 基本形, feature column 6) for content
//! words. 助詞/助動詞/記号/接頭辞/接尾辞/フィラー tokens are dropped; a token whose lemma is the
//! unassigned marker `*` emits its surface. The kana counter-variant fold (ヶ/ヵ → ケ,
//! plan 0339) applies to the EMITTED units only — never to the pre-tokenization input,
//! because ipadic surfaces contain ヶ (茅ヶ崎, 関ヶ原) and folding pre-tokenization would
//! rewrite the input away from the dictionary and damage Viterbi matching.
//! Output is a deterministic function of the input and strict idempotence holds:
//! `analyze(units.join(" ")) == analyze(input)` for every fixture (whitespace surface
//! tokens are skipped, so re-analyzing the space-joined units reproduces the units; the
//! folded units re-tokenize to themselves because ipadic carries the ケ-counterpart
//! surfaces).
//!
//! Dictionary lifecycle (plan 0334): region 16 carries the MPD container
//! (magic + entry table {name, offset, len, sha256} + the four MeCab-format images:
//! sys.dic + unk.dic + matrix.bin + char.bin, 52,930,923 bytes for ipadic 2.7.0 utf8).
//! Open/finalize rebind = structural validation + resident-set memcpy over batched
//! stable reads — NO decode, NO full-container copy: the feature-string region stays
//! lazy over the durable region via the `ic-morph-dict` `StableImage` (measured hot set:
//! ~472 KiB of feature pages per MB of text). The resident set is ~21 MB
//! (matrix.bin 3.46 + char.bin 0.26 + unk.dic ~0 + sys.dic trie/word-params ~17.7 MB).

use std::cell::RefCell;
use std::ops::Range;

use crate::analyzer::{Located, Placing, Positioned};
use std::sync::Arc;

use gleaph_graph_kernel::provisioning::dictionary::DictKind;
#[cfg(test)]
use morph_dict::HeapImage;
use morph_dict::{ByteImage, DictionaryProfile};

thread_local! {
    /// The pinned analyzer over the finalized MeCab-format container, paired with the
    /// loaded dictionary kind. `None` until the stable dictionary is finalized (and
    /// loaded); dictionary pipelines fail closed before that point. The kind rides the
    /// same bind-once slot as the profile (plan 0343): koine dispatches per language
    /// path on it (Japanese path needs `Japanese`, Hangul path needs `Korean`).
    static ANALYZER: RefCell<Option<(morph_dict::Analyzer, DictKind)>> =
        const { RefCell::new(None) };

    /// The buffers every analysis builds its lattices in: kept across calls, so analyzing a
    /// document one script run at a time allocates nothing per run but the units.
    static WORKSPACE: RefCell<morph_dict::Workspace> = RefCell::new(morph_dict::Workspace::new());
}

/// What the text handed to [`analyze_input`] has been through already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// Text as stored or queried: the pre-pass runs first.
    Raw,
    /// A run of Han, kana, Hangul or Thai characters cut from pre-passed text that held no
    /// variation selector, which the pre-pass would return unchanged: those characters have
    /// no case, and a substring of NFKC text is NFKC. (A stripped selector could have stood
    /// between two characters the pre-pass would compose or reorder, so text with one is
    /// [`Input::Raw`].)
    Prepassed,
}

/// Unit-emission profile for a dictionary KIND (plan 0343): the load binds the profile
/// by kind, never by analyzer id — an id-0 koine index with kinds=[Japanese] loads the
/// ipadic container, with kinds=[Korean] the ko-dic container.
pub fn profile_for_kind(kind: DictKind) -> DictionaryProfile {
    match kind {
        DictKind::Japanese => DictionaryProfile::japanese_ipadic(),
        DictKind::Korean => DictionaryProfile::korean_mecab_ko_dic(),
        DictKind::Thai => DictionaryProfile::thai(),
        DictKind::Chinese => DictionaryProfile::chinese(),
    }
}

/// Resolves the single loadable dictionary kind for one (analyzer, kinds) pair
/// (plan 0343). Exactly one kind must be selected (the open already fails multi-kind
/// before any load; this is the defense-in-depth backstop), and the dedicated
/// pipelines additionally pin their kind (id 2 = Japanese, id 3 = Korean — admission
/// guarantees it, the load re-checks). Id 0 accepts whichever single kind is pinned.
pub fn dict_kind_for(analyzer_id: u32, kinds: &[DictKind]) -> Result<DictKind, String> {
    let [kind] = kinds else {
        return Err(format!(
            "analyzer-{analyzer_id} dictionary load needs exactly one pinned kind, got {kinds:?} — multi-container layout undecided"
        ));
    };
    match (analyzer_id, kind) {
        (crate::analyzer::ANALYZER_MECAB, DictKind::Japanese)
        | (crate::analyzer::ANALYZER_KOREAN, DictKind::Korean)
        | (crate::analyzer::ANALYZER_MULTILINGUAL, _) => Ok(*kind),
        _ => Err(format!(
            "analyzer-{analyzer_id} cannot load dictionary kind {kind:?} (dedicated pipelines pin their kind)"
        )),
    }
}

/// Builds the pinned analyzer from a container IMAGE (the durable region 16, addressed
/// through any `ByteImage` — production: the `ic-morph-dict` `StableImage`). Structural
/// validation + resident-set materialization happen here; the container image must stay
/// valid for the process lifetime (the lazy feature reads go through it).
///
/// Fails closed on any validation miss — the caller must not record Finalized state
/// (and must not open) for bytes that fail validation.
pub fn load_dictionary_from_image<M>(
    kind: DictKind,
    region_image: ic_morph_dict::CanisterStableImage<M>,
) -> Result<(), String>
where
    M: ic_stable_structures::Memory + 'static,
{
    let image: Arc<dyn ByteImage> = Arc::new(region_image);
    let analyzer = morph_dict::Analyzer::open(&image, profile_for_kind(kind))
        .map_err(|error| format!("mecab dictionary load failed (corrupt artifact): {error:?}"))?;
    ANALYZER.with(|slot| {
        *slot.borrow_mut() = Some((analyzer, kind));
    });
    Ok(())
}

/// Builds the pinned analyzer from an in-memory container (test path, ipadic profile).
#[cfg(test)]
pub fn load_dictionary_bytes(container: &[u8]) -> Result<(), String> {
    load_dictionary_bytes_for(DictKind::Japanese, container)
}

/// Builds the pinned analyzer from an in-memory container under an explicit dictionary
/// kind (tests — the plan-0341 Korean path binds the ko-dic profile at load).
#[cfg(test)]
pub fn load_dictionary_bytes_for(kind: DictKind, container: &[u8]) -> Result<(), String> {
    load_dictionary_from_heap(kind, Arc::new(HeapImage::from_vec(container.to_vec())))
}

/// Variant taking any heap-backed image under an explicit dictionary kind (tests).
#[cfg(test)]
pub fn load_dictionary_from_heap(kind: DictKind, image: Arc<dyn ByteImage>) -> Result<(), String> {
    let analyzer = morph_dict::Analyzer::open(&image, profile_for_kind(kind))
        .map_err(|error| format!("mecab dictionary load failed (corrupt artifact): {error:?}"))?;
    ANALYZER.with(|slot| {
        *slot.borrow_mut() = Some((analyzer, kind));
    });
    Ok(())
}

/// Whether the pinned analyzer is resident. Open-time validation guarantees it is
/// loaded exactly when meta pins analyzer 2 AND the dictionary is finalized, so this
/// is diagnostic-only.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "diagnostic only; tests read it")
)]
pub fn dictionary_loaded() -> bool {
    ANALYZER.with(|slot| slot.borrow().is_some())
}

/// The loaded dictionary kind, if the pinned analyzer is resident (plan 0343). Koine
/// dispatches per language path on this: the Japanese path needs `Some(Japanese)`,
/// the Hangul path needs `Some(Korean)`; any other shape falls back deterministically.
pub fn loaded_kind() -> Option<DictKind> {
    ANALYZER.with(|slot| slot.borrow().as_ref().map(|(_, kind)| *kind))
}

/// Drops the resident analyzer (test helper; production reloads only at finalize/open).
#[cfg(test)]
pub fn reset() {
    ANALYZER.with(|slot| *slot.borrow_mut() = None);
}

/// Analyzes `text` into ipadic lemma units. Panics fail-closed when the dictionary is
/// not resident — callers gate every analyze-touching operation on the finalized
/// dictionary state (open validation + ingest/search preflight).
pub fn analyze(text: &str) -> Vec<String> {
    analyze_input(text, Input::Raw)
}

/// [`analyze`] for text that is `input`.
pub fn analyze_input(text: &str, input: Input) -> Vec<String> {
    with_analyzer(|analyzer, workspace| analyze_with(analyzer, workspace, text, input))
}

/// Runs `f` with the resident analyzer and the thread's workspace. Panics fail-closed when the
/// dictionary is not resident (see [`analyze`]).
fn with_analyzer<T>(f: impl FnOnce(&morph_dict::Analyzer, &mut morph_dict::Workspace) -> T) -> T {
    ANALYZER.with(|slot| {
        let slot = slot.borrow();
        let (analyzer, _) = slot.as_ref().expect(
            "analyzer 2 (mecab) used without a finalized MeCab-format dictionary — \
             broken open/finalize invariant",
        );
        WORKSPACE.with(|workspace| f(analyzer, &mut workspace.borrow_mut()))
    })
}

/// [`analyze_input`] with each unit's bytes in `text`.
pub fn analyze_input_located(text: &str, input: Input) -> Vec<(String, Range<usize>)> {
    with_analyzer(|analyzer, workspace| {
        let prepassed = match input {
            Input::Raw => Some(morph_dict::normalize::prepass_located(text)),
            Input::Prepassed => None,
        };
        let normalized = prepassed.as_ref().map_or(text, |p| p.text());
        let located = analyzer
            .analyze_located_in(normalized, workspace)
            .unwrap_or_else(|error| panic!("mecab analysis failed closed: {error}"));
        located
            .into_iter()
            .map(|unit| {
                let span = prepassed
                    .as_ref()
                    .map_or_else(|| unit.span(), |p| p.source_span(unit.span()));
                let mut folded = unit.into_unit();
                morph_dict::normalize::fold_unit(&mut folded);
                (folded, span)
            })
            .collect()
    })
}

/// The whole text through the dictionary, a slot per unit, each located in `text`: what
/// [`crate::analyzer::Pipeline::locate`] gives for ids 2 and 3.
pub fn locate(text: &str) -> Positioned<Located> {
    let mut out = Positioned::locating();
    for (unit, span) in analyze_input_located(text, Input::Raw) {
        out.units_mut().push(unit);
        out.locate(span);
    }
    out.place_from(0, Placing::SlotEach);
    out
}

/// Analyzes pre-normalized text with `analyzer` (unit-testable core).
fn analyze_with(
    analyzer: &morph_dict::Analyzer,
    workspace: &mut morph_dict::Workspace,
    text: &str,
    input: Input,
) -> Vec<String> {
    // Whole-text shared pre-pass (plan 0339 SSOT): NFKC + lowercase + variation-selector
    // strip. The strip is safe pre-tokenization — no ipadic surface (entry text) contains
    // a variation selector (pinned by `ipadic_dictionary_fields_contain_no_variation_selectors`
    // below). The KANA fold is deliberately NOT applied here: ipadic surfaces contain ヶ
    // (茅ヶ崎, 関ヶ原), so pre-tokenization folding would rewrite the input away from the
    // dictionary; the fold applies to the EMITTED units below (plan 0339 key design
    // decision — dictionary fidelity).
    let prepassed;
    let normalized = match input {
        Input::Raw => {
            prepassed = morph_dict::normalize::prepass(text);
            prepassed.as_str()
        }
        Input::Prepassed => text,
    };
    // A line over the analyzer's bound fails closed (the canister traps), as before the
    // analyzer reported it as a value.
    let mut units = analyzer
        .analyze_in(normalized, workspace)
        .unwrap_or_else(|error| panic!("mecab analysis failed closed: {error}"));
    morph_dict::normalize::fold_units(&mut units);
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built container path (gitignored; built from the four MeCab-format images under
    /// `pocket-ic-tests/resources/mecrab/` by the plan 0334 E2E fetch). Tests needing
    /// the dictionary SKIP (loudly) when the artifact is absent so the suite stays
    /// runnable without the 53 MB download; the E2E fetches it fail-closed.
    fn with_container_if_present() -> Option<()> {
        let dir = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pocket-ic-tests/resources/mecrab"
        ));
        let names = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        for n in names {
            images.push((n.to_string(), std::fs::read(dir.join(n)).ok()?));
        }
        let container = morph_dict::container::build(&images).ok()?;
        load_dictionary_bytes(&container).ok()?;
        Some(())
    }

    #[test]
    fn load_rejects_corrupt_bytes_without_residency() {
        assert!(load_dictionary_bytes(b"not a dictionary").is_err());
        assert!(!dictionary_loaded());
    }

    #[test]
    fn mecab_unit_emission_fixtures() {
        let Some(()) = with_container_if_present() else {
            eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
            return;
        };
        // Lemma recall: 走った emits the base form 走る; the auxiliary た is dropped.
        assert_eq!(analyze("走った"), vec!["走る"]);
        // Particle dropped, content lemma kept.
        assert_eq!(
            analyze("昨日、公園を全力で走った。"),
            vec!["昨日", "公園", "全力", "走る"]
        );
        // Proper-noun-style tokens with an unassigned base form keep their surface.
        let units = analyze("富士山");
        assert_eq!(units, vec!["富士山"]);
    }

    /// Plan 0341 todo 2 (text side): the Korean path binds the ko-dic profile at load
    /// and recalls through the same `analyze` entry point. SKIPs loudly when the
    /// ko-dic images are absent (same fetch-once pattern as the ipadic cache).
    #[test]
    fn korean_profile_recalls_headline_through_canister_entry_point() {
        let dir = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pocket-ic-tests/resources/mecab-ko-dic"
        ));
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        for n in ["sys.dic", "unk.dic", "matrix.bin", "char.bin"] {
            let Ok(bytes) = std::fs::read(dir.join(n)) else {
                eprintln!(
                    "SKIPPED (ko-dic images not built; see pocket-ic-tests/resources/mecab-ko-dic)"
                );
                return;
            };
            images.push((n.to_string(), bytes));
        }
        let container =
            morph_dict::container::build(&images).expect("ko-dic images fit a container");
        load_dictionary_bytes_for(DictKind::Korean, &container)
            .expect("ko-dic container loads under the Korean profile");
        // Headline: 학교 from 학교에서 (조사 에서 dropped by the PREFIX drop set);
        // the dispatch arm routes id 3 through this same entry point.
        assert_eq!(
            crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_KOREAN).analyze("학교에서"),
            vec!["학교"]
        );
        // An inflected entry indexes its stem: 갔 is 가 + 았, and the copula drops.
        assert_eq!(
            crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_KOREAN).analyze("갔다 가서"),
            vec!["가", "가"]
        );
        // Thread-local hygiene: this test binds the GLOBAL pinned slot (Korean).
        // Reset so sibling-module tests on this thread observe the dict-less
        // fallback paths they pin (koine fallback parity).
        reset();
    }

    // -- Plan 0339: IVS-strip safety + emitted-unit fold fidelity ----------------------------

    /// Verification method (plan 0339, recorded): the ipadic images are scanned at test
    /// time for variation selectors. A raw byte scan is NOT the predicate — sys.dic's
    /// binary table regions contain two coincidental 4-byte collisions that decode as
    /// nothing — so the check scans every NUL-delimited chunk and flags a selector only
    /// inside a chunk that is VALID UTF-8: the only way a selector could take part in
    /// tokenization is by sitting in a text field (feature string) or being matched as
    /// input text, and the pre-pass strips selectors from input BEFORE the lattice.
    /// The pin: zero valid-UTF-8 fields carry a selector across all four images, so
    /// stripping input can never rewrite a dictionary surface away (the strip is safe
    /// pre-tokenization).
    #[test]
    fn ipadic_dictionary_fields_contain_no_variation_selectors() {
        let dir = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pocket-ic-tests/resources/mecrab"
        ));
        for name in ["sys.dic", "unk.dic", "matrix.bin", "char.bin"] {
            let Ok(bytes) = std::fs::read(dir.join(name)) else {
                eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
                return;
            };
            for chunk in bytes.split(|b| *b == 0) {
                let Ok(field) = std::str::from_utf8(chunk) else {
                    continue; // binary region: selectors there cannot reach analysis
                };
                assert!(
                    !field
                        .chars()
                        .any(morph_dict::normalize::is_variation_selector),
                    "{name} carries a variation selector in a valid-UTF-8 field: {field:?}"
                );
            }
        }
    }

    /// THE design-decision pin (plan 0339 key decision): the fold unifies only the
    /// OUTPUT space. Tokenization must see the original codepoint: 三ヶ月 has no
    /// single ipadic entry and tokenizes as the unknown 数詞 三 + the ipadic
    /// 助数詞 suffix ヶ月 — TWO units, whose emitted suffix folds to ケ月. The wrong
    /// implementation (folding pre-tokenization input) rewrites that lattice unit
    /// ヶ月 → ケ月 before the Viterbi match — a dictionary-identity rewrite, observed
    /// here through `morphemes`, the raw pre-fold (surface, feature) stream.
    /// The same-word ケ spelling (三ケ月) emits the identical folded unit, so the
    /// output space unifies across the ヶ/ケ spelling.
    #[test]
    fn fold_applies_to_emitted_units_never_to_pre_tokenization_input() {
        let Some(()) = with_container_if_present() else {
            eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
            return;
        };
        // The raw pre-fold tokenization matches the ipadic suffix entry ヶ月 — the
        // unit identity pre-tokenization folding would have rewritten (wrong-impl
        // detector: a pre-tokenization fold changes this stream to ケ月).
        let raw = ANALYZER
            .with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|(analyzer, _)| analyzer.morphemes("三ヶ月"))
            })
            .expect("dictionary resident")
            .expect("a short line analyzes")
            .iter()
            .map(|m| (m.surface().to_string(), m.feature().to_string()))
            .collect::<Vec<_>>();
        assert_eq!(
            raw,
            vec![
                ("三".to_string(), "名詞,数,*,*,*,*,三,サン,サン".to_string()),
                (
                    "ヶ月".to_string(),
                    "名詞,接尾,助数詞,*,*,*,ヶ月,カゲツ,カゲツ".to_string()
                ),
            ],
            "pre-fold tokenization must see the original ヶ codepoint: {raw:?}"
        );
        // Output space: the same input's EMITTED units carry the folded suffix, and
        // the same-word ケ spelling emits the identical folded unit.
        assert_eq!(analyze("三ヶ月"), vec!["三", "ケ月"]);
        assert_eq!(analyze("三ケ月"), vec!["三", "ケ月"]);
        assert_eq!(
            analyze("三ヶ月"),
            analyze("三ケ月"),
            "emitted units unify across the ヶ/ケ spelling"
        );
    }

    #[test]
    fn mecab_analysis_is_deterministic_and_idempotent() {
        let Some(()) = with_container_if_present() else {
            eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
            return;
        };
        let fixtures = [
            "",
            "走った",
            "昨日、公園を全力で走った。",
            "Hello, World!",
            "㍿",
            // Plan 0339: folded units re-tokenize to themselves (ケ月 is an ipadic
            // surface), so strict idempotence survives the fold; 葛󠄀 pins the strip.
            "3ヶ月",
            "茅ヶ崎",
            "葛\u{E0100}飾区",
        ];
        for fixture in fixtures {
            let first = analyze(fixture);
            let second = analyze(fixture);
            assert_eq!(
                first, second,
                "analysis of {fixture:?} must be deterministic"
            );
            let replay = analyze(&first.join(" "));
            assert_eq!(
                replay, first,
                "re-analysis of {fixture:?} must be idempotent"
            );
        }
    }

    /// Pins the id-2 emissions the E2E folding leg (plan 0339 todo 3) asserts on, so
    /// the PocketIC leg's expectations are grounded in the engine's actual behavior.
    #[test]
    fn mecab_emission_for_folding_e2e_docs() {
        let Some(()) = with_container_if_present() else {
            eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
            return;
        };
        // 3ヶ月 doc: the 助数詞 suffix ヶ月 folds to ケ月.
        assert_eq!(analyze("3ヶ月"), vec!["3", "ケ月"]);
        // 3か月 doc: the 助数詞 suffix か月 matches after the numeral and is NOT
        // folded (か ≠ ヶ/ヵ) — the v1 boundary the E2E negative asserts.
        assert_eq!(analyze("3か月"), vec!["3", "か月"]);
        // The IVS doc strips to its bare base form before the lattice.
        assert_eq!(analyze("葛\u{E0100}区"), analyze("葛区"));
        // The standalone counter units the queries emit.
        assert_eq!(analyze("ケ月"), vec!["ケ月"]);
        assert_eq!(analyze("か月"), vec!["か月"]);
    }

    /// Koine parity (plan 0339 todo 2): the multilingual composite (id 0) routes its
    /// {kanji∪kana} runs through the mecab layer, so the kana counter-variant fold
    /// applies there too. The digit 3 is a separate UAX #29 segment, so the composite
    /// hands only the run ヶ月 to mecab, which reads it as the counter ケ月; its bigram
    /// forms over the same fold. 3ヶ月 and ３ケ月 unify to the SAME emitted units, and
    /// the hiragana counter 3か月 stays distinct (v1 boundary).
    #[test]
    fn koine_composite_folds_kana_counter_variants() {
        let Some(()) = with_container_if_present() else {
            eprintln!("SKIPPED (mecab dictionary not fetched; see pocket-ic-tests resources)");
            return;
        };
        let bigram = |unit: &str| format!("{}{unit}", crate::analyzer_multilingual::BIGRAM_FIELD);
        assert_eq!(
            crate::analyzer_multilingual::analyze(
                "3ヶ月",
                crate::analyzer_multilingual::Words::plain()
            ),
            vec!["3".to_owned(), "ケ月".to_owned(), bigram("ケ月")],
            "koine folds the ヶ counter through its mecab layer and its bigrams"
        );
        assert_eq!(
            crate::analyzer_multilingual::analyze(
                "3ヶ月",
                crate::analyzer_multilingual::Words::plain()
            ),
            crate::analyzer_multilingual::analyze(
                "３ケ月",
                crate::analyzer_multilingual::Words::plain()
            ),
            "fullwidth NFKC + fold chain composes on the composite: 3ヶ月 and ３ケ月 unify"
        );
        // The v1 boundary survives the composite: か is never folded to ケ.
        assert_eq!(
            crate::analyzer_multilingual::analyze(
                "3か月",
                crate::analyzer_multilingual::Words::plain()
            ),
            vec!["3".to_owned(), "か月".to_owned(), bigram("か月")],
            "hiragana counter stays distinct (v1 boundary)"
        );
        // The composite's own pre-pass now routes through the shared module, so it
        // strips variation selectors too (parity with ids 1/2): the IVS-bearing
        // pure-Han run analyzes byte-identically to its bare base form.
        assert_eq!(
            crate::analyzer_multilingual::analyze(
                "葛\u{E0100}区",
                crate::analyzer_multilingual::Words::plain()
            ),
            crate::analyzer_multilingual::analyze(
                "葛区",
                crate::analyzer_multilingual::Words::plain()
            ),
            "koine strips IVS through the shared pre-pass (parity fix)"
        );
    }
}
