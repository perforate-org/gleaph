//! Client mutation sessions (MemoryId 59), after RIFL's exactly-once RPCs.
//!
//! A client numbers its mutation requests in a session it opened and reports, with each, the
//! sequence number below which it has every outcome. The client mutation journal (MemoryId 7)
//! keys a request by its session and sequence number, and a terminal record goes once its
//! session acknowledged it or its session's lease ran out, unless an obligation pins it: the
//! journal holds what clients may still retry, not every request of a retention window.
//!
//! Exactly once holds because a session's id is never reused and a request is admitted only
//! inside its session's lease and at or past its acknowledgement mark: a retry the journal can
//! no longer answer is refused, never run again. One exception keeps unfinished work reachable:
//! a retry of a request whose record is not yet terminal (an ordered batch or bulk job waiting
//! on a lost callback) is admitted past the lease, as a replay; it starts nothing new. A session
//! row therefore stays until the journal holds none of its records.

use super::super::stable::label_stats::{ClientMutationKey, MutationSession};
use super::super::stable::{ROUTER_MUTATION_BY_CLIENT_KEY, ROUTER_MUTATION_SESSIONS};
use super::{MUTATION_SESSION_LEASE_NS, MUTATION_SESSION_WINDOW, RouterStore, ic_time_ns};
use crate::state::RouterError;
use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::MutationRequest;
use std::cell::RefCell;
use std::ops::Bound;

thread_local! {
    /// Heap round-robin cursor of the session sweep; a reset just restarts the lap.
    static SESSION_GC_CURSOR: RefCell<Option<u64>> = const { RefCell::new(None) };
}

/// Sessions examined per sweep step.
const SESSION_GC_BUDGET: usize = 2;

/// Whether the journal may drop `key`'s terminal record: its session acknowledged it, or the
/// session is gone or past its lease, so no retry under the key can still be admitted.
pub(crate) fn mutation_record_released(key: &ClientMutationKey, now: u64) -> bool {
    ROUTER_MUTATION_SESSIONS.with_borrow(|sessions| match sessions.get(&key.session) {
        Some(session) => now > session.lease_until_ns || key.seq < session.ack_below,
        None => true,
    })
}

impl RouterStore {
    /// Opens a mutation session for `caller` and returns its id, never one issued before. A
    /// session spans graphs: each request's graph goes into its key.
    pub fn open_mutation_session(&self, caller: Principal) -> Result<u64, RouterError> {
        self.open_mutation_session_at(caller, ic_time_ns())
    }

    pub(crate) fn open_mutation_session_at(
        &self,
        caller: Principal,
        now: u64,
    ) -> Result<u64, RouterError> {
        // Session ids share the mutation id counter, which never repeats a value.
        let id = self.allocate_mutation_id()?.raw();
        ROUTER_MUTATION_SESSIONS.with_borrow_mut(|sessions| {
            sessions.insert(
                id,
                MutationSession {
                    caller,
                    lease_until_ns: now.saturating_add(MUTATION_SESSION_LEASE_NS),
                    ack_below: 0,
                },
            )
        });
        self.gc_expired_mutation_sessions(now);
        Ok(id)
    }

    /// Admits `request` from `caller` on `graph_id`: its session must be the caller's and inside
    /// its lease, and the request at or past the session's acknowledgement mark and inside its
    /// window. Renews the lease, takes the request's acknowledgement, and returns
    /// the request's journal key.
    pub fn admit_mutation_request(
        &self,
        caller: Principal,
        graph_id: GraphId,
        request: MutationRequest,
    ) -> Result<ClientMutationKey, RouterError> {
        self.admit_mutation_request_at(caller, graph_id, request, ic_time_ns())
    }

    pub(crate) fn admit_mutation_request_at(
        &self,
        caller: Principal,
        graph_id: GraphId,
        request: MutationRequest,
        now: u64,
    ) -> Result<ClientMutationKey, RouterError> {
        if request.ack_below > request.seq {
            return Err(RouterError::InvalidArgument(
                "ack_below must not pass the request's own seq".into(),
            ));
        }
        let key = ClientMutationKey::request(graph_id, request.session, request.seq);
        let mut session = match live_session(caller, request.session, now) {
            Ok(session) => session,
            Err(error) => return unfinished_replay(caller, key).ok_or(error),
        };
        if request.seq < session.ack_below {
            return Err(RouterError::Conflict(
                "mutation request already acknowledged in its session".into(),
            ));
        }
        let ack_below = session.ack_below.max(request.ack_below);
        if request.seq - ack_below >= MUTATION_SESSION_WINDOW {
            return Err(RouterError::InvalidArgument(format!(
                "seq is {MUTATION_SESSION_WINDOW} or more past the session's acknowledgement; \
                 acknowledge received outcomes first"
            )));
        }
        session.ack_below = ack_below;
        session.lease_until_ns = now.saturating_add(MUTATION_SESSION_LEASE_NS);
        ROUTER_MUTATION_SESSIONS
            .with_borrow_mut(|sessions| sessions.insert(request.session, session));
        Ok(key)
    }

    /// Renews `session` for a command on a job it already holds (a bulk load's Append, Finalize
    /// or Abort): the session must be the caller's and inside its lease, unless
    /// the job is unfinished. The job's acknowledgement does not matter: acknowledging Start
    /// says its outcome arrived, not that the job ended. Returns the job's journal key.
    pub(crate) fn renew_mutation_session_for(
        &self,
        caller: Principal,
        graph_id: GraphId,
        session_id: u64,
        seq: u64,
        now: u64,
    ) -> Result<ClientMutationKey, RouterError> {
        let key = ClientMutationKey::request(graph_id, session_id, seq);
        let mut session = match live_session(caller, session_id, now) {
            Ok(session) => session,
            Err(error) => return unfinished_replay(caller, key).ok_or(error),
        };
        session.lease_until_ns = now.saturating_add(MUTATION_SESSION_LEASE_NS);
        ROUTER_MUTATION_SESSIONS.with_borrow_mut(|sessions| sessions.insert(session_id, session));
        Ok(key)
    }

    /// The journal key of request `seq` of `session_id` on `graph_id` for a status read by
    /// `caller`: the session must exist and be the caller's. Neither the lease nor the
    /// acknowledgement is required, and nothing is renewed.
    pub fn mutation_key_for_read(
        &self,
        caller: Principal,
        graph_id: GraphId,
        session_id: u64,
        seq: u64,
    ) -> Result<ClientMutationKey, RouterError> {
        let session = ROUTER_MUTATION_SESSIONS
            .with_borrow(|sessions| sessions.get(&session_id))
            .ok_or_else(|| RouterError::NotFound("mutation session".into()))?;
        if session.caller != caller {
            return Err(RouterError::NotFound("mutation session".into()));
        }
        Ok(ClientMutationKey::request(graph_id, session_id, seq))
    }

    /// The session `session_id`, when it is still held.
    pub fn mutation_session(&self, session_id: u64) -> Option<MutationSession> {
        ROUTER_MUTATION_SESSIONS.with_borrow(|sessions| sessions.get(&session_id))
    }

    /// Drops up to [`SESSION_GC_BUDGET`] sessions past their lease whose records the journal's
    /// sweep has all removed, round-robin. A session past its lease releases its terminal
    /// records to that sweep; its row stays until they are gone, so a retry of an unfinished one
    /// can still be matched to its caller.
    pub(crate) fn gc_expired_mutation_sessions(&self, now: u64) {
        let start = SESSION_GC_CURSOR.with_borrow(|cursor| *cursor);
        let mut expired = Vec::new();
        let mut last = None;
        let mut scanned = 0;
        ROUTER_MUTATION_SESSIONS.with_borrow(|sessions| {
            let lower = start.map_or(Bound::Unbounded, Bound::Excluded);
            for entry in sessions
                .range((lower, Bound::Unbounded))
                .take(SESSION_GC_BUDGET)
            {
                scanned += 1;
                let id = *entry.key();
                let session = entry.value();
                if now > session.lease_until_ns && !session_has_records(id) {
                    expired.push(id);
                }
                last = Some(id);
            }
        });
        if !expired.is_empty() {
            ROUTER_MUTATION_SESSIONS.with_borrow_mut(|sessions| {
                for id in &expired {
                    sessions.remove(id);
                }
            });
        }
        let next = if scanned < SESSION_GC_BUDGET {
            None
        } else {
            last
        };
        SESSION_GC_CURSOR.with_borrow_mut(|cursor| *cursor = next);
    }
}

/// Whether the journal holds any record of `session`; its records lie together, first in key
/// order.
fn session_has_records(session: u64) -> bool {
    let first = ClientMutationKey::request(GraphId::from_raw(0), session, 0);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|journal| {
        journal
            .range(first..)
            .next()
            .is_some_and(|entry| entry.key().session == session)
    })
}

/// `key` when its record is not terminal and its session, held past the lease, is `caller`'s:
/// a retry that can only replay unfinished work.
fn unfinished_replay(caller: Principal, key: ClientMutationKey) -> Option<ClientMutationKey> {
    let owner = ROUTER_MUTATION_SESSIONS.with_borrow(|sessions| sessions.get(&key.session))?;
    if owner.caller != caller {
        return None;
    }
    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(|journal| journal.get(&key))
        .filter(|record| !record.is_terminal())
        .map(|_| key)
}

/// `session_id` when it is `caller`'s and inside its lease.
fn live_session(
    caller: Principal,
    session_id: u64,
    now: u64,
) -> Result<MutationSession, RouterError> {
    let session = ROUTER_MUTATION_SESSIONS
        .with_borrow(|sessions| sessions.get(&session_id))
        .ok_or_else(|| {
            RouterError::Conflict("mutation session unknown or expired; open a new one".into())
        })?;
    if session.caller != caller {
        return Err(RouterError::Conflict(
            "mutation session unknown or expired; open a new one".into(),
        ));
    }
    if now > session.lease_until_ns {
        return Err(RouterError::Conflict(
            "mutation session unknown or expired; open a new one".into(),
        ));
    }
    Ok(session)
}

/// Test and bench support: request `name` of `caller`'s session (`graph_id` is unused: a session
/// spans graphs). The session is opened at time 0 on first use (so its lease ends at
/// [`MUTATION_SESSION_LEASE_NS`]) and again whenever the store was reset; each distinct name
/// takes the session's next sequence number.
#[cfg(any(test, feature = "canbench"))]
pub(crate) fn test_mutation_request(
    caller: Principal,
    _graph_id: GraphId,
    name: &str,
) -> MutationRequest {
    use std::collections::HashMap;
    thread_local! {
        static SESSIONS: RefCell<HashMap<Principal, u64>> = RefCell::new(HashMap::new());
        static SEQS: RefCell<HashMap<(u64, String), u64>> = RefCell::new(HashMap::new());
    }
    let held = SESSIONS
        .with_borrow(|sessions| sessions.get(&caller).copied())
        .filter(|id| ROUTER_MUTATION_SESSIONS.with_borrow(|sessions| sessions.contains_key(id)));
    let session = match held {
        Some(id) => id,
        None => {
            let id = RouterStore::new()
                .open_mutation_session_at(caller, 0)
                .expect("open test mutation session");
            SESSIONS.with_borrow_mut(|sessions| sessions.insert(caller, id));
            id
        }
    };
    let seq = SEQS.with_borrow_mut(|seqs| {
        let next = seqs.keys().filter(|(id, _)| *id == session).count() as u64;
        *seqs.entry((session, name.to_owned())).or_insert(next)
    });
    MutationRequest {
        session,
        seq,
        ack_below: 0,
    }
}

/// Test and bench support: the journal key of [`test_mutation_request`].
#[cfg(any(test, feature = "canbench"))]
pub(crate) fn test_mutation_key(
    caller: Principal,
    graph_id: GraphId,
    name: &str,
) -> ClientMutationKey {
    let request = test_mutation_request(caller, graph_id, name);
    ClientMutationKey::request(graph_id, request.session, request.seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::label_stats::RouterMutationRecord;
    use crate::facade::store::tests::{graph_principal, test_init_args};

    const GRAPH: GraphId = GraphId::from_raw(1);

    fn store() -> RouterStore {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        super::super::idempotency::reset_mutation_gc_cursor_for_test();
        SESSION_GC_CURSOR.with_borrow_mut(|cursor| *cursor = None);
        store
    }

    fn request(session: u64, seq: u64, ack_below: u64) -> MutationRequest {
        MutationRequest {
            session,
            seq,
            ack_below,
        }
    }

    fn conflict<T: std::fmt::Debug>(result: Result<T, RouterError>) -> bool {
        matches!(result, Err(RouterError::Conflict(_)))
    }

    /// A terminal record (completed, its retirement discharged) or a non-terminal one (routing
    /// released, no outcome yet) under `key`.
    fn insert_record(key: ClientMutationKey, terminal: bool) {
        let mut record = RouterMutationRecord::new(1.into(), 0, [1; 32]);
        record.as_v1_mut().routing_in_progress = false;
        if terminal {
            record.as_v1_mut().completed_row_count = Some(0);
            record.mark_scalar_retirement_acked();
            record.mark_terminal_at_ns(0);
        }
        assert_eq!(record.is_terminal(), terminal);
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|journal| journal.insert(key, record));
    }

    fn journal_has(key: ClientMutationKey) -> bool {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|journal| journal.contains_key(&key))
    }

    #[test]
    fn admission_refuses_unknown_foreign_and_expired_sessions() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();
        assert_eq!(
            store.mutation_session(session).unwrap().lease_until_ns,
            MUTATION_SESSION_LEASE_NS
        );

        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session + 1_000, 0, 0),
            1
        )));
        assert!(conflict(store.admit_mutation_request_at(
            graph_principal(2),
            GRAPH,
            request(session, 0, 0),
            1
        )));
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 0, 0),
            MUTATION_SESSION_LEASE_NS + 1
        )));
        assert!(conflict(store.renew_mutation_session_for(
            caller,
            GRAPH,
            session,
            0,
            MUTATION_SESSION_LEASE_NS + 1
        )));

        // The last instant of the lease still admits; a session spans graphs, so the key carries
        // the request's graph.
        let other_graph = GraphId::from_raw(2);
        assert_eq!(
            store.admit_mutation_request_at(
                caller,
                other_graph,
                request(session, 0, 0),
                MUTATION_SESSION_LEASE_NS
            ),
            Ok(ClientMutationKey::request(other_graph, session, 0))
        );

        // Status reads need the session to exist and be the caller's, nothing more.
        assert_eq!(
            store.mutation_key_for_read(caller, GRAPH, session, 7),
            Ok(ClientMutationKey::request(GRAPH, session, 7))
        );
        assert_eq!(
            store.mutation_key_for_read(graph_principal(2), GRAPH, session, 7),
            Err(RouterError::NotFound("mutation session".into()))
        );
        assert_eq!(
            store.mutation_key_for_read(caller, GRAPH, session + 1_000, 7),
            Err(RouterError::NotFound("mutation session".into()))
        );
    }

    #[test]
    fn admission_takes_acknowledgements_forward_only_and_renews_the_lease() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();

        assert!(matches!(
            store.admit_mutation_request_at(caller, GRAPH, request(session, 2, 3), 1),
            Err(RouterError::InvalidArgument(_))
        ));
        assert_eq!(store.mutation_session(session).unwrap().ack_below, 0);

        // A request may acknowledge up to its own seq.
        store
            .admit_mutation_request_at(caller, GRAPH, request(session, 5, 3), 10)
            .unwrap();
        let held = store.mutation_session(session).unwrap();
        assert_eq!(held.ack_below, 3);
        assert_eq!(held.lease_until_ns, 10 + MUTATION_SESSION_LEASE_NS);

        // Below the acknowledgement mark: refused, never run again.
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 2, 0),
            11
        )));
        // A lower acknowledgement does not move the mark back.
        store
            .admit_mutation_request_at(caller, GRAPH, request(session, 6, 1), 12)
            .unwrap();
        assert_eq!(store.mutation_session(session).unwrap().ack_below, 3);
        // Seq 3 is at the mark, so it is still admitted (a retry of an unacknowledged request).
        store
            .admit_mutation_request_at(caller, GRAPH, request(session, 3, 0), 13)
            .unwrap();
        assert_eq!(
            store.mutation_session(session).unwrap().lease_until_ns,
            13 + MUTATION_SESSION_LEASE_NS
        );
    }

    #[test]
    fn admission_bounds_unacknowledged_requests_by_the_window() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();

        store
            .admit_mutation_request_at(
                caller,
                GRAPH,
                request(session, MUTATION_SESSION_WINDOW - 1, 0),
                1,
            )
            .unwrap();
        assert!(matches!(
            store.admit_mutation_request_at(
                caller,
                GRAPH,
                request(session, MUTATION_SESSION_WINDOW, 0),
                1
            ),
            Err(RouterError::InvalidArgument(_))
        ));
        // The request's own acknowledgement counts toward the window it is checked against.
        store
            .admit_mutation_request_at(
                caller,
                GRAPH,
                request(session, MUTATION_SESSION_WINDOW, 1),
                1,
            )
            .unwrap();
        assert_eq!(store.mutation_session(session).unwrap().ack_below, 1);
    }

    #[test]
    fn acknowledgement_releases_terminal_records_to_the_journal_sweep() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();
        let key = |seq| ClientMutationKey::request(GRAPH, session, seq);
        insert_record(key(0), true);
        insert_record(key(1), true);
        insert_record(key(2), false);
        let now = 100;
        assert!(!mutation_record_released(&key(0), now));

        // Seq 3 acknowledges every outcome below seq 2.
        store
            .admit_mutation_request_at(caller, GRAPH, request(session, 3, 2), now)
            .unwrap();
        assert!(mutation_record_released(&key(0), now));
        assert!(mutation_record_released(&key(1), now));
        assert!(!mutation_record_released(&key(2), now));
        for _ in 0..4 {
            store.gc_expired_client_mutation_keys(now);
        }
        assert!(!journal_has(key(0)));
        assert!(!journal_has(key(1)));
        assert!(journal_has(key(2)), "an unacknowledged record stays");

        // Acknowledging a non-terminal record releases it, but only a terminal record goes.
        store
            .admit_mutation_request_at(caller, GRAPH, request(session, 4, 3), now)
            .unwrap();
        for _ in 0..4 {
            store.gc_expired_client_mutation_keys(now);
        }
        assert!(
            journal_has(key(2)),
            "a non-terminal record is never evicted"
        );
        // The acknowledged retry itself is refused at admission.
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 1, 0),
            now
        )));
    }

    #[test]
    fn unfinished_request_is_replayable_past_the_lease_but_a_finished_one_is_not() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();
        let unfinished = ClientMutationKey::request(GRAPH, session, 0);
        insert_record(unfinished, false);
        let finished = ClientMutationKey::request(GRAPH, session, 1);
        insert_record(finished, true);
        let late = MUTATION_SESSION_LEASE_NS + 1;

        assert_eq!(
            store.admit_mutation_request_at(caller, GRAPH, request(session, 0, 0), late),
            Ok(unfinished)
        );
        assert_eq!(
            store.renew_mutation_session_for(caller, GRAPH, session, 0, late),
            Ok(unfinished)
        );
        // A replay renews nothing: the session stays past its lease.
        assert_eq!(
            store.mutation_session(session).unwrap().lease_until_ns,
            MUTATION_SESSION_LEASE_NS
        );
        // Only the owner may replay it.
        assert!(conflict(store.admit_mutation_request_at(
            graph_principal(2),
            GRAPH,
            request(session, 0, 0),
            late
        )));
        // A finished request, or one never recorded, is refused past the lease.
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 1, 0),
            late
        )));
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 2, 0),
            late
        )));
        // The released finished record goes; the unfinished one stays for its replay.
        for _ in 0..4 {
            store.gc_expired_client_mutation_keys(late);
        }
        assert!(!journal_has(finished));
        assert!(journal_has(unfinished));
    }

    #[test]
    fn session_sweep_keeps_an_expired_session_while_the_journal_holds_its_records() {
        let store = store();
        let caller = graph_principal(1);
        let session = store.open_mutation_session_at(caller, 0).unwrap();
        let other = store.open_mutation_session_at(caller, 0).unwrap();
        let unfinished = ClientMutationKey::request(GRAPH, session, 0);
        insert_record(unfinished, false);
        let late = MUTATION_SESSION_LEASE_NS + 1;

        // Inside the lease nothing goes, records or not.
        for _ in 0..4 {
            store.gc_expired_mutation_sessions(MUTATION_SESSION_LEASE_NS);
        }
        assert!(store.mutation_session(session).is_some());
        assert!(store.mutation_session(other).is_some());

        // Past the lease, the empty session goes and the one with a record stays, so a retry of
        // the unfinished request can still be matched to its caller.
        for _ in 0..4 {
            store.gc_expired_mutation_sessions(late);
        }
        assert!(store.mutation_session(other).is_none());
        assert!(store.mutation_session(session).is_some());
        assert_eq!(
            store.admit_mutation_request_at(caller, GRAPH, request(session, 0, 0), late),
            Ok(unfinished)
        );

        // Once the record finishes, the journal sweep drops it and the session follows.
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|journal| journal.remove(&unfinished));
        insert_record(unfinished, true);
        for _ in 0..4 {
            store.gc_expired_client_mutation_keys(late);
        }
        assert!(!journal_has(unfinished));
        assert!(store.mutation_session(session).is_none());
        assert!(mutation_record_released(&unfinished, late));
        assert!(conflict(store.admit_mutation_request_at(
            caller,
            GRAPH,
            request(session, 0, 0),
            late
        )));
    }
}
