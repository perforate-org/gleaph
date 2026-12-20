//! How `ORDER BY` compares two key values: the Graph sorts its rows by it, and the Router sorts
//! the rows of several shards by it again (ADR 0169).

use std::cmp::Ordering;

use leaph_gql::Value;
use leaph_gql::ast::{NullOrder, SortDirection};
use leaph_gql::value::cmp::compare_values;

/// Two sort key values `ORDER BY` cannot order.
#[derive(Clone, Debug, PartialEq)]
pub struct Incomparable {
    /// The value on the left of the comparison.
    pub left: Value,
    /// The value on the right of the comparison.
    pub right: Value,
}

/// The order of two values of one sort key: `NULL` sorts last ascending and first descending
/// unless `null_order` says otherwise.
///
/// # Errors
///
/// Returns [`Incomparable`] for two non-null values of kinds that do not compare.
pub fn compare_sort_values(
    left: &Value,
    right: &Value,
    direction: Option<SortDirection>,
    null_order: Option<NullOrder>,
) -> Result<Ordering, Incomparable> {
    let descending = matches!(
        direction,
        Some(SortDirection::Desc | SortDirection::Descending)
    );
    let nulls_first = match null_order {
        Some(NullOrder::First) => true,
        Some(NullOrder::Last) => false,
        None => descending,
    };
    let null_side = |null_first: bool| {
        if null_first {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    };
    match (left == &Value::Null, right == &Value::Null) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => return Ok(null_side(nulls_first)),
        (false, true) => return Ok(null_side(nulls_first).reverse()),
        (false, false) => {}
    }
    let ordering = compare_values(left, right).ok_or_else(|| Incomparable {
        left: left.clone(),
        right: right.clone(),
    })?;
    Ok(if descending {
        ordering.reverse()
    } else {
        ordering
    })
}

/// Sorts `items` stably by `compare`, failing with the first error `compare` returns.
///
/// A merge sort over the input's ascending runs: `O(n log n)` comparisons, `n - 1` for input
/// already in order. Every pair that ends up next to each other has been compared, so two keys
/// `ORDER BY` cannot order fail the sort whenever they would have to sit side by side.
///
/// # Errors
///
/// Returns the first error `compare` returns; the items are dropped.
pub fn try_sort_by<T, E>(
    items: Vec<T>,
    mut compare: impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<Vec<T>, E> {
    let mut runs = ascending_runs(items, &mut compare)?;
    while runs.len() > 1 {
        let mut merged = Vec::with_capacity(runs.len().div_ceil(2));
        let mut pending = runs.into_iter();
        while let Some(left) = pending.next() {
            merged.push(match pending.next() {
                Some(right) => merge(left, right, &mut compare)?,
                None => left,
            });
        }
        runs = merged;
    }
    Ok(runs.into_iter().next().unwrap_or_default())
}

/// `items` cut where an item sorts strictly before the one ahead of it.
fn ascending_runs<T, E>(
    items: Vec<T>,
    compare: &mut impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<Vec<Vec<T>>, E> {
    let mut runs: Vec<Vec<T>> = Vec::new();
    let mut run: Vec<T> = Vec::new();
    for item in items {
        if let Some(last) = run.last()
            && compare(&item, last)? == Ordering::Less
        {
            runs.push(std::mem::take(&mut run));
        }
        run.push(item);
    }
    if !run.is_empty() {
        runs.push(run);
    }
    Ok(runs)
}

/// The items of two sorted runs in order, `left`'s first among equals.
fn merge<T, E>(
    left: Vec<T>,
    right: Vec<T>,
    compare: &mut impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<Vec<T>, E> {
    let mut out = Vec::with_capacity(left.len().saturating_add(right.len()));
    let mut left = left.into_iter().peekable();
    let mut right = right.into_iter().peekable();
    while let (Some(first), Some(second)) = (left.peek(), right.peek()) {
        let next = if compare(second, first)? == Ordering::Less {
            right.next()
        } else {
            left.next()
        };
        out.extend(next);
    }
    out.extend(left);
    out.extend(right);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nulls_go_last_ascending_and_first_descending_by_default() {
        let null = Value::Null;
        let one = Value::Int64(1);
        assert_eq!(
            compare_sort_values(&null, &one, None, None),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            compare_sort_values(&null, &one, Some(SortDirection::Desc), None),
            Ok(Ordering::Less)
        );
        assert_eq!(
            compare_sort_values(&one, &null, None, Some(NullOrder::First)),
            Ok(Ordering::Greater)
        );
    }

    #[test]
    fn descending_reverses_values() {
        assert_eq!(
            compare_sort_values(
                &Value::Int64(1),
                &Value::Int64(2),
                Some(SortDirection::Descending),
                None
            ),
            Ok(Ordering::Greater)
        );
    }

    #[test]
    fn try_sort_by_is_stable_and_matches_a_std_sort() {
        let mut seed = 7_u64;
        for len in 0..200_usize {
            let items: Vec<(u64, usize)> = (0..len)
                .map(|at| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    ((seed >> 33) % 8, at)
                })
                .collect();
            let mut expected = items.clone();
            expected.sort_by_key(|item| item.0);
            let sorted = try_sort_by(items, |left, right| Ok::<_, ()>(left.0.cmp(&right.0)));
            assert_eq!(sorted, Ok(expected));
        }
    }

    #[test]
    fn try_sort_by_compares_sorted_input_once_per_neighbour() {
        let mut comparisons = 0;
        let sorted = try_sort_by((0..100).collect(), |left: &i32, right| {
            comparisons += 1;
            Ok::<_, ()>(left.cmp(right))
        });
        assert_eq!(sorted, Ok((0..100).collect()));
        assert_eq!(comparisons, 99);
    }

    #[test]
    fn try_sort_by_fails_on_keys_that_do_not_compare() {
        let keys = vec![
            Value::Int64(3),
            Value::Null,
            Value::Text("a".into()),
            Value::Int64(1),
        ];
        let sorted = try_sort_by(keys, |left, right| {
            compare_sort_values(left, right, None, None)
        });
        assert!(sorted.is_err());
    }
}
