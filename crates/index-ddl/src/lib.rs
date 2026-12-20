//! Gleaph-specific extension DDL for indexes and uniqueness constraints.
//!
//! This crate is the single parser owner for the vendor `CREATE INDEX` / `DROP INDEX` syntax
//! (ADR 0009, ADR 0012) and `CREATE CONSTRAINT` / `DROP CONSTRAINT` syntax (ADR 0030). It
//! intentionally does not extend the general-purpose `leaph-gql` grammar; Router and migration
//! tooling consume parsed, Gleaph-specific statements through separate entrypoints at this
//! boundary.

#![expect(
    clippy::as_conversions,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::match_same_arms,
    clippy::missing_panics_doc,
    clippy::struct_excessive_bools,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use gleaph_graph_kernel::index::IndexedPropertyKind;
use gleaph_graph_kernel::provisioning::init_args::{
    TextDocumentLimit, TextLanguage, TextPositions, TextStopWords,
};
use gleaph_graph_kernel::search_expand::ExpandWeight;
use gleaph_graph_kernel::search_weights::{
    RerankPassages, RerankWeight, SearchWeights, SearchWeightsPatch, TextShare, TuningNote,
};
use gleaph_graph_kernel::vector_index::{
    LateFormat, VectorEncoding, VectorIndexKind, VectorMetric,
};
pub use gleaph_routing_wire::EmbeddingModelId;
use leaph_gql::types::EdgeDirection;

/// One parsed Gleaph property-index statement: `CREATE INDEX` or `DROP INDEX` (ADR 0009,
/// ADR 0012).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexDdlStatement {
    /// `CREATE INDEX <name> [IF NOT EXISTS] FOR <pattern> ON (<var>.<prop>)`.
    Create {
        /// Name the index is registered under.
        index_name: String,
        /// `IF NOT EXISTS` was given: an existing index of this name is not an error.
        if_not_exists: bool,
        /// The vertex or edge property the index covers.
        target: IndexTarget,
    },
    /// `DROP INDEX <name> [IF EXISTS]`.
    Drop {
        /// Name of the index to remove.
        index_name: String,
        /// `IF EXISTS` was given: a missing index is not an error.
        if_exists: bool,
    },
}

/// Gleaph-specific `CREATE TEXT INDEX` / `DROP TEXT INDEX` DDL (plan 0297 `backfill-pull`;
/// ADR 0059).
///
/// Grammar (recorded decision, 2026-08-26; analyzer clause per plan 0331; dictionary
/// clause per plan 0343):
/// `CREATE TEXT INDEX [IF NOT EXISTS] <name> FOR (<var>:<Label>) ON (<same var>.<prop>) [ ANALYZER <ident> [WITH DICTIONARY <lang>[, ...]] ] [LANGUAGE <name> [WITHOUT STOP WORDS]] [WITH POSITIONS] [MAX DOCUMENT BYTES <n>]`
/// and `DROP TEXT INDEX <name> [IF EXISTS]`. The optional analyzer clause parses after
/// the ON group, case-insensitive keyword, identifier token (implementation name, never
/// a numeric id). An absent clause is `None` = the default analyzer — plan 0332
/// changes the default to the multilingual composite (id 0); the parse itself is
/// name-agnostic.
///
/// Deliberately separate from [`IndexDdlStatement`]: a text declaration routes through the
/// text-canister backfill lifecycle, never the property-posting build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextIndexDdlStatement {
    /// `CREATE TEXT INDEX ...` with its optional analyzer, dictionary, language and positions
    /// clauses.
    Create {
        /// Name the text index is registered under.
        index_name: String,
        /// `IF NOT EXISTS` was given: an existing index of this name is not an error.
        if_not_exists: bool,
        /// Vertex label from the `FOR (<var>:<Label>)` pattern.
        label: String,
        /// Vertex property from the `ON (<var>.<prop>)` reference whose text is indexed.
        property: String,
        /// Implementation analyzer name pinned at creation (e.g. `japanese`);
        /// `None` = the default analyzer (plan 0332: the multilingual composite,
        /// id 0); the parse accepts any identifier — names resolve at admission.
        /// Name → id resolution (and unknown-name rejection) is admission-owned, never
        /// parser-owned: the parser only accepts a bare identifier.
        analyzer: Option<String>,
        /// Selected dictionary kinds pinned at creation (plan 0343): lowercase-normalized
        /// `japanese` / `korean` / `thai` / `chinese` tokens in order of appearance; empty = no dictionary
        /// (the default — koine falls back to bigram on CJK paths). The parser validates
        /// the closed kind set, rejects duplicates, and requires the ANALYZER clause:
        /// a bare `WITH DICTIONARY` without `ANALYZER` is a parse error (STRICT —
        /// no implied cost). (Analyzer, kinds) strict-matrix validation is
        /// admission-owned, never parser-owned.
        dictionaries: Vec<String>,
        /// The language whose stems the index adds (`LANGUAGE <name>`, after any dictionary
        /// clause); unspecified by default. Which analyzers take one is admission-owned.
        language: TextLanguage,
        /// Whether the index drops its language's stop words (`WITHOUT STOP WORDS`, right
        /// after the language, which it needs); kept by default.
        stop_words: TextStopWords,
        /// Whether the index keeps term positions for phrase queries (`WITH POSITIONS`);
        /// omitted by default, since positions grow the index.
        positions: TextPositions,
        /// The longest document the index takes, in UTF-8 bytes (`MAX DOCUMENT BYTES <n>`, the
        /// last clause); [`TextDocumentLimit::MAX`] by default.
        document_limit: TextDocumentLimit,
    },
    /// `DROP TEXT INDEX <name> [IF EXISTS]`.
    Drop {
        /// Name of the text index to remove.
        index_name: String,
        /// `IF EXISTS` was given: a missing index is not an error.
        if_exists: bool,
    },
}

/// Why a query recognized as text-index DDL failed to parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextIndexDdlParseError {
    /// A required token is missing; the string names what the parser wanted next.
    #[error("expected {0}")]
    Expected(String),
    /// A complete statement is followed by more input.
    #[error("unexpected trailing input")]
    TrailingInput,
    /// The `ON` reference uses a different variable from the `FOR` pattern.
    #[error("the ON variable must match the FOR pattern variable")]
    VariableMismatch,
    /// The `FOR` pattern is an edge pattern; text indexes cover vertices only.
    #[error("edge patterns are not supported in CREATE TEXT INDEX")]
    EdgePatternUnsupported,
    /// A `WITH DICTIONARY` entry outside `japanese` / `korean` / `thai` / `chinese`; carries
    /// the entry.
    #[error("unknown DICTIONARY kind `{0}` (admitted set: japanese, korean, thai, chinese)")]
    UnknownDictionaryKind(String),
    /// A `WITH DICTIONARY` entry listed twice; carries the entry.
    #[error("duplicate DICTIONARY kind `{0}`")]
    DuplicateDictionaryKind(String),
    /// `WITH DICTIONARY` appears without a preceding `ANALYZER` clause.
    #[error("WITH DICTIONARY requires an ANALYZER clause (no implied dictionary cost)")]
    DictionaryClauseWithoutAnalyzer,
    /// The `LANGUAGE` name is not one Snowball stems; carries the name as written.
    #[error("unknown LANGUAGE `{0}` (admitted set: Snowball's languages, e.g. english, german)")]
    UnknownLanguage(String),
    /// `WITHOUT STOP WORDS` for a language without a stop list; carries the language's name.
    #[error("LANGUAGE `{0}` has no stop list, so WITHOUT STOP WORDS has nothing to drop")]
    NoStopWords(String),
    /// `MAX DOCUMENT BYTES` is 0 or over the highest limit; carries the value as written.
    #[error(
        "MAX DOCUMENT BYTES `{0}` is out of range (1 to {max})",
        max = TextDocumentLimit::MAX.bytes()
    )]
    DocumentLimitOutOfRange(String),
}

/// The property a `CREATE INDEX` covers, taken from its `FOR` pattern and `ON` reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexTarget {
    /// Whether the `FOR` pattern names a vertex `(n:L)`, a bracket edge `()-[e:L]-()`, or
    /// the outgoing edges of each vertex `(u)-[e:L]->()` (ADR 0173).
    pub kind: IndexedPropertyKind,
    /// The vertex or edge label in the `FOR` pattern.
    pub label: String,
    /// Property path after the variable in `ON (<var>.<path>)`; nested segments stay
    /// dot-joined (`stats.score`).
    pub property: String,
    /// Direction of the edge pattern; `None` exactly when `kind` is a vertex.
    pub edge_direction: Option<EdgeDirection>,
}

/// Gleaph-specific vertex vector-index DDL.
///
/// `DROP VECTOR INDEX <name> [IF EXISTS]` removes a targetless `Registered` definition (v1
/// fail-closed bounds live at the Router admission: a provisioned/attached target, an
/// activation-gated active definition, pending direct-ingestion intents, or an in-flight
/// build rejects the drop).
///
/// This is deliberately separate from [`IndexDdlStatement`]: property-index migration consumers
/// must not accidentally acquire vector catalog semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VectorIndexDdlStatement {
    /// `CREATE VECTOR INDEX <name> [IF NOT EXISTS] FOR (<var>:<Label>) ON (<var>.<embedding>)
    /// OPTIONS {...}`.
    Create {
        /// Name the vector index is registered under.
        index_name: String,
        /// `IF NOT EXISTS` was given: an existing index of this name is not an error.
        if_not_exists: bool,
        /// The embedding field and physical shape the index is built for.
        target: VectorIndexTarget,
    },
    /// `DROP VECTOR INDEX <name> [IF EXISTS]`.
    Drop {
        /// Name of the vector index to remove.
        index_name: String,
        /// `IF EXISTS` was given: a missing index is not an error.
        if_exists: bool,
    },
    /// `ALTER VECTOR INDEX <name> SET OPTIONS {...}`: changes the index's search weights, the
    /// only options that do not fix what the index stores.
    Alter {
        /// Name of the vector index to change.
        index_name: String,
        /// The weights the statement sets; never empty.
        weights: SearchWeightsPatch,
        /// `tuned_questions` and `tuned_metric`: the tuning that chose the weights; `None` for a
        /// hand-written change.
        tuned: Option<TuningNote>,
    },
}

/// The complete, immutable shape declared by `CREATE VECTOR INDEX`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorIndexTarget {
    /// Vertex label from the `FOR (<var>:<Label>)` pattern.
    pub label: String,
    /// Vertex embedding field named in `ON (<var>.<embedding>)`.
    pub embedding_name: String,
    /// Vector length from the `dimensions` option; always positive.
    pub dims: u16,
    /// Distance from the `metric` (or `similarity_function`) option: `l2_squared` or `cosine`.
    pub metric: VectorMetric,
    /// Stored element encoding from the `encoding` option.
    pub encoding: VectorEncoding,
    /// Index algorithm from the `algorithm` option; only `ivf_flat` is accepted.
    pub kind: VectorIndexKind,
    /// Embedding model from the `model` option. An index that names one is searched with text:
    /// `FOR $q` with a string embeds it with this model. `dimensions` may be omitted and must
    /// otherwise equal the model's.
    pub model: Option<EmbeddingModelId>,
    /// The `hybrid_text_weight`, `rerank_weight`, `rerank_passages`, `expand_pagerank` and
    /// `expand_adjacent` options: the weights searches over this index use without a query
    /// `WEIGHT`; the engine defaults without them. `ALTER VECTOR INDEX` changes them later.
    pub search_weights: SearchWeights,
    /// The `late_interaction` option: the token-vector format each passage keeps for `RERANK`.
    /// Needs a `model`, whose image produces the token vectors, and a `source`.
    pub late: Option<LateFormat>,
    /// The `source` option: the text property the vectors (and token vectors) are embedded from,
    /// which `RERANK … ON <var>.<source>` must name. Needs a `model`.
    pub source: Option<String>,
}

/// Why a query recognized as vector-index DDL failed to parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VectorIndexDdlParseError {
    /// A required token is missing (including an unterminated block comment); the string
    /// names what the parser wanted next.
    #[error("expected {0}")]
    Expected(String),
    /// A complete statement is followed by more input.
    #[error("unexpected trailing input")]
    TrailingInput,
    /// The `ON` reference uses a different variable from the `FOR` pattern.
    #[error("the ON variable must match the FOR pattern variable")]
    VariableMismatch,
    /// The `FOR` pattern is an edge pattern; vector indexes cover vertices only.
    #[error("edge patterns are not supported in CREATE VECTOR INDEX")]
    EdgePatternUnsupported,
    /// A required `OPTIONS` key (`dimensions`, `metric`, `encoding`, `algorithm`) is absent;
    /// carries the key.
    #[error("missing required OPTIONS key: {0}")]
    MissingOption(String),
    /// An `OPTIONS` key, or a nested `indexConfig` map, appears twice; carries the key.
    #[error("duplicate OPTIONS key: {0}")]
    DuplicateOption(String),
    /// An `OPTIONS` key the parser does not know; carries the key.
    #[error("unsupported OPTIONS key: {0}")]
    UnsupportedOption(String),
    /// A known `OPTIONS` key with a value outside its admitted set.
    #[error("invalid value for OPTIONS key {option}: {value}")]
    InvalidOptionValue {
        /// The key, lowercased.
        option: String,
        /// The rejected value as written.
        value: String,
    },
    /// The `dimensions` value is zero, not an integer, or exceeds `u16::MAX`.
    #[error("dimensions must be a positive u16 integer")]
    InvalidDimensions,
    /// `CREATE VECTOR INDEX` names an option only `ALTER VECTOR INDEX` takes; carries the key.
    #[error("OPTIONS key {0} is recorded by ALTER VECTOR INDEX, not CREATE")]
    AlterOnlyOption(String),
    /// `ALTER VECTOR INDEX` names an option that fixes what the index stores; carries the key.
    #[error("OPTIONS key {0} is fixed at creation; drop and recreate the index to change it")]
    FixedOption(String),
    /// `dimensions` differs from the output size of the named `model`.
    #[error("model {} produces {} dimensions, not {dims}", model.name(), model.dims())]
    ModelDimensionsMismatch {
        /// The model the index names.
        model: EmbeddingModelId,
        /// The declared `dimensions`.
        dims: u16,
    },
}

/// Why a query recognized as property-index DDL failed to parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IndexDdlParseError {
    /// A required token is missing; the string names what the parser wanted next.
    #[error("expected {0}")]
    Expected(String),
    /// A statement is followed by input that is neither `NEXT` nor the end.
    #[error("unexpected trailing input")]
    TrailingInput,
    /// The `FOR` pattern uses slash edge syntax (`-/L/->`), which binds no edge variable.
    #[error(
        "edge FOR pattern must use bracket form -[var:Label]-; slash form is not supported in CREATE INDEX"
    )]
    SlashEdgePatternNotSupported,
    /// A per-vertex edge index names a label on its owner vertex (`(u:User)-[r:L]->()`); the
    /// index would then depend on vertex labels changing, so the owner stays unlabeled.
    #[error("per-vertex edge index owner must be unlabeled: FOR (u)-[r:L]->()")]
    OwnerLabelNotSupported,
    /// A per-vertex edge index is written with an edge direction other than `->`. Only the
    /// source vertex's home copy holds the edge's properties (ADR 0161, ADR 0173).
    #[error("per-vertex edge index must follow outgoing edges: FOR (u)-[r:L]->()")]
    PerVertexDirectionNotSupported,
    /// `ON (...)` of a per-vertex edge index does not lead with the owner vertex variable.
    #[error("per-vertex edge index must be ON (<owner>, <edge>.<prop>)")]
    PerVertexOwnerMismatch,
}

/// One parsed vertex uniqueness-constraint statement (ADR 0030).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstraintDdlStatement {
    /// `CREATE CONSTRAINT <name> [IF NOT EXISTS] FOR (<var>:<Label>) REQUIRE <var>.<prop> IS
    /// UNIQUE`.
    Create {
        /// Name the constraint is registered under.
        constraint_name: String,
        /// `IF NOT EXISTS` was given: an existing constraint of this name is not an error.
        if_not_exists: bool,
        /// Vertex label the constraint applies to.
        label: String,
        /// Vertex property whose values must be unique among vertices with `label`.
        property: String,
    },
    /// `DROP CONSTRAINT <name> [IF EXISTS]`.
    Drop {
        /// Name of the constraint to remove.
        constraint_name: String,
        /// `IF EXISTS` was given: a missing constraint is not an error.
        if_exists: bool,
    },
}

/// Why a query recognized as constraint DDL failed to parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConstraintDdlParseError {
    /// A required token is missing; the string names what the parser wanted next.
    #[error("expected {0}")]
    Expected(String),
    /// A complete statement is followed by more input.
    #[error("unexpected trailing input")]
    TrailingInput,
    /// The `REQUIRE` reference uses a different variable from the `FOR` pattern.
    #[error("the REQUIRE variable must match the FOR pattern variable")]
    VariableMismatch,
    /// The `FOR` pattern is an edge pattern; only vertex constraints exist so far.
    #[error("edge uniqueness constraints are not supported in the first cut (ADR 0030)")]
    EdgeConstraintUnsupported,
}

/// Returns `None` when the query is not index DDL (caller should use standard GQL parsing).
///
/// A query may chain several statements with `NEXT`, mirroring the migration payload convention;
/// each statement keeps its optional trailing semicolon and `NEXT` is the only chain operator.
#[must_use]
pub fn try_parse(query: &str) -> Option<Result<Vec<IndexDdlStatement>, IndexDdlParseError>> {
    let raw_trimmed = query.trim();
    let raw_upper = raw_trimmed.to_ascii_uppercase();
    if raw_upper.starts_with("CREATE INDEX") || raw_upper.starts_with("DROP INDEX") {
        return Some(parse(raw_trimmed));
    }
    let lexical = leaph_gql::lexer::tokenize_with_comments(query).ok()?;
    let is_index = first_two_idents_are(&lexical.tokens, "CREATE", "INDEX")
        || first_two_idents_are(&lexical.tokens, "DROP", "INDEX");
    if !is_index {
        return None;
    }

    // Preserve the exact caller bytes for checksum purposes while replacing comments only in the
    // parser's private input. Keeping newlines avoids accidentally joining two adjacent tokens.
    let mut parse_bytes = query.as_bytes().to_vec();
    for comment in lexical.comments {
        for byte in &mut parse_bytes[comment.span.start..comment.span.end] {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }
    let parse_input =
        String::from_utf8(parse_bytes).expect("comment replacement preserves UTF-8 boundaries");
    Some(parse(&parse_input))
}

/// Returns `None` when the query is not `CREATE` / `DROP` / `ALTER VECTOR INDEX` DDL.
///
/// Vector DDL has its own AST because its target names a vertex embedding field and its complete
/// physical shape, rather than an ordinary property-index target.
#[must_use]
pub fn try_parse_vector(
    query: &str,
) -> Option<Result<VectorIndexDdlStatement, VectorIndexDdlParseError>> {
    // `leaph_gql` tokenization deliberately follows its ISO literal rules, while this vendor DDL
    // contract uses quoted option values. Strip comments locally before recognition so comments
    // do not make an otherwise valid vector declaration look like ordinary GQL.
    let stripped = strip_vector_comments(query);
    let trimmed = stripped.input.trim();
    if !starts_with_vector_ddl(trimmed) {
        return None;
    }
    if stripped.unterminated_block_comment {
        return Some(Err(VectorIndexDdlParseError::Expected(
            "closing block comment".into(),
        )));
    }
    Some(parse_vector(trimmed))
}

/// Returns `None` when the query is not text-index DDL.
///
/// Grammar: `CREATE TEXT INDEX [IF NOT EXISTS] <name> FOR (<var>:<Label>) ON (<same var>.<prop>)`
/// and `DROP TEXT INDEX <name> [IF EXISTS]`, mirroring the vendor property-index target shape
/// (`CREATE INDEX person_age FOR (n:Person) ON (n.age)`). The analyzer is creation-fixed
/// at admission: the optional `ANALYZER <ident>` clause carries the implementation name
/// and the Router resolves it to the pinned id (plan 0331; absent = default pipeline).
#[must_use]
pub fn try_parse_text(
    query: &str,
) -> Option<Result<TextIndexDdlStatement, TextIndexDdlParseError>> {
    let trimmed = query.trim();
    if !starts_with_text_ddl(trimmed) {
        return None;
    }
    Some(parse_text(trimmed))
}

/// The optional `LANGUAGE <name> [WITHOUT STOP WORDS]` clause of a `CREATE TEXT INDEX`: the
/// stop words follow the language, since only a language has a list of them.
fn parse_text_language(
    cur: &mut Cursor<'_>,
) -> Result<(TextLanguage, TextStopWords), TextIndexDdlParseError> {
    if !cur.try_consume_ascii_ci("LANGUAGE") {
        return Ok((TextLanguage::Unspecified, TextStopWords::Kept));
    }
    cur.skip_ws();
    let raw = cur.parse_ident()?;
    let Some(language) = TextLanguage::from_name(&raw) else {
        return Err(TextIndexDdlParseError::UnknownLanguage(raw));
    };
    let stop_words = if cur.try_consume_ascii_ci("WITHOUT") {
        cur.expect_ascii_ci("STOP")?;
        cur.expect_ascii_ci("WORDS")?;
        if !language.has_stop_words() {
            return Err(TextIndexDdlParseError::NoStopWords(raw));
        }
        TextStopWords::Dropped
    } else {
        TextStopWords::Kept
    };
    Ok((language, stop_words))
}

/// The optional `MAX DOCUMENT BYTES <n>` clause of a `CREATE TEXT INDEX`.
fn parse_text_document_limit(
    cur: &mut Cursor<'_>,
) -> Result<TextDocumentLimit, TextIndexDdlParseError> {
    if !cur.try_consume_ascii_ci("MAX") {
        return Ok(TextDocumentLimit::MAX);
    }
    cur.expect_ascii_ci("DOCUMENT")?;
    cur.expect_ascii_ci("BYTES")?;
    let digits = cur.parse_digits()?;
    digits
        .parse::<u64>()
        .ok()
        .and_then(TextDocumentLimit::new)
        .ok_or(TextIndexDdlParseError::DocumentLimitOutOfRange(digits))
}

fn parse_text(query: &str) -> Result<TextIndexDdlStatement, TextIndexDdlParseError> {
    let mut cur = Cursor::new(query);
    cur.skip_ws();
    if cur.consume_ascii_ci("CREATE") {
        cur.expect_ascii_ci("TEXT")?;
        cur.expect_ascii_ci("INDEX")?;
        let index_name = cur.parse_ident()?;
        let if_not_exists = cur.try_consume_ascii_ci("IF NOT EXISTS");
        cur.expect_ascii_ci("FOR")?;
        let (variable, label) = parse_text_vertex_pattern(&mut cur)?;
        cur.expect_ascii_ci("ON")?;
        let (on_variable, property) = parse_text_property_ref(&mut cur)?;
        if on_variable != variable {
            return Err(TextIndexDdlParseError::VariableMismatch);
        }
        // Optional ANALYZER clause (plan 0331): a bare identifier after the ON group;
        // anything not followed by the keyword stays ordinary trailing-input handling.
        // Optional WITH DICTIONARY clause (plan 0343): only after ANALYZER (STRICT —
        // a bare WITH DICTIONARY without ANALYZER is a parse error, no implied cost).
        let analyzer = if cur.try_consume_ascii_ci("ANALYZER") {
            cur.skip_ws();
            Some(cur.parse_ident()?)
        } else {
            None
        };
        // Optional WITH POSITIONS clause: last, after any dictionary clause.
        let with_dictionary = cur.try_consume_words(&["WITH", "DICTIONARY"]);
        let dictionaries = if with_dictionary {
            let Some(_) = analyzer else {
                return Err(TextIndexDdlParseError::DictionaryClauseWithoutAnalyzer);
            };
            let mut kinds = Vec::new();
            loop {
                cur.skip_ws();
                let raw = cur.parse_ident()?;
                let kind = raw.to_ascii_lowercase();
                if !matches!(kind.as_str(), "japanese" | "korean" | "thai" | "chinese") {
                    return Err(TextIndexDdlParseError::UnknownDictionaryKind(raw));
                }
                if kinds.contains(&kind) {
                    return Err(TextIndexDdlParseError::DuplicateDictionaryKind(kind));
                }
                kinds.push(kind);
                cur.skip_ws();
                if !cur.try_consume(',') {
                    break;
                }
            }
            kinds
        } else {
            Vec::new()
        };
        // Optional LANGUAGE clause: after any dictionary clause, before WITH POSITIONS.
        let (language, stop_words) = parse_text_language(&mut cur)?;
        let positions = if cur.try_consume_ascii_ci("WITH") {
            cur.expect_ascii_ci("POSITIONS")?;
            TextPositions::Kept
        } else {
            TextPositions::Omitted
        };
        let document_limit = parse_text_document_limit(&mut cur)?;
        cur.try_consume(';');
        cur.skip_ws();
        if !cur.is_eof() {
            return Err(TextIndexDdlParseError::TrailingInput);
        }
        Ok(TextIndexDdlStatement::Create {
            index_name,
            if_not_exists,
            label,
            property,
            analyzer,
            dictionaries,
            language,
            stop_words,
            positions,
            document_limit,
        })
    } else if cur.consume_ascii_ci("DROP") {
        cur.expect_ascii_ci("TEXT")?;
        cur.expect_ascii_ci("INDEX")?;
        let index_name = cur.parse_ident()?;
        let if_exists = cur.try_consume_ascii_ci("IF EXISTS");
        cur.try_consume(';');
        cur.skip_ws();
        if !cur.is_eof() {
            return Err(TextIndexDdlParseError::TrailingInput);
        }
        Ok(TextIndexDdlStatement::Drop {
            index_name,
            if_exists,
        })
    } else {
        Err(TextIndexDdlParseError::Expected(
            "CREATE TEXT INDEX or DROP TEXT INDEX".into(),
        ))
    }
}

/// Word-boundary-precise recognition so `CREATE TEXT INDEXED …` stays ordinary GQL instead of
/// surfacing as a confusing text-DDL parse error.
fn starts_with_text_ddl(input: &str) -> bool {
    let mut cur = Cursor::new(input);
    (cur.consume_ascii_ci("CREATE") || cur.consume_ascii_ci("DROP"))
        && cur.consume_ascii_ci("TEXT")
        && cur.consume_ascii_ci("INDEX")
}

/// Parses `(var:Label)`. An edge pattern (`()-[..]-()`) is rejected as unsupported; the TEXT
/// catalog only declares vertex-property targets.
fn parse_text_vertex_pattern(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), TextIndexDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    if cur.peek() == Some(')') {
        return Err(TextIndexDdlParseError::EdgePatternUnsupported);
    }
    let var = cur.parse_ident()?;
    cur.expect(':')?;
    let label = cur.parse_ident()?;
    cur.skip_ws();
    cur.expect(')')?;
    Ok((var, label))
}

/// Parses `(var.property)` — the parenthesized single-segment form shared with the vendor
/// `CREATE INDEX` ON clause. Nested dotted paths are not part of the v0 text contract.
fn parse_text_property_ref(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), TextIndexDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    let var = cur.parse_ident()?;
    cur.expect('.')?;
    let property = cur.parse_ident()?;
    cur.skip_ws();
    cur.expect(')')?;
    Ok((var, property))
}

/// Returns `None` when the query is not constraint DDL (caller should use standard GQL parsing).
#[must_use]
pub fn try_parse_constraint(
    query: &str,
) -> Option<Result<ConstraintDdlStatement, ConstraintDdlParseError>> {
    let trimmed = query.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("CREATE CONSTRAINT") || upper.starts_with("DROP CONSTRAINT") {
        Some(parse_constraint(trimmed))
    } else {
        None
    }
}

fn ident_is(token: &leaph_gql::token::Token, expected: &str) -> bool {
    matches!(token, leaph_gql::token::Token::Ident(value) if value.eq_ignore_ascii_case(expected))
}

fn first_two_idents_are(tokens: &[leaph_gql::token::Spanned], first: &str, second: &str) -> bool {
    tokens
        .first()
        .is_some_and(|token| ident_is(&token.token, first))
        && tokens
            .get(1)
            .is_some_and(|token| ident_is(&token.token, second))
}

struct StrippedVectorComments {
    input: String,
    unterminated_block_comment: bool,
}

fn starts_with_vector_ddl(input: &str) -> bool {
    let mut cur = Cursor::new(input);
    (cur.consume_ascii_ci("CREATE")
        || cur.consume_ascii_ci("DROP")
        || cur.consume_ascii_ci("ALTER"))
        && cur.consume_ascii_ci("VECTOR")
        && cur.consume_ascii_ci("INDEX")
}

fn strip_vector_comments(query: &str) -> StrippedVectorComments {
    let bytes = query.as_bytes();
    let mut output = bytes.to_vec();
    let mut pos = 0;
    let mut string_quote = None;
    let mut unterminated_block_comment = false;
    while pos < bytes.len() {
        if string_quote.is_some_and(|quote| bytes[pos] == quote) {
            string_quote = None;
            pos += 1;
            continue;
        }
        if string_quote.is_some() {
            pos += 1;
            continue;
        }
        if bytes[pos] == b'"' || bytes[pos] == b'\'' {
            string_quote = Some(bytes[pos]);
            pos += 1;
            continue;
        }
        if pos + 1 >= bytes.len() {
            pos += 1;
            continue;
        }
        let line_comment = (bytes[pos] == b'/' && bytes[pos + 1] == b'/')
            || (bytes[pos] == b'-' && bytes[pos + 1] == b'-');
        if line_comment {
            let start = pos;
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
            replace_comment_bytes(&mut output[start..pos]);
            continue;
        }
        if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            let start = pos;
            pos += 2;
            let mut depth = 1;
            while pos + 1 < bytes.len() && depth > 0 {
                if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            if depth > 0 {
                unterminated_block_comment = true;
                pos = bytes.len();
            }
            replace_comment_bytes(&mut output[start..pos]);
            continue;
        }
        pos += 1;
    }
    StrippedVectorComments {
        input: String::from_utf8(output).expect("comment replacement preserves UTF-8 boundaries"),
        unterminated_block_comment,
    }
}

fn replace_comment_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' && *byte != b'\r' {
            *byte = b' ';
        }
    }
}

fn parse(query: &str) -> Result<Vec<IndexDdlStatement>, IndexDdlParseError> {
    let mut cur = Cursor::new(query);
    let mut statements = Vec::new();
    loop {
        statements.push(parse_statement(&mut cur)?);
        if !cur.try_consume_ascii_ci("NEXT") {
            break;
        }
    }
    cur.skip_ws();
    if !cur.is_eof() {
        return Err(IndexDdlParseError::TrailingInput);
    }
    Ok(statements)
}

fn parse_vector(query: &str) -> Result<VectorIndexDdlStatement, VectorIndexDdlParseError> {
    let mut cur = Cursor::new(query);
    cur.skip_ws();
    if cur.consume_ascii_ci("DROP") {
        cur.expect_ascii_ci("VECTOR")?;
        cur.expect_ascii_ci("INDEX")?;
        let index_name = cur.parse_ident()?;
        let if_exists = cur.try_consume_ascii_ci("IF EXISTS");
        cur.try_consume(';');
        cur.skip_ws();
        if !cur.is_eof() {
            return Err(VectorIndexDdlParseError::TrailingInput);
        }
        return Ok(VectorIndexDdlStatement::Drop {
            index_name,
            if_exists,
        });
    }
    if cur.consume_ascii_ci("ALTER") {
        return parse_vector_alter(&mut cur);
    }
    cur.expect_ascii_ci("CREATE")?;
    cur.expect_ascii_ci("VECTOR")?;
    cur.expect_ascii_ci("INDEX")?;
    let index_name = cur.parse_ident()?;
    let if_not_exists = if cur.try_consume_ascii_ci("IF") {
        cur.expect_ascii_ci("NOT")?;
        cur.expect_ascii_ci("EXISTS")?;
        true
    } else {
        false
    };
    cur.expect_ascii_ci("FOR")?;
    let (variable, label) = parse_vector_vertex_pattern(&mut cur)?;
    cur.expect_ascii_ci("ON")?;
    let (on_variable, embedding_name) = parse_vector_embedding_ref(&mut cur)?;
    if on_variable != variable {
        return Err(VectorIndexDdlParseError::VariableMismatch);
    }
    cur.expect_ascii_ci("OPTIONS")?;
    let VectorOptions {
        dims,
        metric,
        encoding,
        kind,
        model,
        search_weights,
        late,
        source,
    } = parse_vector_options(&mut cur)?;
    cur.try_consume(';');
    cur.skip_ws();
    if !cur.is_eof() {
        return Err(VectorIndexDdlParseError::TrailingInput);
    }
    Ok(VectorIndexDdlStatement::Create {
        index_name,
        if_not_exists,
        target: VectorIndexTarget {
            label,
            embedding_name,
            dims,
            metric,
            encoding,
            kind,
            model,
            search_weights,
            late,
            source,
        },
    })
}

/// `ALTER VECTOR INDEX <name> SET OPTIONS {...}`, after `ALTER`.
fn parse_vector_alter(
    cur: &mut Cursor<'_>,
) -> Result<VectorIndexDdlStatement, VectorIndexDdlParseError> {
    cur.expect_ascii_ci("VECTOR")?;
    cur.expect_ascii_ci("INDEX")?;
    let index_name = cur.parse_ident()?;
    cur.expect_ascii_ci("SET")?;
    cur.expect_ascii_ci("OPTIONS")?;
    cur.expect('{')?;
    let mut options = ParsedVectorOptions::default();
    parse_vector_option_map(cur, &mut options, false)?;
    cur.try_consume(';');
    cur.skip_ws();
    if !cur.is_eof() {
        return Err(VectorIndexDdlParseError::TrailingInput);
    }
    if let Some(fixed) = options.fixed_option() {
        return Err(VectorIndexDdlParseError::FixedOption(fixed.into()));
    }
    let weights = options.weights;
    if weights.is_empty() {
        return Err(VectorIndexDdlParseError::Expected(
            "a search weight option".into(),
        ));
    }
    let tuned = match (options.tuned_questions, options.tuned_metric) {
        (None, None) => None,
        (Some(questions), Some(metric)) => Some(TuningNote::new(questions, &metric).ok_or(
            VectorIndexDdlParseError::InvalidOptionValue {
                option: TUNED_METRIC.into(),
                value: metric,
            },
        )?),
        (Some(_), None) => {
            return Err(VectorIndexDdlParseError::MissingOption(TUNED_METRIC.into()));
        }
        (None, Some(_)) => {
            return Err(VectorIndexDdlParseError::MissingOption(
                TUNED_QUESTIONS.into(),
            ));
        }
    };
    Ok(VectorIndexDdlStatement::Alter {
        index_name,
        weights,
        tuned,
    })
}

fn parse_vector_vertex_pattern(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), VectorIndexDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    if cur.peek() == Some(')') {
        return Err(VectorIndexDdlParseError::EdgePatternUnsupported);
    }
    let variable = cur.parse_ident()?;
    cur.expect(':')?;
    let label = cur.parse_ident()?;
    cur.expect(')')?;
    Ok((variable, label))
}

fn parse_vector_embedding_ref(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), VectorIndexDdlParseError> {
    let variable = cur.parse_ident()?;
    cur.expect('.')?;
    let embedding_name = cur.parse_ident()?;
    Ok((variable, embedding_name))
}

struct VectorOptions {
    dims: u16,
    metric: VectorMetric,
    encoding: VectorEncoding,
    kind: VectorIndexKind,
    model: Option<EmbeddingModelId>,
    search_weights: SearchWeights,
    late: Option<LateFormat>,
    source: Option<String>,
}

fn parse_vector_options(cur: &mut Cursor<'_>) -> Result<VectorOptions, VectorIndexDdlParseError> {
    cur.expect('{')?;
    let mut options = ParsedVectorOptions::default();
    parse_vector_option_map(cur, &mut options, true)?;
    if options.tuned_questions.is_some() {
        return Err(VectorIndexDdlParseError::AlterOnlyOption(
            TUNED_QUESTIONS.into(),
        ));
    }
    if options.tuned_metric.is_some() {
        return Err(VectorIndexDdlParseError::AlterOnlyOption(
            TUNED_METRIC.into(),
        ));
    }

    let dims = vector_dims(options.dims, options.model)?;
    if options.late.is_some() && options.model.is_none() {
        return Err(VectorIndexDdlParseError::MissingOption(
            "model (late_interaction needs the model that embeds the token vectors)".into(),
        ));
    }
    if options.late.is_some() && options.source.is_none() {
        return Err(VectorIndexDdlParseError::MissingOption(
            "source (late_interaction needs the text property RERANK ... ON reads)".into(),
        ));
    }
    if options.source.is_some() && options.model.is_none() {
        return Err(VectorIndexDdlParseError::MissingOption(
            "model (source names the text property the model embeds)".into(),
        ));
    }
    Ok(VectorOptions {
        dims,
        metric: options
            .metric
            .ok_or_else(|| VectorIndexDdlParseError::MissingOption("metric".into()))?,
        encoding: options
            .encoding
            .ok_or_else(|| VectorIndexDdlParseError::MissingOption("encoding".into()))?,
        kind: options
            .kind
            .ok_or_else(|| VectorIndexDdlParseError::MissingOption("algorithm".into()))?,
        model: options.model,
        search_weights: SearchWeights::default().patched(&options.weights),
        late: options.late,
        source: options.source,
    })
}

/// The index's dimensions: as declared, else the model's; both given must agree.
fn vector_dims(
    declared: Option<u16>,
    model: Option<EmbeddingModelId>,
) -> Result<u16, VectorIndexDdlParseError> {
    match (declared, model) {
        (Some(dims), Some(model)) if dims != model.dims() => {
            Err(VectorIndexDdlParseError::ModelDimensionsMismatch { model, dims })
        }
        (Some(dims), _) => Ok(dims),
        (None, Some(model)) => Ok(model.dims()),
        (None, None) => Err(VectorIndexDdlParseError::MissingOption("dimensions".into())),
    }
}

#[derive(Default)]
struct ParsedVectorOptions {
    dims: Option<u16>,
    metric: Option<VectorMetric>,
    encoding: Option<VectorEncoding>,
    kind: Option<VectorIndexKind>,
    model: Option<EmbeddingModelId>,
    weights: SearchWeightsPatch,
    late: Option<LateFormat>,
    source: Option<String>,
    tuned_questions: Option<u32>,
    tuned_metric: Option<String>,
}

impl ParsedVectorOptions {
    /// The first option given that fixes what the index stores, which only `CREATE` may set.
    fn fixed_option(&self) -> Option<&'static str> {
        [
            (self.dims.is_some(), "dimensions"),
            (self.metric.is_some(), "metric"),
            (self.encoding.is_some(), "encoding"),
            (self.kind.is_some(), "algorithm"),
            (self.model.is_some(), "model"),
            (self.late.is_some(), "late_interaction"),
            (self.source.is_some(), "source"),
        ]
        .into_iter()
        .find_map(|(given, key)| given.then_some(key))
    }
}

fn parse_vector_option_map(
    cur: &mut Cursor<'_>,
    options: &mut ParsedVectorOptions,
    allow_index_config: bool,
) -> Result<(), VectorIndexDdlParseError> {
    let mut index_config_seen = false;

    loop {
        cur.skip_ws();
        if cur.try_consume('}') {
            break;
        }
        let option = cur.parse_ident()?.to_ascii_lowercase();
        cur.expect(':')?;
        if option == "indexconfig" && allow_index_config {
            if index_config_seen {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            index_config_seen = true;
            cur.expect('{')?;
            parse_vector_option_map(cur, options, false)?;
        } else {
            parse_vector_option(cur, options, option)?;
        }

        cur.skip_ws();
        if cur.try_consume('}') {
            break;
        }
        cur.expect(',')?;
        cur.skip_ws();
        if cur.peek() == Some('}') {
            return Err(VectorIndexDdlParseError::Expected("option name".into()));
        }
    }

    Ok(())
}

fn parse_vector_option(
    cur: &mut Cursor<'_>,
    options: &mut ParsedVectorOptions,
    option: String,
) -> Result<(), VectorIndexDdlParseError> {
    match option.as_str() {
        "dimensions" => {
            if options.dims.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            options.dims = Some(parse_vector_dimensions(cur)?);
        }
        "metric" | "similarity_function" => {
            if options.metric.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            options.metric = Some(match value.as_str() {
                "l2_squared" => VectorMetric::L2Squared,
                "cosine" => VectorMetric::Cosine,
                _ => {
                    return Err(VectorIndexDdlParseError::InvalidOptionValue { option, value });
                }
            });
        }
        "encoding" => {
            if options.encoding.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            options.encoding = Some(match value.as_str() {
                "f32" => VectorEncoding::F32,
                "i8" => VectorEncoding::I8,
                "f16" => VectorEncoding::F16,
                "bf16" => VectorEncoding::Bf16,
                "u8" => VectorEncoding::U8,
                "binary" => VectorEncoding::Binary,
                _ => {
                    return Err(VectorIndexDdlParseError::InvalidOptionValue { option, value });
                }
            });
        }
        "algorithm" => {
            if options.kind.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            options.kind = Some(match value.as_str() {
                "ivf_flat" => VectorIndexKind::IvfFlat,
                _ => {
                    return Err(VectorIndexDdlParseError::InvalidOptionValue { option, value });
                }
            });
        }
        "model" => {
            if options.model.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            options.model = Some(
                EmbeddingModelId::from_name(&value)
                    .ok_or(VectorIndexDdlParseError::InvalidOptionValue { option, value })?,
            );
        }
        "late_interaction" => {
            if options.late.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            options.late = Some(match value.as_str() {
                "residual2_d64_c128" => LateFormat::Residual2Dims64Cap128,
                _ => {
                    return Err(VectorIndexDdlParseError::InvalidOptionValue { option, value });
                }
            });
        }
        "source" => {
            if options.source.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            let value = parse_vector_option_string(cur)?;
            if !is_property_name(&value) {
                return Err(VectorIndexDdlParseError::InvalidOptionValue { option, value });
            }
            options.source = Some(value);
        }
        TUNED_QUESTIONS => {
            let value = parse_option_number(cur, &option, |v| {
                v.parse::<u32>().ok().filter(|questions| *questions > 0)
            })?;
            set_once(&mut options.tuned_questions, value, option)?;
        }
        TUNED_METRIC => {
            if options.tuned_metric.is_some() {
                return Err(VectorIndexDdlParseError::DuplicateOption(option));
            }
            options.tuned_metric = Some(parse_vector_option_string(cur)?);
        }
        _ => parse_search_weight_option(cur, &mut options.weights, option)?,
    }
    Ok(())
}

/// The search weight option keys, in the order [`alter_vector_index_statement`] writes them.
const HYBRID_TEXT_WEIGHT: &str = "hybrid_text_weight";
const RERANK_WEIGHT: &str = "rerank_weight";
const RERANK_PASSAGES: &str = "rerank_passages";
const EXPAND_PAGERANK: &str = "expand_pagerank";
const EXPAND_ADJACENT: &str = "expand_adjacent";
/// The tuning note keys, which only `ALTER VECTOR INDEX` takes.
const TUNED_QUESTIONS: &str = "tuned_questions";
const TUNED_METRIC: &str = "tuned_metric";

/// The `ALTER VECTOR INDEX <index_name> SET OPTIONS {...}` statement that sets every weight
/// `patch` sets, with the tuning that chose them (what `gleaph search tune --apply` runs); `None`
/// for an empty patch.
#[must_use]
pub fn alter_vector_index_statement(
    index_name: &str,
    patch: &SearchWeightsPatch,
    tuned: Option<&TuningNote>,
) -> Option<String> {
    let options: Vec<String> = [
        patch
            .text_share
            .map(|share| format!("{HYBRID_TEXT_WEIGHT}: {}", share.text())),
        patch
            .rerank_weight
            .map(|weight| format!("{RERANK_WEIGHT}: {}", weight.get())),
        patch
            .rerank_passages
            .map(|passages| format!("{RERANK_PASSAGES}: {}", passages.get())),
        patch
            .expand_pagerank
            .map(|weight| format!("{EXPAND_PAGERANK}: {}", weight.get())),
        patch
            .expand_adjacent
            .map(|weight| format!("{EXPAND_ADJACENT}: {}", weight.get())),
        tuned.map(|note| {
            format!(
                "{TUNED_QUESTIONS}: {}, {TUNED_METRIC}: '{}'",
                note.questions(),
                note.metric()
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!patch.is_empty()).then(|| {
        format!(
            "ALTER VECTOR INDEX {index_name} SET OPTIONS {{ {} }}",
            options.join(", ")
        )
    })
}

/// One of the search weight options, the only ones `ALTER VECTOR INDEX` takes (ADR 0159).
fn parse_search_weight_option(
    cur: &mut Cursor<'_>,
    weights: &mut SearchWeightsPatch,
    option: String,
) -> Result<(), VectorIndexDdlParseError> {
    match option.as_str() {
        HYBRID_TEXT_WEIGHT => {
            let value =
                parse_option_number(cur, &option, |v| v.parse().ok().and_then(TextShare::new))?;
            set_once(&mut weights.text_share, value, option)?;
        }
        RERANK_WEIGHT => {
            let value =
                parse_option_number(cur, &option, |v| v.parse().ok().and_then(RerankWeight::new))?;
            set_once(&mut weights.rerank_weight, value, option)?;
        }
        RERANK_PASSAGES => {
            let value = parse_option_number(cur, &option, |v| {
                v.parse().ok().and_then(RerankPassages::new)
            })?;
            set_once(&mut weights.rerank_passages, value, option)?;
        }
        EXPAND_PAGERANK => {
            let value =
                parse_option_number(cur, &option, |v| v.parse().ok().and_then(ExpandWeight::new))?;
            set_once(&mut weights.expand_pagerank, value, option)?;
        }
        EXPAND_ADJACENT => {
            let value =
                parse_option_number(cur, &option, |v| v.parse().ok().and_then(ExpandWeight::new))?;
            set_once(&mut weights.expand_adjacent, value, option)?;
        }
        _ => return Err(VectorIndexDdlParseError::UnsupportedOption(option)),
    }
    Ok(())
}

/// Whether `name` is a plain property name, as `<var>.<name>` would write it unquoted.
fn is_property_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}

/// Puts `value` in `slot`, refusing a second occurrence of the key.
fn set_once<T>(
    slot: &mut Option<T>,
    value: T,
    option: String,
) -> Result<(), VectorIndexDdlParseError> {
    if slot.is_some() {
        return Err(VectorIndexDdlParseError::DuplicateOption(option));
    }
    *slot = Some(value);
    Ok(())
}

/// A numeric option: a non-negative decimal number such as `0`, `5` or `0.25`, accepted when
/// `build` admits its text.
fn parse_option_number<T>(
    cur: &mut Cursor<'_>,
    option: &str,
    build: impl FnOnce(&str) -> Option<T>,
) -> Result<T, VectorIndexDdlParseError> {
    cur.skip_ws();
    let start = cur.pos;
    while matches!(cur.peek(), Some(ch) if ch.is_ascii_digit() || ch == '.') {
        cur.pos += 1;
    }
    let value = std::str::from_utf8(&cur.bytes[start..cur.pos])
        .expect("ASCII digits and dots are UTF-8")
        .to_owned();
    build(&value).ok_or_else(|| VectorIndexDdlParseError::InvalidOptionValue {
        option: option.to_owned(),
        value,
    })
}

fn parse_vector_dimensions(cur: &mut Cursor<'_>) -> Result<u16, VectorIndexDdlParseError> {
    let value = cur
        .parse_digits()
        .map_err(|_| VectorIndexDdlParseError::InvalidDimensions)?
        .parse::<u16>()
        .map_err(|_| VectorIndexDdlParseError::InvalidDimensions)?;
    if value == 0 {
        return Err(VectorIndexDdlParseError::InvalidDimensions);
    }
    Ok(value)
}

fn parse_vector_option_string(cur: &mut Cursor<'_>) -> Result<String, VectorIndexDdlParseError> {
    cur.skip_ws();
    let quote = match cur.peek() {
        Some(quote @ ('"' | '\'')) => {
            cur.pos += 1;
            quote
        }
        _ => return Err(VectorIndexDdlParseError::Expected("quoted string".into())),
    };
    let start = cur.pos;
    while let Some(ch) = cur.peek() {
        if ch == quote {
            let value = std::str::from_utf8(&cur.bytes[start..cur.pos])
                .expect("string token is a UTF-8 substring")
                .to_owned();
            cur.pos += 1;
            return Ok(value);
        }
        cur.pos += 1;
    }
    Err(VectorIndexDdlParseError::Expected("closing quote".into()))
}

fn parse_constraint(query: &str) -> Result<ConstraintDdlStatement, ConstraintDdlParseError> {
    let mut cur = Cursor::new(query);
    cur.skip_ws();
    if cur.consume_ascii_ci("CREATE") {
        cur.expect_ascii_ci("CONSTRAINT")?;
        let constraint_name = cur.parse_ident()?;
        let if_not_exists = cur.try_consume_ascii_ci("IF NOT EXISTS");
        cur.expect_ascii_ci("FOR")?;
        let (var, label) = parse_constraint_vertex_pattern(&mut cur)?;
        cur.expect_ascii_ci("REQUIRE")?;
        let (required_var, property) = parse_constraint_property_ref(&mut cur)?;
        if required_var != var {
            return Err(ConstraintDdlParseError::VariableMismatch);
        }
        cur.expect_ascii_ci("IS")?;
        cur.expect_ascii_ci("UNIQUE")?;
        cur.try_consume(';');
        cur.skip_ws();
        if !cur.is_eof() {
            return Err(ConstraintDdlParseError::TrailingInput);
        }
        Ok(ConstraintDdlStatement::Create {
            constraint_name,
            if_not_exists,
            label,
            property,
        })
    } else if cur.consume_ascii_ci("DROP") {
        cur.expect_ascii_ci("CONSTRAINT")?;
        let constraint_name = cur.parse_ident()?;
        let if_exists = cur.try_consume_ascii_ci("IF EXISTS");
        cur.try_consume(';');
        cur.skip_ws();
        if !cur.is_eof() {
            return Err(ConstraintDdlParseError::TrailingInput);
        }
        Ok(ConstraintDdlStatement::Drop {
            constraint_name,
            if_exists,
        })
    } else {
        Err(ConstraintDdlParseError::Expected(
            "CREATE CONSTRAINT or DROP CONSTRAINT".into(),
        ))
    }
}

/// Parses `(var:Label)`. An edge pattern (`()-[..]-()`) is rejected as unsupported.
fn parse_constraint_vertex_pattern(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), ConstraintDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    if cur.peek() == Some(')') {
        return Err(ConstraintDdlParseError::EdgeConstraintUnsupported);
    }
    let var = cur.parse_ident()?;
    cur.expect(':')?;
    let label = cur.parse_ident()?;
    cur.skip_ws();
    cur.expect(')')?;
    Ok((var, label))
}

fn parse_constraint_property_ref(
    cur: &mut Cursor<'_>,
) -> Result<(String, String), ConstraintDdlParseError> {
    let var = cur.parse_ident()?;
    cur.expect('.')?;
    let property = cur.parse_ident()?;
    Ok((var, property))
}

fn parse_statement(cur: &mut Cursor<'_>) -> Result<IndexDdlStatement, IndexDdlParseError> {
    cur.skip_ws();
    if cur.consume_ascii_ci("CREATE") {
        cur.expect_ascii_ci("INDEX")?;
        let index_name = cur.parse_ident()?;
        cur.skip_ws();
        let if_not_exists = cur.try_consume_ascii_ci("IF NOT EXISTS");
        if if_not_exists {
            cur.skip_ws();
        }
        cur.expect_ascii_ci("FOR")?;
        let ForPattern {
            kind,
            label,
            edge_direction,
            owner,
        } = parse_for_pattern(cur)?;
        cur.skip_ws();
        cur.expect_ascii_ci("ON")?;
        let property = parse_on_property(cur, owner.as_deref())?;
        cur.skip_ws();
        cur.try_consume(';');
        Ok(IndexDdlStatement::Create {
            index_name,
            if_not_exists,
            target: IndexTarget {
                kind,
                label,
                property,
                edge_direction,
            },
        })
    } else if cur.consume_ascii_ci("DROP") {
        cur.expect_ascii_ci("INDEX")?;
        let index_name = cur.parse_ident()?;
        cur.skip_ws();
        let if_exists = cur.try_consume_ascii_ci("IF EXISTS");
        cur.skip_ws();
        cur.try_consume(';');
        Ok(IndexDdlStatement::Drop {
            index_name,
            if_exists,
        })
    } else {
        Err(IndexDdlParseError::Expected(
            "CREATE INDEX or DROP INDEX".into(),
        ))
    }
}

/// What a `FOR` pattern names.
struct ForPattern {
    kind: IndexedPropertyKind,
    label: String,
    edge_direction: Option<EdgeDirection>,
    /// The owner vertex variable of a per-vertex edge index; `ON` must lead with it.
    owner: Option<String>,
}

fn parse_for_pattern(cur: &mut Cursor<'_>) -> Result<ForPattern, IndexDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    if cur.peek() == Some(')') {
        cur.expect(')')?;
        let (label, direction) = parse_edge_after_source(cur)?;
        return Ok(ForPattern {
            kind: IndexedPropertyKind::Edge,
            label,
            edge_direction: Some(direction),
            owner: None,
        });
    }
    let var = cur.parse_ident()?;
    if cur.try_consume(')') {
        let (label, direction) = parse_edge_after_source(cur)?;
        if direction != EdgeDirection::PointingRight {
            return Err(IndexDdlParseError::PerVertexDirectionNotSupported);
        }
        return Ok(ForPattern {
            kind: IndexedPropertyKind::PerVertexEdge,
            label,
            edge_direction: Some(direction),
            owner: Some(var),
        });
    }
    cur.expect(':')?;
    let label = cur.parse_ident()?;
    cur.skip_ws();
    cur.expect(')')?;
    cur.skip_ws();
    if matches!(cur.peek(), Some('-' | '<' | '~')) {
        return Err(IndexDdlParseError::OwnerLabelNotSupported);
    }
    Ok(ForPattern {
        kind: IndexedPropertyKind::Vertex,
        label,
        edge_direction: None,
        owner: None,
    })
}

/// Parses `-[e:L]->()` (any bracket arrow form) after the source vertex's `)`.
fn parse_edge_after_source(
    cur: &mut Cursor<'_>,
) -> Result<(String, EdgeDirection), IndexDdlParseError> {
    cur.skip_ws();
    reject_slash_edge_pattern(cur)?;
    let (label, direction) = parse_for_edge_pattern(cur)?;
    cur.skip_ws();
    cur.expect('(')?;
    cur.skip_ws();
    cur.expect(')')?;
    Ok((label, direction))
}

/// Slash edge patterns (`-/L/->`, `~/L/~`, …) bind no edge variable; `ON (e.prop)` requires
/// bracket form.
fn reject_slash_edge_pattern(cur: &mut Cursor<'_>) -> Result<(), IndexDdlParseError> {
    let saved = cur.pos;
    cur.skip_ws();
    let slash = match cur.peek() {
        Some('-') => {
            cur.pos += 1;
            cur.skip_ws();
            cur.peek() == Some('/')
        }
        Some('~') => {
            cur.pos += 1;
            cur.skip_ws();
            cur.peek() == Some('/')
        }
        Some('<') => {
            cur.pos += 1;
            cur.skip_ws();
            match cur.peek() {
                Some('~' | '-') => {
                    cur.pos += 1;
                    cur.skip_ws();
                    cur.peek() == Some('/')
                }
                _ => false,
            }
        }
        _ => false,
    };
    cur.pos = saved;
    if slash {
        Err(IndexDdlParseError::SlashEdgePatternNotSupported)
    } else {
        Ok(())
    }
}

/// Parses the `[var:Label]` filler shared by every edge-pattern arrow form.
fn parse_bracket_label(cur: &mut Cursor<'_>) -> Result<String, IndexDdlParseError> {
    cur.expect('[')?;
    let label = parse_edge_pattern_filler(cur)?;
    cur.skip_ws();
    cur.expect(']')?;
    cur.skip_ws();
    Ok(label)
}

fn parse_for_edge_pattern(
    cur: &mut Cursor<'_>,
) -> Result<(String, EdgeDirection), IndexDdlParseError> {
    if cur.try_consume('<') {
        if cur.try_consume('~') {
            let label = parse_bracket_label(cur)?;
            cur.expect('~')?;
            return Ok((label, EdgeDirection::LeftOrUndirected));
        }
        cur.expect('-')?;
        let label = parse_bracket_label(cur)?;
        if cur.try_consume('-') {
            if cur.try_consume('>') {
                return Ok((label, EdgeDirection::LeftOrRight));
            }
            return Ok((label, EdgeDirection::PointingLeft));
        }
        return Err(IndexDdlParseError::Expected("]- or ]->".into()));
    }
    if cur.try_consume('~') {
        let label = parse_bracket_label(cur)?;
        cur.expect('~')?;
        if cur.try_consume('>') {
            return Ok((label, EdgeDirection::UndirectedOrRight));
        }
        return Ok((label, EdgeDirection::Undirected));
    }
    cur.expect('-')?;
    let label = parse_bracket_label(cur)?;
    if cur.try_consume('-') {
        if cur.try_consume('>') {
            return Ok((label, EdgeDirection::PointingRight));
        }
        return Ok((label, EdgeDirection::AnyDirection));
    }
    Err(IndexDdlParseError::Expected("edge closing token".into()))
}

fn parse_edge_pattern_filler(cur: &mut Cursor<'_>) -> Result<String, IndexDdlParseError> {
    let _var = cur.parse_ident()?;
    cur.expect(':')?;
    Ok(cur.parse_ident()?)
}

/// Parses `ON (<var>.<path>)`, or `ON (<owner>, <var>.<path>)` when `owner` is the owner
/// vertex variable of a per-vertex edge index.
fn parse_on_property(
    cur: &mut Cursor<'_>,
    owner: Option<&str>,
) -> Result<String, IndexDdlParseError> {
    cur.expect('(')?;
    cur.skip_ws();
    if let Some(owner) = owner {
        let lead = cur.parse_ident()?;
        if lead != owner || !cur.try_consume(',') {
            return Err(IndexDdlParseError::PerVertexOwnerMismatch);
        }
    }
    let _var = cur.parse_ident()?;
    cur.expect('.')?;
    let mut parts = vec![cur.parse_ident()?];
    while cur.try_consume('.') {
        parts.push(cur.parse_ident()?);
    }
    cur.skip_ws();
    cur.expect(')')?;
    Ok(parts.join("."))
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

struct CursorExpected(String);

impl From<CursorExpected> for IndexDdlParseError {
    fn from(error: CursorExpected) -> Self {
        Self::Expected(error.0)
    }
}

impl From<CursorExpected> for ConstraintDdlParseError {
    fn from(error: CursorExpected) -> Self {
        Self::Expected(error.0)
    }
}

impl From<CursorExpected> for VectorIndexDdlParseError {
    fn from(error: CursorExpected) -> Self {
        Self::Expected(error.0)
    }
}

impl From<CursorExpected> for TextIndexDdlParseError {
    fn from(error: CursorExpected) -> Self {
        Self::Expected(error.0)
    }
}

impl<'a> Cursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<char> {
        if self.is_eof() {
            None
        } else {
            Some(self.bytes[self.pos] as char)
        }
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn consume_ascii_ci(&mut self, word: &str) -> bool {
        self.skip_ws();
        let word_bytes = word.as_bytes();
        if self.bytes[self.pos..].len() < word_bytes.len() {
            return false;
        }
        for (i, b) in word_bytes.iter().enumerate() {
            if !self.bytes[self.pos + i].eq_ignore_ascii_case(b) {
                return false;
            }
        }
        let next = self.pos + word_bytes.len();
        if next < self.bytes.len() {
            let tail = self.bytes[next] as char;
            if tail.is_ascii_alphanumeric() || tail == '_' {
                return false;
            }
        }
        self.pos = next;
        true
    }

    fn try_consume_ascii_ci(&mut self, word: &str) -> bool {
        let saved = self.pos;
        self.skip_ws();
        if self.consume_ascii_ci(word) {
            true
        } else {
            self.pos = saved;
            false
        }
    }

    /// Consumes `words` in order, each after optional whitespace, or nothing when one is absent.
    fn try_consume_words(&mut self, words: &[&str]) -> bool {
        let saved = self.pos;
        if words.iter().all(|word| self.consume_ascii_ci(word)) {
            true
        } else {
            self.pos = saved;
            false
        }
    }

    fn expect_ascii_ci(&mut self, word: &str) -> Result<(), CursorExpected> {
        if self.consume_ascii_ci(word) {
            Ok(())
        } else {
            Err(CursorExpected(word.to_string()))
        }
    }

    fn expect(&mut self, ch: char) -> Result<(), CursorExpected> {
        self.skip_ws();
        if self.peek() == Some(ch) {
            self.pos += 1;
            Ok(())
        } else {
            Err(CursorExpected(ch.to_string()))
        }
    }

    fn try_consume(&mut self, ch: char) -> bool {
        self.skip_ws();
        if self.peek() == Some(ch) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// A run of ASCII digits, as written.
    fn parse_digits(&mut self) -> Result<String, CursorExpected> {
        self.skip_ws();
        let start = self.pos;
        while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
            self.pos += 1;
        }
        self.bytes
            .get(start..self.pos)
            .filter(|digits| !digits.is_empty())
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .map(str::to_owned)
            .ok_or_else(|| CursorExpected("a number".into()))
    }

    fn parse_ident(&mut self) -> Result<String, CursorExpected> {
        self.skip_ws();
        let start = self.pos;
        let first = self
            .peek()
            .ok_or_else(|| CursorExpected("identifier".into()))?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(CursorExpected("identifier".into()));
        }
        self.pos += 1;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| CursorExpected("identifier".into()))?;
        Ok(s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one(query: &str) -> IndexDdlStatement {
        let statements = try_parse(query).expect("index DDL").expect("parse");
        assert_eq!(statements.len(), 1, "expected one statement: {query}");
        statements.into_iter().next().expect("one statement")
    }

    #[test]
    fn parses_vertex_and_edge_create_index() {
        let IndexDdlStatement::Create {
            index_name,
            if_not_exists,
            target,
        } = parse_one("CREATE INDEX person_age FOR (n:Person) ON (n.age)")
        else {
            panic!("expected vertex index");
        };
        assert_eq!(index_name, "person_age");
        assert!(!if_not_exists);
        assert_eq!(target.kind, IndexedPropertyKind::Vertex);
        assert_eq!(target.label, "Person");
        assert_eq!(target.property, "age");

        let IndexDdlStatement::Create { target, .. } =
            parse_one("CREATE INDEX knows_weight FOR ()-[e:KNOWS]->() ON (e.weight)")
        else {
            panic!("expected edge index");
        };
        assert_eq!(target.kind, IndexedPropertyKind::Edge);
        assert_eq!(target.edge_direction, Some(EdgeDirection::PointingRight));
    }

    #[test]
    fn parses_per_vertex_edge_index() {
        let IndexDdlStatement::Create { target, .. } =
            parse_one("CREATE INDEX posts_by_time FOR (u)-[r:POSTED]->() ON (u, r.at)")
        else {
            panic!("expected per-vertex edge index");
        };
        assert_eq!(
            target,
            IndexTarget {
                kind: IndexedPropertyKind::PerVertexEdge,
                label: "POSTED".into(),
                property: "at".into(),
                edge_direction: Some(EdgeDirection::PointingRight),
            }
        );
    }

    #[test]
    fn rejects_per_vertex_edge_index_outside_v1() {
        let error = |query: &str| {
            try_parse(query)
                .expect("index DDL")
                .expect_err("rejected per-vertex form")
        };
        assert_eq!(
            error("CREATE INDEX p FOR (u)<-[r:POSTED]-() ON (u, r.at)"),
            IndexDdlParseError::PerVertexDirectionNotSupported
        );
        assert_eq!(
            error("CREATE INDEX p FOR (u)~[r:POSTED]~() ON (u, r.at)"),
            IndexDdlParseError::PerVertexDirectionNotSupported
        );
        assert_eq!(
            error("CREATE INDEX p FOR (u:User)-[r:POSTED]->() ON (u, r.at)"),
            IndexDdlParseError::OwnerLabelNotSupported
        );
        assert_eq!(
            error("CREATE INDEX p FOR (u)-[r:POSTED]->() ON (r.at)"),
            IndexDdlParseError::PerVertexOwnerMismatch
        );
        assert_eq!(
            error("CREATE INDEX p FOR (u)-[r:POSTED]->() ON (v, r.at)"),
            IndexDdlParseError::PerVertexOwnerMismatch
        );
        assert_eq!(
            error("CREATE INDEX p FOR (u)-/POSTED/->() ON (u, r.at)"),
            IndexDdlParseError::SlashEdgePatternNotSupported
        );
    }

    #[test]
    fn parses_next_chained_create_index_sequence_in_order() {
        let statements = try_parse(
            "CREATE INDEX a FOR (n:Person) ON (n.age)\nNEXT CREATE INDEX b FOR (n:Post) ON (n.demo_id);\nNEXT CREATE INDEX c FOR ()-[e:KNOWS]-() ON (e.weight)",
        )
        .expect("index DDL")
        .expect("parse");
        assert_eq!(statements.len(), 3);
        let names: Vec<_> = statements
            .iter()
            .map(|statement| match statement {
                IndexDdlStatement::Create { index_name, .. } => index_name.as_str(),
                IndexDdlStatement::Drop { .. } => panic!("expected creates"),
            })
            .collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        let IndexDdlStatement::Create { target, .. } = &statements[1] else {
            panic!("expected create");
        };
        assert_eq!(target.property, "demo_id");

        // A trailing semicolon after the final statement is tolerated, as in single-statement DDL.
        let statements = try_parse("CREATE INDEX a FOR (n:Person) ON (n.age);")
            .expect("index DDL")
            .expect("parse");
        assert_eq!(statements.len(), 1);
    }

    #[test]
    fn rejects_semicolon_without_next_and_malformed_chains() {
        // `;` is only a trailing terminator; NEXT is the only chain operator.
        assert_eq!(
            try_parse("CREATE INDEX a FOR (n:Person) ON (n.age); CREATE INDEX b FOR (n:Post) ON (n.demo_id)")
                .expect("index DDL")
                .expect_err("semicolon-only chain"),
            IndexDdlParseError::TrailingInput
        );
        // A dangling NEXT has no following statement.
        assert!(
            try_parse("CREATE INDEX a FOR (n:Person) ON (n.age) NEXT")
                .expect("index DDL")
                .is_err()
        );
    }

    #[test]
    fn preserves_all_bracket_edge_directions_and_if_not_exists() {
        let cases = [
            (
                "CREATE INDEX w FOR () <-[e:KNOWS]- () ON (e.weight)",
                EdgeDirection::PointingLeft,
            ),
            (
                "CREATE INDEX w FOR () <-[e:KNOWS]-> () ON (e.weight)",
                EdgeDirection::LeftOrRight,
            ),
            (
                "CREATE INDEX w FOR () ~[e:KNOWS]~ () ON (e.weight)",
                EdgeDirection::Undirected,
            ),
            (
                "CREATE INDEX w FOR () ~[e:KNOWS]~> () ON (e.weight)",
                EdgeDirection::UndirectedOrRight,
            ),
            (
                "CREATE INDEX w FOR () <~[e:KNOWS]~ () ON (e.weight)",
                EdgeDirection::LeftOrUndirected,
            ),
            (
                "CREATE INDEX w FOR ()-[e:KNOWS]-() ON (e.weight)",
                EdgeDirection::AnyDirection,
            ),
        ];
        for (ddl, direction) in cases {
            let IndexDdlStatement::Create { target, .. } = parse_one(ddl) else {
                panic!("expected edge index: {ddl}");
            };
            assert_eq!(target.edge_direction, Some(direction), "ddl: {ddl}");
        }
        let IndexDdlStatement::Create { if_not_exists, .. } =
            parse_one("CREATE INDEX w IF NOT EXISTS FOR (n:Person) ON (n.age)")
        else {
            panic!("expected IF NOT EXISTS");
        };
        assert!(if_not_exists);
    }

    #[test]
    fn preserves_nested_edge_property_and_rejects_slash_syntax() {
        let IndexDdlStatement::Create { target, .. } =
            parse_one("CREATE INDEX affinity FOR ()-[e:AFFINITY]-() ON (e.stats.score)")
        else {
            panic!("expected edge index");
        };
        assert_eq!(target.property, "stats.score");

        let Some(Err(error)) =
            try_parse("CREATE INDEX affinity FOR ()-/AFFINITY/->() ON (e.score)")
        else {
            panic!("expected slash syntax rejection");
        };
        assert_eq!(error, IndexDdlParseError::SlashEdgePatternNotSupported);
    }

    #[test]
    fn parses_drop_and_ignores_non_index_queries() {
        let IndexDdlStatement::Drop {
            index_name,
            if_exists,
        } = parse_one("DROP INDEX person_age IF EXISTS;")
        else {
            panic!("expected drop index");
        };
        assert_eq!(index_name, "person_age");
        assert!(if_exists);
        assert!(try_parse("MATCH (n) RETURN n").is_none());
    }

    #[test]
    fn accepts_leading_and_trailing_comments_without_changing_statement_shape() {
        let IndexDdlStatement::Create { target, .. } = parse_one(
            "// leading\n/* between */ CREATE INDEX person_age FOR (n:Person) ON (n.age) // trailing",
        ) else {
            panic!("expected commented index");
        };
        assert_eq!(target.kind, IndexedPropertyKind::Vertex);
        assert_eq!(target.label, "Person");
        assert_eq!(target.property, "age");

        let IndexDdlStatement::Create { index_name, .. } =
            parse_one("CREATE /* between */ INDEX person_age FOR (n:Person) ON (n.age)")
        else {
            panic!("expected comment between CREATE and INDEX");
        };
        assert_eq!(index_name, "person_age");
    }

    fn parse_vector_one(query: &str) -> VectorIndexDdlStatement {
        try_parse_vector(query)
            .expect("vector index DDL")
            .expect("parse")
    }

    #[test]
    fn parses_complete_neo4j_shaped_vector_index() {
        assert_eq!(
            parse_vector_one(
                r#"// leading comment
                   CREATE VECTOR INDEX document_embedding IF NOT EXISTS
                   FOR (d:Document)
                   ON d.embedding
                   OPTIONS {
                     DIMENSIONS: 768,
                     MeTrIc: "cosine",
                     encoding: "i8",
                     algorithm: "ivf_flat"
                   }; // trailing comment"#
            ),
            VectorIndexDdlStatement::Create {
                index_name: "document_embedding".into(),
                if_not_exists: true,
                target: VectorIndexTarget {
                    label: "Document".into(),
                    embedding_name: "embedding".into(),
                    dims: 768,
                    metric: VectorMetric::Cosine,
                    encoding: VectorEncoding::I8,
                    kind: VectorIndexKind::IvfFlat,
                    model: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
            }
        );
    }

    #[test]
    fn vector_index_recognition_accepts_trivia_between_header_and_optional_keywords() {
        let statement = parse_vector_one(
            r#"CREATE
               /* before vector */ VECTOR // before index
               INDEX document_embedding IF
               /* before not */ NOT -- before exists
               EXISTS FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 768, metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#,
        );
        let VectorIndexDdlStatement::Create {
            index_name,
            if_not_exists,
            ..
        } = statement
        else {
            panic!("expected CREATE vector statement: {statement:?}");
        };
        assert_eq!(index_name, "document_embedding");
        assert!(if_not_exists);
    }

    #[test]
    fn vector_index_recognition_requires_exact_keyword_boundaries() {
        assert!(try_parse_vector("MATCH (n) RETURN n").is_none());
        assert!(try_parse_vector("CREATE INDEX x FOR (n:N) ON (n.p)").is_none());
        assert!(try_parse_vector("CREATE VECTOR INDEXED x").is_none());
        assert!(try_parse_vector("DROP VECTOR INDEXED x").is_none());
    }

    #[test]
    fn vector_index_parses_drop_with_and_without_if_exists() {
        let parsed = try_parse_vector("DROP VECTOR INDEX docs IF EXISTS;").expect("vector DDL");
        assert_eq!(
            parsed.expect("parse"),
            VectorIndexDdlStatement::Drop {
                index_name: "docs".into(),
                if_exists: true,
            }
        );
        assert_eq!(
            try_parse_vector("drop vector index docs")
                .expect("vector DDL")
                .expect("parse"),
            VectorIndexDdlStatement::Drop {
                index_name: "docs".into(),
                if_exists: false,
            }
        );
    }

    #[test]
    fn vector_index_drop_rejects_trailing_garbage() {
        let trailing = try_parse_vector("DROP VECTOR INDEX docs EXTRA")
            .expect("recognized")
            .expect_err("trailing input");
        assert_eq!(trailing, VectorIndexDdlParseError::TrailingInput);
        let missing_name = try_parse_vector("DROP VECTOR INDEX")
            .expect("recognized")
            .expect_err("missing name");
        assert!(matches!(
            missing_name,
            VectorIndexDdlParseError::Expected(_)
        ));
    }

    #[test]
    fn vector_index_rejects_unterminated_block_comment() {
        assert_eq!(
            try_parse_vector("CREATE VECTOR INDEX document_embedding /* unterminated")
                .expect("vector index DDL")
                .expect_err("unterminated block comment"),
            VectorIndexDdlParseError::Expected("closing block comment".into())
        );
    }

    #[test]
    fn parses_neo4j_shaped_index_config_with_similarity_alias_and_single_quoted_values() {
        assert_eq!(
            parse_vector_one(
                r"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
                   OPTIONS { indexConfig: {
                     dimensions: 768,
                     similarity_function: 'cosine',
                     encoding: 'i8',
                     algorithm: 'ivf_flat'
                   } }"
            ),
            VectorIndexDdlStatement::Create {
                index_name: "document_embedding".into(),
                if_not_exists: false,
                target: VectorIndexTarget {
                    label: "Document".into(),
                    embedding_name: "embedding".into(),
                    dims: 768,
                    metric: VectorMetric::Cosine,
                    encoding: VectorEncoding::I8,
                    kind: VectorIndexKind::IvfFlat,
                    model: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
            }
        );
    }

    #[test]
    fn vector_index_late_interaction_needs_a_model_and_a_source() {
        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
               OPTIONS { model: "bekko-embedding-v1-a8m", late_interaction: "residual2_d64_c128", source: "body", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(target.late, Some(LateFormat::Residual2Dims64Cap128));
        assert_eq!(target.source.as_deref(), Some("body"));
        let error = |options: &str| {
            try_parse_vector(&format!(
                "CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding OPTIONS {{ {options}, metric: \"cosine\", encoding: \"i8\", algorithm: \"ivf_flat\" }}"
            ))
            .expect("recognized")
            .expect_err("rejected")
        };
        assert_eq!(
            error(r#"dimensions: 384, late_interaction: "residual2_d64_c128", source: "body""#),
            VectorIndexDdlParseError::MissingOption(
                "model (late_interaction needs the model that embeds the token vectors)".into()
            )
        );
        assert_eq!(
            error(r#"model: "bekko-embedding-v1-a8m", late_interaction: "residual2_d64_c128""#),
            VectorIndexDdlParseError::MissingOption(
                "source (late_interaction needs the text property RERANK ... ON reads)".into()
            )
        );
        assert_eq!(
            error(r#"dimensions: 384, source: "body""#),
            VectorIndexDdlParseError::MissingOption(
                "model (source names the text property the model embeds)".into()
            )
        );
        assert_eq!(
            error(r#"model: "bekko-embedding-v1-a8m", source: "d.body""#),
            VectorIndexDdlParseError::InvalidOptionValue {
                option: "source".into(),
                value: "d.body".into(),
            }
        );
        assert_eq!(
            error(r#"model: "bekko-embedding-v1-a8m", late_interaction: "int8", source: "body""#),
            VectorIndexDdlParseError::InvalidOptionValue {
                option: "late_interaction".into(),
                value: "int8".into(),
            }
        );
        // A text index without token vectors may still name its source.
        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
               OPTIONS { model: "bekko-embedding-v1-a8m", source: "本文", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(
            (target.late, target.source.as_deref()),
            (None, Some("本文"))
        );
    }

    #[test]
    fn vector_index_model_fixes_or_checks_dimensions() {
        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
               OPTIONS { model: "bekko-embedding-v1-a8m", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(target.dims, 384);
        assert_eq!(target.model, Some(EmbeddingModelId::BekkoEmbeddingV1A8m));

        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 384, model: 'bekko-embedding-v1-a8m', metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(target.dims, 384);

        assert_eq!(
            try_parse_vector(
                r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
                   OPTIONS { dimensions: 768, model: "bekko-embedding-v1-a8m", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#
            )
            .expect("recognized")
            .expect_err("mismatch"),
            VectorIndexDdlParseError::ModelDimensionsMismatch {
                model: EmbeddingModelId::BekkoEmbeddingV1A8m,
                dims: 768,
            }
        );
        assert_eq!(
            try_parse_vector(
                r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
                   OPTIONS { model: "e5-small", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#
            )
            .expect("recognized")
            .expect_err("unknown model"),
            VectorIndexDdlParseError::InvalidOptionValue {
                option: "model".into(),
                value: "e5-small".into(),
            }
        );
        assert_eq!(
            try_parse_vector(
                r#"CREATE VECTOR INDEX doc_text FOR (d:Document) ON d.embedding
                   OPTIONS { model: "bekko-embedding-v1-a8m", model: "bekko-embedding-v1-a8m", metric: "cosine", encoding: "i8", algorithm: "ivf_flat" }"#
            )
            .expect("recognized")
            .expect_err("duplicate"),
            VectorIndexDdlParseError::DuplicateOption("model".into())
        );
    }

    #[test]
    fn vector_index_stores_expand_weights_and_defaults_the_rest() {
        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 4, metric: "cosine", encoding: "f32", algorithm: "ivf_flat",
                         expand_pagerank: 0.25 }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(
            target.search_weights.expand().pagerank,
            ExpandWeight::new(0.25).unwrap()
        );
        assert_eq!(
            target.search_weights.expand().adjacent,
            SearchWeights::default().expand().adjacent
        );

        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 4, metric: "cosine", encoding: "f32", algorithm: "ivf_flat",
                         expand_pagerank: 5, expand_adjacent: 0 }"#,
        ) else {
            panic!("expected CREATE");
        };
        assert_eq!(
            target.search_weights.expand().pagerank,
            ExpandWeight::new(5.0).unwrap()
        );
        assert_eq!(
            target.search_weights.expand().adjacent,
            ExpandWeight::new(0.0).unwrap()
        );

        for bad in ["-1", "'x'", "1e999"] {
            assert!(
                try_parse_vector(&format!(
                    r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
                       OPTIONS {{ dimensions: 4, metric: "cosine", encoding: "f32",
                                  algorithm: "ivf_flat", expand_pagerank: {bad} }}"#
                ))
                .expect("recognized")
                .is_err(),
                "{bad} is not a weight"
            );
        }
        assert_eq!(
            try_parse_vector(
                r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
                   OPTIONS { dimensions: 4, metric: "cosine", encoding: "f32", algorithm: "ivf_flat",
                             expand_adjacent: 1, expand_adjacent: 1 }"#
            )
            .expect("recognized")
            .expect_err("duplicate"),
            VectorIndexDdlParseError::DuplicateOption("expand_adjacent".into())
        );
    }

    #[test]
    fn vector_index_stores_rerank_and_hybrid_weights() {
        let VectorIndexDdlStatement::Create { target, .. } = parse_vector_one(
            r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 4, metric: "cosine", encoding: "f32", algorithm: "ivf_flat",
                         hybrid_text_weight: 0.2, rerank_weight: 0.65, rerank_passages: 3 }"#,
        ) else {
            panic!("expected CREATE");
        };
        let weights = target.search_weights;
        assert_eq!(weights.text_share(), TextShare::new(0.2).unwrap());
        assert_eq!(weights.rerank_weight(), RerankWeight::new(0.65).unwrap());
        assert_eq!(weights.rerank_passages(), RerankPassages::new(3).unwrap());
        assert_eq!(weights.expand(), SearchWeights::default().expand());

        for bad in [
            "hybrid_text_weight: 0",
            "hybrid_text_weight: 1",
            "rerank_weight: 1.5",
            "rerank_passages: 0",
            "rerank_passages: 5",
            "rerank_passages: 1.5",
        ] {
            assert!(
                matches!(
                    try_parse_vector(&format!(
                        r#"CREATE VECTOR INDEX doc FOR (d:Document) ON d.embedding
                           OPTIONS {{ dimensions: 4, metric: "cosine", encoding: "f32",
                                      algorithm: "ivf_flat", {bad} }}"#
                    ))
                    .expect("recognized"),
                    Err(VectorIndexDdlParseError::InvalidOptionValue { .. })
                ),
                "{bad} is out of range"
            );
        }
    }

    #[test]
    fn alter_statement_round_trips_through_the_parser() {
        let patch = SearchWeightsPatch {
            text_share: TextShare::new(0.15),
            rerank_weight: RerankWeight::new(1.0),
            rerank_passages: RerankPassages::new(3),
            expand_pagerank: ExpandWeight::new(0.05),
            expand_adjacent: ExpandWeight::new(0.0),
        };
        let note = TuningNote::new(150, "ndcg@10");
        let statement =
            alter_vector_index_statement("doc", &patch, note.as_ref()).expect("a statement");
        assert_eq!(
            parse_vector_one(&statement),
            VectorIndexDdlStatement::Alter {
                index_name: "doc".into(),
                weights: patch,
                tuned: note.clone(),
            }
        );
        let hand = alter_vector_index_statement("doc", &patch, None).expect("a statement");
        assert!(matches!(
            parse_vector_one(&hand),
            VectorIndexDdlStatement::Alter { tuned: None, .. }
        ));
        assert_eq!(
            alter_vector_index_statement("doc", &SearchWeightsPatch::default(), note.as_ref()),
            None
        );
    }

    #[test]
    fn a_tuning_note_needs_both_keys_and_only_alter_takes_it() {
        let alter = |options: &str| {
            try_parse_vector(&format!(
                "ALTER VECTOR INDEX doc SET OPTIONS {{ {options} }}"
            ))
            .expect("recognized")
        };
        assert_eq!(
            alter("rerank_weight: 0.6, tuned_questions: 120").expect_err("half a note"),
            VectorIndexDdlParseError::MissingOption("tuned_metric".into())
        );
        assert_eq!(
            alter("rerank_weight: 0.6, tuned_metric: 'mrr@10'").expect_err("half a note"),
            VectorIndexDdlParseError::MissingOption("tuned_questions".into())
        );
        assert!(alter("rerank_weight: 0.6, tuned_questions: 0, tuned_metric: 'x'").is_err());
        assert!(
            alter("tuned_questions: 5, tuned_metric: 'x'").is_err(),
            "no weight"
        );
        assert_eq!(
            try_parse_vector(
                "CREATE VECTOR INDEX v FOR (d:Doc) ON d.e OPTIONS { dimensions: 4, metric: 'cosine', \
                 encoding: 'f32', algorithm: 'ivf_flat', tuned_questions: 3, tuned_metric: 'x' }"
            )
            .expect("recognized")
            .expect_err("CREATE takes no note"),
            VectorIndexDdlParseError::AlterOnlyOption("tuned_questions".into())
        );
    }

    #[test]
    fn alter_vector_index_sets_only_search_weights() {
        assert_eq!(
            parse_vector_one(
                "ALTER VECTOR INDEX doc SET OPTIONS { hybrid_text_weight: 0.25, expand_pagerank: 0.2 };",
            ),
            VectorIndexDdlStatement::Alter {
                index_name: "doc".into(),
                weights: SearchWeightsPatch {
                    text_share: TextShare::new(0.25),
                    expand_pagerank: ExpandWeight::new(0.2),
                    ..SearchWeightsPatch::default()
                },
                tuned: None,
            }
        );
        assert_eq!(
            try_parse_vector(
                r#"ALTER VECTOR INDEX doc SET OPTIONS { model: "bekko-embedding-v1-a8m" }"#
            )
            .expect("recognized")
            .expect_err("fixed"),
            VectorIndexDdlParseError::FixedOption("model".into())
        );
        assert_eq!(
            try_parse_vector(
                "ALTER VECTOR INDEX doc SET OPTIONS { dimensions: 8, rerank_weight: 0.4 }"
            )
            .expect("recognized")
            .expect_err("fixed"),
            VectorIndexDdlParseError::FixedOption("dimensions".into())
        );
        assert!(
            try_parse_vector("ALTER VECTOR INDEX doc SET OPTIONS { }")
                .expect("recognized")
                .is_err()
        );
        assert!(
            try_parse_vector("ALTER VECTOR INDEX doc SET OPTIONS { rerank_weight: 0.4 } extra")
                .expect("recognized")
                .is_err()
        );
        assert!(try_parse_vector("ALTER TABLE doc").is_none());
    }

    #[test]
    fn vector_index_rejects_metric_alias_conflicts() {
        assert_eq!(
            try_parse_vector(
                r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
                   OPTIONS { indexConfig: {
                     dimensions: 768,
                     metric: "cosine",
                     similarity_function: "cosine",
                     encoding: "i8",
                     algorithm: "ivf_flat"
                   } }"#
            )
            .expect("vector index DDL")
            .expect_err("metric alias conflict"),
            VectorIndexDdlParseError::DuplicateOption("similarity_function".into())
        );
    }

    #[test]
    fn vector_index_comment_stripping_preserves_single_quoted_values() {
        assert_eq!(
            try_parse_vector(
                r"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
                   OPTIONS {
                     dimensions: 768,
                     metric: 'not--valid',
                     encoding: 'i8',
                     algorithm: 'ivf_flat'
                   }"
            )
            .expect("vector index DDL")
            .expect_err("invalid metric"),
            VectorIndexDdlParseError::InvalidOptionValue {
                option: "metric".into(),
                value: "not--valid".into(),
            }
        );
    }

    #[test]
    fn vector_index_requires_exact_vertex_shape_and_all_options() {
        let missing_option = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 768, metric: "l2_squared", encoding: "f32" }"#,
        )
        .expect("vector index DDL")
        .expect_err("missing algorithm");
        assert_eq!(
            missing_option,
            VectorIndexDdlParseError::MissingOption("algorithm".into())
        );

        let edge_pattern = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR ()-[e:REL]->() ON e.embedding
               OPTIONS { dimensions: 768, metric: "l2_squared", encoding: "f32", algorithm: "ivf_flat" }"#,
        )
        .expect("vector index DDL")
        .expect_err("edge pattern");
        assert_eq!(
            edge_pattern,
            VectorIndexDdlParseError::EdgePatternUnsupported
        );

        let variable_mismatch = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON e.embedding
               OPTIONS { dimensions: 768, metric: "l2_squared", encoding: "f32", algorithm: "ivf_flat" }"#,
        )
        .expect("vector index DDL")
        .expect_err("variable mismatch");
        assert_eq!(
            variable_mismatch,
            VectorIndexDdlParseError::VariableMismatch
        );
    }

    #[test]
    fn vector_index_rejects_invalid_or_duplicated_options() {
        let duplicate = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 768, dimensions: 512, metric: "l2_squared", encoding: "f32", algorithm: "ivf_flat" }"#,
        )
        .expect("vector index DDL")
        .expect_err("duplicate dimensions");
        assert_eq!(
            duplicate,
            VectorIndexDdlParseError::DuplicateOption("dimensions".into())
        );

        let unknown = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 768, metric: "l2_squared", encoding: "f32", algorithm: "ivf_flat", nlist: 1 }"#,
        )
        .expect("vector index DDL")
        .expect_err("unknown option");
        assert_eq!(
            unknown,
            VectorIndexDdlParseError::UnsupportedOption("nlist".into())
        );

        let invalid_dimensions = try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 0, metric: "l2_squared", encoding: "f32", algorithm: "ivf_flat" }"#,
        )
        .expect("vector index DDL")
        .expect_err("zero dimensions");
        assert_eq!(
            invalid_dimensions,
            VectorIndexDdlParseError::InvalidDimensions
        );
    }

    fn parse_constraint_ok(query: &str) -> ConstraintDdlStatement {
        try_parse_constraint(query)
            .expect("constraint DDL")
            .expect("parse")
    }

    #[test]
    fn parses_create_constraint_with_and_without_if_not_exists() {
        assert_eq!(
            parse_constraint_ok(
                "CREATE CONSTRAINT user_email IF NOT EXISTS FOR (n:User) REQUIRE n.email IS UNIQUE;"
            ),
            ConstraintDdlStatement::Create {
                constraint_name: "user_email".into(),
                if_not_exists: true,
                label: "User".into(),
                property: "email".into(),
            }
        );
        assert_eq!(
            parse_constraint_ok("CREATE CONSTRAINT c FOR (u:Account) REQUIRE u.handle IS UNIQUE"),
            ConstraintDdlStatement::Create {
                constraint_name: "c".into(),
                if_not_exists: false,
                label: "Account".into(),
                property: "handle".into(),
            }
        );
    }

    #[test]
    fn parses_drop_constraint_with_and_without_if_exists() {
        assert_eq!(
            parse_constraint_ok("DROP CONSTRAINT user_email IF EXISTS"),
            ConstraintDdlStatement::Drop {
                constraint_name: "user_email".into(),
                if_exists: true,
            }
        );
        assert_eq!(
            parse_constraint_ok("DROP CONSTRAINT user_email;"),
            ConstraintDdlStatement::Drop {
                constraint_name: "user_email".into(),
                if_exists: false,
            }
        );
    }

    #[test]
    fn constraint_rejects_edge_pattern_and_variable_mismatch() {
        let edge_error = try_parse_constraint(
            "CREATE CONSTRAINT c FOR ()-[r:KNOWS]-() REQUIRE r.weight IS UNIQUE",
        )
        .expect("constraint DDL")
        .expect_err("edge constraint");
        assert_eq!(
            edge_error,
            ConstraintDdlParseError::EdgeConstraintUnsupported
        );

        let mismatch_error =
            try_parse_constraint("CREATE CONSTRAINT c FOR (n:User) REQUIRE m.email IS UNIQUE")
                .expect("constraint DDL")
                .expect_err("variable mismatch");
        assert_eq!(mismatch_error, ConstraintDdlParseError::VariableMismatch);
    }

    #[test]
    fn constraint_rejects_trailing_input_and_incomplete_syntax() {
        let trailing_error = try_parse_constraint(
            "CREATE CONSTRAINT c FOR (n:User) REQUIRE n.email IS UNIQUE trailing",
        )
        .expect("constraint DDL")
        .expect_err("trailing input");
        assert_eq!(trailing_error, ConstraintDdlParseError::TrailingInput);

        let syntax_error =
            try_parse_constraint("CREATE CONSTRAINT c FOR (n:User) REQUIRE n.email IS")
                .expect("constraint DDL")
                .expect_err("missing UNIQUE");
        assert_eq!(
            syntax_error,
            ConstraintDdlParseError::Expected("UNIQUE".into())
        );
    }

    #[test]
    fn constraint_recognition_stays_separate_from_index_ddl() {
        assert!(try_parse_constraint("MATCH (n) RETURN n").is_none());
        assert!(try_parse_constraint("CREATE INDEX x FOR (n:N) ON (n.p)").is_none());
        assert!(try_parse("CREATE CONSTRAINT c FOR (n:N) REQUIRE n.p IS UNIQUE").is_none());
        assert!(
            try_parse_constraint("CREATE CONSTRAINT c FOR (n:N) REQUIRE n.p IS UNIQUE").is_some()
        );
    }

    #[test]
    fn constraint_does_not_accept_index_comment_or_next_extensions() {
        assert!(
            try_parse_constraint("// leading\nCREATE CONSTRAINT c FOR (n:N) REQUIRE n.p IS UNIQUE")
                .is_none()
        );

        assert!(
            try_parse_constraint(
                "CREATE /* between */ CONSTRAINT c FOR (n:N) REQUIRE n.p IS UNIQUE"
            )
            .is_none()
        );

        let next_error = try_parse_constraint(
            "CREATE CONSTRAINT c FOR (n:N) REQUIRE n.p IS UNIQUE NEXT DROP CONSTRAINT c",
        )
        .expect("constraint DDL")
        .expect_err("NEXT is index-only");
        assert_eq!(next_error, ConstraintDdlParseError::TrailingInput);
    }

    #[test]
    fn text_ddl_parses_for_on_target_and_rejects_other_statements() {
        let parsed =
            try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio);").expect("text DDL");
        assert_eq!(
            parsed.expect("parse"),
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: None,
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Case-insensitive keywords, optional semicolon.
        assert!(try_parse_text("create text index docs for (v:person) on (v.bio)").is_some());
        // Other vendor DDL and plain GQL are not text DDL.
        assert!(try_parse_text("CREATE INDEX x FOR (n:N) ON (n.p)").is_none());
        assert!(try_parse_text("DROP INDEX x IF EXISTS").is_none());
        assert!(try_parse_text("CREATE VECTOR INDEX v FOR (n:N) ON (n.e)").is_none());
        assert!(try_parse_text("MATCH (n) RETURN n").is_none());
        // Keyword boundaries: a longer identifier is not the TEXT INDEX header.
        assert!(try_parse_text("CREATE TEXT INDEXED x FOR (n:N) ON (n.p)").is_none());
        // Trailing junk rejects.
        let trailing =
            try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) DROP TEXT INDEX x")
                .expect("recognized")
                .expect_err("trailing input");
        assert_eq!(trailing, TextIndexDdlParseError::TrailingInput);
    }

    #[test]
    fn text_ddl_parses_if_not_exists_between_name_and_for() {
        let parsed =
            try_parse_text("CREATE TEXT INDEX docs IF NOT EXISTS FOR (v:Person) ON (v.bio);")
                .expect("text DDL")
                .expect("parse");
        assert_eq!(
            parsed,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: true,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: None,
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
    }

    // -- ANALYZER clause (plan 0331) ---------------------------------------------------------

    #[test]
    fn text_ddl_parses_analyzer_clause_after_on_group() {
        let parsed =
            try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER japanese;")
                .expect("text DDL")
                .expect("parse");
        assert_eq!(
            parsed,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: Some("japanese".into()),
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Case-insensitive keyword; case-preserving identifier (admission resolves it).
        let lowered = try_parse_text(
            "create text index docs for (v:person) on (v.bio) analyzer UNICODE_BIGRAM",
        )
        .expect("text DDL")
        .expect("parse");
        assert_eq!(
            lowered,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "person".into(),
                property: "bio".into(),
                analyzer: Some("UNICODE_BIGRAM".into()),
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Plan 0332: the composite's DDL identifier parses like any other name
        // (admission maps `multilingual` → id 0); the default (absent clause) is
        // also id 0.
        let composite = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER multilingual",
        )
        .expect("text DDL")
        .expect("parse");
        assert_eq!(
            composite,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: Some("multilingual".into()),
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Plan 0341: the Korean DDL identifier parses like any other name
        // (admission maps `korean` → id 3).
        let korean =
            try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER korean")
                .expect("text DDL")
                .expect("parse");
        assert_eq!(
            korean,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: Some("korean".into()),
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
    }

    #[test]
    fn text_ddl_analyzer_clause_shape_is_fail_closed() {
        // Numeric ids are never part of the clause: a number is not an identifier token.
        let numeric = try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER 2")
            .expect("text DDL")
            .expect_err("numeric analyzer id");
        assert!(matches!(numeric, TextIndexDdlParseError::Expected(_)));
        // Trailing input after the clause still rejects.
        let trailing = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER japanese EXTRA",
        )
        .expect("recognized")
        .expect_err("trailing input");
        assert_eq!(trailing, TextIndexDdlParseError::TrailingInput);
    }

    #[test]
    fn text_ddl_parses_drop_with_and_without_if_exists() {
        let parsed = try_parse_text("DROP TEXT INDEX docs IF EXISTS;").expect("text DDL");
        assert_eq!(
            parsed.expect("parse"),
            TextIndexDdlStatement::Drop {
                index_name: "docs".into(),
                if_exists: true,
            }
        );
        assert_eq!(
            try_parse_text("drop text index docs")
                .expect("text DDL")
                .expect("parse"),
            TextIndexDdlStatement::Drop {
                index_name: "docs".into(),
                if_exists: false,
            }
        );
    }

    #[test]
    fn text_ddl_rejects_variable_mismatch_and_edge_patterns() {
        let mismatch = try_parse_text("CREATE TEXT INDEX docs FOR (n:Person) ON (m.bio)")
            .expect("text DDL")
            .expect_err("variable mismatch");
        assert_eq!(mismatch, TextIndexDdlParseError::VariableMismatch);

        let edge = try_parse_text("CREATE TEXT INDEX docs FOR ()-[r:KNOWS]->() ON (r.weight)")
            .expect("text DDL")
            .expect_err("edge pattern");
        assert_eq!(edge, TextIndexDdlParseError::EdgePatternUnsupported);
    }

    // -- WITH DICTIONARY clause (plan 0343) --------------------------------------------------

    /// Chinese is a kind of the composite, like Thai.
    #[test]
    fn text_ddl_parses_a_chinese_dictionary() {
        let chinese = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) ANALYZER multilingual WITH DICTIONARY chinese",
        )
        .expect("text DDL")
        .expect("parse");
        assert!(matches!(
            chinese,
            TextIndexDdlStatement::Create { ref dictionaries, .. } if dictionaries == &["chinese"]
        ));
    }

    #[test]
    fn text_ddl_parses_with_dictionary_matrix() {
        // Absent clause = empty (the default: no dictionary).
        let no_clause =
            try_parse_text("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER japanese")
                .expect("text DDL")
                .expect("parse");
        assert_eq!(
            no_clause,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: Some("japanese".into()),
                dictionaries: Vec::new(),
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Single kind.
        let single = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER japanese WITH DICTIONARY japanese;",
        )
        .expect("text DDL")
        .expect("parse");
        assert_eq!(
            single,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "Person".into(),
                property: "bio".into(),
                analyzer: Some("japanese".into()),
                dictionaries: vec!["japanese".to_string()],
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Multi-kind keeps order of appearance; keywords case-insensitive, kinds
        // lowercase-normalized.
        let multi = try_parse_text(
            "create text index docs for (v:person) on (v.bio) analyzer multilingual with dictionary KOREAN, japanese",
        )
        .expect("text DDL")
        .expect("parse");
        assert_eq!(
            multi,
            TextIndexDdlStatement::Create {
                index_name: "docs".into(),
                if_not_exists: false,
                label: "person".into(),
                property: "bio".into(),
                analyzer: Some("multilingual".into()),
                dictionaries: vec!["korean".to_string(), "japanese".to_string()],
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                positions: TextPositions::Omitted,
                document_limit: TextDocumentLimit::MAX,
            }
        );
        // Thai is a kind of the composite.
        let thai = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER multilingual WITH DICTIONARY Thai",
        )
        .expect("text DDL")
        .expect("parse");
        assert!(matches!(
            thai,
            TextIndexDdlStatement::Create { ref dictionaries, .. } if dictionaries == &["thai"]
        ));
        // Unknown kind => parse error (closed set).
        let unknown = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER multilingual WITH DICTIONARY lao",
        )
        .expect("text DDL")
        .expect_err("unknown kind");
        assert_eq!(
            unknown,
            TextIndexDdlParseError::UnknownDictionaryKind("lao".into())
        );
        // Duplicates rejected (case-insensitively: normalization precedes the check).
        let dup = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER multilingual WITH DICTIONARY japanese, JAPANESE",
        )
        .expect("text DDL")
        .expect_err("duplicate kind");
        assert_eq!(
            dup,
            TextIndexDdlParseError::DuplicateDictionaryKind("japanese".into())
        );
        // STRICT: bare WITH DICTIONARY without ANALYZER is a parse error.
        let bare = try_parse_text(
            "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) WITH DICTIONARY japanese",
        )
        .expect("text DDL")
        .expect_err("bare WITH DICTIONARY");
        assert_eq!(
            bare,
            TextIndexDdlParseError::DictionaryClauseWithoutAnalyzer
        );
    }

    #[test]
    fn text_ddl_parses_with_positions_last() {
        let positions = |query: &str| match try_parse_text(query).expect("text DDL") {
            Ok(TextIndexDdlStatement::Create {
                positions,
                dictionaries,
                ..
            }) => Ok((positions, dictionaries)),
            Ok(other) => panic!("not a create: {other:?}"),
            Err(error) => Err(error),
        };
        assert_eq!(
            positions("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) WITH POSITIONS"),
            Ok((TextPositions::Kept, Vec::new()))
        );
        assert_eq!(
            positions(
                "create text index docs for (v:Person) on (v.bio) analyzer multilingual\n  with\tdictionary japanese with positions;"
            ),
            Ok((TextPositions::Kept, vec!["japanese".to_string()]))
        );
        assert_eq!(
            positions("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER koine"),
            Ok((TextPositions::Omitted, Vec::new()))
        );
        assert_eq!(
            positions("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) WITH OFFSETS"),
            Err(TextIndexDdlParseError::Expected("POSITIONS".into()))
        );
        assert_eq!(
            positions(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) ANALYZER koine WITH POSITIONS WITH DICTIONARY japanese"
            ),
            Err(TextIndexDdlParseError::TrailingInput)
        );
    }

    #[test]
    fn text_ddl_parses_a_language_before_positions() {
        let language = |query: &str| match try_parse_text(query).expect("text DDL") {
            Ok(TextIndexDdlStatement::Create {
                language,
                positions,
                ..
            }) => Ok((language, positions)),
            Ok(other) => panic!("not a create: {other:?}"),
            Err(error) => Err(error),
        };
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE English"),
            Ok((TextLanguage::English, TextPositions::Omitted))
        );
        assert_eq!(
            language(
                "create text index docs for (v:Person) on (v.bio) analyzer multilingual with dictionary japanese language german with positions"
            ),
            Ok((TextLanguage::German, TextPositions::Kept))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) LANGUAGE indonesian"),
            Ok((TextLanguage::Indonesian, TextPositions::Omitted))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) LANGUAGE Polish"),
            Ok((TextLanguage::Polish, TextPositions::Omitted))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) LANGUAGE croatian"),
            Ok((TextLanguage::Croatian, TextPositions::Omitted))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) LANGUAGE slovak"),
            Ok((TextLanguage::Slovak, TextPositions::Omitted))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Page) ON (v.body) LANGUAGE hebrew"),
            Ok((TextLanguage::Hebrew, TextPositions::Omitted))
        );
        assert_eq!(
            language("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE klingon"),
            Err(TextIndexDdlParseError::UnknownLanguage("klingon".into()))
        );
        assert_eq!(
            language(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) WITH POSITIONS LANGUAGE english"
            ),
            Err(TextIndexDdlParseError::TrailingInput)
        );
    }

    #[test]
    fn text_ddl_parses_a_document_limit_last() {
        let limit = |query: &str| match try_parse_text(query).expect("text DDL") {
            Ok(TextIndexDdlStatement::Create {
                document_limit,
                positions,
                ..
            }) => Ok((document_limit.bytes(), positions)),
            Ok(other) => panic!("not a create: {other:?}"),
            Err(error) => Err(error),
        };
        assert_eq!(
            limit("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio)"),
            Ok((TextDocumentLimit::MAX.bytes(), TextPositions::Omitted))
        );
        assert_eq!(
            limit(
                "create text index docs for (v:Person) on (v.bio) with positions max document bytes 65536;"
            ),
            Ok((65_536, TextPositions::Kept))
        );
        assert_eq!(
            limit("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) MAX DOCUMENT BYTES 0"),
            Err(TextIndexDdlParseError::DocumentLimitOutOfRange("0".into()))
        );
        let over = (TextDocumentLimit::MAX.bytes() + 1).to_string();
        assert_eq!(
            limit(&format!(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) MAX DOCUMENT BYTES {over}"
            )),
            Err(TextIndexDdlParseError::DocumentLimitOutOfRange(over))
        );
        assert_eq!(
            limit("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) MAX DOCUMENT BYTES lots"),
            Err(TextIndexDdlParseError::Expected("a number".into()))
        );
        // Positions come before the limit.
        assert_eq!(
            limit(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) MAX DOCUMENT BYTES 10 WITH POSITIONS"
            ),
            Err(TextIndexDdlParseError::TrailingInput)
        );
    }

    #[test]
    fn text_ddl_parses_stop_words_after_a_language() {
        let options = |query: &str| match try_parse_text(query).expect("text DDL") {
            Ok(TextIndexDdlStatement::Create {
                language,
                stop_words,
                positions,
                ..
            }) => Ok((language, stop_words, positions)),
            Ok(other) => panic!("not a create: {other:?}"),
            Err(error) => Err(error),
        };
        assert_eq!(
            options(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE english WITHOUT STOP WORDS"
            ),
            Ok((
                TextLanguage::English,
                TextStopWords::Dropped,
                TextPositions::Omitted
            ))
        );
        assert_eq!(
            options(
                "create text index docs for (v:Person) on (v.bio) language german without stop words with positions"
            ),
            Ok((
                TextLanguage::German,
                TextStopWords::Dropped,
                TextPositions::Kept
            ))
        );
        assert_eq!(
            options("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE english"),
            Ok((
                TextLanguage::English,
                TextStopWords::Kept,
                TextPositions::Omitted
            ))
        );
        // Without a language there is no list to drop.
        assert_eq!(
            options("CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) WITHOUT STOP WORDS"),
            Err(TextIndexDdlParseError::TrailingInput)
        );
        assert_eq!(
            options(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE english WITHOUT POSITIONS"
            ),
            Err(TextIndexDdlParseError::Expected("STOP".into()))
        );
        // A language without a stop list has nothing to drop.
        assert_eq!(
            options(
                "CREATE TEXT INDEX docs FOR (v:Person) ON (v.bio) LANGUAGE polish WITHOUT STOP WORDS"
            ),
            Err(TextIndexDdlParseError::NoStopWords("polish".into()))
        );
    }
}
