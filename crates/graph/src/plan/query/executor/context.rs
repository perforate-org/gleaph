//! Per-query execution context threaded through plan operators.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use candid::Principal;
use gleaph_graph_kernel::federation::ElementIdEncodingKey;
use gleaph_graph_kernel::plan_exec::{
    ResolvedLabelTable, ResolvedPropertyTable, SearchChainReceiptRecord,
};
use leaph_gql::Value;
use leaph_gql_planner::plan::AggregateSpec;

use crate::facade::{GraphStore, assert_no_canonical_segment};
use crate::federation::StandaloneFederation;
use crate::gql_execution_context::GqlExecutionContext;
use crate::index::lookup::PropertyIndexLookup;

/// Fixed inputs for one [`super::ops::execute_ops_from`] run.
#[derive(Clone)]
pub(crate) struct ExecuteCtx<'a> {
    pub store: &'a GraphStore,
    pub parameters: &'a BTreeMap<String, Value>,
    pub index: Option<&'a dyn PropertyIndexLookup>,
    pub execution: GqlExecutionContext,
    pub federation: StandaloneFederation,
    /// ADR 0092 chain-survivor receipt slot: the `PlanOp::Search` arm records the
    /// per-shard `{dispatched, chain_survivors}` counts here; the query read path
    /// drains it into the execution result. Clones share the slot, so nested
    /// `execute_ops_from` runs (semi-apply probes) observe the same cell. A second
    /// SEARCH-bearing arm finding a filled slot fails closed (ADR 0092: one SEARCH
    /// binding per query).
    pub search_chain_receipt: Rc<RefCell<Option<SearchChainReceiptRecord>>>,
}

impl<'a> ExecuteCtx<'a> {
    #[inline]
    pub fn new(
        store: &'a GraphStore,
        parameters: &'a BTreeMap<String, Value>,
        index: Option<&'a dyn PropertyIndexLookup>,
        execution: GqlExecutionContext,
    ) -> Self {
        // The per-query `ExecuteCtx` is the chokepoint that hands a
        // `PropertyIndexLookup` to the read path. Acquiring an inter-canister
        // handle from inside a canonical segment would silently extend the
        // critical section across a commit point. Trap at the acquisition
        // boundary so the whole message rolls back.
        assert_no_canonical_segment("executor_context_new");
        Self {
            store,
            parameters,
            index,
            execution,
            federation: StandaloneFederation::from_store(store),
            search_chain_receipt: Rc::new(RefCell::new(None)),
        }
    }

    /// Drains the ADR 0092 chain-survivor receipt recorded by the `PlanOp::Search` arm
    /// (`None` for executions whose plan carries no SEARCH binding).
    #[inline]
    pub fn take_search_chain_receipt(&self) -> Option<SearchChainReceiptRecord> {
        self.search_chain_receipt.borrow_mut().take()
    }

    #[inline]
    pub fn caller(&self) -> Option<Principal> {
        self.execution.caller
    }

    #[inline]
    pub fn expr_evaluator<'b>(
        &'b self,
        aggregate_specs: Option<&'b [AggregateSpec]>,
    ) -> QueryExprEvaluator<'b> {
        QueryExprEvaluator {
            store: self.store,
            parameters: self.parameters,
            aggregate_specs,
            caller: self.caller(),
            resolved_labels: self.execution.resolved_labels.as_ref(),
            resolved_properties: self.execution.resolved_properties.as_ref(),
            element_id_key: crate::element_id_encoding::resolve_or_host_fixture(
                self.execution.element_id_encoding_key(),
            ),
        }
    }
}

/// Expression evaluator with access to the active query context.
pub(crate) struct QueryExprEvaluator<'a> {
    pub store: &'a GraphStore,
    pub parameters: &'a BTreeMap<String, Value>,
    /// When set, `ExprKind::Aggregate` reads precomputed results from the row.
    pub aggregate_specs: Option<&'a [AggregateSpec]>,
    /// IC caller for runtime functions such as `MSG_CALLER()`.
    pub caller: Option<Principal>,
    /// Router-resolved labels available to this execution.
    pub resolved_labels: Option<&'a ResolvedLabelTable>,
    /// Router-resolved properties available to this execution.
    pub resolved_properties: Option<&'a ResolvedPropertyTable>,
    /// Router-issued per-graph element-id encoding key (ADR 0019), owned by this evaluator so
    /// `ELEMENT_ID`/path encoding never reads ambient thread-local state across an `await`.
    pub element_id_key: ElementIdEncodingKey,
}

impl QueryExprEvaluator<'_> {
    /// The name the Router resolved for property `id`, if it sent one.
    pub(crate) fn resolved_property_name(
        &self,
        id: gleaph_graph_kernel::entry::PropertyId,
    ) -> Option<&str> {
        self.resolved_properties?
            .properties
            .iter()
            .find(|property| property.id == id)
            .map(|property| property.name.as_str())
    }

    pub(crate) fn resolved_property_id(
        &self,
        name: &str,
    ) -> Option<gleaph_graph_kernel::entry::PropertyId> {
        if let Some(properties) = self.resolved_properties {
            return properties
                .properties
                .iter()
                .find(|property| property.name == name)
                .map(|property| property.id);
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            Some(crate::test_labels::property_id_for_name(name))
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }
}
