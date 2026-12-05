//! Shared wire facts for the TEXT index canister.
//!
//! The text canister, the Router and the Graph all speak these values: `admin_flush` returns
//! [`FlushReport`], `search` answers at most [`MAX_SEARCH_K`] hits, `search_candidates` admits at
//! most [`MAX_CANDIDATE_KEYS`] keys, every hit's
//! score is fixed point with [`TEXT_SCORE_FRACTION_BITS`] fractional bits, and documents travel
//! to `ingest_text` in [`TextPart`]s cut by [`split_document`] within the per-call bounds
//! [`MAX_DOCS_PER_INGEST`] and [`MAX_KEYS_PER_DELETE`]. They live here so the sides cannot drift.

use crate::provisioning::init_args::TextDocumentLimit;
use candid::CandidType;
use serde::{Deserialize, Serialize};

/// Upper bound on hits per `search` / `search_phrase` call: a larger `k` clamps to it.
///
/// The Router widens a filtered top-k by asking for more hits round by round, up to this many;
/// a filter that keeps fewer than `k` of them ends the search with the result marked truncated.
pub const MAX_SEARCH_K: u32 = 4096;

/// Upper bound on distinct candidate keys per `search_candidates` call.
///
/// The Router's prefix cap funnels at most this many TEXT keys into one call; larger sets are
/// rejected before any posting work.
pub const MAX_CANDIDATE_KEYS: usize = 4096;

/// Upper bound on documents (parts) per `ingest_text` call.
pub const MAX_DOCS_PER_INGEST: usize = 1_000;

/// Upper bound on keys per `delete_docs` call.
pub const MAX_KEYS_PER_DELETE: usize = 1_000;

/// Longest part of a document one delivery carries, in UTF-8 bytes. A longer document travels
/// as several parts, so neither one call's payload nor one message's analysis grows with the
/// document; a document at or under it travels whole.
pub const MAX_TEXT_PART_BYTES: usize = 256 * 1024;

const _: () = assert!(
    MAX_TEXT_PART_BYTES <= gleaph_message_sizing::INTER_CANISTER_TARGET_PAYLOAD_BYTES / 2,
    "a part leaves room for its envelope and for other documents in one call"
);

/// Which part of a document one delivery carries. Every document travels this way: one cut
/// short enough by [`split_document`] is part 0 of 1. The text canister analyzes each part as it
/// arrives, continuing the positions of the one before, and indexes the whole document once the
/// last part is in, so the document is searchable to its end and its length is the whole length.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPart {
    /// Names one value of the document: every part of it carries the same, so parts of two
    /// values of one key never mix (the Graph's outbox sequence; 0 for a backfill, whose pages
    /// arrive in order).
    pub version: u64,
    /// This part's place, from 0.
    pub index: u32,
    /// How many parts the document has.
    pub count: u32,
    /// UTF-8 bytes of the whole document: the canister leaves a document longer than its
    /// index takes out of the index at part 0, without analyzing any part.
    pub document_bytes: u64,
}

impl TextPart {
    /// Whether this is the document's last part.
    #[must_use]
    pub const fn is_last(self) -> bool {
        self.index.saturating_add(1) >= self.count
    }
}

/// Why the text canister refused a whole `ingest_text` or `delete_docs` call. A refused call
/// applied nothing.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum TextWriteError {
    /// The index cannot analyze yet (its dictionary is not finalized): the same call succeeds
    /// once it can.
    NotReady,
    /// A part of `key` does not follow the part before it (a part was lost, or the parts of
    /// two values crossed): sending the document again from part 0 succeeds.
    PartOutOfSequence {
        /// The document key.
        key: u64,
    },
    /// The call breaks a per-call bound or carries a malformed part: sending it again fails
    /// the same way.
    Invalid(String),
}

impl std::fmt::Display for TextWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotReady => f.write_str("the index's dictionary is not finalized"),
            Self::PartOutOfSequence { key } => {
                write!(f, "a part of document {key} is out of sequence")
            }
            Self::Invalid(detail) => f.write_str(detail),
        }
    }
}

/// Cuts `text` into the parts it travels in: each at most [`MAX_TEXT_PART_BYTES`], and
/// together exactly `text`. A cut falls after the last line break in reach, else after the last
/// whitespace, else after the last sentence-ending punctuation (`。`, `！`, `？`, ...), else at the
/// last character boundary, so a word or a CJK bigram rarely straddles two parts. Pure and
/// deterministic: the Graph's delivery and its backfill export cut a value identically.
pub fn split_document(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let (part, tail) = rest.split_at_checked(cut_point(rest))?;
        if part.is_empty() {
            return None;
        }
        rest = tail;
        Some(part)
    })
}

/// The parts one value of a document travels in, each with its [`TextPart`]: the cuts of
/// [`split_document`] (one empty part for an empty text). A text longer than any index takes
/// ([`TextDocumentLimit::MAX`]) travels as one empty part that still names its length, so the
/// canister leaves the document out (and counts it) without the Graph sending what no index
/// would keep. The Graph's delivery and its backfill export both cut through here.
#[must_use]
pub fn document_parts(version: u64, text: &str) -> Vec<(TextPart, &str)> {
    let document_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
    let mut pieces: Vec<&str> = if TextDocumentLimit::MAX.admits(document_bytes) {
        split_document(text).collect()
    } else {
        Vec::new()
    };
    if pieces.is_empty() {
        pieces.push("");
    }
    let count = u32::try_from(pieces.len()).unwrap_or(u32::MAX);
    (0..count)
        .zip(pieces)
        .map(|(index, piece)| {
            (
                TextPart {
                    version,
                    index,
                    count,
                    document_bytes,
                },
                piece,
            )
        })
        .collect()
}

/// Where the first part of `rest` ends: see [`split_document`]. Always a character boundary,
/// and past the first character of a non-empty `rest`.
fn cut_point(rest: &str) -> usize {
    if rest.len() <= MAX_TEXT_PART_BYTES {
        return rest.len();
    }
    // The longest prefix within reach that ends on a character boundary.
    let window = rest
        .char_indices()
        .map(|(at, c)| at + c.len_utf8())
        .take_while(|end| *end <= MAX_TEXT_PART_BYTES)
        .last()
        .and_then(|end| rest.get(..end))
        .unwrap_or_default();
    let after = |found: Option<(usize, char)>| found.map(|(at, c)| at + c.len_utf8());
    let last = |pred: fn(char) -> bool| after(window.char_indices().rev().find(|(_, c)| pred(*c)));
    last(|c| c == '\n')
        .or_else(|| last(char::is_whitespace))
        .or_else(|| last(is_sentence_end))
        .unwrap_or(window.len())
        .max(rest.chars().next().map_or(0, char::len_utf8))
}

/// Punctuation that ends a sentence in scripts written without spaces (and in the others).
const fn is_sentence_end(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | '\u{0E2F}')
}

/// Fractional bits of a hit's fixed-point score (BM25 in 16.16 fixed point). The text canister
/// asserts at compile time that its ranking layer uses this scale.
pub const TEXT_SCORE_FRACTION_BITS: u32 = 16;

/// A hit's fixed-point score as the number GQL sees (`text_score`, thresholds, projections).
#[must_use]
pub fn text_score_value(score: u32) -> f64 {
    f64::from(score) / f64::from(1u32 << TEXT_SCORE_FRACTION_BITS)
}

/// Bounded flush-step outcome; repeat until `done`.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushReport {
    /// Pending ops applied during this call.
    pub drained_ops: u64,
    /// Ops still awaiting application.
    pub remaining_ops: u64,
    /// True when the pending log is fully applied.
    pub done: bool,
}

/// Bytes of one value that `snippets` and `highlights` read: the start of a longer value, cut
/// at a character boundary by [`snippet_source`]. Matches past it are not marked; ranking still
/// sees the whole value. Analysis costs about 2,000 instructions a byte with a dictionary, so one
/// value costs at most about 130 million instructions.
pub const MAX_SNIPPET_SOURCE_BYTES: usize = 64 * 1024;

/// Bytes of values one `snippets` or `highlights` call carries: the Router sends more in
/// several calls. At most about 2 billion instructions of analysis per call.
pub const MAX_SNIPPET_CALL_BYTES: usize = 1024 * 1024;

const _: () = assert!(
    MAX_SNIPPET_CALL_BYTES <= gleaph_message_sizing::INTER_CANISTER_TARGET_PAYLOAD_BYTES,
    "one call's values fit one message"
);

/// The longest snippet `snippets` returns, in characters: a longer request clamps to it.
pub const MAX_SNIPPET_CHARS: u32 = 1_000;

/// The part of `text` that `snippets` and `highlights` read: at most
/// [`MAX_SNIPPET_SOURCE_BYTES`], ending on a character boundary.
#[must_use]
pub fn snippet_source(text: &str) -> &str {
    let mut end = text.len().min(MAX_SNIPPET_SOURCE_BYTES);
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text.get(..end).unwrap_or_default()
}

/// Characters `start..end` of a text (Unicode scalar values, as GQL's `SUBSTRING` counts).
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CharSpan {
    /// The first character.
    pub start: u32,
    /// One past the last.
    pub end: u32,
}

/// What `snippets` returns for one value: the window of it that best matches the query, with
/// `…` where it cuts the value, and the matches in that window.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TextSnippet {
    /// The window.
    pub text: String,
    /// The matches in [`Self::text`], in order and disjoint.
    pub highlights: Vec<CharSpan>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(text: &str) -> String {
        split_document(text).collect()
    }

    #[test]
    fn short_documents_travel_whole() {
        assert_eq!(split_document("").count(), 0);
        assert_eq!(split_document("a b").collect::<Vec<_>>(), vec!["a b"]);
        let at_cap = "x".repeat(MAX_TEXT_PART_BYTES);
        assert_eq!(split_document(&at_cap).count(), 1);
        let empty = document_parts(3, "");
        assert_eq!(
            empty.len(),
            1,
            "an empty value still replaces the indexed one"
        );
        assert_eq!(empty[0].1, "");
        assert!(empty[0].0.is_last());
    }

    #[test]
    fn a_text_longer_than_any_index_takes_travels_as_its_length_alone() {
        let over = "x".repeat(usize::try_from(TextDocumentLimit::MAX.bytes()).unwrap() + 1);
        let parts = document_parts(1, &over);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].1, "");
        assert_eq!(parts[0].0.document_bytes, over.len() as u64);
        assert!(parts[0].0.is_last());
    }

    #[test]
    fn cuts_prefer_line_breaks_then_spaces_then_sentence_ends() {
        let words = "word ".repeat(MAX_TEXT_PART_BYTES / 5 + 10);
        let parts: Vec<&str> = split_document(&words).collect();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].ends_with(' '), "a part ends after a space");
        assert!(parts[1].starts_with("word"), "no word straddles the cut");

        let mut lines = "line one\n".repeat(MAX_TEXT_PART_BYTES / 9 - 1);
        lines.push_str(&"b ".repeat(64));
        let first = split_document(&lines).next().expect("a part");
        assert!(first.ends_with('\n'), "a line break wins over later spaces");

        let japanese = "これは文です。".repeat(MAX_TEXT_PART_BYTES / 21 + 10);
        let first = split_document(&japanese).next().expect("a part");
        assert!(
            first.ends_with('。'),
            "a sentence end wins when there is no space"
        );
    }

    #[test]
    fn parts_are_bounded_and_rejoin_to_the_text() {
        let cases = [
            "x".repeat(3 * MAX_TEXT_PART_BYTES + 7),
            "語".repeat(MAX_TEXT_PART_BYTES),
            format!("{}é{}", "a".repeat(MAX_TEXT_PART_BYTES - 1), "b".repeat(10)),
            "ab cd\nef。".repeat(MAX_TEXT_PART_BYTES / 4),
        ];
        for text in &cases {
            let parts: Vec<&str> = split_document(text).collect();
            assert!(parts.len() > 1, "long texts are cut");
            assert!(parts.iter().all(|part| !part.is_empty()));
            assert!(parts.iter().all(|part| part.len() <= MAX_TEXT_PART_BYTES));
            assert_eq!(&joined(text), text);
            let numbered = document_parts(9, text);
            assert_eq!(numbered.len(), parts.len());
            for (at, (part, piece)) in numbered.iter().enumerate() {
                assert_eq!(part.index as usize, at);
                assert_eq!(part.count as usize, parts.len());
                assert_eq!(part.version, 9);
                assert_eq!(part.document_bytes, text.len() as u64);
                assert_eq!(*piece, parts[at]);
            }
        }
    }

    #[test]
    fn the_last_part_knows_it_is_last() {
        let part = |index, count| TextPart {
            version: 0,
            index,
            count,
            document_bytes: 0,
        };
        assert!(part(0, 1).is_last());
        assert!(!part(0, 2).is_last());
        assert!(part(1, 2).is_last());
    }

    #[test]
    fn snippet_sources_end_on_a_character_boundary() {
        assert_eq!(snippet_source("short"), "short");
        let long = "é".repeat(MAX_SNIPPET_SOURCE_BYTES);
        let source = snippet_source(&long);
        assert_eq!(source.len(), MAX_SNIPPET_SOURCE_BYTES);
        let odd = format!("a{long}");
        assert_eq!(snippet_source(&odd).len(), MAX_SNIPPET_SOURCE_BYTES - 1);
    }

    #[test]
    fn flush_report_round_trips_through_candid() {
        let report = FlushReport {
            drained_ops: 7,
            remaining_ops: 3,
            done: false,
        };
        let bytes = candid::encode_one(report).expect("encode");
        let decoded: FlushReport = candid::decode_one(&bytes).expect("decode");
        assert_eq!(decoded, report);
    }
}
