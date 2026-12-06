//! Cypher's string and list functions ([`CypherFunction`]), evaluated on argument values.
//!
//! A null argument gives null. `keys` and `properties` read a record: the query evaluator
//! passes a bound vertex or edge as the record of its properties.

use core::fmt;

use leaph_gql::Value;
use leaph_gql::ast::CypherFunction;

/// The most elements `range` makes, so one call cannot exhaust the canister heap.
const RANGE_LIMIT: u64 = 1_000_000;

/// Why a [`CypherFunction`] call has no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CypherFunctionProblem {
    /// An argument of the wrong type, or the wrong number of arguments.
    InvalidArgument,
    /// `substring` from a negative start or with a negative length.
    NegativeIndex,
    /// `range` with a step of zero.
    ZeroStep,
    /// `range` with more than [`RANGE_LIMIT`] elements.
    RangeTooLarge,
}

/// A failed [`CypherFunction`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CypherFunctionError {
    function: CypherFunction,
    problem: CypherFunctionProblem,
}

impl fmt::Display for CypherFunctionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.function.name();
        match self.problem {
            CypherFunctionProblem::InvalidArgument => write!(f, "{name}() got an invalid argument"),
            CypherFunctionProblem::NegativeIndex => {
                write!(f, "{name}() takes a start and length of at least 0")
            }
            CypherFunctionProblem::ZeroStep => write!(f, "{name}() takes a step other than 0"),
            CypherFunctionProblem::RangeTooLarge => {
                write!(f, "{name}() makes at most {RANGE_LIMIT} elements")
            }
        }
    }
}

/// The value of `function` applied to `args`.
pub(crate) fn eval_cypher_function(
    function: CypherFunction,
    args: Vec<Value>,
) -> Result<Value, CypherFunctionError> {
    let fail = |problem| CypherFunctionError { function, problem };
    if args.iter().any(|arg| matches!(arg, Value::Null)) {
        return Ok(Value::Null);
    }
    let invalid = || fail(CypherFunctionProblem::InvalidArgument);
    match (function, args.as_slice()) {
        (CypherFunction::Replace, [Value::Text(text), Value::Text(search), Value::Text(with)]) => {
            Ok(Value::Text(text.replace(search.as_str(), with)))
        }
        (CypherFunction::Split, [Value::Text(text), delimiter]) => split(text, delimiter)
            .map(|parts| Value::List(parts.into_iter().map(Value::Text).collect()))
            .ok_or_else(invalid),
        (CypherFunction::Substring, [Value::Text(text), start, rest @ ..]) => {
            let index = |value: &Value| {
                integer(value).ok_or_else(invalid).and_then(|n| {
                    usize::try_from(n).map_err(|_| fail(CypherFunctionProblem::NegativeIndex))
                })
            };
            let start = index(start)?;
            let length = match rest {
                [] => usize::MAX,
                [length] => index(length)?,
                _ => return Err(invalid()),
            };
            Ok(Value::Text(text.chars().skip(start).take(length).collect()))
        }
        (CypherFunction::Reverse, [Value::Text(text)]) => {
            Ok(Value::Text(text.chars().rev().collect()))
        }
        (CypherFunction::Reverse, [Value::List(items)]) => {
            Ok(Value::List(items.iter().rev().cloned().collect()))
        }
        (CypherFunction::Keys, [Value::Record(fields)]) => Ok(Value::List(
            fields
                .iter()
                .map(|(name, _)| Value::Text(name.clone()))
                .collect(),
        )),
        (CypherFunction::Properties, [record @ Value::Record(_)]) => Ok(record.clone()),
        (CypherFunction::Range, [start, end, rest @ ..]) => {
            let step = match rest {
                [] => 1,
                [step] => integer(step).ok_or_else(invalid)?,
                _ => return Err(invalid()),
            };
            let (Some(start), Some(end)) = (integer(start), integer(end)) else {
                return Err(invalid());
            };
            range(start, end, step).map_err(fail)
        }
        (CypherFunction::Head, [Value::List(items)]) => {
            Ok(items.first().cloned().unwrap_or(Value::Null))
        }
        (CypherFunction::Last, [Value::List(items)]) => {
            Ok(items.last().cloned().unwrap_or(Value::Null))
        }
        (CypherFunction::Tail, [Value::List(items)]) => {
            Ok(Value::List(items.iter().skip(1).cloned().collect()))
        }
        _ => Err(invalid()),
    }
}

/// The parts of `text` between `delimiter`s: a string, or a list of strings any of which
/// splits. An empty delimiter splits into characters.
fn split(text: &str, delimiter: &Value) -> Option<Vec<String>> {
    let delimiters: Vec<&str> = match delimiter {
        Value::Text(one) => vec![one.as_str()],
        Value::List(many) => many
            .iter()
            .map(|item| match item {
                Value::Text(one) => Some(one.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?,
        _ => return None,
    };
    if delimiters.iter().all(|one| one.is_empty()) {
        return Some(text.chars().map(String::from).collect());
    }
    let mut parts = Vec::new();
    let mut part_start = 0;
    let mut at = 0;
    while at < text.len() {
        let rest = text.get(at..)?;
        match delimiters
            .iter()
            .filter(|one| !one.is_empty())
            .find(|one| rest.starts_with(**one))
        {
            Some(found) => {
                parts.push(text.get(part_start..at)?.to_owned());
                at = at.checked_add(found.len())?;
                part_start = at;
            }
            None => at = at.checked_add(rest.chars().next()?.len_utf8())?,
        }
    }
    parts.push(text.get(part_start..)?.to_owned());
    Some(parts)
}

/// The integers from `start` to `end` inclusive, `step` apart.
fn range(start: i64, end: i64, step: i64) -> Result<Value, CypherFunctionProblem> {
    if step == 0 {
        return Err(CypherFunctionProblem::ZeroStep);
    }
    let span = i128::from(end) - i128::from(start);
    let count = if (span >= 0) == (step > 0) || span == 0 {
        span / i128::from(step) + 1
    } else {
        0
    };
    if count > i128::from(RANGE_LIMIT) {
        return Err(CypherFunctionProblem::RangeTooLarge);
    }
    let mut items = Vec::new();
    let mut next = i128::from(start);
    for _ in 0..count {
        items.push(Value::Int64(
            i64::try_from(next).map_err(|_| CypherFunctionProblem::RangeTooLarge)?,
        ));
        next += i128::from(step);
    }
    Ok(Value::List(items))
}

/// A signed or unsigned integer value as `i64`.
fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u128().and_then(|n| i64::try_from(n).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(function: CypherFunction, args: &[Value]) -> Result<Value, CypherFunctionError> {
        eval_cypher_function(function, args.to_vec())
    }

    fn text(s: &str) -> Value {
        Value::Text(s.to_owned())
    }

    fn ints(items: &[i64]) -> Value {
        Value::List(items.iter().copied().map(Value::Int64).collect())
    }

    fn texts(items: &[&str]) -> Value {
        Value::List(items.iter().copied().map(text).collect())
    }

    #[test]
    fn strings() {
        assert_eq!(
            call(
                CypherFunction::Replace,
                &[text("banana"), text("an"), text("o")]
            ),
            Ok(text("booa"))
        );
        assert_eq!(
            call(CypherFunction::Split, &[text("a,b,,c"), text(",")]),
            Ok(texts(&["a", "b", "", "c"]))
        );
        assert_eq!(
            call(CypherFunction::Split, &[text("a,b;c"), texts(&[",", ";"])]),
            Ok(texts(&["a", "b", "c"]))
        );
        assert_eq!(
            call(CypherFunction::Split, &[text("日本"), text("")]),
            Ok(texts(&["日", "本"]))
        );
        assert_eq!(
            call(
                CypherFunction::Substring,
                &[text("日本語です"), Value::Int64(1), Value::Int64(2)]
            ),
            Ok(text("本語"))
        );
        assert_eq!(
            call(CypherFunction::Substring, &[text("abc"), Value::Int64(1)]),
            Ok(text("bc"))
        );
        assert_eq!(
            call(CypherFunction::Substring, &[text("abc"), Value::Int64(9)]),
            Ok(text(""))
        );
        assert!(call(CypherFunction::Substring, &[text("abc"), Value::Int64(-1)]).is_err());
        assert_eq!(
            call(CypherFunction::Reverse, &[text("abc")]),
            Ok(text("cba"))
        );
        assert_eq!(
            call(
                CypherFunction::Replace,
                &[Value::Null, text("a"), text("b")]
            ),
            Ok(Value::Null)
        );
        assert!(
            call(
                CypherFunction::Replace,
                &[Value::Int64(1), text("a"), text("b")]
            )
            .is_err()
        );
    }

    #[test]
    fn lists() {
        assert_eq!(
            call(CypherFunction::Reverse, &[ints(&[1, 2, 3])]),
            Ok(ints(&[3, 2, 1]))
        );
        assert_eq!(
            call(CypherFunction::Head, &[ints(&[1, 2])]),
            Ok(Value::Int64(1))
        );
        assert_eq!(
            call(CypherFunction::Last, &[ints(&[1, 2])]),
            Ok(Value::Int64(2))
        );
        assert_eq!(call(CypherFunction::Head, &[ints(&[])]), Ok(Value::Null));
        assert_eq!(call(CypherFunction::Tail, &[ints(&[1, 2])]), Ok(ints(&[2])));
        assert_eq!(call(CypherFunction::Tail, &[ints(&[])]), Ok(ints(&[])));
        let record = Value::Record(vec![("a".to_owned(), Value::Int64(1))]);
        assert_eq!(
            call(CypherFunction::Keys, std::slice::from_ref(&record)),
            Ok(texts(&["a"]))
        );
        assert_eq!(
            call(CypherFunction::Properties, std::slice::from_ref(&record)),
            Ok(record)
        );
    }

    #[test]
    fn ranges() {
        let r = |args: &[i64]| {
            call(
                CypherFunction::Range,
                &args.iter().copied().map(Value::Int64).collect::<Vec<_>>(),
            )
        };
        assert_eq!(r(&[1, 3]), Ok(ints(&[1, 2, 3])));
        assert_eq!(r(&[0, 10, 4]), Ok(ints(&[0, 4, 8])));
        assert_eq!(r(&[3, 1, -1]), Ok(ints(&[3, 2, 1])));
        assert_eq!(r(&[3, 1]), Ok(ints(&[])));
        assert_eq!(r(&[2, 2]), Ok(ints(&[2])));
        assert_eq!(
            r(&[i64::MAX - 1, i64::MAX]),
            Ok(ints(&[i64::MAX - 1, i64::MAX]))
        );
        assert!(r(&[1, 3, 0]).is_err());
        assert!(r(&[0, 10_000_000]).is_err());
    }
}
