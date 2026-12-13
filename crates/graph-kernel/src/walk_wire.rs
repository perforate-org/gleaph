//! Rows of a read walk that crossed to another shard (ADR 0162).
//!
//! A Graph shard stops a row whose pattern walk reaches a vertex of another shard and returns it
//! in `ExecutePlanResult.walk_exits_blob`; the Router sends those rows to the shard they reached in
//! `ExecutePlanArgs.walk_resume_blob`, which runs the rest of the same plan over them. Both blobs
//! are Candid of the types here, so a call that crosses no shard pays nothing for them.

use candid::{CandidType, Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::entry::{PropertyId, VertexLabelId};
use crate::federation::{GlobalVertexId, ShardId};
use crate::plan_exec::CanonicalGqlValueBytesV1;

/// Where in the plan the receiving shard picks the rows up, by operator index.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum WalkResumeV1 {
    /// Run the plan from this operator: an expand whose source vertex lives on the receiver.
    Before(u32),
    /// This expand reached a vertex of the receiver: finish the hop there (the destination's
    /// filter) and run the plan from the next operator.
    FinishingHop(u32),
    /// This variable-length expand reached a vertex of the receiver part-way along its paths:
    /// each row carries the path so far ([`WalkTrailV1`]); the receiver finishes the hop that
    /// arrived and walks on from there, then runs the plan from the next operator.
    Extending(u32),
    /// This shortest-path search reached a vertex of the receiver: each row carries the path so
    /// far and the row the search began from; the receiver searches on from there (ADR 0164).
    Searching(u32),
    /// A path this shortest-path search found to the receiver's vertex. The Router holds these
    /// until every search has ended, keeps the shortest for each search and destination, and
    /// sends those on to run the plan from the next operator.
    Candidate(u32),
    /// The paths the Router kept for this `SHORTEST k GROUP` search (ADR 0165): rows with the
    /// same candidate origin and destination come together, and the receiver gathers each run
    /// of them into one row, its path and edge variables bound to lists, then runs the plan from
    /// the next operator.
    Grouping(u32),
    /// Rows of a join for the receiver to run the join's right arm over: they bind the left arm,
    /// and the receiver's own vertices meet them there (ADR 0166). The receiver then finishes the
    /// joins around it and runs the plan from the next operator.
    Joining(WalkJoinV1),
    /// Only from a shard to the Router: rows of a join that every other live shard of the graph
    /// meets, as [`Self::Joining`]. The exit names the shard that sent them.
    Spread(WalkJoinV1),
    /// Only from a shard to the Router: the row an `OPTIONAL MATCH` at this operator began from,
    /// with its pattern's variables bound to null, for a row whose pattern went on to other
    /// shards and found no match here (ADR 0167). The Router holds it until every shard is done
    /// and sends it on, from the next operator, only when no shard matched it.
    Padding(u32),
    /// Only from a shard to the Router: rows the `OPTIONAL MATCH` at this operator began from
    /// matched here, so their padding is not needed.
    Matched(u32),
    /// Rows that finished a write's read prefix, which ends before this operator, for the
    /// receiver to write (ADR 0168). The Router holds them until every walk of the read prefix has
    /// ended, then sends each shard its rows as the write's seeds.
    Writing(u32),
}

/// The one column of a [`WalkPurposeV1::MergeProbe`]'s rows: whether the `MERGE` pattern matched
/// the read-prefix row on the probed shard (ADR 0170).
pub const MERGE_PROBE_MATCHED: &str = "matched";

/// What a walk's rows are read for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum WalkPurposeV1 {
    /// A read: rows that finish the plan are its result.
    Read,
    /// A write's read prefix (ADR 0168): nothing is written; rows that finish the prefix leave as
    /// [`WalkResumeV1::Writing`] for the shard that writes them.
    ReadBeforeWrite,
    /// A vertex `MERGE`'s probe (ADR 0170): nothing is written; one result row per read-prefix
    /// row, in order, saying whether the `MERGE` pattern matches it on this shard.
    MergeProbe,
}

/// A join a walk's rows meet other shards at: the join at operator `op`, or for `depth` above
/// zero the join that many levels down the first operator of its left arm (left-deep joins of
/// three or more patterns).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub struct WalkJoinV1 {
    pub op: u32,
    pub depth: u32,
}

impl WalkResumeV1 {
    /// The operator index the point names.
    #[must_use]
    pub const fn op(self) -> u32 {
        match self {
            Self::Before(op)
            | Self::FinishingHop(op)
            | Self::Extending(op)
            | Self::Searching(op)
            | Self::Candidate(op)
            | Self::Grouping(op)
            | Self::Padding(op)
            | Self::Matched(op)
            | Self::Writing(op) => op,
            Self::Joining(join) | Self::Spread(join) => join.op,
        }
    }
}

/// An element of the sending shard, as much of it as the rest of the plan can read.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct CarriedElementV1 {
    /// The vertex it is, when it is a vertex.
    pub vertex: Option<GlobalVertexId>,
    /// `ELEMENT_ID` of the element, as GQL value bytes.
    pub element_id: CanonicalGqlValueBytesV1,
    /// The vertex's labels (empty for an edge).
    pub labels: Vec<VertexLabelId>,
    /// The values of the properties the plan names, read where the element lives.
    pub properties: Vec<CarriedPropertyV1>,
    /// The element as the query returns it, as GQL value bytes.
    pub value: CanonicalGqlValueBytesV1,
}

/// One property of a [`CarriedElementV1`].
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct CarriedPropertyV1 {
    pub property: PropertyId,
    pub value: CanonicalGqlValueBytesV1,
}

/// What a variable of a carried row is bound to.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum CarriedBindingV1 {
    /// A vertex the walk has not read: the receiver's own, or a third shard's.
    Vertex(GlobalVertexId),
    /// An element the sender read for the receiver.
    Element(CarriedElementV1),
    /// A computed value, as GQL value bytes.
    Value(CanonicalGqlValueBytesV1),
}

/// One variable of a carried row.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct CarriedVariableV1 {
    pub variable: String,
    pub binding: CarriedBindingV1,
}

/// The part of a variable-length path a sender walked before it reached the receiver.
///
/// The path runs `vertices[0]`, `hops[0]`, `vertices[1]`, ... and its last hop arrives at
/// `arrival`, the receiver's vertex; each of the optional fields is there when the expand binds
/// what it holds.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct WalkTrailV1 {
    /// The vertex the path reached on the receiver.
    pub arrival: GlobalVertexId,
    /// The vertices before `arrival`, from the path's start (no vertex repeats on the path).
    pub vertices: Vec<GlobalVertexId>,
    /// The vertices before `arrival` as the query returns them (a GQL list).
    pub vertex_values: Option<CanonicalGqlValueBytesV1>,
    /// Every hop's edge as the expand binds it (a GQL list).
    pub edges: Option<CanonicalGqlValueBytesV1>,
    /// Every hop's edge inline bytes, as the expand's per-hop auxiliary binding (a GQL list).
    pub hop_aux: Option<CanonicalGqlValueBytesV1>,
    /// The path up to and including the last hop's edge (a GQL path without its last vertex).
    pub path: Option<CanonicalGqlValueBytesV1>,
    /// For a shortest-path search, the row it began from, as the shard that began it encoded it.
    pub origin: Option<Vec<u8>>,
    /// For a shortest-path search, the cost of the path so far, as a GQL number.
    pub cost: Option<CanonicalGqlValueBytesV1>,
}

/// What the Router chooses a shortest-path candidate by.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct WalkCandidateV1 {
    /// The row the search began from ([`WalkTrailV1::origin`]).
    pub origin: Vec<u8>,
    /// The destination the path reached.
    pub dst: GlobalVertexId,
    /// The path's cost as a GQL number: its hops, or the sum of its edges' `COST BY` values.
    pub cost: CanonicalGqlValueBytesV1,
}

/// One carried row: its variables, and for [`WalkResumeV1::Extending`] the path it is on.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct WalkRowV1 {
    pub variables: Vec<CarriedVariableV1>,
    pub trail: Option<WalkTrailV1>,
    /// For [`WalkResumeV1::Candidate`], what the Router chooses the row by; for
    /// [`WalkResumeV1::Grouping`], which group the row belongs to.
    pub candidate: Option<WalkCandidateV1>,
    /// For rows inside an `OPTIONAL MATCH` pattern ([`WalkRowsV1::within`]), and for
    /// [`WalkResumeV1::Padding`] and [`WalkResumeV1::Matched`], the row the optional match began
    /// from, as the shard that began it encoded it (ADR 0167).
    pub optional_origin: Option<Vec<u8>>,
}

/// Rows that resume the plan at one point on one shard.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct WalkRowsV1 {
    pub resume: WalkResumeV1,
    pub rows: Vec<WalkRowV1>,
    /// The `OPTIONAL MATCH` operator the rows are inside the pattern of: `resume` then names an
    /// operator of its sub-plan, and once the rows match it they run the plan from the operator
    /// after it (ADR 0167). `None` for the plan's own operators.
    pub within: Option<u32>,
}

/// Rows a shard hands to another shard.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct WalkExitV1 {
    pub shard_id: ShardId,
    pub rows: WalkRowsV1,
}

/// The bytes that name a shortest-path search's origin row: the Candid of its variables.
///
/// # Errors
///
/// Returns the Candid encoder's message.
pub fn encode_walk_origin(variables: &Vec<CarriedVariableV1>) -> Result<Vec<u8>, String> {
    Encode!(variables).map_err(|error| format!("walk origin encode: {error}"))
}

/// The `walk_resume_blob` bytes of `rows`.
///
/// # Errors
///
/// Returns the Candid encoder's message.
pub fn encode_walk_rows(rows: &WalkRowsV1) -> Result<Vec<u8>, String> {
    Encode!(rows).map_err(|error| format!("walk rows encode: {error}"))
}

/// The rows of a `walk_resume_blob`.
///
/// # Errors
///
/// Returns the Candid decoder's message.
pub fn decode_walk_rows(bytes: &[u8]) -> Result<WalkRowsV1, String> {
    Decode!(bytes, WalkRowsV1).map_err(|error| format!("walk rows decode: {error}"))
}

/// The `walk_exits_blob` bytes of `exits`.
///
/// # Errors
///
/// Returns the Candid encoder's message.
pub fn encode_walk_exits(exits: &Vec<WalkExitV1>) -> Result<Vec<u8>, String> {
    Encode!(exits).map_err(|error| format!("walk exits encode: {error}"))
}

/// The exits of a `walk_exits_blob`.
///
/// # Errors
///
/// Returns the Candid decoder's message.
pub fn decode_walk_exits(bytes: &[u8]) -> Result<Vec<WalkExitV1>, String> {
    Decode!(bytes, Vec<WalkExitV1>).map_err(|error| format!("walk exits decode: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::LocalVertexId;

    #[test]
    fn walk_exits_round_trip() {
        let vertex = GlobalVertexId::new(ShardId::new(2), LocalVertexId::new(9));
        let exits = vec![WalkExitV1 {
            shard_id: ShardId::new(2),
            rows: WalkRowsV1 {
                resume: WalkResumeV1::FinishingHop(3),
                rows: vec![WalkRowV1 {
                    variables: vec![
                        CarriedVariableV1 {
                            variable: "b".into(),
                            binding: CarriedBindingV1::Vertex(vertex),
                        },
                        CarriedVariableV1 {
                            variable: "a".into(),
                            binding: CarriedBindingV1::Element(CarriedElementV1 {
                                vertex: None,
                                element_id: vec![1],
                                labels: vec![VertexLabelId::from_raw(4)],
                                properties: vec![CarriedPropertyV1 {
                                    property: PropertyId::from_raw(5),
                                    value: vec![0],
                                }],
                                value: vec![0],
                            }),
                        },
                    ],
                    trail: Some(WalkTrailV1 {
                        arrival: vertex,
                        vertices: vec![GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(3))],
                        vertex_values: None,
                        edges: Some(vec![2]),
                        hop_aux: None,
                        path: Some(vec![3]),
                        origin: Some(vec![4]),
                        cost: Some(vec![5]),
                    }),
                    candidate: Some(WalkCandidateV1 {
                        origin: vec![4],
                        dst: vertex,
                        cost: vec![2],
                    }),
                    optional_origin: Some(vec![6]),
                }],
                within: Some(7),
            },
        }];
        let bytes = encode_walk_exits(&exits).expect("encode");
        assert_eq!(decode_walk_exits(&bytes).expect("decode"), exits);
        let rows = encode_walk_rows(&exits[0].rows).expect("encode rows");
        assert_eq!(decode_walk_rows(&rows).expect("decode rows"), exits[0].rows);
    }
}
