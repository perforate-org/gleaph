//! Client side of a Router mutation session (RIFL-style exactly-once requests).
//!
//! Mirrors `gleaph-sdk`'s `session` module (the bookkeeping is identical; each SDK keeps its own
//! copy so neither depends on the other).
//!
//! The client opens a session with the Router (`open_mutation_session`), numbers its idempotent
//! mutations in it from 0, and retries a mutation under the same `(session, seq)`: the Router
//! runs it once and replays its outcome. With every request the client reports `ack_below`, the
//! sequence number below which it has every outcome and will retry nothing.
//!
//! [`MutationSessionState`] is the sans-IO bookkeeping: the session id, the next sequence number,
//! and the requests still awaiting their outcome. A request is outstanding from allocation until
//! it is settled (its outcome arrived: success or a Router rejection) or released (the caller
//! gives up retrying it). The lowest outstanding sequence number is the acknowledgement mark, so
//! a request that is never settled or released holds it back; the Router admits requests only
//! within a window of 4096 past the mark.

use std::collections::BTreeSet;

use candid::{CandidType, Deserialize};

use crate::types::MutationRequest;

/// Bookkeeping for one mutation session. The canister keeps one per Router canister id.
///
/// It is Candid/serde-serializable so a canister can persist it across an upgrade (see
/// [`GleaphClient::mutation_session`](crate::GleaphClient::mutation_session) and
/// [`GleaphClient::resume_mutation_session`](crate::GleaphClient::resume_mutation_session)).
#[derive(Clone, Debug, Default, PartialEq, Eq, CandidType, Deserialize)]
pub struct MutationSessionState {
    session: Option<u64>,
    next_seq: u64,
    outstanding: BTreeSet<u64>,
}

impl MutationSessionState {
    /// A state with no session; the first [`allocate`](Self::allocate) needs one opened.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session: None,
            next_seq: 0,
            outstanding: BTreeSet::new(),
        }
    }

    /// Resume a session persisted elsewhere (for example across a canister upgrade): its id, the
    /// next sequence number to hand out, and the requests still awaiting their outcome.
    pub fn resume(session: u64, next_seq: u64, outstanding: impl IntoIterator<Item = u64>) -> Self {
        Self {
            session: Some(session),
            next_seq,
            outstanding: outstanding
                .into_iter()
                .filter(|seq| *seq < next_seq)
                .collect(),
        }
    }

    /// The open session's id, if any.
    #[must_use]
    pub fn session(&self) -> Option<u64> {
        self.session
    }

    /// The next sequence number [`allocate`](Self::allocate) hands out.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Requests of the open session still awaiting their outcome, ascending.
    pub fn outstanding(&self) -> impl Iterator<Item = u64> + '_ {
        self.outstanding.iter().copied()
    }

    /// Adopt a freshly opened session unless one was adopted meanwhile (a concurrent open);
    /// returns the session now in use.
    pub fn install(&mut self, session: u64) -> u64 {
        if let Some(current) = self.session {
            current
        } else {
            self.session = Some(session);
            self.next_seq = 0;
            self.outstanding.clear();
            session
        }
    }

    /// Hand out the next request of the open session, or `None` when no session is open.
    pub fn allocate(&mut self) -> Option<MutationRequest> {
        let session = self.session?;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.outstanding.insert(seq);
        Some(MutationRequest {
            session,
            seq,
            ack_below: self.ack_below(seq),
        })
    }

    /// The request as it goes on the wire now: a request of the open session carries the
    /// current acknowledgement mark (never above its own `seq`); a request of another session (an
    /// earlier one, kept across a reset or an upgrade) is sent unchanged.
    #[must_use]
    pub fn stamp(&self, request: MutationRequest) -> MutationRequest {
        if self.session != Some(request.session) {
            return request;
        }
        MutationRequest {
            ack_below: self.ack_below(request.seq),
            ..request
        }
    }

    /// The request's outcome arrived, or the caller gave it up: it will not be retried.
    pub fn settle(&mut self, session: u64, seq: u64) {
        if self.session == Some(session) {
            self.outstanding.remove(&seq);
        }
    }

    /// Forget the session; the next request needs a new one opened.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    fn ack_below(&self, seq: u64) -> u64 {
        self.outstanding.first().map_or(seq, |low| (*low).min(seq))
    }
}

/// Whether a Router call's result means its outcome arrived (the request may be settled): a
/// success or a definite Router rejection. A transport failure or an undecodable reply leaves the
/// outcome unknown, and a `Busy` rejection ran nothing, so those stay retryable.
pub(crate) fn outcome_received<T>(result: &Result<T, crate::CallError>) -> bool {
    match result {
        Ok(_) => true,
        Err(crate::CallError::Router(crate::types::RouterError::Busy { .. })) => false,
        Err(crate::CallError::Router(_)) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledges_only_the_settled_prefix() {
        let mut state = MutationSessionState::new();
        assert_eq!(state.allocate(), None, "no session open yet");
        assert_eq!(state.install(9), 9);
        assert_eq!(
            state.install(10),
            9,
            "a concurrent open keeps the first session"
        );
        let first = state.allocate().unwrap();
        let second = state.allocate().unwrap();
        let third = state.allocate().unwrap();
        assert_eq!((first.seq, second.seq, third.seq), (0, 1, 2));
        assert_eq!(third.ack_below, 0);
        state.settle(9, 1);
        assert_eq!(state.stamp(third).ack_below, 0, "seq 0 still outstanding");
        state.settle(9, 0);
        assert_eq!(state.stamp(third).ack_below, 2);
        state.settle(9, 2);
        let fourth = state.allocate().unwrap();
        assert_eq!((fourth.seq, fourth.ack_below), (3, 3));
    }

    #[test]
    fn requests_of_another_session_go_out_unchanged() {
        let mut state = MutationSessionState::resume(4, 10, [3, 7, 12]);
        assert_eq!(state.outstanding().collect::<Vec<_>>(), vec![3, 7]);
        let old = MutationRequest {
            session: 2,
            seq: 5,
            ack_below: 5,
        };
        assert_eq!(state.stamp(old), old);
        let next = state.allocate().unwrap();
        assert_eq!((next.session, next.seq, next.ack_below), (4, 10, 3));
        state.reset();
        assert_eq!(state.session(), None);
    }
}
