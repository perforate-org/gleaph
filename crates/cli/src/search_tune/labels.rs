//! The relevance labels `gleaph search tune` reads: one JSON object per line with the question
//! `q` and its relevant documents, named by the values of the `--id` property:
//!
//! - `{"q": "…", "relevant": ["d1", "d2"]}`: every listed document has grade 1;
//! - `{"q": "…", "relevant": {"d1": 2, "d2": 1}}`: graded, string ids;
//! - `{"q": "…", "relevant": [{"id": 7, "grade": 2}, 8]}`: graded, ids of any type.
//!
//! An id is a JSON string or integer and must have the property's type. A grade of 0 is not
//! relevant.

use std::collections::BTreeMap;

use gleaph_gql_ic_wire::GqlWireValue;
use gleaph_gql_params::{GqlValue, gql_param_value};
use serde::Deserialize;

/// A document id as the labels and the `--id` property write it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LabelId {
    /// An integer id.
    Int(i64),
    /// A string id.
    Text(String),
}

impl LabelId {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::String(text) => Some(Self::Text(text.clone())),
            serde_json::Value::Number(number) => number.as_i64().map(Self::Int),
            _ => None,
        }
    }

    /// The id a query row's property value holds.
    #[must_use]
    pub fn from_wire(value: &GqlWireValue) -> Option<Self> {
        match value {
            GqlWireValue::Text(text) => Some(Self::Text(text.clone())),
            GqlWireValue::Int8(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Int16(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Int32(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Int64(v) => Some(Self::Int(*v)),
            GqlWireValue::Uint8(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Uint16(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Uint32(v) => Some(Self::Int((*v).into())),
            GqlWireValue::Uint64(v) => i64::try_from(*v).ok().map(Self::Int),
            _ => None,
        }
    }

    /// The id as a query parameter value.
    #[must_use]
    pub fn to_param(&self) -> GqlValue {
        match self {
            Self::Int(v) => gql_param_value(*v),
            Self::Text(text) => gql_param_value(text.clone()),
        }
    }
}

/// One labelled question: its text and the grade of each relevant document.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    /// The question text, the statement's question parameter.
    pub question: String,
    /// Each relevant document's grade, above 0.
    pub relevant: BTreeMap<LabelId, f64>,
}

#[derive(Deserialize)]
struct Line {
    q: String,
    relevant: serde_json::Value,
}

/// A grade: a finite number, not negative.
fn grade_of(value: &serde_json::Value) -> Option<f64> {
    value.as_f64().filter(|g| g.is_finite() && *g >= 0.0)
}

/// One entry of a `relevant` list: an id (grade 1) or `{"id": …, "grade": …}`.
fn list_entry(entry: &serde_json::Value) -> Option<(LabelId, f64)> {
    match entry {
        serde_json::Value::Object(fields) => Some((
            LabelId::from_json(fields.get("id")?)?,
            grade_of(fields.get("grade")?)?,
        )),
        id => Some((LabelId::from_json(id)?, 1.0)),
    }
}

/// Parses labels JSONL; blank lines are skipped.
///
/// # Errors
///
/// Returns a message naming the line when it is not a label object, its question is blank, an
/// entry is not an id or `{id, grade}`, a grade is negative or not a number, or it lists no
/// relevant document.
pub fn parse_labels(text: &str) -> Result<Vec<Label>, String> {
    let mut labels = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let Line { q, relevant } =
            serde_json::from_str(line).map_err(|error| format!("labels line {number}: {error}"))?;
        if q.trim().is_empty() {
            return Err(format!("labels line {number}: q is blank"));
        }
        let entries: Vec<(LabelId, f64)> = match &relevant {
            serde_json::Value::Array(entries) => entries
                .iter()
                .map(|entry| {
                    list_entry(entry).ok_or_else(|| {
                        format!(
                            "labels line {number}: an entry must be a string or integer id, or \
                             {{\"id\": …, \"grade\": n}} with n >= 0"
                        )
                    })
                })
                .collect::<Result<_, _>>()?,
            serde_json::Value::Object(graded) => graded
                .iter()
                .map(|(key, grade)| {
                    grade_of(grade)
                        .map(|grade| (LabelId::Text(key.clone()), grade))
                        .ok_or_else(|| {
                            format!("labels line {number}: grade of {key} must be a number >= 0")
                        })
                })
                .collect::<Result<_, _>>()?,
            _ => {
                return Err(format!(
                    "labels line {number}: relevant must be a list of ids or an object of grades"
                ));
            }
        };
        let relevant: BTreeMap<LabelId, f64> = entries
            .into_iter()
            .filter(|(_, grade)| *grade > 0.0)
            .collect();
        if relevant.is_empty() {
            return Err(format!("labels line {number}: no relevant document"));
        }
        labels.push(Label {
            question: q,
            relevant,
        });
    }
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_graded_objects_and_graded_entries_parse() {
        let labels = parse_labels(concat!(
            "{\"q\": \"a\", \"relevant\": [\"d1\", 7]}\n",
            "\n",
            "{\"q\": \"b\", \"relevant\": {\"7\": 2, \"x\": 0, \"y\": 1}}\n",
            "{\"q\": \"c\", \"relevant\": [{\"id\": 7, \"grade\": 3}, 8]}\n",
        ))
        .unwrap();
        assert_eq!(labels.len(), 3);
        assert_eq!(
            labels[0].relevant.get(&LabelId::Text("d1".into())),
            Some(&1.0)
        );
        assert_eq!(labels[0].relevant.get(&LabelId::Int(7)), Some(&1.0));
        // Object keys are strings; grade 0 is not relevant.
        assert_eq!(
            labels[1].relevant.get(&LabelId::Text("7".into())),
            Some(&2.0)
        );
        assert_eq!(labels[1].relevant.len(), 2);
        assert_eq!(labels[2].relevant.get(&LabelId::Int(7)), Some(&3.0));
        assert_eq!(labels[2].relevant.get(&LabelId::Int(8)), Some(&1.0));
    }

    #[test]
    fn bad_lines_name_their_number() {
        for (text, needle) in [
            ("{\"q\": \" \", \"relevant\": [1]}", "line 1: q is blank"),
            ("{\"q\": \"a\", \"relevant\": []}", "no relevant"),
            ("{\"q\": \"a\", \"relevant\": [true]}", "an entry must be"),
            (
                "{\"q\": \"a\", \"relevant\": [{\"id\": 1}]}",
                "an entry must be",
            ),
            ("{\"q\": \"a\", \"relevant\": {\"x\": -1}}", ">= 0"),
            ("{\"q\": \"a\", \"relevant\": 3}", "list of ids"),
        ] {
            let error = parse_labels(text).unwrap_err();
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
}
