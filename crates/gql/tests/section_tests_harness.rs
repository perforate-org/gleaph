#![expect(
    clippy::doc_link_with_quotes,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::match_same_arms,
        clippy::unwrap_used,
        clippy::wildcard_enum_match_arm,
        missing_docs,
        unreachable_pub,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

mod section_tests;
