//! Identity of one client mutation request: a session and a sequence number in it.

use candid::CandidType;
use serde::{Deserialize, Serialize};

/// One mutation request's place in its client session, after RIFL's exactly-once RPCs.
///
/// A client opens a session with the Router (`open_mutation_session`), numbers its requests in
/// it from zero, and retries a request under the same `seq`: the Router runs it once and replays
/// its outcome. With each request the client reports `ack_below`, the sequence number below
/// which it has received every outcome and will retry nothing; the Router then keeps no
/// completion record for those, so it holds a session's unacknowledged requests only rather
/// than every request of a retention window. A request below the session's acknowledgement, or
/// under a session whose lease ran out, is refused, never run again.
///
/// Requests of a session may be in flight together and arrive in any order, within the
/// Router's window past the acknowledgement mark.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MutationRequest {
    pub session: u64,
    pub seq: u64,
    /// Every request of the session below this sequence number has its outcome received and
    /// will not be retried. At most `seq`.
    pub ack_below: u64,
}
