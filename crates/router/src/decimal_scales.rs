//! How many digits after the point the decimals of a result are written with.
//!
//! A stored decimal keeps no zeros at its end: `2.50` in a `DECIMAL(10, 2)` property is `2.5`, as
//! is every sum that comes to it. The digits belong to the column's type, so the Router reads them
//! from the types of the planned block and names them beside the merged rows.

use gleaph_gql_ic_wire::DecimalScale;
use leaph_gql::ast::StatementBlock;
use leaph_gql::type_check::types::shown_scale;
use leaph_gql::type_check::{PropertySchema, infer_statement_block_output_types_with_schema};
use std::collections::BTreeMap;

/// The columns of `block`'s result whose type is a decimal of declared scale under `schema`.
///
/// Of columns with the same name, which a row cannot tell apart, only those that agree are named.
pub(crate) fn decimal_scales(
    block: &StatementBlock,
    schema: &dyn PropertySchema,
) -> Vec<DecimalScale> {
    let mut columns: BTreeMap<String, Option<u32>> = BTreeMap::new();
    for (column, ty) in infer_statement_block_output_types_with_schema(block, schema) {
        let scale = shown_scale(&ty);
        columns
            .entry(column)
            .and_modify(|known| *known = known.filter(|known| Some(*known) == scale))
            .or_insert(scale);
    }
    columns
        .into_iter()
        .filter_map(|(column, scale)| {
            Some(DecimalScale {
                column,
                scale: scale?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql::type_check::NoSchema;

    fn scales(query: &str) -> Vec<(String, u32)> {
        let program = leaph_gql::parser::parse(query).expect("parse");
        let block = program
            .transaction_activity
            .and_then(|activity| activity.body)
            .expect("a statement block");
        decimal_scales(&block, &NoSchema)
            .into_iter()
            .map(|named| (named.column, named.scale))
            .collect()
    }

    #[test]
    fn only_columns_of_declared_scale_are_named() {
        assert_eq!(
            scales("RETURN CAST(1 AS DECIMAL(9, 2)) AS a, CAST(1 AS DECIMAL) AS b, 1 AS c"),
            [("a".to_owned(), 2)]
        );
    }

    #[test]
    fn columns_that_share_a_name_are_named_only_where_they_agree() {
        let expr = |scale: u32| format!("CAST(1 AS DECIMAL(9, {scale}))");
        assert_eq!(
            scales(&format!("RETURN {}, {}", expr(2), expr(2))),
            [("expr".to_owned(), 2)]
        );
        assert_eq!(scales(&format!("RETURN {}, {}", expr(2), expr(3))), []);
        assert_eq!(scales(&format!("RETURN 1, {}", expr(3))), []);
    }
}
