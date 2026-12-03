#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![expect(
    clippy::doc_link_with_quotes,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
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
