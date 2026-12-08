//! Shared canister init args for resources issued by Provision.
//!
//! These types live here so the issuing canisters (Router, Account) and Provision agree on a
//! single wire shape for `ProvisionRequest.install_args` without depending on each other. The
//! Router still owns the logical values (principals, shard ids); this module only fixes the
//! Candid shape.

use candid::{CandidType, Deserialize, Principal};

use super::dictionary::DictKind;
use crate::federation::ShardId;

/// Candid init args for a Router canister issued by Provision.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct RouterInitArgs {
    /// Installer principal; receives the full administrative capability set in stable auth.
    pub issuing_principal: Principal,
    /// Additional principals seeded with the full administrative capability set at init.
    #[serde(default)]
    pub initial_admins: Vec<Principal>,
    /// Optional provision-canister principal for ADR 0035.
    #[serde(default)]
    pub provision_canister: Option<Principal>,
}

/// Candid init args for a Graph shard canister issued by Provision.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct GraphInitArgs {
    pub logical_graph_name: Option<String>,
    /// Router canister for federation (required together with `shard_id`).
    #[serde(default)]
    pub router_canister: Option<Principal>,
    #[serde(default)]
    pub shard_id: Option<ShardId>,
    /// Index canister for install-time federation wiring.
    ///
    /// Canister init cannot perform inter-canister calls, so deployments pass this after the
    /// Router registry has been configured.
    #[serde(default)]
    pub index_canister: Option<Principal>,
}

/// Candid init args for a Property Index canister issued by Provision.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct IndexInitArgs {
    /// Router canister allowed to call `admin_attach_shard_canister` / `admin_detach_shard_canister`.
    pub router_canister: Principal,
}

/// Deterministic trusted seed used by local fixtures and deploy tooling. Production callers still
/// pass the value explicitly so the persisted header records the install-time trust decision.
pub const DEFAULT_DEFINITION_MAP_SEED: u64 = 0x6a09_e667_f3bc_c909;
pub const DEFAULT_SUBJECT_MAP_SEED: u64 = 0xbb67_ae85_84ca_a73b;

/// Candid init args for a Vector canister issued by Provision.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct VectorCanisterInitArgs {
    /// Router canister allowed to call `admin_attach_shard_canister` / `admin_detach_shard_canister`.
    pub router_canister: Principal,
    /// Trusted hash seed persisted by the strict fresh-install definition-map create operation.
    pub definition_map_seed: u64,
    /// Trusted hash seed persisted by the strict fresh-install subject-map create operation.
    pub subject_map_seed: u64,
}

/// Whether a text index keeps where each unit stands in its document, for phrase queries.
/// Creation-fixed like the analyzer: positions cost about as much again as the postings, so
/// an index keeps them only when asked.
#[derive(CandidType, Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextPositions {
    /// No positions: phrase queries are refused.
    #[default]
    Omitted,
    /// Each posting keeps its positions.
    Kept,
}

/// The language whose stemmer a text index applies to its words, pinned at creation
/// (`LANGUAGE <name>`).
///
/// `Unspecified` (the default) analyzes every language alike, words as written. A named
/// language adds each word's Snowball stem as a term of its own beside the word: measured on
/// MIRACL, MLDR and BEIR, that gains up to +0.06 nDCG@10 in the named language and never loses
/// more than 0.005, at about twice the index and query cost; stemming without knowing the
/// language, or the stem alone, loses in some (Indonesian: +0.028 on MIRACL-id). The closed set
/// is Snowball's (3.2): on `WebFAQ`, Polish +0.071, Czech +0.064, Ukrainian +0.071, Serbian
/// +0.068, Croatian +0.067, Lithuanian +0.103, Estonian +0.051, Catalan +0.018, Hindi +0.024,
/// Persian +0.012. A language Snowball lacks takes each word's first four characters as its
/// stem, which beat a lemma dictionary and Lucene's rules where tried (`WebFAQ`: Slovak +0.083,
/// Slovenian +0.099, Bulgarian +0.076, Latvian +0.072; Bengali +0.040, Telugu +0.114 on
/// MIRACL). Hebrew, written with proclitic letters in front of a word (and, the, in, ...), takes
/// them and plural endings off instead (`concorde-stem`): +0.02 to +0.09 on six Hebrew sets.
#[derive(CandidType, Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextLanguage {
    /// No stemming.
    #[default]
    Unspecified,
    Arabic,
    Danish,
    Dutch,
    English,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
    Indonesian,
    Polish,
    Czech,
    Ukrainian,
    /// Snowball's Serbian stemmer, which reads Latin and Cyrillic.
    Serbian,
    /// Snowball's Serbian stemmer, under the language's own name.
    Croatian,
    Lithuanian,
    Estonian,
    Catalan,
    Hindi,
    Persian,
    /// No Snowball stemmer: the word's first four characters stand for its stem.
    Slovak,
    Slovenian,
    Bulgarian,
    Latvian,
    Bengali,
    Telugu,
    Marathi,
    Georgian,
    Albanian,
    Icelandic,
    Kazakh,
    Azerbaijani,
    Uzbek,
    /// No Snowball stemmer: proclitic letters and plural endings come off.
    Hebrew,
}

impl TextLanguage {
    /// Every named language, in the order they were added: segments record a language by its
    /// slot here, so a new one goes last.
    pub const NAMED: [Self; 43] = [
        Self::Arabic,
        Self::Danish,
        Self::Dutch,
        Self::English,
        Self::Finnish,
        Self::French,
        Self::German,
        Self::Greek,
        Self::Hungarian,
        Self::Italian,
        Self::Norwegian,
        Self::Portuguese,
        Self::Romanian,
        Self::Russian,
        Self::Spanish,
        Self::Swedish,
        Self::Tamil,
        Self::Turkish,
        Self::Indonesian,
        Self::Polish,
        Self::Czech,
        Self::Ukrainian,
        Self::Serbian,
        Self::Croatian,
        Self::Lithuanian,
        Self::Estonian,
        Self::Catalan,
        Self::Hindi,
        Self::Persian,
        Self::Slovak,
        Self::Slovenian,
        Self::Bulgarian,
        Self::Latvian,
        Self::Bengali,
        Self::Telugu,
        Self::Marathi,
        Self::Georgian,
        Self::Albanian,
        Self::Icelandic,
        Self::Kazakh,
        Self::Azerbaijani,
        Self::Uzbek,
        Self::Hebrew,
    ];

    /// The DDL name (`english`); `None` for [`Self::Unspecified`], which has no clause.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        Some(match self {
            Self::Unspecified => return None,
            Self::Arabic => "arabic",
            Self::Danish => "danish",
            Self::Dutch => "dutch",
            Self::English => "english",
            Self::Finnish => "finnish",
            Self::French => "french",
            Self::German => "german",
            Self::Greek => "greek",
            Self::Hungarian => "hungarian",
            Self::Italian => "italian",
            Self::Norwegian => "norwegian",
            Self::Portuguese => "portuguese",
            Self::Romanian => "romanian",
            Self::Russian => "russian",
            Self::Spanish => "spanish",
            Self::Swedish => "swedish",
            Self::Tamil => "tamil",
            Self::Turkish => "turkish",
            Self::Indonesian => "indonesian",
            Self::Polish => "polish",
            Self::Czech => "czech",
            Self::Ukrainian => "ukrainian",
            Self::Serbian => "serbian",
            Self::Croatian => "croatian",
            Self::Lithuanian => "lithuanian",
            Self::Estonian => "estonian",
            Self::Catalan => "catalan",
            Self::Hindi => "hindi",
            Self::Persian => "persian",
            Self::Slovak => "slovak",
            Self::Slovenian => "slovenian",
            Self::Bulgarian => "bulgarian",
            Self::Latvian => "latvian",
            Self::Bengali => "bengali",
            Self::Telugu => "telugu",
            Self::Marathi => "marathi",
            Self::Georgian => "georgian",
            Self::Albanian => "albanian",
            Self::Icelandic => "icelandic",
            Self::Kazakh => "kazakh",
            Self::Azerbaijani => "azerbaijani",
            Self::Uzbek => "uzbek",
            Self::Hebrew => "hebrew",
        })
    }

    /// Whether the language has a Snowball stop list (as NLTK ships it), so that
    /// `WITHOUT STOP WORDS` has words to drop. The languages Snowball 3 added mostly have none.
    #[must_use]
    pub const fn has_stop_words(self) -> bool {
        match self {
            Self::Unspecified
            | Self::Polish
            | Self::Czech
            | Self::Ukrainian
            | Self::Serbian
            | Self::Croatian
            | Self::Lithuanian
            | Self::Estonian
            | Self::Hindi
            | Self::Persian
            | Self::Slovak
            | Self::Bulgarian
            | Self::Latvian
            | Self::Telugu
            | Self::Marathi
            | Self::Georgian
            | Self::Icelandic => false,
            Self::Arabic
            | Self::Danish
            | Self::Dutch
            | Self::English
            | Self::Finnish
            | Self::French
            | Self::German
            | Self::Greek
            | Self::Hungarian
            | Self::Italian
            | Self::Norwegian
            | Self::Portuguese
            | Self::Romanian
            | Self::Russian
            | Self::Spanish
            | Self::Swedish
            | Self::Tamil
            | Self::Turkish
            | Self::Indonesian
            | Self::Catalan
            | Self::Slovenian
            | Self::Bengali
            | Self::Albanian
            | Self::Kazakh
            | Self::Azerbaijani
            | Self::Uzbek
            | Self::Hebrew => true,
        }
    }

    /// The named language a DDL name spells, ASCII case-insensitively.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::NAMED.into_iter().find(|language| {
            language
                .name()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    }
}

/// Whether a text index drops its language's stop words, pinned at creation
/// (`LANGUAGE <name> WITHOUT STOP WORDS`).
///
/// `Kept` (the default) indexes every word. `Dropped` leaves out the words of the language's
/// Snowball stop list (`the`, `of`, `und`, ...), in documents and in queries alike: their
/// postings are the longest, so queries run faster on a smaller index (measured on BEIR, MLDR
/// and MIRACL: p50 about 0.3x, index about 0.88x, nDCG@10 -0.011 to +0.019), but a query whose
/// meaning lies in them ("The Who", "to be or not to be") loses it. A dropped word still takes its position, so a phrase across it matches any word
/// there. Only a named [`TextLanguage`] has a list.
#[derive(CandidType, Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextStopWords {
    /// Every word is indexed.
    #[default]
    Kept,
    /// The language's stop words are left out.
    Dropped,
}

/// The longest document, in UTF-8 bytes, a text index takes, pinned at creation
/// (`MAX DOCUMENT BYTES <n>`); [`Self::MAX`] by default. A longer document is left out of the
/// index (an earlier value of it too), and the canister counts it.
///
/// [`Self::MAX`] bounds what one document costs the index: its parts are staged until the
/// last one arrives, and the flush that seals it handles it whole in one message. At 8 MiB of
/// one-letter words (the most analyzed units such a document can hold) with positions kept,
/// the call bringing the last part takes 5.9B instructions and the flush 8.7B, against the
/// 40B a message may take (text canister canbench `bench_long_document_max_units`).
#[derive(CandidType, Deserialize, serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextDocumentLimit {
    bytes: u64,
}

impl TextDocumentLimit {
    /// The highest limit an index may declare, and the default.
    pub const MAX: Self = Self {
        bytes: 8 * 1024 * 1024,
    };

    /// A limit of `bytes`; `None` unless `1 <= bytes <= MAX`.
    #[must_use]
    pub const fn new(bytes: u64) -> Option<Self> {
        if bytes == 0 || bytes > Self::MAX.bytes {
            None
        } else {
            Some(Self { bytes })
        }
    }

    /// The limit in bytes, never above [`Self::MAX`] (a decoded value is not re-validated).
    #[must_use]
    pub const fn bytes(self) -> u64 {
        if self.bytes > Self::MAX.bytes {
            Self::MAX.bytes
        } else {
            self.bytes
        }
    }

    /// Whether the index takes a document of `document_bytes`.
    #[must_use]
    pub const fn admits(self, document_bytes: u64) -> bool {
        document_bytes <= self.bytes()
    }
}

impl Default for TextDocumentLimit {
    fn default() -> Self {
        Self::MAX
    }
}

/// Candid init args for a Text canister issued by Provision (plan 0297; analyzer id per
/// plan 0331; dictionary kinds per plan 0343). The Candid shape mirrors
/// `text_canister::TextCanisterInitArgs` exactly (`controller`, `analyzer_id`,
/// `dict_relay_caller`, `kinds`, `positions`, `language`, `stop_words`, `document_limit`); this module only fixes the wire shape so Router-built
/// install args decode in the text canister's init handler.
#[derive(CandidType, Deserialize, serde::Serialize, Clone, Debug, Default)]
pub struct TextCanisterInitArgs {
    /// Controller allowed to call the text canister's admin endpoints (`admin_flush`,
    /// `admin_merge_step`, and the later backfill/dictionary steps). Wired to the issuing
    /// Router so Router-driven backfill/flush work is authorized from day one.
    pub controller: Option<Principal>,
    /// Pinned analyzer id (plan 0331): 1 = unicode-bigram, 2 = vibrato + ipadic lemma
    /// pipeline. The text canister validates ∈ {1, 2} fail-closed at the open.
    pub analyzer_id: Option<u32>,
    /// Principal allowed to call the dictionary-relay endpoints (`admin_upload_dict_chunk` /
    /// `admin_finalize_dict_upload`) in addition to the stored controller. Wired to the
    /// Provision canister principal by the Router at build time. `None` (or anonymous) is
    /// fail-closed on the text side: no relay caller is authorized.
    pub dict_relay_caller: Option<Principal>,
    /// Dictionary kinds selected via `WITH DICTIONARY` (plan 0343), in admission canonical
    /// order. Empty means no dictionary (the default).
    pub kinds: Vec<DictKind>,
    /// Whether the index keeps positions (`Omitted` by default).
    pub positions: TextPositions,
    /// The language whose stems the index adds (`Unspecified` by default).
    pub language: TextLanguage,
    /// Whether the index drops the language's stop words (`Kept` by default).
    pub stop_words: TextStopWords,
    /// The longest document the index takes ([`TextDocumentLimit::MAX`] by default).
    pub document_limit: TextDocumentLimit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::{decode_args, encode_args};

    #[test]
    fn document_limit_is_bounded() {
        assert_eq!(TextDocumentLimit::new(0), None);
        assert_eq!(
            TextDocumentLimit::new(TextDocumentLimit::MAX.bytes() + 1),
            None
        );
        let limit = TextDocumentLimit::new(10).expect("in range");
        assert!(limit.admits(10));
        assert!(!limit.admits(11));
        assert_eq!(TextDocumentLimit::default(), TextDocumentLimit::MAX);
        // A decoded value above the maximum still admits no more than it.
        let decoded: TextDocumentLimit = candid::decode_one(
            &candid::encode_one(TextDocumentLimit { bytes: u64::MAX }).expect("encode"),
        )
        .expect("decode");
        assert_eq!(decoded.bytes(), TextDocumentLimit::MAX.bytes());
    }

    #[test]
    fn text_canister_init_args_candid_roundtrip() {
        use crate::provisioning::dictionary::DictKind;
        for kinds in [
            Vec::new(),
            vec![DictKind::Japanese],
            vec![DictKind::Japanese, DictKind::Korean],
        ] {
            for dict_relay_caller in [None, Some(Principal::from_slice(&[0x42; 29]))] {
                let args = TextCanisterInitArgs {
                    controller: Some(Principal::from_slice(&[0x41; 29])),
                    analyzer_id: Some(2),
                    dict_relay_caller,
                    kinds: kinds.clone(),
                    positions: TextPositions::Kept,
                    language: TextLanguage::German,
                    stop_words: TextStopWords::Dropped,
                    document_limit: TextDocumentLimit::new(4096).expect("in range"),
                };
                let bytes = encode_args((args.clone(),)).unwrap();
                let decoded: (TextCanisterInitArgs,) = decode_args(&bytes).unwrap();
                assert_eq!(decoded.0.controller, args.controller);
                assert_eq!(decoded.0.analyzer_id, args.analyzer_id);
                assert_eq!(decoded.0.dict_relay_caller, args.dict_relay_caller);
                assert_eq!(decoded.0.kinds, args.kinds);
                assert_eq!(decoded.0.positions, args.positions);
                assert_eq!(decoded.0.language, args.language);
                assert_eq!(decoded.0.stop_words, args.stop_words);
                assert_eq!(decoded.0.document_limit, args.document_limit);
            }
        }
    }

    #[test]
    fn text_language_names_round_trip() {
        for language in TextLanguage::NAMED {
            let name = language.name().unwrap();
            assert_eq!(TextLanguage::from_name(name), Some(language));
            assert_eq!(
                TextLanguage::from_name(&name.to_uppercase()),
                Some(language)
            );
        }
        assert_eq!(TextLanguage::Unspecified.name(), None);
        assert_eq!(TextLanguage::from_name("klingon"), None);
        assert_eq!(TextLanguage::from_name("unspecified"), None);
    }
}
