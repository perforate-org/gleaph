//! Iterative deepening of a ranked candidate source behind a filtering graph plan (ADR 0078).
//!
//! An index that ranks without seeing the plan's filters (vector SEARCH, full-text
//! `text_score`) answers its top `n`; the graph plan then filters those candidates, and fewer than
//! the wanted rows may survive. The Router asks again for more: round `r` requests `want · 2^r`
//! candidates, up to the index's per-call cap, while the query instruction budget allows another
//! round. This module owns that round policy for every such source.

/// Round `r` requests `want · 2^r` candidates: the shift applied per round.
const MULTIPLIER_SHIFT: u32 = 1;

/// Conservative instruction estimate charged to one deepening round against the query
/// instruction budget. It reuses the shared per-operation batch estimate rather than introducing
/// a second limit knob.
const ROUND_INSTRUCTION_ESTIMATE: u64 =
    gleaph_instruction_budget::GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION;

/// Request size for round `round`: `want · 2^round`, saturated at `cap` (the candidate source's
/// per-call bound).
pub(crate) fn request_size(want: u32, round: u32, cap: u32) -> u32 {
    let scale = 1u64
        .checked_shl(round.saturating_mul(MULTIPLIER_SHIFT).min(63))
        .unwrap_or(u64::MAX);
    let size = u64::from(want).saturating_mul(scale).min(u64::from(cap));
    u32::try_from(size).unwrap_or(cap)
}

/// Maximum number of rounds the query instruction budget admits: every round is charged
/// [`ROUND_INSTRUCTION_ESTIMATE`] against
/// [`gleaph_instruction_budget::MAX_QUERY_CALL_INSTRUCTIONS`].
fn max_rounds() -> u32 {
    u32::try_from(gleaph_instruction_budget::max_operation_count(
        ROUND_INSTRUCTION_ESTIMATE,
        gleaph_instruction_budget::MAX_QUERY_CALL_INSTRUCTIONS,
    ))
    .unwrap_or(u32::MAX)
}

/// Whether round `next_round` stays inside the query instruction budget, consulting the live
/// per-message counter on canister builds.
pub(crate) fn may_start_round(next_round: u32) -> bool {
    next_round < max_rounds()
        && !gleaph_instruction_budget::should_cutoff(
            gleaph_instruction_budget::MAX_QUERY_CALL_INSTRUCTIONS,
            gleaph_instruction_budget::instruction_counter(),
            ROUND_INSTRUCTION_ESTIMATE,
            0,
            0,
        )
}

/// The rounds of one deepening search whose source answers at most `cap` candidates per call.
///
/// Unlike the bare round counter, it stops once the request stops growing: a round at the cap
/// would ask the source the same question again.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rounds {
    want: u32,
    cap: u32,
    round: u32,
}

impl Rounds {
    /// Rounds that start by asking for `want` candidates (at least one) from a source capped at
    /// `cap`.
    pub(crate) fn new(want: u32, cap: u32) -> Self {
        Self {
            want: want.max(1),
            cap,
            round: 0,
        }
    }

    /// How many candidates this round asks for.
    pub(crate) fn request_size(&self) -> u32 {
        request_size(self.want, self.round, self.cap)
    }

    /// Moves to the next round, or answers `false` when it would ask for no more candidates than
    /// this one or the budget does not admit it.
    pub(crate) fn advance(&mut self) -> bool {
        let next = self.round.saturating_add(1);
        if request_size(self.want, next, self.cap) <= self.request_size() || !may_start_round(next)
        {
            return false;
        }
        self.round = next;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_size_doubles_and_saturates_at_the_cap() {
        assert_eq!(request_size(10, 0, 4096), 10);
        assert_eq!(request_size(10, 1, 4096), 20);
        assert_eq!(request_size(10, 2, 4096), 40);
        assert_eq!(request_size(1, 5, 4096), 32);
        assert_eq!(request_size(1000, 2, 4096), 4000);
        assert_eq!(request_size(1000, 3, 4096), 4096);
        assert_eq!(request_size(3, 30, 4096), 4096);
        // Extreme rounds must not panic or wrap.
        assert_eq!(request_size(10, u32::MAX, 4096), 4096);
        assert_eq!(request_size(u32::MAX, 0, 4096), 4096);
    }

    #[test]
    fn rounds_are_bounded_by_the_query_budget() {
        let rounds = max_rounds();
        assert_eq!(rounds, 10);
        assert!(
            u64::from(rounds) * ROUND_INSTRUCTION_ESTIMATE
                <= gleaph_instruction_budget::MAX_QUERY_CALL_INSTRUCTIONS
        );
        // Host builds read the instruction counter as 0, so only the round bound applies.
        assert!(!may_start_round(rounds));
        assert!(may_start_round(rounds - 1));
    }

    #[test]
    fn rounds_stop_once_the_request_stops_growing() {
        let mut rounds = Rounds::new(1000, 4096);
        assert_eq!(rounds.request_size(), 1000);
        assert!(rounds.advance());
        assert_eq!(rounds.request_size(), 2000);
        assert!(rounds.advance());
        assert_eq!(rounds.request_size(), 4000);
        assert!(rounds.advance());
        assert_eq!(rounds.request_size(), 4096);
        assert!(!rounds.advance(), "a round at the cap never repeats");
        assert_eq!(rounds.request_size(), 4096);
    }

    #[test]
    fn rounds_starting_at_the_cap_run_once() {
        let mut rounds = Rounds::new(5000, 4096);
        assert_eq!(rounds.request_size(), 4096);
        assert!(!rounds.advance());
    }

    #[test]
    fn rounds_stop_at_the_budget_bound() {
        // A source with a huge cap still stops after the budgeted rounds.
        let mut rounds = Rounds::new(1, u32::MAX);
        let mut taken = 1;
        while rounds.advance() {
            taken += 1;
        }
        assert_eq!(taken, max_rounds());
    }

    #[test]
    fn a_zero_want_still_asks_for_one() {
        assert_eq!(Rounds::new(0, 4096).request_size(), 1);
    }
}
