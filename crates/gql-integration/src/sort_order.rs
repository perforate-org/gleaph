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
}
