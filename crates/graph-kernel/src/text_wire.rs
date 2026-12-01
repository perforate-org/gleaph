//! Shared wire facts for the TEXT index canister.
//!
//! The text canister and the Router both speak these values: `admin_flush` returns
//! [`FlushReport`], `search_candidates` admits at most [`MAX_CANDIDATE_KEYS`] keys, and every hit's
//! score is fixed point with [`TEXT_SCORE_FRACTION_BITS`] fractional bits. They live here so the
//! two sides cannot drift.

use candid::CandidType;
use serde::{Deserialize, Serialize};

/// Upper bound on distinct candidate keys per `search_candidates` call.
///
/// The Router's prefix cap funnels at most this many TEXT keys into one call; larger sets are
/// rejected before any posting work.
pub const MAX_CANDIDATE_KEYS: usize = 256;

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

#[cfg(test)]
mod tests {
    use super::FlushReport;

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
