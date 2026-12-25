//! Numbers become ones of the declared type when they are written (ADR 0174).

use gleaph_gql_integration::number_type::kept_as;
use gleaph_graph_kernel::declared_number::{DeclaredNumber, DeclaringLabel};
use gleaph_graph_kernel::entry::{EdgeLabelId, PropertyId, VertexLabelId};
use leaph_gql::Value;

/// Makes the `values` of a vertex with `labels` what the shard keeps, by the `declared` types.
pub(crate) fn keep_vertex_values(
    declared: &[DeclaredNumber],
    labels: &[VertexLabelId],
    values: &mut [(PropertyId, Value)],
) {
    let labels = labels.iter().copied().map(DeclaringLabel::Vertex);
    keep(declared, labels, values);
}

/// Makes the `values` of an edge with `label` what the shard keeps, by the `declared` types.
pub(crate) fn keep_edge_values(
    declared: &[DeclaredNumber],
    label: Option<EdgeLabelId>,
    values: &mut [(PropertyId, Value)],
) {
    keep(declared, label.map(DeclaringLabel::Edge), values);
}

fn keep(
    declared: &[DeclaredNumber],
    labels: impl IntoIterator<Item = DeclaringLabel> + Clone,
    values: &mut [(PropertyId, Value)],
) {
    if declared.is_empty() {
        return;
    }
    for (property, value) in values {
        if let Some(number) = DeclaredNumber::of(declared, *property, labels.clone()) {
            *value = kept_as(std::mem::replace(value, Value::Null), number);
        }
    }
}
