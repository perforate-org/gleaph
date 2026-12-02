#![cfg_attr(
    test,
    expect(
        clippy::doc_link_with_quotes,
        clippy::doc_markdown,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::match_same_arms,
        clippy::match_wildcard_for_single_variants,
        clippy::unwrap_used,
        clippy::wildcard_enum_match_arm,
        missing_docs,
        unreachable_pub,
        unused_qualifications,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

mod section_tests;
