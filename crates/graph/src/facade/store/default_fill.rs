//! `GraphStore` default fills (ADR 0149): write a property's declared default into the vertices
//! of a label that existed when the property was added, skipping any vertex whose value for it a
//! write set or removed while the fill ran.

use super::super::stable::DEFAULT_FILLS;
use super::super::stable::default_fills::{DefaultFill, DefaultFills, FillStage};
use super::super::stable::vertex_labels::VertexLabelStore;
use super::GraphStore;
use super::error::GraphStoreError;
use gleaph_graph_kernel::entry::{PropertyId, VertexId};
use gleaph_graph_kernel::federation::{
    DefaultFillAction, DefaultFillFinish, DefaultFillProgress, DefaultFillStep,
};
use leaph_gql::Value;
use std::cell::RefCell;

/// Touched rows dropped by one step once the fill has looked at every vertex.
const CLEAR_BUDGET: u32 = 1024;

thread_local! {
    /// The properties whose fill records writes, read from stable memory on first use. Heap
    /// only: an upgrade drops it and the next write reads it again, and a trap rolls it back
    /// with the stable rows it mirrors.
    static RECORDING: RefCell<Option<Vec<PropertyId>>> = const { RefCell::new(None) };
}

/// Records that a write set or removed `property` on `vertex`, when a fill of `property` runs on
/// this shard, so the fill leaves the vertex as the write left it.
pub(super) fn note_written(vertex: VertexId, property: PropertyId) {
    let recording = RECORDING.with_borrow_mut(|cache| {
        cache
            .get_or_insert_with(|| DEFAULT_FILLS.with_borrow(DefaultFills::recording))
            .contains(&property)
    });
    if recording {
        DEFAULT_FILLS.with_borrow_mut(|fills| fills.touch(property, vertex));
    }
}

fn forget_recording() {
    RECORDING.with_borrow_mut(|cache| *cache = None);
}

fn progress(filled: u32, finished: DefaultFillFinish) -> DefaultFillProgress {
    DefaultFillProgress { filled, finished }
}

impl GraphStore {
    /// Runs one step of a default fill on this shard.
    ///
    /// The first `Advance` of a fill starts it: vertices from the next id this shard allocates
    /// on were created after the property was added and have the default already. A step looks
    /// at no more than `max_vertices` vertices of the label, and gives the default to each one
    /// that is live, has no value for the property, and that no write touched since the fill
    /// began. Once every vertex is looked at, steps drop the touched rows and then report
    /// `Finished`. `Abort` stops the fill and drops its touched rows the same way.
    ///
    /// # Errors
    ///
    /// Returns an error when the default does not decode, when another fill of the property is
    /// still running here, or when writing a vertex fails other than by the vertex being gone.
    /// The vertices filled before the failure stay filled, and the next step goes on after them.
    pub(crate) fn default_fill_step(
        &self,
        step: &DefaultFillStep,
    ) -> Result<DefaultFillProgress, String> {
        let current = DEFAULT_FILLS.with_borrow(|fills| fills.fill(step.property));
        let mut fill = match (current, step.action) {
            (Some(fill), _) if fill.id == step.fill => fill,
            (Some(fill), DefaultFillAction::Advance { .. })
                if matches!(fill.stage, FillStage::Filling | FillStage::Clearing) =>
            {
                return Err(format!(
                    "property {} is still being filled by fill {}",
                    step.property.raw(),
                    fill.id.raw()
                ));
            }
            (_, DefaultFillAction::Abort) => return Ok(progress(0, DefaultFillFinish::Aborted)),
            (_, DefaultFillAction::Advance { .. }) => DefaultFill {
                id: step.fill,
                label: step.label,
                watermark: self.vertex_count(),
                next: 0,
                stage: FillStage::Filling,
                value: step.value.clone(),
            },
        };
        let mut filled = 0;
        match step.action {
            DefaultFillAction::Abort => {
                if fill.stage != FillStage::Finished {
                    fill.stage = FillStage::Aborted;
                }
            }
            DefaultFillAction::Advance { max_vertices } if fill.stage == FillStage::Filling => {
                let outcome = self.fill_vertices(step.property, &mut fill, max_vertices);
                self.save(step.property, &fill);
                filled = outcome?;
            }
            DefaultFillAction::Advance { .. } => {}
        }
        let finished = match fill.stage {
            FillStage::Filling => DefaultFillFinish::Continuing,
            FillStage::Finished => DefaultFillFinish::Finished,
            FillStage::Clearing | FillStage::Aborted => {
                let cleared = DEFAULT_FILLS
                    .with_borrow_mut(|fills| fills.clear_touched(step.property, CLEAR_BUDGET));
                match (cleared < CLEAR_BUDGET, fill.stage) {
                    (false, _) => DefaultFillFinish::Continuing,
                    (true, FillStage::Aborted) => DefaultFillFinish::Aborted,
                    (true, _) => {
                        fill.stage = FillStage::Finished;
                        DefaultFillFinish::Finished
                    }
                }
            }
        };
        self.save(step.property, &fill);
        Ok(progress(filled, finished))
    }

    fn save(&self, property: PropertyId, fill: &DefaultFill) {
        DEFAULT_FILLS.with_borrow_mut(|fills| fills.put_fill(property, fill));
        forget_recording();
    }

    /// Looks at up to `budget` vertices of the fill's label from its cursor, filling those that
    /// need it, and moves the cursor past them. Returns how many it filled.
    fn fill_vertices(
        &self,
        property: PropertyId,
        fill: &mut DefaultFill,
        budget: u32,
    ) -> Result<u32, String> {
        let value = Value::from_binary_bytes(&fill.value)
            .map_err(|error| format!("default fill value does not decode: {error}"))?;
        let mut page = Vec::new();
        let limit = usize::try_from(budget).unwrap_or(usize::MAX);
        let more = VertexLabelStore::vertices_with_label(fill.label, fill.next, limit, &mut page);
        let mut filled = 0u32;
        for vertex in page {
            let id = u32::from(vertex);
            if id >= fill.watermark {
                fill.stage = FillStage::Clearing;
                return Ok(filled);
            }
            fill.next = id.saturating_add(1);
            let skip = self.vertex_property(vertex, property).is_some()
                || DEFAULT_FILLS.with_borrow(|fills| fills.is_touched(property, vertex));
            if skip {
                continue;
            }
            match self.set_vertex_property(vertex, property, value.clone()) {
                Ok(_) => filled = filled.saturating_add(1),
                Err(GraphStoreError::VertexTombstoned) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        match more {
            Some(next) if next < fill.watermark => fill.next = next,
            Some(_) | None => fill.stage = FillStage::Clearing,
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::VertexLabelId;
    use gleaph_graph_kernel::federation::DefaultFillId;

    #[test]
    fn a_fill_gives_the_default_to_old_vertices_a_write_left_alone() {
        let store = GraphStore::new();
        let label = VertexLabelId::from_raw(41);
        let other = VertexLabelId::from_raw(42);
        let property = PropertyId::from_raw(4_100);
        let labelled = |label| {
            let vertex = store.insert_vertex().expect("vertex");
            store.add_vertex_label(vertex, label).expect("label");
            vertex
        };
        let plain = [labelled(label), labelled(label), labelled(label)];
        let kept = labelled(label);
        store
            .set_vertex_property(kept, property, Value::Int64(7))
            .expect("own value");
        let removed = labelled(label);
        let deleted = labelled(label);
        let elsewhere = labelled(other);
        let step = |action| DefaultFillStep {
            fill: DefaultFillId::from_raw(1),
            label,
            property,
            value: Value::Int64(0).to_binary_bytes().expect("value"),
            action,
        };
        let advance = DefaultFillAction::Advance { max_vertices: 2 };
        let first = store.default_fill_step(&step(advance)).expect("first step");
        assert_eq!(first.filled, 2);
        assert_eq!(first.finished, DefaultFillFinish::Continuing);
        // Writes after the fill began: an explicit removal, a deletion and a new vertex.
        store
            .remove_vertex_property(removed, property)
            .expect("remove");
        store.delete_vertex(deleted).expect("delete");
        let new = labelled(label);
        let mut finished = first.finished;
        let mut steps = 0;
        while finished == DefaultFillFinish::Continuing {
            finished = store
                .default_fill_step(&step(advance))
                .expect("step")
                .finished;
            steps += 1;
            assert!(steps < 10, "the fill ends");
        }
        assert_eq!(finished, DefaultFillFinish::Finished);
        for vertex in plain {
            assert_eq!(
                store.vertex_property(vertex, property),
                Some(Value::Int64(0))
            );
        }
        assert_eq!(store.vertex_property(kept, property), Some(Value::Int64(7)));
        assert_eq!(
            store.vertex_property(removed, property),
            None,
            "a removal stays"
        );
        assert_eq!(store.vertex_property(elsewhere, property), None);
        assert_eq!(
            store.vertex_property(new, property),
            None,
            "newer vertices are left"
        );
        // A retried step of a finished fill does nothing, and writes are no longer recorded.
        let again = store.default_fill_step(&step(advance)).expect("retry");
        assert_eq!(
            (again.filled, again.finished),
            (0, DefaultFillFinish::Finished)
        );
        assert!(DEFAULT_FILLS.with_borrow(|fills| fills.recording().is_empty()));
        assert!(!DEFAULT_FILLS.with_borrow(|fills| fills.is_touched(property, removed)));
    }

    #[test]
    fn an_aborted_fill_stops_and_another_fill_waits_for_a_running_one() {
        let store = GraphStore::new();
        let label = VertexLabelId::from_raw(43);
        let property = PropertyId::from_raw(4_300);
        let vertices: Vec<VertexId> = (0..3)
            .map(|_| {
                let vertex = store.insert_vertex().expect("vertex");
                store.add_vertex_label(vertex, label).expect("label");
                vertex
            })
            .collect();
        let step = |fill, action| DefaultFillStep {
            fill: DefaultFillId::from_raw(fill),
            label,
            property,
            value: Value::Bool(true).to_binary_bytes().expect("value"),
            action,
        };
        let advance = DefaultFillAction::Advance { max_vertices: 1 };
        store.default_fill_step(&step(5, advance)).expect("start");
        assert!(
            store.default_fill_step(&step(6, advance)).is_err(),
            "one fill of a property at a time"
        );
        let aborted = store
            .default_fill_step(&step(5, DefaultFillAction::Abort))
            .expect("abort");
        assert_eq!(aborted.finished, DefaultFillFinish::Aborted);
        let after = store.default_fill_step(&step(5, advance)).expect("after");
        assert_eq!(
            (after.filled, after.finished),
            (0, DefaultFillFinish::Aborted)
        );
        let filled = vertices
            .iter()
            .filter(|vertex| store.vertex_property(**vertex, property).is_some())
            .count();
        assert_eq!(filled, 1, "only the step before the abort wrote");
        // A new fill of the property may start once the old one stopped.
        store
            .default_fill_step(&step(6, advance))
            .expect("new fill");
    }
}
