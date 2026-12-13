//! A vertex `MERGE` over a graph of several shards (ADR 0170).
//!
//! A shard sees only its own store. The Router first asks every live shard which of the write's
//! read-prefix rows the `MERGE` pattern matches there, with nothing written; the prefix reads no
//! graph, so every shard yields the same rows in the same order. Each shard that matched a row
//! then writes `ON MATCH` for its matches, and the latest shard, where new vertices go, creates
//! the rows no other shard matched. The latest shard decides its own matches when it writes, so
//! two such writes never both create a row there.

use gleaph_gql_ic::{GqlWireRows, GqlWireValue};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::{ExecutePlanArgs, MergeShareV1, SeedBindingsWire};
use gleaph_graph_kernel::seed_wire::encode_seed_bindings;
use gleaph_graph_kernel::walk_wire::MERGE_PROBE_MATCHED;

use super::ShardDispatch;
use crate::facade::store::RouterStore;
use crate::graph_client::execute_plan_on_graph;
use crate::state::RouterError;

/// Probe every live shard of `graph_id` with the args `probe` builds, which ask for
/// [`gleaph_graph_kernel::walk_wire::WalkPurposeV1::MergeProbe`], and return one dispatch per
/// shard that writes, seeded with its [`MergeShareV1`].
///
/// # Errors
///
/// Returns an error when a shard cannot be reached, a probe's rows do not decode, or the probes
/// saw different read-prefix rows.
pub async fn merge_dispatches<F>(
    store: &RouterStore,
    graph_id: GraphId,
    probe: &F,
) -> Result<Vec<ShardDispatch>, RouterError>
where
    F: Fn(&ShardDispatch) -> ExecutePlanArgs,
{
    let shards: Vec<ShardDispatch> = store
        .list_live_shards_for_graph_id(graph_id)?
        .iter()
        .map(|entry| ShardDispatch {
            shard_id: entry.shard_id,
            graph_canister: entry.graph_canister,
            seed_bindings_blob: None,
            resolved_search_blob: None,
        })
        .collect();
    let latest = shards
        .iter()
        .map(|shard| shard.shard_id)
        .max_by_key(|shard| shard.raw())
        .ok_or(RouterError::ShardNotRegistered)?;
    let calls = shards
        .iter()
        .map(|shard| execute_plan_on_graph(shard.graph_canister, probe(shard)));
    let mut probes = Vec::with_capacity(shards.len());
    for (shard, reply) in shards.iter().zip(futures::future::join_all(calls).await) {
        let result = reply.map_err(RouterError::InvalidArgument)?;
        probes.push((shard.shard_id, matched_rows(result.rows_blob.as_deref())?));
    }
    MergeShareV1::shares(&probes, latest)
        .map_err(RouterError::Conflict)?
        .into_iter()
        .map(|(shard_id, share)| {
            let shard = shards
                .iter()
                .find(|shard| shard.shard_id == shard_id)
                .ok_or(RouterError::ShardNotRegistered)?;
            Ok(ShardDispatch {
                seed_bindings_blob: Some(encode_seed_bindings(&SeedBindingsWire::Merging(share))),
                ..shard.clone()
            })
        })
        .collect()
}

/// Whether a probe's rows say the pattern matched each read-prefix row, in order.
fn matched_rows(rows_blob: Option<&[u8]>) -> Result<Vec<bool>, RouterError> {
    let rows = GqlWireRows::decode_blob(rows_blob.unwrap_or_default())
        .map_err(|error| RouterError::InvalidArgument(error.to_string()))?;
    rows.rows
        .iter()
        .map(|row| match row.columns.as_slice() {
            [(name, GqlWireValue::Bool(matched))] if name == MERGE_PROBE_MATCHED => Ok(*matched),
            _ => Err(RouterError::InvalidArgument(
                "a MERGE probe row is one matched flag".into(),
            )),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use gleaph_gql_ic::GqlWireRow;

    use super::*;

    fn blob(rows: &[GqlWireValue]) -> Vec<u8> {
        GqlWireRows {
            rows: rows
                .iter()
                .map(|value| GqlWireRow {
                    columns: vec![(MERGE_PROBE_MATCHED.to_owned(), value.clone())],
                })
                .collect(),
        }
        .encode_blob()
        .expect("encode")
    }

    #[test]
    fn a_probe_says_which_rows_matched_in_order() {
        let rows = blob(&[GqlWireValue::Bool(false), GqlWireValue::Bool(true)]);
        assert_eq!(matched_rows(Some(&rows)).expect("rows"), vec![false, true]);
        assert_eq!(
            matched_rows(Some(&blob(&[]))).expect("none"),
            Vec::<bool>::new()
        );
        assert!(matched_rows(Some(&blob(&[GqlWireValue::Int64(1)]))).is_err());
        assert!(matched_rows(None).is_err());
    }
}
