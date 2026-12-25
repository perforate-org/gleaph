//! Numbers as the graph type declares them (ADR 0174).

use gleaph_graph_kernel::declared_number::NumberType;
use leaph_gql::Value;
use leaph_gql::ast::{Keyword, ValueType};
use leaph_gql_eval::store::store;

/// `declared` as a type of numbers, if it is one.
#[must_use]
pub fn number_type(declared: &ValueType) -> Option<NumberType> {
    Some(match declared {
        ValueType::NotNull(inner) => return number_type(inner),
        ValueType::Int8 { .. } => NumberType::Int8,
        ValueType::Int16 { .. } => NumberType::Int16,
        ValueType::Int32 { .. } => NumberType::Int32,
        ValueType::Int64 { .. } => NumberType::Int64,
        ValueType::Int128 { .. } => NumberType::Int128,
        ValueType::Int256 { .. } => NumberType::Int256,
        ValueType::IntPrecision { precision, .. } => NumberType::IntPrecision {
            precision: *precision,
        },
        ValueType::Uint8 { .. } => NumberType::Uint8,
        ValueType::Uint16 { .. } => NumberType::Uint16,
        ValueType::Uint32 { .. } => NumberType::Uint32,
        ValueType::Uint64 { .. } => NumberType::Uint64,
        ValueType::Uint128 { .. } => NumberType::Uint128,
        ValueType::Uint256 { .. } => NumberType::Uint256,
        ValueType::UintPrecision { precision, .. } => NumberType::UintPrecision {
            precision: *precision,
        },
        ValueType::Float16 { .. } => NumberType::Float16,
        ValueType::Float32 { .. } => NumberType::Float32,
        ValueType::Float64 { .. } => NumberType::Float64,
        ValueType::Float128 => NumberType::Float128,
        ValueType::Float256 => NumberType::Float256,
        ValueType::FloatPrecision { precision, scale } => NumberType::FloatPrecision {
            precision: *precision,
            scale: *scale,
        },
        ValueType::Decimal {
            precision, scale, ..
        } => NumberType::Decimal {
            precision: *precision,
            scale: *scale,
        },
        _ => return None,
    })
}

/// `number` as GQL writes it.
fn value_type(number: NumberType) -> ValueType {
    let keyword = Keyword::new;
    match number {
        NumberType::Int8 => ValueType::Int8 {
            keyword: keyword("INT8"),
        },
        NumberType::Int16 => ValueType::Int16 {
            keyword: keyword("INT16"),
        },
        NumberType::Int32 => ValueType::Int32 {
            keyword: keyword("INT32"),
        },
        NumberType::Int64 => ValueType::Int64 {
            keyword: keyword("INT64"),
        },
        NumberType::Int128 => ValueType::Int128 {
            keyword: keyword("INT128"),
        },
        NumberType::Int256 => ValueType::Int256 {
            keyword: keyword("INT256"),
        },
        NumberType::IntPrecision { precision } => ValueType::IntPrecision {
            keyword: keyword("INT"),
            precision,
        },
        NumberType::Uint8 => ValueType::Uint8 {
            keyword: keyword("UINT8"),
        },
        NumberType::Uint16 => ValueType::Uint16 {
            keyword: keyword("UINT16"),
        },
        NumberType::Uint32 => ValueType::Uint32 {
            keyword: keyword("UINT32"),
        },
        NumberType::Uint64 => ValueType::Uint64 {
            keyword: keyword("UINT64"),
        },
        NumberType::Uint128 => ValueType::Uint128 {
            keyword: keyword("UINT128"),
        },
        NumberType::Uint256 => ValueType::Uint256 {
            keyword: keyword("UINT256"),
        },
        NumberType::UintPrecision { precision } => ValueType::UintPrecision {
            keyword: keyword("UINT"),
            precision,
        },
        NumberType::Float16 => ValueType::Float16 {
            keyword: keyword("FLOAT16"),
        },
        NumberType::Float32 => ValueType::Float32 {
            keyword: keyword("FLOAT32"),
        },
        NumberType::Float64 => ValueType::Float64 {
            keyword: keyword("FLOAT64"),
        },
        NumberType::Float128 => ValueType::Float128,
        NumberType::Float256 => ValueType::Float256,
        NumberType::FloatPrecision { precision, scale } => {
            ValueType::FloatPrecision { precision, scale }
        }
        NumberType::Decimal { precision, scale } => ValueType::Decimal {
            keyword: keyword("DECIMAL"),
            precision,
            scale,
        },
    }
}

/// `value` as a property declared as a `number` keeps it: a number the type can say becomes one
/// of the type, by the rules of [`store`]. Anything else is kept as written, since a graph type
/// does not refuse values (ADR 0150).
#[must_use]
pub fn kept_as(value: Value, number: NumberType) -> Value {
    if !value.is_numeric() {
        return value;
    }
    store(value.clone(), &value_type(number)).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENTS: NumberType = NumberType::Decimal {
        precision: Some(10),
        scale: Some(2),
    };

    fn decimal(text: &str) -> Value {
        Value::Decimal(text.parse().expect("a decimal"))
    }

    #[test]
    fn a_number_becomes_one_of_the_declared_type() {
        assert_eq!(kept_as(Value::Float64(2.5), CENTS), decimal("2.5"));
        assert_eq!(kept_as(Value::Int64(3), CENTS), decimal("3"));
        assert_eq!(kept_as(decimal("2.505"), CENTS), decimal("2.51"));
        assert_eq!(
            kept_as(Value::Int64(3), NumberType::Float64),
            Value::Float64(3.0)
        );
        assert_eq!(
            kept_as(Value::Float64(3.0), NumberType::Int32),
            Value::Int32(3)
        );
    }

    #[test]
    fn what_the_type_cannot_say_is_kept_as_written() {
        for (value, number) in [
            (Value::Float64(2.5), NumberType::Int64),
            (Value::Int64(300), NumberType::Int8),
            (Value::Int64(-1), NumberType::Uint64),
            (Value::Float64(f64::INFINITY), CENTS),
            (decimal("123456789.5"), CENTS),
            (Value::Text("2.50".into()), CENTS),
            (Value::Null, CENTS),
        ] {
            assert_eq!(kept_as(value.clone(), number), value, "{number:?}");
        }
    }

    #[test]
    fn every_number_type_reads_back_from_the_type_it_is_written_as() {
        let precision = 9;
        for number in [
            NumberType::Int8,
            NumberType::Int16,
            NumberType::Int32,
            NumberType::Int64,
            NumberType::Int128,
            NumberType::Int256,
            NumberType::IntPrecision { precision },
            NumberType::Uint8,
            NumberType::Uint16,
            NumberType::Uint32,
            NumberType::Uint64,
            NumberType::Uint128,
            NumberType::Uint256,
            NumberType::UintPrecision { precision },
            NumberType::Float16,
            NumberType::Float32,
            NumberType::Float64,
            NumberType::Float128,
            NumberType::Float256,
            NumberType::FloatPrecision {
                precision,
                scale: Some(2),
            },
            CENTS,
        ] {
            let not_null = ValueType::NotNull(Box::new(value_type(number)));
            assert_eq!(number_type(&not_null), Some(number));
        }
        assert_eq!(number_type(&ValueType::Date), None);
    }
}
