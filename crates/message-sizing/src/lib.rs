#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::exhaustive_structs,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![no_std]

//! Adaptive sizing for prefix-shaped encoded messages.
//!
//! The crate deliberately does not depend on Candid or on any canister type. Callers provide a
//! measurement closure that builds and encodes the candidate payload. The returned hint is only an
//! optimization: every reuse still performs an authoritative measurement before the payload is
//! sent.

/// A sizing policy for a prefix-shaped payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizingPolicy {
    /// Hard encoded-byte limit. A candidate above this limit cannot be sent.
    pub hard_limit_bytes: usize,
    /// Preferred target below the hard limit. The initial estimate aims here so that later
    /// changes in entry shape retain headroom.
    pub target_bytes: usize,
    /// Number of entries to use for the first measurement when no reusable hint exists.
    pub sample_entries: usize,
}

/// Current portable ICP inter-canister message ceiling: the cross-subnet inter-canister message
/// payload limit (2 MiB). A same-subnet request may carry up to 10 MiB, but Gleaph does not rely on
/// canisters sharing a subnet. Keep this as a policy input rather than baking it into callers: if
/// the platform raises the ceiling, only this constant needs updating. A reply to a client is
/// bounded by [`ReplyExecution::max_reply_bytes`] instead.
pub const MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// ICP "Max response size (replicated execution)": the reply of an update call.
pub const MAX_REPLICATED_REPLY_BYTES: usize = 2 * 1024 * 1024;

/// ICP "Max response size (non-replicated execution, query calls)": the reply of a query or
/// composite query call.
pub const MAX_NON_REPLICATED_REPLY_BYTES: usize = 3 * 1024 * 1024;

/// How the canister method that produces a reply executes, which selects the ICP reply-size
/// ceiling (ICP resource limits, "Message limits").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyExecution {
    /// An update call.
    Replicated,
    /// A query or composite query call.
    NonReplicated,
}

impl ReplyExecution {
    /// The ICP reply-size ceiling in bytes for a method that executes this way.
    #[must_use]
    pub const fn max_reply_bytes(self) -> usize {
        match self {
            Self::Replicated => MAX_REPLICATED_REPLY_BYTES,
            Self::NonReplicated => MAX_NON_REPLICATED_REPLY_BYTES,
        }
    }
}

/// Fixed headroom reserved below the current platform ceiling for envelope growth and policy
/// drift. The target is derived from the current ceiling minus this value.
pub const INTER_CANISTER_MESSAGE_HEADROOM_BYTES: usize = 500 * 1024;

/// Target encoded size for an inter-canister payload: the portable ceiling minus
/// [`INTER_CANISTER_MESSAGE_HEADROOM_BYTES`].
pub const INTER_CANISTER_TARGET_PAYLOAD_BYTES: usize =
    MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES - INTER_CANISTER_MESSAGE_HEADROOM_BYTES;

/// Entries measured for the first size sample of an inter-canister payload when no hint exists.
pub const INTER_CANISTER_INITIAL_SAMPLE_ENTRIES: usize = 96;

impl SizingPolicy {
    /// Builds a policy from its parts as given. Out-of-range values (zero limits, a target above
    /// the hard limit) are clamped when the policy is used, not here.
    #[must_use]
    pub const fn new(hard_limit_bytes: usize, target_bytes: usize, sample_entries: usize) -> Self {
        Self {
            hard_limit_bytes,
            target_bytes,
            sample_entries,
        }
    }

    /// The portable ICP inter-canister policy. Its target is always derived from the current
    /// platform ceiling minus the fixed headroom, so an increased ceiling is used automatically.
    #[must_use]
    pub const fn inter_canister() -> Self {
        Self::new(
            MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES,
            INTER_CANISTER_TARGET_PAYLOAD_BYTES,
            INTER_CANISTER_INITIAL_SAMPLE_ENTRIES,
        )
    }

    fn normalized(self) -> Self {
        let hard = self.hard_limit_bytes.max(1);
        Self {
            hard_limit_bytes: hard,
            target_bytes: self.target_bytes.max(1).min(hard),
            sample_entries: self.sample_entries.max(1),
        }
    }
}

/// A previously observed prefix count. Hints are shape-specific caller-owned optimization state;
/// they are never correctness state and must not be shared across unrelated payload shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeHint {
    /// Prefix entry count that fitted the last payload of the same shape.
    pub entry_count: usize,
}

impl SizeHint {
    /// Wraps an observed entry count; it is clamped to the payload length when used.
    #[must_use]
    pub const fn new(entry_count: usize) -> Self {
        Self { entry_count }
    }
}

/// A measured prefix that fits the hard limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FittedPrefix {
    /// Number of leading entries in the prefix; at least 1.
    pub entry_count: usize,
    /// Measured encoded size of the payload holding that prefix; at most the hard limit.
    pub encoded_bytes: usize,
}

/// Measurement or admission failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitError<E> {
    /// The caller's candidate construction or encoding failed.
    Measure(E),
    /// Even one entry (or the fixed envelope) cannot fit the hard limit.
    NoEntryFits {
        /// Measured size of the smallest candidate tried (the empty envelope or one entry).
        encoded_bytes: usize,
        /// The normalized hard limit it exceeded.
        hard_limit_bytes: usize,
    },
}

/// Find a target-sized fitting prefix using a measured sample and an optional reusable hint.
///
/// `measure(count)` must return the encoded byte length for the complete payload containing the
/// first `count` entries. The function assumes prefix sizes are monotone for the supplied payload
/// shape, which is true for the Candid vectors used by the canister batch envelopes. The target is
/// intentionally below the hard limit; this avoids consuming transport-specific envelope overhead
/// that is not included in the canister argument measurement. Every returned result is based on an
/// actual final measurement; estimates and hints only reduce probes.
///
/// Returns `Ok(None)` when `length` is zero.
///
/// # Errors
///
/// Returns [`FitError::Measure`] when `measure` fails, and [`FitError::NoEntryFits`] when the
/// empty envelope or a single-entry prefix already exceeds the hard limit.
pub fn adaptive_fitting_prefix<E, F>(
    length: usize,
    hint: Option<SizeHint>,
    policy: SizingPolicy,
    mut measure: F,
) -> Result<Option<FittedPrefix>, FitError<E>>
where
    F: FnMut(usize) -> Result<usize, E>,
{
    if length == 0 {
        return Ok(None);
    }
    let policy = policy.normalized();

    let mut candidate = if let Some(hint) = hint {
        hint.entry_count.clamp(1, length)
    } else {
        let sample = policy.sample_entries.min(length).max(1);
        let base = measure(0).map_err(FitError::Measure)?;
        if base > policy.hard_limit_bytes {
            return Err(FitError::NoEntryFits {
                encoded_bytes: base,
                hard_limit_bytes: policy.hard_limit_bytes,
            });
        }
        let sample_bytes = measure(sample).map_err(FitError::Measure)?;
        estimate_count(length, policy, base, sample, sample_bytes)
    };

    let mut measured = measure(candidate).map_err(FitError::Measure)?;
    if hint.is_some() && measured > policy.hard_limit_bytes {
        // A cached count is shape-specific. If it no longer fits, discard it and re-estimate from
        // a fresh fixed-size sample instead of repeatedly retrying a stale hint.
        let sample = policy.sample_entries.min(length).max(1);
        let base = measure(0).map_err(FitError::Measure)?;
        if base > policy.hard_limit_bytes {
            return Err(FitError::NoEntryFits {
                encoded_bytes: base,
                hard_limit_bytes: policy.hard_limit_bytes,
            });
        }
        let sample_bytes = measure(sample).map_err(FitError::Measure)?;
        candidate = estimate_count(length, policy, base, sample, sample_bytes);
        measured = measure(candidate).map_err(FitError::Measure)?;
    }
    while measured > policy.hard_limit_bytes {
        if candidate == 1 {
            return Err(FitError::NoEntryFits {
                encoded_bytes: measured,
                hard_limit_bytes: policy.hard_limit_bytes,
            });
        }
        let next = proportional_count(candidate, policy.target_bytes, measured)
            .min(candidate.saturating_sub(1))
            .max(1);
        candidate = next;
        measured = measure(candidate).map_err(FitError::Measure)?;
    }

    Ok(Some(FittedPrefix {
        entry_count: candidate,
        encoded_bytes: measured,
    }))
}

fn estimate_count(
    length: usize,
    policy: SizingPolicy,
    base_bytes: usize,
    sample_count: usize,
    sample_bytes: usize,
) -> usize {
    if sample_bytes <= base_bytes {
        return sample_count.min(length).max(1);
    }
    let variable_bytes = sample_bytes.saturating_sub(base_bytes);
    let available = policy.target_bytes.saturating_sub(base_bytes);
    let estimate = ((available as u128).saturating_mul(sample_count as u128)
        / variable_bytes as u128) as usize;
    estimate.clamp(1, length)
}

fn proportional_count(count: usize, target_bytes: usize, measured_bytes: usize) -> usize {
    if measured_bytes == 0 {
        return count.saturating_mul(2).max(count.saturating_add(1));
    }
    ((count as u128).saturating_mul(target_bytes as u128) / measured_bytes as u128) as usize
}

/// What one delivery may carry: the consumer's entry bound and the encoded payload bound.
///
/// The two limits are independent and a page ends at whichever is reached first. Entries are not a
/// proxy for cost - a text posting rebuild and a scalar rekey are both one entry - so the entry
/// bound belongs to the consumer that knows its own cost, and the byte bound is measured here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageBounds {
    /// Most entries the consumer accepts in one delivery.
    pub max_ops: u32,
    /// Hard encoded-byte limit for the delivery.
    pub max_bytes: usize,
}

impl PageBounds {
    /// Builds bounds from an entry bound and a byte bound.
    #[must_use]
    pub const fn new(max_ops: u32, max_bytes: usize) -> Self {
        Self { max_ops, max_bytes }
    }

    /// The portable inter-canister ceiling for the byte half, with no entry bound implied.
    #[must_use]
    pub const fn inter_canister(max_ops: u32) -> Self {
        Self::new(max_ops, INTER_CANISTER_TARGET_PAYLOAD_BYTES)
    }

    /// How many leading entries fit, ending at the first bound that is reached.
    ///
    /// `bytes_of` is the authoritative size of one entry as it will be encoded; the byte bound is
    /// inclusive, so a page that lands exactly on `max_bytes` is accepted. An entry that alone
    /// exceeds the byte bound stops the page instead of being truncated, because a partial entry is
    /// not a delivery unit.
    pub fn fit<T>(&self, entries: &[T], bytes_of: impl Fn(&T) -> usize) -> usize {
        let mut used = 0usize;
        let mut count = 0usize;
        for entry in entries {
            if count as u32 >= self.max_ops {
                break;
            }
            let next = used.saturating_add(bytes_of(entry));
            if next > self.max_bytes {
                break;
            }
            used = next;
            count += 1;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn linear_measure(
        base: usize,
        per_entry: usize,
        limit: usize,
    ) -> impl FnMut(usize) -> Result<usize, ()> {
        move |count| {
            Ok(base
                .saturating_add(count.saturating_mul(per_entry))
                .min(limit + 1))
        }
    }

    #[test]
    fn estimates_a_target_sized_fitting_prefix() {
        let result = adaptive_fitting_prefix(
            2_000,
            None,
            SizingPolicy::new(2_000, 1_500, 10),
            linear_measure(100, 10, 2_000),
        )
        .expect("measurement")
        .expect("non-empty");
        assert_eq!(result.entry_count, 140);
        assert_eq!(result.encoded_bytes, 1_500);
    }

    #[test]
    fn oversized_hint_is_reestimated_from_a_fresh_sample() {
        let result = adaptive_fitting_prefix(
            500,
            Some(SizeHint::new(400)),
            SizingPolicy::new(2_000, 1_500, 10),
            linear_measure(100, 10, 2_000),
        )
        .expect("measurement")
        .expect("non-empty");
        assert_eq!(result.entry_count, 140);
        assert_eq!(result.encoded_bytes, 1_500);
    }

    #[test]
    fn reports_when_one_entry_does_not_fit() {
        let error = adaptive_fitting_prefix(10, None, SizingPolicy::new(100, 75, 4), |count| {
            Ok::<_, ()>(200 + count * 10)
        })
        .expect_err("one entry must be rejected");
        assert_eq!(
            error,
            FitError::NoEntryFits {
                encoded_bytes: 200,
                hard_limit_bytes: 100
            }
        );
    }

    #[test]
    fn keeps_a_cached_hint_as_a_starting_point() {
        let mut calls = Vec::new();
        let result = adaptive_fitting_prefix(
            100,
            Some(SizeHint::new(8)),
            SizingPolicy::new(1_000, 750, 4),
            |count| {
                calls.push(count);
                Ok::<_, ()>(100 + count * 50)
            },
        )
        .expect("measurement")
        .expect("non-empty");
        assert_eq!(result.entry_count, 8);
        assert_eq!(result.encoded_bytes, 500);
        assert_eq!(calls.first().copied(), Some(8));
    }

    #[test]
    fn page_bounds_stop_at_the_first_limit_reached() {
        let entries = [10usize, 10, 10, 10];
        let bytes = |entry: &usize| *entry;

        // The entry bound stops first.
        assert_eq!(PageBounds::new(3, 1_000).fit(&entries, bytes), 3);
        // The byte bound stops first: three entries fit exactly (inclusive), the fourth does not.
        assert_eq!(PageBounds::new(10, 30).fit(&entries, bytes), 3);
        // An entry that alone exceeds the bound stops the page rather than being split.
        assert_eq!(PageBounds::new(10, 5).fit(&entries, bytes), 0);
        // Nothing to deliver.
        assert_eq!(PageBounds::new(10, 30).fit(&[] as &[usize], bytes), 0);
    }

    #[test]
    fn inter_canister_target_is_derived_from_current_limit_and_headroom() {
        assert_eq!(
            INTER_CANISTER_TARGET_PAYLOAD_BYTES,
            MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES - INTER_CANISTER_MESSAGE_HEADROOM_BYTES
        );
        assert_eq!(
            SizingPolicy::inter_canister().target_bytes,
            INTER_CANISTER_TARGET_PAYLOAD_BYTES
        );
    }
}
