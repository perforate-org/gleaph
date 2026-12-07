//! The canister's state over the verified core.
//!
//! Stable memory belongs to `gleaph-vector-core`: block 0 is the allocator's superblock, block 1
//! ([`ROOT`]) holds the canister's [`Meta`] (Candid, at most one block), and every index lives in
//! blocks the allocator hands out. Each message opens the memory once, reads the allocator from
//! its superblock and works through the core; nothing on the heap is the truth except caches that
//! [`post_upgrade`] rebuilds.
//!
//! Orderings and clocks are the core's: an older stamp is ignored, a newer one applies, a same
//! stamp with different content is a conflict that leaves the subject as it was. A remove of a
//! subject the index has never seen still records its clock. Deleted clocks are collected once
//! both the graph's acknowledged stamp and the Router's frontier for their shard pass them. That
//! is sound because a shard never reissues a vertex id (lara-graph node ids are not reused, and a
//! test there holds it): no later subject can share a collected clock's key.

use candid::{CandidType, Decode, Deserialize, Encode, Principal};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{
    ShardDetachCursor, ShardDetachPhase, ShardDetachStepResult, ShardId,
};
use gleaph_graph_kernel::vector_index::{
    LateFormat, MAX_EMBEDDING_PASSAGES, MAX_LATE_PASSAGES_PER_SUBJECT,
    MAX_VECTOR_SEARCH_FILTER_CANDIDATES, MAX_VECTOR_SEARCH_TOP_K, VectorCanisterError,
    VectorEmbeddingSyncOp, VectorEncoding, VectorIndexRetireCursor, VectorIndexRetireStep,
    VectorIndexStatus, VectorLatePassage, VectorLateRequest, VectorLateResult,
    VectorMaintenanceProgress, VectorMetric, VectorSearchHit, VectorSearchRequest,
    VectorSearchResult, VectorSubject, VectorSyncBatchOutcome, VectorSyncBatchUnavailable,
    VectorSyncTerminalError, embedding_passage_count,
};
use gleaph_vector_core::ann::{Ann, MAX_PASSAGES};
use gleaph_vector_core::blocks::{BLOCK_WORDS, Blocks};
use gleaph_vector_core::bucket::Key;
use gleaph_vector_core::codec::{Codec, Encoding, Metric};
use gleaph_vector_core::index::{IGeom, Ix, Outcome};
use gleaph_vector_core::partition::PGeom;
use gleaph_vector_core::rows::Geom;
use gleaph_vector_core::stable::StableWords;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};

/// The block holding [`Meta`].
pub const ROOT: u32 = 1;
const MAGIC: u32 = 0x5645_4331;
/// A partition that reaches this many rows splits into two of about half.
pub const SPLIT_AT: u64 = 4000;
/// Buckets one collection step visits per index.
const GC_BUCKETS: u64 = 4;
/// Buckets one detach step visits.
const DETACH_BUCKETS: u64 = 8;
/// Partitions one retirement step frees.
const RETIRE_PARTITIONS: u64 = 16;
/// A batch stops before an operation once this little of its budget is left: an upsert whose
/// partition has no room left splits it on the spot (a backstop when maintenance lags), which at
/// 4096 dimensions takes a few billion instructions.
const BATCH_MAX_INSTRUCTIONS: u64 = 32_000_000_000;
const BATCH_RESERVE_INSTRUCTIONS: u64 = 5_000_000_000;

/// Everything the canister keeps besides the indexes' own blocks.
#[derive(CandidType, Deserialize, Clone, Debug, Default)]
pub struct Meta {
    /// The trusted Router, set at init; `None` until then, and the anonymous principal is never
    /// trusted.
    pub router: Option<Principal>,
    /// The graph every attached shard belongs to, fixed by the first attach.
    pub graph: Option<GraphId>,
    /// Attached shards and the graph canister each one's sync calls must come from.
    pub shards: Vec<(ShardId, Principal)>,
    /// Shards being detached, with their session's generation and resume point.
    pub detaching: Vec<Detach>,
    /// Generation of the most recently begun detach session; each new session takes the next one.
    pub detach_generation: u64,
    /// Per shard: the graph's highest acknowledged stamp and the Router's frontier.
    pub watermarks: Vec<(ShardId, u64, u64)>,
    /// Every index this canister has seen, live or retired; a retired entry stays so that no
    /// late upsert recreates it.
    pub indexes: Vec<IndexMeta>,
}

/// One shard's detach session: the purge walks every index's directory in order.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detach {
    /// The shard being detached; it is no longer attached.
    pub shard: ShardId,
    /// Session generation a resume cursor must echo.
    pub generation: u64,
    /// Position in [`Meta::indexes`] of the index to visit next.
    pub index: u32,
    /// Directory slot of that index to visit next.
    pub slot: u64,
}

/// Lifecycle of one index.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Accepts upserts, removes and searches.
    Live,
    /// Being torn down; the next retirement step.
    Retiring {
        /// Next teardown step: below the partition count, the partition freed next; at it, the
        /// final release of the subject table, record blocks and root.
        next: u64,
    },
    /// Gone for good: no upsert may recreate it.
    Retired,
}

/// One index's definition and its layout in the verified core, enough to reopen it after an
/// upgrade. A retired index never seen live has zero layout fields.
#[derive(CandidType, Deserialize, Clone, Copy, Debug)]
pub struct IndexMeta {
    /// Router-assigned index id, never reused.
    pub index_id: u32,
    /// Element encoding of the stored vectors, fixed by the first upsert.
    pub encoding: VectorEncoding,
    /// Distance metric, fixed by the first upsert.
    pub metric: VectorMetric,
    /// Vector dimensions, fixed by the first upsert.
    pub dims: u16,
    /// Directory block of the index's subject table.
    pub d: u32,
    /// Root block: the partition count, then the partition record blocks.
    pub root: u32,
    /// Rows per partition segment block.
    pub rows: u64,
    /// Most segments one partition may own.
    pub maxb: u64,
    /// Partition records per record block.
    pub k: u64,
    /// Row count at which a partition splits ([`SPLIT_AT`] when created).
    pub split_at: u64,
    /// Whether the index is live, retiring or retired.
    pub state: IndexState,
    /// Directory slot the next collection step visits.
    pub gc_slot: u64,
    /// The token vectors each passage row carries after its vector, fixed by the first
    /// operation; `None` for rows without them.
    pub late: Option<LateFormat>,
}

impl IndexMeta {
    fn codec(&self) -> Codec {
        codec_of(self.encoding, self.metric, self.dims)
    }

    /// Words each row carries after its vector.
    fn tail_words(&self) -> u64 {
        self.late.map_or(0, |late| u64::from(late.tail_words()))
    }

    fn ann(&self) -> Ann {
        let codec = self.codec();
        let ig = IGeom {
            pg: PGeom {
                seg: Geom {
                    rows: self.rows,
                    pw: codec.payload_words() + self.tail_words(),
                },
                maxb: self.maxb,
            },
            k: self.k,
            cw: u64::from(self.dims),
        };
        Ann::open(
            Ix {
                d: self.d,
                root: self.root,
            },
            ig,
            codec,
            self.split_at,
        )
    }
}

fn codec_of(encoding: VectorEncoding, metric: VectorMetric, dims: u16) -> Codec {
    Codec {
        encoding: match encoding {
            VectorEncoding::F32 => Encoding::F32,
            VectorEncoding::F16 => Encoding::F16,
            VectorEncoding::Bf16 => Encoding::Bf16,
            VectorEncoding::I8 => Encoding::I8,
            VectorEncoding::U8 => Encoding::U8,
            VectorEncoding::Binary => Encoding::Binary,
        },
        metric: match metric {
            VectorMetric::L2Squared => Metric::L2,
            VectorMetric::Cosine => Metric::Cosine,
        },
        dims: u32::from(dims),
    }
}

thread_local! {
    static META: RefCell<Meta> = RefCell::new(Meta::default());
    /// Live indexes with their centroid caches, by index id.
    static ANNS: RefCell<BTreeMap<u32, Ann>> = const { RefCell::new(BTreeMap::new()) };
    /// Test seam: report the store unavailable without touching it.
    static UNAVAILABLE: Cell<bool> = const { Cell::new(false) };
    /// A maintenance timer is pending.
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` on index `id`'s heap side, if it is live.
fn with_ann<R>(id: u32, f: impl FnOnce(&mut Ann) -> R) -> Option<R> {
    ANNS.with_borrow_mut(|anns| anns.get_mut(&id).map(f))
}

/// Runs `f` with the allocator and stable memory, opened for this message.
fn with_mem<R>(f: impl FnOnce(&mut Blocks, &mut StableWords) -> R) -> R {
    let mut m = StableWords::open();
    let mut blocks = Blocks::open(&m);
    f(&mut blocks, &mut m)
}

/// Why [`Meta`] could not be written: it no longer fits its block.
struct MetaFull;

fn save(blocks: &Blocks, m: &mut StableWords, meta: &Meta) -> Result<(), MetaFull> {
    let bytes = Encode!(meta).expect("encode vector canister meta");
    let words = 2 + bytes.len().div_ceil(4);
    if words as u64 > BLOCK_WORDS {
        return Err(MetaFull);
    }
    let mut out = vec![0u32; words];
    out[0] = MAGIC;
    out[1] = bytes.len() as u32;
    for (i, b) in bytes.iter().enumerate() {
        out[2 + i / 4] |= u32::from(*b) << (8 * (i % 4));
    }
    blocks.write_words_owned(m, ROOT, 0, &out);
    Ok(())
}

fn load(blocks: &Blocks, m: &StableWords) -> Meta {
    let mut head = [0u32; 2];
    blocks.read_words_block(m, ROOT, 0, &mut head);
    assert_eq!(
        head[0], MAGIC,
        "vector canister root block is not formatted"
    );
    let len = head[1] as usize;
    let mut words = vec![0u32; len.div_ceil(4)];
    blocks.read_words_block(m, ROOT, 2, &mut words);
    let bytes: Vec<u8> = (0..len)
        .map(|i| (words[i / 4] >> (8 * (i % 4))) as u8)
        .collect();
    Decode!(&bytes, Meta).expect("decode vector canister meta")
}

/// Changes [`Meta`] and writes it back. A change that does not fit leaves everything as it was.
fn update_meta<R>(
    blocks: &Blocks,
    m: &mut StableWords,
    f: impl FnOnce(&mut Meta) -> R,
) -> Result<R, MetaFull> {
    let mut meta = META.with_borrow(Clone::clone);
    let r = f(&mut meta);
    save(blocks, m, &meta)?;
    META.set(meta);
    Ok(r)
}

/// Formats stable memory for a fresh install.
pub fn init(router: Principal) {
    let mut m = StableWords::open();
    let mut blocks = Blocks::format(&mut m).expect("format vector stable memory");
    let root = blocks
        .alloc(&mut m)
        .expect("allocate the vector root block");
    assert_eq!(root, ROOT);
    let meta = Meta {
        router: Some(router),
        ..Meta::default()
    };
    if save(&blocks, &mut m, &meta).is_err() {
        unreachable!("an empty meta fits its block");
    }
    META.set(meta);
    ANNS.with_borrow_mut(BTreeMap::clear);
}

/// Reads [`Meta`] back and rebuilds every live index's centroid cache.
pub fn post_upgrade() {
    with_mem(|blocks, m| {
        let meta = load(blocks, m);
        let anns = meta
            .indexes
            .iter()
            .filter(|i| i.state == IndexState::Live)
            .map(|i| {
                let mut ann = i.ann();
                ann.refresh(blocks, m);
                (i.index_id, ann)
            })
            .collect();
        META.set(meta);
        ANNS.set(anns);
    });
    arm_maintenance();
}

/// The trusted Router principal, if init has set one.
#[must_use]
pub fn router() -> Option<Principal> {
    META.with_borrow(|meta| meta.router)
}

/// Test seam: makes [`sync_batch`] report the store unavailable until the next upgrade, without
/// touching stable memory.
pub fn set_unavailable_for_test() {
    UNAVAILABLE.set(true);
}

fn assert_router(caller: Principal) -> Result<(), VectorCanisterError> {
    if caller != Principal::anonymous() && Some(caller) == router() {
        Ok(())
    } else {
        Err(VectorCanisterError::Unauthorized)
    }
}

// The wire's passage limit is the core's.
const _: () = assert!(MAX_EMBEDDING_PASSAGES == MAX_PASSAGES);

fn key_of(subject: VectorSubject) -> Key {
    let VectorSubject::Vertex {
        shard_id,
        vertex_id,
    } = subject;
    Key {
        shard: shard_id.raw(),
        vertex: vertex_id,
        passage: 0,
    }
}

fn subject_of(key: Key) -> VectorSubject {
    VectorSubject::Vertex {
        shard_id: ShardId::new(key.shard),
        vertex_id: key.vertex,
    }
}

// ---------------------------------------------------------------------------------------------
// Shards

/// Router-only: authorizes `canister` to sync embeddings for `shard` of `graph`. The first
/// attach fixes the canister's graph; re-attaching the same pair is a no-op.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router,
/// [`VectorCanisterError::InvalidPrincipalInRegistry`] for an anonymous `canister`,
/// [`VectorCanisterError::DetachInProgress`] while `shard` is being detached,
/// [`VectorCanisterError::GraphOwnershipMismatch`] for a graph other than the fixed one,
/// [`VectorCanisterError::ShardCanisterAlreadyAttached`] when the shard or the canister is
/// attached to a different counterpart, and [`VectorCanisterError::StableGrowFailed`] when the
/// metadata block is full.
pub fn attach_shard(
    caller: Principal,
    graph: GraphId,
    shard: ShardId,
    canister: Principal,
) -> Result<(), VectorCanisterError> {
    assert_router(caller)?;
    if canister == Principal::anonymous() {
        return Err(VectorCanisterError::InvalidPrincipalInRegistry);
    }
    let meta = META.with_borrow(Clone::clone);
    if meta.detaching.iter().any(|d| d.shard == shard) {
        return Err(VectorCanisterError::DetachInProgress);
    }
    if meta.graph.is_some_and(|g| g != graph) {
        return Err(VectorCanisterError::GraphOwnershipMismatch);
    }
    for (s, p) in &meta.shards {
        if (*s == shard) != (*p == canister) {
            return Err(VectorCanisterError::ShardCanisterAlreadyAttached);
        }
        if *s == shard {
            return Ok(());
        }
    }
    with_mem(|blocks, m| {
        update_meta(blocks, m, |meta| {
            meta.graph = Some(graph);
            meta.shards.push((shard, canister));
        })
    })
    .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)
}

/// One bounded step of detaching `shard`: the first step drops the shard's authorization; every
/// step purges the shard's subjects from a few buckets; the last forgets the shard.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router,
/// [`VectorCanisterError::StaleDetachCursor`] when `resume` does not match the shard's
/// active session, and [`VectorCanisterError::StableGrowFailed`] when the metadata block is
/// full.
pub fn detach_shard_step(
    caller: Principal,
    shard: ShardId,
    resume: Option<ShardDetachCursor>,
) -> Result<ShardDetachStepResult, VectorCanisterError> {
    assert_router(caller)?;
    let session =
        META.with_borrow(|meta| meta.detaching.iter().find(|d| d.shard == shard).copied());
    let session = match (resume, session) {
        (Some(cursor), Some(s))
            if cursor.detach_generation == s.generation
                && cursor.phase == ShardDetachPhase::Vertex =>
        {
            s
        }
        (Some(_), _) => return Err(VectorCanisterError::StaleDetachCursor),
        (None, Some(s)) => s,
        (None, None) => {
            let attached = META.with_borrow(|meta| meta.shards.iter().any(|(s, _)| *s == shard));
            if !attached {
                return Ok(ShardDetachStepResult {
                    next: None,
                    examined: 0,
                    removed: 0,
                    done: true,
                });
            }
            with_mem(|blocks, m| {
                update_meta(blocks, m, |meta| {
                    meta.detach_generation += 1;
                    let s = Detach {
                        shard,
                        generation: meta.detach_generation,
                        index: 0,
                        slot: 0,
                    };
                    meta.shards.retain(|(x, _)| *x != shard);
                    meta.detaching.push(s);
                    s
                })
            })
            .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)?
        }
    };
    let indexes = META.with_borrow(|meta| meta.indexes.clone());
    with_mem(|blocks, m| {
        let mut s = session;
        let (mut examined, mut removed) = (0u32, 0u32);
        while examined < DETACH_BUCKETS as u32 && (s.index as usize) < indexes.len() {
            let i = indexes[s.index as usize];
            let next = with_ann(i.index_id, |ann| {
                let (next, purged) = ann.purge_step(blocks, m, shard.raw(), s.slot);
                removed += purged as u32;
                next
            })
            .flatten();
            examined += 1;
            if let Some(x) = next {
                s.slot = x;
            } else {
                s.index += 1;
                s.slot = 0;
            }
        }
        let done = s.index as usize >= indexes.len();
        update_meta(blocks, m, |meta| {
            meta.detaching.retain(|d| d.shard != shard);
            if done {
                meta.watermarks.retain(|(x, _, _)| *x != shard);
            } else {
                meta.detaching.push(s);
            }
        })
        .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)?;
        Ok(ShardDetachStepResult {
            next: (!done).then(|| ShardDetachCursor {
                detach_generation: s.generation,
                phase: ShardDetachPhase::Vertex,
                resume_key: Vec::new(),
            }),
            examined,
            removed,
            done,
        })
    })
}

/// The shard `caller` may write subjects of: `None` for the Router, which may write any.
fn writer_shard(caller: Principal) -> Result<Option<ShardId>, VectorCanisterError> {
    if Some(caller) == router() && caller != Principal::anonymous() {
        return Ok(None);
    }
    META.with_borrow(|meta| {
        meta.shards
            .iter()
            .find(|(_, p)| *p == caller)
            .map(|(s, _)| Some(*s))
            .ok_or(VectorCanisterError::ShardNotAttached)
    })
}

// ---------------------------------------------------------------------------------------------
// Frontier and collection

/// Collection cutoff of `shard`: no later delivery for it is stamped at or below this.
fn cutoff(meta: &Meta, shard: u32) -> u64 {
    meta.watermarks
        .iter()
        .find(|(s, _, _)| s.raw() == shard)
        .map_or(0, |(_, graph, router)| (*graph).min(*router))
}

/// One bounded collection step over every live index.
fn collect_step(blocks: &mut Blocks, m: &mut StableWords) {
    let meta = META.with_borrow(Clone::clone);
    let mut slots = Vec::new();
    for i in meta.indexes.iter().filter(|i| i.state == IndexState::Live) {
        let x = with_ann(i.index_id, |ann| {
            let mut x = i.gc_slot;
            for _ in 0..GC_BUCKETS {
                x = ann.collect_step(blocks, m, x, |s| cutoff(&meta, s)).0;
                if x == 0 {
                    break;
                }
            }
            x
        });
        if let Some(x) = x {
            slots.push((i.index_id, x));
        }
    }
    // A cursor is only a hint: losing it when meta is full restarts collection, nothing more.
    let _ = update_meta(blocks, m, |meta| {
        for (id, x) in slots {
            if let Some(i) = meta.indexes.iter_mut().find(|i| i.index_id == id) {
                i.gc_slot = x;
            }
        }
    });
}

/// Router-only: raises the Router's frontier for `shard` to `frontier` (never lowers it) and runs
/// one collection step for deleted clocks both watermarks have passed.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router,
/// [`VectorCanisterError::ShardNotAttached`] for an unattached shard, and
/// [`VectorCanisterError::StableGrowFailed`] when the metadata block is full.
pub fn advance_router_frontier(
    caller: Principal,
    shard: ShardId,
    frontier: u64,
) -> Result<(), VectorCanisterError> {
    assert_router(caller)?;
    let attached = META.with_borrow(|meta| meta.shards.iter().any(|(s, _)| *s == shard));
    if !attached {
        return Err(VectorCanisterError::ShardNotAttached);
    }
    with_mem(|blocks, m| {
        update_meta(blocks, m, |meta| advance(meta, shard, 0, frontier))
            .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)?;
        collect_step(blocks, m);
        Ok(())
    })
}

fn advance(meta: &mut Meta, shard: ShardId, graph: u64, router: u64) {
    match meta.watermarks.iter_mut().find(|(s, _, _)| *s == shard) {
        Some((_, g, r)) => {
            *g = (*g).max(graph);
            *r = (*r).max(router);
        }
        None => meta.watermarks.push((shard, graph, router)),
    }
}

// ---------------------------------------------------------------------------------------------
// Indexes

/// Router-only: one bounded step of retiring `index_id`, freeing a few partitions. The Router
/// repeats with the returned cursor until `next` is `None`. An index never seen here is recorded
/// as retired at once, so no late upsert recreates it.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router,
/// [`VectorCanisterError::StaleRetireCursor`] when `resume` is given for an index that is not
/// retiring, and [`VectorCanisterError::StableGrowFailed`] when the metadata block is full.
pub fn retire_index_step(
    caller: Principal,
    index_id: u32,
    resume: Option<VectorIndexRetireCursor>,
) -> Result<VectorIndexRetireStep, VectorCanisterError> {
    assert_router(caller)?;
    let i = META.with_borrow(|meta| {
        meta.indexes
            .iter()
            .find(|i| i.index_id == index_id)
            .copied()
    });
    let next = match i.map(|i| i.state) {
        Some(IndexState::Retired) => return Ok(VectorIndexRetireStep { next: None }),
        Some(IndexState::Retiring { next }) => next,
        Some(IndexState::Live) | None if resume.is_some() => {
            return Err(VectorCanisterError::StaleRetireCursor);
        }
        Some(IndexState::Live) => 0,
        None => {
            // Never seen here: remember it so no late upsert recreates it.
            with_mem(|blocks, m| {
                update_meta(blocks, m, |meta| {
                    meta.indexes.push(IndexMeta {
                        index_id,
                        encoding: VectorEncoding::F32,
                        metric: VectorMetric::L2Squared,
                        dims: 0,
                        d: 0,
                        root: 0,
                        rows: 0,
                        maxb: 0,
                        k: 0,
                        split_at: 0,
                        state: IndexState::Retired,
                        gc_slot: 0,
                        late: None,
                    });
                })
            })
            .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)?;
            return Ok(VectorIndexRetireStep { next: None });
        }
    };
    let ann = i.expect("retiring index has meta").ann();
    ANNS.with_borrow_mut(|anns| anns.remove(&index_id));
    with_mem(|blocks, m| {
        let mut next = Some(next);
        for _ in 0..RETIRE_PARTITIONS {
            match next {
                Some(c) => next = ann.retire_step(blocks, m, c),
                None => break,
            }
        }
        update_meta(blocks, m, |meta| {
            let i = meta
                .indexes
                .iter_mut()
                .find(|i| i.index_id == index_id)
                .expect("retiring index has meta");
            i.state = match next {
                Some(next) => IndexState::Retiring { next },
                None => IndexState::Retired,
            };
        })
        .map_err(|MetaFull| VectorCanisterError::StableGrowFailed)?;
        Ok(VectorIndexRetireStep {
            next: next.map(|_| VectorIndexRetireCursor::Pages { resume_key: None }),
        })
    })
}

/// Why one operation was not applied.
enum OpError {
    /// The table that would have to grow cannot: acknowledge the prefix before it.
    Terminal(VectorSyncTerminalError),
    /// The operation is malformed or not allowed.
    Fatal(VectorCanisterError),
}

/// Whether the operation's index is live, creating it on first use from the operation's
/// definition.
fn index_for(
    blocks: &mut Blocks,
    m: &mut StableWords,
    op: &VectorEmbeddingSyncOp,
) -> Result<bool, OpError> {
    let found = META.with_borrow(|meta| {
        meta.indexes
            .iter()
            .find(|i| i.index_id == op.index_id)
            .copied()
    });
    if let Some(i) = found {
        if i.state != IndexState::Live {
            return Ok(false);
        }
        if i.metric != op.metric {
            return Err(OpError::Fatal(VectorCanisterError::MetricMismatch));
        }
        if i.encoding != op.encoding || i.dims != op.dims || i.late != op.late {
            return Err(OpError::Fatal(VectorCanisterError::DimensionMismatch));
        }
        return Ok(true);
    }
    let codec = codec_of(op.encoding, op.metric, op.dims);
    let tail = op.late.map_or(0, |late| u64::from(late.tail_words()));
    let Some((rows, maxb)) = Ann::geometry_with_tail(codec, tail, SPLIT_AT).filter(|_| op.dims > 0)
    else {
        return Err(OpError::Fatal(VectorCanisterError::DimensionMismatch));
    };
    let Some(ann) = Ann::create_with_tail(blocks, m, codec, tail, rows, maxb, SPLIT_AT) else {
        return Err(OpError::Terminal(
            VectorSyncTerminalError::SubjectTablePressure,
        ));
    };
    let i = IndexMeta {
        index_id: op.index_id,
        encoding: op.encoding,
        metric: op.metric,
        dims: op.dims,
        d: ann.ix.d,
        root: ann.ix.root,
        rows,
        maxb,
        k: ann.ig.k,
        split_at: SPLIT_AT,
        state: IndexState::Live,
        gc_slot: 0,
        late: op.late,
    };
    if update_meta(blocks, m, |meta| meta.indexes.push(i)).is_err() {
        // The index's blocks stay allocated but unreferenced; the message traps or the batch
        // stops here, and a trap rolls them back.
        return Err(OpError::Terminal(
            VectorSyncTerminalError::IndexDefinitionTablePressure,
        ));
    }
    ANNS.with_borrow_mut(|anns| anns.insert(op.index_id, ann));
    Ok(true)
}

fn decode_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// Each passage's token-vector words from an upsert: one run per passage in the op's `late`
/// format, or none without one.
fn op_tails(op: &VectorEmbeddingSyncOp) -> Result<Vec<Vec<u32>>, OpError> {
    let Some(late) = op.late else {
        return if op.late_bytes.is_empty() {
            Ok(Vec::new())
        } else {
            Err(OpError::Fatal(VectorCanisterError::ByteWidthMismatch))
        };
    };
    let passages = op.bytes.len() / (usize::from(op.dims) * 4);
    if op.late_bytes.len() != passages * late.tail_bytes() {
        return Err(OpError::Fatal(VectorCanisterError::ByteWidthMismatch));
    }
    Ok(op
        .late_bytes
        .chunks_exact(late.tail_bytes())
        .map(|tail| {
            tail.as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w))
                .collect()
        })
        .collect())
}

/// Applies one operation. A same-stamp conflict is acknowledged: the subject keeps what it has.
fn apply(
    blocks: &mut Blocks,
    m: &mut StableWords,
    writer: Option<ShardId>,
    op: &VectorEmbeddingSyncOp,
) -> Result<Outcome, OpError> {
    if writer.is_some_and(|s| s != op.subject.shard_id()) {
        return Err(OpError::Fatal(VectorCanisterError::ShardMismatch));
    }
    if !op.remove && embedding_passage_count(op.bytes.len(), op.dims).is_none() {
        return Err(OpError::Fatal(VectorCanisterError::ByteWidthMismatch));
    }
    let key = key_of(op.subject);
    if op.remove {
        // A remove needs the index too: its clock fences older upserts that arrive later.
        let retired = META.with_borrow(|meta| {
            meta.indexes
                .iter()
                .any(|i| i.index_id == op.index_id && i.state != IndexState::Live)
        });
        if retired {
            return Ok(Outcome::Ignored);
        }
        let found = META.with_borrow(|meta| meta.indexes.iter().any(|i| i.index_id == op.index_id));
        if !found {
            index_for(blocks, m, op)?;
        }
        return Ok(with_ann(op.index_id, |ann| {
            ann.remove_passages(blocks, m, key, op.mutation_id)
        })
        .expect("a live index has a cache entry"));
    }
    if !index_for(blocks, m, op)? {
        return Err(OpError::Fatal(VectorCanisterError::IndexRetired));
    }
    let v = decode_f32(&op.bytes);
    let tails = op_tails(op)?;
    let passages: Vec<(&[f32], &[u32])> = v
        .chunks_exact(usize::from(op.dims))
        .zip(
            tails
                .iter()
                .map(Vec::as_slice)
                .chain(std::iter::repeat(&[][..])),
        )
        .collect();
    with_ann(op.index_id, |ann| {
        ann.upsert_passages_with_tails(blocks, m, key, op.mutation_id, &passages)
    })
    .expect("a live index has a cache entry")
    .map_err(|_| OpError::Fatal(VectorCanisterError::InvalidQueryVector))
}

fn outcome_error(out: Outcome) -> Result<(), OpError> {
    match out {
        Outcome::Applied | Outcome::Ignored | Outcome::Conflict => Ok(()),
        Outcome::Full => Err(OpError::Terminal(
            VectorSyncTerminalError::SubjectTablePressure,
        )),
    }
}

/// A single upsert or remove; `remove` says which endpoint was called.
///
/// # Errors
///
/// Returns [`VectorCanisterError::MutationKindMismatch`] when `op.remove` disagrees with
/// `remove`, [`VectorCanisterError::ShardNotAttached`] when `caller` is neither the Router nor
/// an attached graph canister, [`VectorCanisterError::ShardMismatch`] when the subject belongs
/// to another shard than the caller's, [`VectorCanisterError::ByteWidthMismatch`],
/// [`VectorCanisterError::DimensionMismatch`] or [`VectorCanisterError::MetricMismatch`] when the
/// vector does not fit the index definition, [`VectorCanisterError::IndexRetired`] for an upsert
/// into a retired index, [`VectorCanisterError::InvalidQueryVector`] for a vector the core
/// rejects, [`VectorCanisterError::MutationStampConflict`] for an upsert whose stamp is already
/// applied with other content, and [`VectorCanisterError::StableGrowFailed`] when a table cannot
/// grow.
pub fn sync_one(
    caller: Principal,
    op: &VectorEmbeddingSyncOp,
    remove: bool,
) -> Result<(), VectorCanisterError> {
    if op.remove != remove {
        return Err(VectorCanisterError::MutationKindMismatch);
    }
    let writer = writer_shard(caller)?;
    let r = with_mem(|blocks, m| match apply(blocks, m, writer, op) {
        Ok(Outcome::Conflict) if !remove => Err(VectorCanisterError::MutationStampConflict),
        Ok(out) => outcome_error(out).map_err(|_| VectorCanisterError::StableGrowFailed),
        Err(OpError::Fatal(e)) => Err(e),
        Err(OpError::Terminal(_)) => Err(VectorCanisterError::StableGrowFailed),
    });
    arm_maintenance();
    r
}

/// Applies a prefix of `ops`, as much as the instruction budget allows. A malformed or refused
/// operation traps the message, so nothing of the batch commits; a table that cannot grow ends
/// the batch with the prefix before it committed.
///
/// # Errors
///
/// Returns [`VectorSyncBatchUnavailable::IndexDefinitionStoreUnavailable`] after
/// [`set_unavailable_for_test`]. Every other refusal traps instead.
pub fn sync_batch(
    caller: Principal,
    ops: &[VectorEmbeddingSyncOp],
    instructions: impl Fn() -> u64,
) -> Result<VectorSyncBatchOutcome, VectorSyncBatchUnavailable> {
    if UNAVAILABLE.get() {
        return Err(VectorSyncBatchUnavailable::IndexDefinitionStoreUnavailable);
    }
    let writer = match writer_shard(caller) {
        Ok(w) => w,
        Err(e) => trap(e),
    };
    let start = instructions();
    let r = with_mem(|blocks, m| {
        let mut applied = 0u32;
        let mut terminal = None;
        for op in ops {
            let used = instructions().saturating_sub(start);
            if applied > 0 && used + BATCH_RESERVE_INSTRUCTIONS >= BATCH_MAX_INSTRUCTIONS {
                break;
            }
            if op.remove != op.bytes.is_empty() {
                trap(VectorCanisterError::MutationKindMismatch);
            }
            match apply(blocks, m, writer, op).and_then(outcome_error) {
                Ok(()) => applied += 1,
                Err(OpError::Terminal(e)) => {
                    terminal = Some(e);
                    break;
                }
                Err(OpError::Fatal(e)) => trap(e),
            }
        }
        // A graph's batch is its own shard's, in stamp order: what it got acknowledged is a
        // floor for collection. The Router's direct ingestion is not.
        if let Some(shard) = writer
            && applied > 0
        {
            let top = ops[..applied as usize]
                .iter()
                .map(|op| op.mutation_id)
                .max()
                .unwrap_or(0);
            if update_meta(blocks, m, |meta| advance(meta, shard, top, 0)).is_ok() {
                collect_step(blocks, m);
            }
        }
        Ok(match terminal {
            Some(error) => VectorSyncBatchOutcome::Terminal {
                applied,
                failed_index: applied,
                error,
            },
            None => VectorSyncBatchOutcome::Progress { applied },
        })
    });
    arm_maintenance();
    r
}

// ---------------------------------------------------------------------------------------------
// Maintenance

/// Oversized partitions over every live index.
fn oversized_total(blocks: &Blocks, m: &StableWords) -> u64 {
    ANNS.with_borrow(|anns| {
        anns.values()
            .map(|ann| ann.oversized(blocks, m).len() as u64)
            .sum()
    })
}

/// Splits one oversized partition, if any.
fn run_maintenance() -> VectorMaintenanceProgress {
    with_mem(|blocks, m| {
        let mut splits = 0;
        ANNS.with_borrow_mut(|anns| {
            for ann in anns.values_mut() {
                if let Some(&p) = ann.oversized(blocks, m).first() {
                    splits += u32::from(ann.split(blocks, m, p));
                    break;
                }
            }
        });
        VectorMaintenanceProgress {
            splits,
            oversized_partitions: oversized_total(blocks, m),
        }
    })
}

/// One maintenance step on the Router's request.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router.
pub fn maintenance_step(
    caller: Principal,
) -> Result<VectorMaintenanceProgress, VectorCanisterError> {
    assert_router(caller)?;
    Ok(run_maintenance())
}

/// Schedules maintenance while partitions are oversized: one split per timer message, so each
/// stays bounded. A step that cannot split stops the chain until the next write re-arms it.
fn arm_maintenance() {
    if ARMED.get() || with_mem(|blocks, m| oversized_total(blocks, m)) == 0 {
        return;
    }
    ARMED.set(true);
    #[cfg(target_family = "wasm")]
    ic_cdk_timers::set_timer(std::time::Duration::ZERO, async {
        ARMED.set(false);
        let p = run_maintenance();
        if p.splits > 0 && p.oversized_partitions > 0 {
            arm_maintenance();
        }
    });
}

/// The size and shape of one index.
///
/// # Errors
///
/// Returns [`VectorCanisterError::Unauthorized`] unless `caller` is the Router, and
/// [`VectorCanisterError::UnknownIndex`] when the index was never seen here.
pub fn index_status(
    caller: Principal,
    index_id: u32,
) -> Result<VectorIndexStatus, VectorCanisterError> {
    assert_router(caller)?;
    let i = META
        .with_borrow(|meta| {
            meta.indexes
                .iter()
                .find(|i| i.index_id == index_id)
                .copied()
        })
        .ok_or(VectorCanisterError::UnknownIndex)?;
    if i.state != IndexState::Live {
        return Ok(VectorIndexStatus {
            retired: true,
            ..VectorIndexStatus::default()
        });
    }
    with_ann(index_id, |ann| {
        with_mem(|blocks, m| {
            let (live_rows, partitions, largest_partition_rows) = ann.status(blocks, m);
            VectorIndexStatus {
                live_rows,
                partitions,
                largest_partition_rows,
                split_at: ann.split_at,
                oversized_partitions: ann.oversized(blocks, m).len() as u64,
                retired: false,
            }
        })
    })
    .ok_or(VectorCanisterError::UnknownIndex)
}

fn trap(e: VectorCanisterError) -> ! {
    #[cfg(target_family = "wasm")]
    ic_cdk::trap(e.to_string());
    #[cfg(not(target_family = "wasm"))]
    panic!("{e}");
}

// ---------------------------------------------------------------------------------------------
// Reads

/// Returns the `req.top_k` nearest subjects to `req.query` (little-endian `f32` bytes), probing
/// the nearest [`Ann::probes`] partitions, or ranking exactly among `req.candidate_subjects` when
/// given. An unknown or retired index yields no hits.
///
/// # Errors
///
/// Returns [`VectorCanisterError::InvalidSearchTopK`] for a `top_k` of zero or above
/// `MAX_VECTOR_SEARCH_TOP_K`, [`VectorCanisterError::InvalidSearchCandidates`] for too many or
/// repeated candidates, [`VectorCanisterError::DimensionMismatch`] when the encoding, metric or
/// dimensions differ from the index, [`VectorCanisterError::ByteWidthMismatch`] when the query
/// length is not `dims * 4`, and [`VectorCanisterError::InvalidQueryVector`] for a query the
/// core rejects.
pub fn search(req: &VectorSearchRequest) -> Result<VectorSearchResult, VectorCanisterError> {
    if req.top_k == 0 || req.top_k > MAX_VECTOR_SEARCH_TOP_K {
        return Err(VectorCanisterError::InvalidSearchTopK);
    }
    if let Some(c) = &req.candidate_subjects {
        let distinct: HashSet<_> = c.iter().collect();
        if c.len() > MAX_VECTOR_SEARCH_FILTER_CANDIDATES || distinct.len() != c.len() {
            return Err(VectorCanisterError::InvalidSearchCandidates);
        }
    }
    let found = META.with_borrow(|meta| {
        meta.indexes
            .iter()
            .find(|i| i.index_id == req.index_id)
            .copied()
    });
    let Some(i) = found.filter(|i| i.state == IndexState::Live) else {
        // Registered but empty, or gone: nothing to find.
        return Ok(VectorSearchResult { hits: Vec::new() });
    };
    if req.encoding != i.encoding || req.metric != i.metric || req.dims != i.dims {
        return Err(VectorCanisterError::DimensionMismatch);
    }
    if req.query.len() != req.dims as usize * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let query = decode_f32(&req.query);
    let top_k = req.top_k as usize;
    let hits = with_ann(req.index_id, |ann| {
        with_mem(|blocks, m| match &req.candidate_subjects {
            Some(c) => {
                let keys: Vec<Key> = c.iter().map(|s| key_of(*s)).collect();
                ann.search_among(blocks, m, &keys, &query, top_k)
            }
            None => ann.search(blocks, m, &query, top_k, ann.probes()),
        })
    })
    .expect("a live index has a cache entry")
    .map_err(|_| VectorCanisterError::InvalidQueryVector)?;
    Ok(VectorSearchResult {
        hits: hits
            .into_iter()
            .map(|(k, distance)| VectorSearchHit {
                subject: subject_of(k),
                distance,
                passage: k.passage,
            })
            .collect(),
    })
}

/// The token vectors of each of `req.subjects`' `req.passages` passages nearest to `req.query`.
///
/// # Errors
///
/// Returns [`VectorCanisterError::UnknownIndex`] for an index that is not live,
/// [`VectorCanisterError::LateInteractionMissing`] for one whose rows keep no token vectors,
/// [`VectorCanisterError::InvalidSearchCandidates`] for too many subjects or passages,
/// [`VectorCanisterError::ByteWidthMismatch`] when the query length is not `dims * 4`, and
/// [`VectorCanisterError::InvalidQueryVector`] for a query the core rejects.
pub fn late_tails(req: &VectorLateRequest) -> Result<VectorLateResult, VectorCanisterError> {
    if req.subjects.len() > MAX_VECTOR_SEARCH_FILTER_CANDIDATES
        || req.passages == 0
        || req.passages > MAX_LATE_PASSAGES_PER_SUBJECT
    {
        return Err(VectorCanisterError::InvalidSearchCandidates);
    }
    let i = META
        .with_borrow(|meta| {
            meta.indexes
                .iter()
                .find(|i| i.index_id == req.index_id)
                .copied()
        })
        .filter(|i| i.state == IndexState::Live)
        .ok_or(VectorCanisterError::UnknownIndex)?;
    let format = i.late.ok_or(VectorCanisterError::LateInteractionMissing)?;
    if req.query.len() != usize::from(i.dims) * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let query = decode_f32(&req.query);
    let passages = with_ann(req.index_id, |ann| {
        with_mem(|blocks, m| {
            let mut out = Vec::new();
            for subject in &req.subjects {
                let nearest = ann
                    .nearest_passages(blocks, m, key_of(*subject), &query, req.passages as usize)
                    .map_err(|_| VectorCanisterError::InvalidQueryVector)?;
                for (key, _) in nearest {
                    if let Some(tail) = ann.tail_of(blocks, m, key) {
                        out.push(VectorLatePassage {
                            subject: *subject,
                            passage: key.passage,
                            tail,
                        });
                    }
                }
            }
            Ok(out)
        })
    })
    .expect("a live index has a cache entry")?;
    Ok(VectorLateResult { format, passages })
}

/// Test-only: `(graph_watermark, router_watermark, Some((stamp, deleted)))` for one vertex
/// subject of `shard`.
#[cfg(feature = "pocket-ic-e2e")]
#[must_use]
pub fn frontier_probe(
    index_id: u32,
    shard: ShardId,
    vertex_id: u32,
) -> (u64, u64, Option<(u64, bool)>) {
    let (graph, router) = META.with_borrow(|meta| {
        meta.watermarks
            .iter()
            .find(|(s, _, _)| *s == shard)
            .map_or((0, 0), |(_, g, r)| (*g, *r))
    });
    let key = key_of(VectorSubject::Vertex {
        shard_id: shard,
        vertex_id,
    });
    let clock = with_ann(index_id, |ann| {
        with_mem(|blocks, m| ann.clock_of(blocks, m, key))
    })
    .flatten();
    (graph, router, clock.map(|c| (c.stamp, !c.live)))
}

/// A live subject's vector as little-endian `f32` bytes, as stored (normalized for cosine,
/// rounded by the encoding). A subject with several passages answers with their mean, so an
/// anchor stands for the whole vertex; one passage is returned as stored.
#[must_use]
pub fn embedding(index_id: u32, subject: VectorSubject) -> Option<Vec<u8>> {
    with_ann(index_id, |ann| {
        let passages: Vec<Vec<f32>> = with_mem(|blocks, m| {
            (0..MAX_EMBEDDING_PASSAGES)
                .map_while(|passage| {
                    let key = Key {
                        passage,
                        ..key_of(subject)
                    };
                    ann.payload_of(blocks, m, key)
                })
                .map(|words| ann.codec.decode(&words))
                .collect()
        });
        let mean = mean_vector(&passages)?;
        Some(mean.iter().flat_map(|x| x.to_le_bytes()).collect())
    })
    .flatten()
}

/// The component-wise mean of `vectors`; `None` for none. One vector is returned unchanged.
#[expect(
    clippy::cast_precision_loss,
    reason = "at most MAX_EMBEDDING_PASSAGES vectors, exact in f32"
)]
fn mean_vector(vectors: &[Vec<f32>]) -> Option<Vec<f32>> {
    let (first, rest) = vectors.split_first()?;
    if rest.is_empty() {
        return Some(first.clone());
    }
    let mut sum = first.clone();
    for v in rest {
        for (s, x) in sum.iter_mut().zip(v) {
            *s += x;
        }
    }
    let n = vectors.len() as f32;
    Some(sum.into_iter().map(|s| s / n).collect())
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    fn principal(n: u8) -> Principal {
        Principal::from_slice(&[n; 10])
    }

    fn op(index_id: u32, vertex: u32, stamp: u64, v: Option<&[f32]>) -> VectorEmbeddingSyncOp {
        VectorEmbeddingSyncOp {
            index_id,
            embedding_name_id: 1,
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: vertex,
            },
            mutation_id: stamp,
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            bytes: v.map_or(Vec::new(), |v| {
                v.iter().flat_map(|x| x.to_le_bytes()).collect()
            }),
            remove: v.is_none(),
            late: None,
            late_bytes: Vec::new(),
        }
    }

    fn search_req(index_id: u32, q: [f32; 4], candidates: Option<Vec<u32>>) -> VectorSearchRequest {
        VectorSearchRequest {
            index_id,
            query: q.iter().flat_map(|x| x.to_le_bytes()).collect(),
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: candidates.map(|c| {
                c.into_iter()
                    .map(|v| VectorSubject::Vertex {
                        shard_id: ShardId::new(0),
                        vertex_id: v,
                    })
                    .collect()
            }),
        }
    }

    fn vertices(index_id: u32, q: [f32; 4]) -> Vec<u32> {
        search(&search_req(index_id, q, None))
            .unwrap()
            .hits
            .iter()
            .map(|h| key_of(h.subject).vertex)
            .collect()
    }

    fn batch(caller: Principal, ops: &[VectorEmbeddingSyncOp]) -> VectorSyncBatchOutcome {
        sync_batch(caller, ops, || 0).expect("available")
    }

    /// A vertex synced with several passages is found once, by its nearest passage; its anchor
    /// embedding is their mean; fewer passages later drop the rest, and a bad width is refused.
    /// Runs inside [`the_shell_follows_the_sync_contract`], which owns the canister state, on an
    /// index of its own.
    fn a_vertex_with_passages_is_searched_by_its_nearest(router: Principal, graph: Principal) {
        let passages = [
            [10.0f32, 0.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 4.0, 0.0, 0.0],
        ]
        .concat();
        let mut ops = vec![
            op(9, 1, 10, Some(&passages)),
            op(9, 2, 10, Some(&[0.0, 0.0, 3.0, 0.0])),
        ];
        assert_eq!(
            batch(graph, &ops),
            VectorSyncBatchOutcome::Progress { applied: 2 }
        );
        let hits = search(&search_req(9, [0.0, 0.0, 2.0, 0.0], None))
            .unwrap()
            .hits;
        let found: Vec<(u32, u32)> = hits
            .iter()
            .map(|h| (key_of(h.subject).vertex, h.passage))
            .collect();
        assert_eq!(found, vec![(1, 1), (2, 0)]);
        let among = search(&search_req(9, [0.0, 4.0, 0.0, 0.0], Some(vec![1]))).unwrap();
        assert_eq!(among.hits[0].passage, 2);
        let mean: Vec<u8> = [10.0f32 / 3.0, 4.0 / 3.0, 2.0 / 3.0, 0.0]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        assert_eq!(embedding(9, op(9, 1, 0, None).subject), Some(mean));
        ops = vec![op(9, 1, 11, Some(&[10.0, 0.0, 0.0, 0.0]))];
        batch(graph, &ops);
        let hits = search(&search_req(9, [0.0, 0.0, 2.0, 0.0], None))
            .unwrap()
            .hits;
        assert_eq!(hits[0].subject, op(9, 2, 0, None).subject);
        assert_eq!(hits[1].passage, 0);
        assert_eq!(
            sync_one(
                router,
                &op(9, 3, 12, Some(&[1.0, 2.0, 3.0, 4.0, 5.0])),
                false
            ),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    /// An index created with token vectors keeps one tail per passage and answers `RERANK`'s
    /// request with each subject's nearest passages' tails; a tail of the wrong width is refused,
    /// and an index without token vectors says so. Runs inside
    /// [`the_shell_follows_the_sync_contract`], on index 11.
    fn late_tails_ride_with_their_passages(router: Principal, graph: Principal) {
        let late = LateFormat::Residual2Dims64Cap128;
        let words = late.tail_words() as usize;
        let tail = |seed: u32| -> Vec<u8> {
            (0..words as u32)
                .flat_map(|w| (seed * 1000 + w).to_le_bytes())
                .collect()
        };
        let passages = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0]].concat();
        let mut upsert = op(11, 1, 20, Some(&passages));
        upsert.late = Some(late);
        upsert.late_bytes = [tail(1), tail(2)].concat();
        assert_eq!(
            batch(graph, &[upsert.clone()]),
            VectorSyncBatchOutcome::Progress { applied: 1 }
        );
        let request = |passages: u32| VectorLateRequest {
            index_id: 11,
            query: [0.0f32, 1.0, 0.0, 0.0]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect(),
            subjects: vec![upsert.subject],
            passages,
        };
        let one = late_tails(&request(1)).expect("late tails");
        assert_eq!(one.format, late);
        assert_eq!(one.passages.len(), 1);
        assert_eq!(one.passages[0].passage, 1);
        assert_eq!(one.passages[0].tail[0], 2000);
        assert_eq!(one.passages[0].tail.len(), words);
        let both = late_tails(&request(2)).expect("late tails");
        let order: Vec<u32> = both.passages.iter().map(|p| p.passage).collect();
        assert_eq!(order, vec![1, 0]);
        let mut short = upsert.clone();
        short.mutation_id = 21;
        short.late_bytes.truncate(4);
        assert_eq!(
            sync_one(router, &short, false),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
        let mut plain = op(11, 2, 22, Some(&[1.0, 0.0, 0.0, 0.0]));
        assert_eq!(
            sync_one(router, &plain, false),
            Err(VectorCanisterError::DimensionMismatch),
            "an index with token vectors needs them"
        );
        plain.index_id = 9;
        assert_eq!(
            late_tails(&VectorLateRequest {
                index_id: 9,
                ..request(1)
            }),
            Err(VectorCanisterError::LateInteractionMissing)
        );
    }

    #[test]
    fn the_shell_follows_the_sync_contract() {
        verus_ic::bridge::reset_native_memory(0);
        let (router, graph) = (principal(1), principal(2));
        init(router);
        attach_shard(router, GraphId::from_raw(1), ShardId::new(0), graph).unwrap();
        assert_eq!(
            attach_shard(router, GraphId::from_raw(2), ShardId::new(1), principal(3)),
            Err(VectorCanisterError::GraphOwnershipMismatch)
        );
        assert_eq!(
            attach_shard(graph, GraphId::from_raw(1), ShardId::new(1), principal(3)),
            Err(VectorCanisterError::Unauthorized)
        );
        a_vertex_with_passages_is_searched_by_its_nearest(router, graph);
        late_tails_ride_with_their_passages(router, graph);

        // Upserts, a remove, a stale upsert and a same-stamp conflict in one batch.
        let ops = vec![
            op(7, 1, 10, Some(&[1.0, 0.0, 0.0, 0.0])),
            op(7, 2, 10, Some(&[0.0, 1.0, 0.0, 0.0])),
            op(7, 3, 10, Some(&[0.0, 0.0, 1.0, 0.0])),
            op(7, 2, 11, None),
            op(7, 2, 9, Some(&[0.0, 1.0, 0.0, 0.0])),
            op(7, 1, 10, Some(&[5.0, 5.0, 5.0, 5.0])),
        ];
        assert_eq!(
            batch(graph, &ops),
            VectorSyncBatchOutcome::Progress { applied: 6 }
        );
        assert_eq!(vertices(7, [1.0, 0.0, 0.0, 0.0]), vec![1, 3]);
        assert_eq!(
            embedding(7, op(7, 1, 0, None).subject),
            Some(
                [1.0f32, 0.0, 0.0, 0.0]
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .collect()
            )
        );
        assert_eq!(embedding(7, op(7, 2, 0, None).subject), None);
        // The single endpoints: a conflicting upsert is refused, a kind mismatch too.
        assert_eq!(
            sync_one(router, &op(7, 1, 10, Some(&[2.0, 0.0, 0.0, 0.0])), false),
            Err(VectorCanisterError::MutationStampConflict)
        );
        assert_eq!(
            sync_one(router, &op(7, 1, 12, None), false),
            Err(VectorCanisterError::MutationKindMismatch)
        );
        // A remove on an index never seen still fences an older upsert.
        sync_one(router, &op(8, 1, 20, None), true).unwrap();
        sync_one(router, &op(8, 1, 19, Some(&[1.0, 1.0, 1.0, 1.0])), false).unwrap();
        assert_eq!(vertices(8, [1.0, 1.0, 1.0, 1.0]), Vec::<u32>::new());
        // Definition mismatches, and filtered search.
        let mut bad = op(7, 4, 30, Some(&[1.0, 0.0, 0.0, 0.0]));
        bad.metric = VectorMetric::Cosine;
        assert_eq!(
            sync_one(router, &bad, false),
            Err(VectorCanisterError::MetricMismatch)
        );
        let hits = search(&search_req(7, [0.0, 0.0, 1.0, 0.0], Some(vec![1, 2, 9]))).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(key_of(hits.hits[0].subject).vertex, 1);
        assert_eq!(vertices(99, [0.0; 4]), Vec::<u32>::new());

        // Collection: once both floors pass the remove's stamp, its clock goes, and an older
        // upsert is no longer fenced (which is why the floors must hold).
        advance_router_frontier(router, ShardId::new(0), 11).unwrap();
        let fenced = || {
            with_ann(7, |ann| {
                with_mem(|blocks, m| {
                    gleaph_vector_core::subject_table::SubjectTable::clock_of(
                        blocks,
                        m,
                        ann.ix.d,
                        Key {
                            shard: 0,
                            vertex: 2,
                            passage: 0,
                        },
                    )
                })
            })
            .unwrap()
        };
        assert!(
            fenced().is_none(),
            "graph floor 10..11 and router floor 11 pass stamp 11"
        );

        // An upgrade keeps everything.
        META.set(Meta::default());
        ANNS.with_borrow_mut(BTreeMap::clear);
        post_upgrade();
        assert_eq!(vertices(7, [1.0, 0.0, 0.0, 0.0]), vec![1, 3]);
        assert_eq!(super::router(), Some(router));

        // Maintenance: a partition past SPLIT_AT rows waits for a step, which splits it.
        let many: Vec<_> = (0..SPLIT_AT as u32 + 100)
            .map(|i| {
                let x = i as f32;
                op(
                    7,
                    1000 + i,
                    60,
                    Some(&[x.sin(), x.cos(), (x * 0.3).sin(), 1.0]),
                )
            })
            .collect();
        for chunk in many.chunks(1000) {
            batch(graph, chunk);
        }
        let status = index_status(router, 7).unwrap();
        assert_eq!(status.live_rows, SPLIT_AT + 102);
        assert_eq!((status.partitions, status.oversized_partitions), (1, 1));
        assert_eq!(
            maintenance_step(graph),
            Err(VectorCanisterError::Unauthorized)
        );
        let progress = maintenance_step(router).unwrap();
        assert_eq!((progress.splits, progress.oversized_partitions), (1, 0));
        let status = index_status(router, 7).unwrap();
        assert_eq!((status.live_rows, status.partitions), (SPLIT_AT + 102, 2));
        assert_eq!(vertices(7, [1.0, 0.0, 0.0, 0.0])[0], 1);

        // Detach: the graph loses its rights at once, then its subjects go.
        let mut step = detach_shard_step(router, ShardId::new(0), None).unwrap();
        assert_eq!(
            sync_one(graph, &op(7, 5, 40, Some(&[1.0; 4])), false),
            Err(VectorCanisterError::ShardNotAttached)
        );
        if !step.done {
            assert_eq!(
                attach_shard(router, GraphId::from_raw(1), ShardId::new(0), graph),
                Err(VectorCanisterError::DetachInProgress)
            );
        }
        while let Some(cursor) = step.next.clone() {
            step = detach_shard_step(router, ShardId::new(0), Some(cursor)).unwrap();
        }
        assert!(step.done);
        assert_eq!(vertices(7, [1.0, 0.0, 0.0, 0.0]), Vec::<u32>::new());
        attach_shard(router, GraphId::from_raw(1), ShardId::new(0), graph).unwrap();

        // Retirement frees the index and keeps it gone.
        let before = with_mem(|blocks, _| blocks.high_water - blocks.free_len);
        let mut step = retire_index_step(router, 7, None).unwrap();
        while step.next.is_some() {
            step = retire_index_step(router, 7, step.next).unwrap();
        }
        let after = with_mem(|blocks, _| blocks.high_water - blocks.free_len);
        assert!(after < before);
        assert_eq!(
            sync_one(router, &op(7, 1, 50, Some(&[1.0; 4])), false),
            Err(VectorCanisterError::IndexRetired)
        );
        sync_one(router, &op(7, 1, 50, None), true).unwrap();
        assert_eq!(vertices(7, [1.0; 4]), Vec::<u32>::new());
        verus_ic::bridge::reset_native_memory(0);
    }
}
