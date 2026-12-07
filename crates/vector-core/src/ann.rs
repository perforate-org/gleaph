//! Approximate nearest-neighbour policy over the verified index (not verified itself).
//!
//! Vectors arrive as `f32` and are stored as the index's [`Codec`] encodes them; a partition's
//! centroid is `dims` `f32` bit patterns. This layer decides *where* rows go and *which*
//! partitions a query scans; every change it makes goes through the verified [`Index`]
//! operations, so it can only affect search quality and speed, never what the index holds for a
//! subject.
//!
//! - Upserts go to the partition with the nearest centroid.
//! - A partition that reaches `split_at` rows (dead ones included) is split by 2-means when the
//!   caller runs maintenance ([`Ann::oversized`], [`Ann::split`]): the rows nearer the second
//!   centre move to a new partition, the rest move to another new partition, and the old one is
//!   cleared, so splits also drop the dead rows the old partition carried. An upsert splits on
//!   the spot only when its partition has no room left ([`Ann::hard_cap`]), as a backstop.
//! - Search scans every centroid, then the `nprobe` nearest partitions' live rows exactly.
//!   [`Ann::probes`] is the canister's `nprobe`: a share of the partitions in use, so recall does
//!   not fall as the index grows.
//! - A row may carry a fixed number of tail words after its vector ([`Ann::create_with_tail`]):
//!   words the caller encodes (a passage's token vectors), stored, compared and removed with the
//!   vector but never read by search or placement.

use crate::blocks::BLOCK_WORDS;
use crate::blocks::Blocks;
use crate::bucket::{DELETED, KEY_WORDS, Key};
use crate::clock::Clock;
use crate::codec::{Codec, CodecError, Scan, l2, l2_within};
use crate::index::{IGeom, Index, Ix, Outcome};
use crate::mem::Mem;
use crate::partition::{PGeom, Partition};
use crate::rows::{Geom, Segment};
use crate::subject_table::SubjectTable;

/// The fewest partitions a search probes.
pub const MIN_PROBES: usize = 8;
/// A search probes one partition in this many (rounded up), and at least [`MIN_PROBES`].
///
/// Partitions hold about `split_at * 2 / 3` rows whatever the index size, so a fixed `nprobe`
/// scans a shrinking share as the index grows. Measured on 1M real 384-dim embeddings
/// (multilingual-e5-small, Japanese and English, `split_at` 4000, ~380 partitions), recall@10
/// was 0.70 at `nprobe` 8, 0.80 at 16, 0.89 at 32 and 0.94 at 64; one in ten keeps it near 0.9.
pub const PROBE_SHARE: usize = 10;
/// The most partitions a search probes, so a query stays well inside the 5B-instruction query
/// limit: scoring a d384 row costs about 2,400 instructions (canbench
/// `core_search_d384_n20000_probes_cosine`), and 256 partitions of ~2,600 rows about 1.6B.
/// Past ~2,560 partitions (~6.6M rows) the share falls below [`PROBE_SHARE`] again.
pub const MAX_PROBES: usize = 256;

fn to_words(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn to_f32(w: &[u32]) -> Vec<f32> {
    w.iter().map(|x| f32::from_bits(*x)).collect()
}

/// One vector index with its placement policy and a heap cache of its centroids.
///
/// The cache lists the partitions in use (holding rows) with their centroids. It lives on the
/// heap, so a canister keeps it across messages and rebuilds it with [`Ann::refresh`] after an
/// upgrade; every placement change made here keeps it current.
#[derive(Clone, Debug)]
pub struct Ann {
    /// Where the index lives: its subject table's directory and its root block.
    pub ix: Ix,
    /// The index's fixed shape.
    pub ig: IGeom,
    /// How vectors are stored and scored.
    pub codec: Codec,
    /// A partition that reaches this many rows is split.
    pub split_at: u64,
    cache: Vec<(u64, Vec<f32>)>,
}

impl Ann {
    /// Creates an index for `codec`'s vectors, `rows` rows per segment, partitions of up to
    /// `maxb` segments (split well before that, at `split_at` rows).
    pub fn create<M: Mem>(
        blocks: &mut Blocks,
        m: &mut M,
        codec: Codec,
        rows: u64,
        maxb: u64,
        split_at: u64,
    ) -> Option<Self> {
        Self::create_with_tail(blocks, m, codec, 0, rows, maxb, split_at)
    }

    /// [`Ann::create`] for rows that carry `tail` words after the vector.
    pub fn create_with_tail<M: Mem>(
        blocks: &mut Blocks,
        m: &mut M,
        codec: Codec,
        tail: u64,
        rows: u64,
        maxb: u64,
        split_at: u64,
    ) -> Option<Self> {
        let dims = u64::from(codec.dims);
        let pg = PGeom {
            seg: Geom {
                rows,
                pw: codec.payload_words() + tail,
            },
            maxb,
        };
        let k = BLOCK_WORDS / (3 + maxb + dims);
        let segment = KEY_WORDS * rows + rows.div_ceil(32) + rows * pg.seg.pw;
        assert!(
            k >= 1
                && split_at < maxb * rows
                && (1..=4096).contains(&rows)
                && segment <= BLOCK_WORDS,
            "geometry does not fit a block"
        );
        let ig = IGeom { pg, k, cw: dims };
        let ix = Index::create(blocks, m, ig)?;
        Some(Ann {
            ix,
            ig,
            codec,
            split_at,
            cache: Vec::new(),
        })
    }

    /// The segment and partition geometry for `codec` when partitions split at `split_at` rows:
    /// as many rows per segment as one block holds (at most 4096), and room for twice `split_at`
    /// rows plus a segment, so maintenance can lag behind upserts. `None` when a row or a partition record does not fit a block.
    #[must_use]
    pub fn geometry(codec: Codec, split_at: u64) -> Option<(u64, u64)> {
        Self::geometry_with_tail(codec, 0, split_at)
    }

    /// [`Ann::geometry`] for rows that carry `tail` words after the vector.
    #[must_use]
    pub fn geometry_with_tail(codec: Codec, tail: u64, split_at: u64) -> Option<(u64, u64)> {
        let pw = codec.payload_words() + tail;
        // The key words, a dead bit and the payload per row.
        let rows = (1..=4096u64)
            .rev()
            .find(|r| KEY_WORDS * r + r.div_ceil(32) + r * pw <= BLOCK_WORDS)?;
        let maxb = 2 * split_at / rows + 2;
        let rw = 3 + maxb + u64::from(codec.dims);
        (rw <= BLOCK_WORDS).then_some((rows, maxb))
    }

    /// [`Ann::create`] with [`Ann::geometry`].
    pub fn create_for<M: Mem>(
        blocks: &mut Blocks,
        m: &mut M,
        codec: Codec,
        split_at: u64,
    ) -> Option<Self> {
        let (rows, maxb) = Self::geometry(codec, split_at)?;
        Self::create(blocks, m, codec, rows, maxb, split_at)
    }

    /// An index [`Ann::create`] made earlier, with an empty cache: call [`Ann::refresh`].
    #[must_use]
    pub fn open(ix: Ix, ig: IGeom, codec: Codec, split_at: u64) -> Self {
        Ann {
            ix,
            ig,
            codec,
            split_at,
            cache: Vec::new(),
        }
    }

    /// Words each row carries after its vector.
    #[must_use]
    pub fn tail_words(&self) -> u64 {
        self.ig.pg.seg.pw - self.codec.payload_words()
    }

    /// Words of a row's vector: what search and placement read.
    fn vector_words(&self) -> usize {
        self.codec.payload_words() as usize
    }

    fn rows_in<M: Mem>(&self, blocks: &Blocks, m: &M, p: u64) -> u64 {
        Partition::len(
            blocks,
            m,
            Index::pref_of(blocks, m, self.ix, self.ig, p),
            self.ig.pg,
        )
    }

    fn live_in<M: Mem>(&self, blocks: &Blocks, m: &M, p: u64) -> u64 {
        Partition::live(
            blocks,
            m,
            Index::pref_of(blocks, m, self.ix, self.ig, p),
            self.ig.pg,
        )
    }

    fn read_centroid<M: Mem>(&self, blocks: &Blocks, m: &M, p: u64) -> Vec<f32> {
        let mut buf = vec![0u32; self.ig.cw as usize];
        Index::centroid_into(blocks, m, self.ix, self.ig, p, &mut buf);
        to_f32(&buf)
    }

    /// Rebuilds the centroid cache from stable memory (after an upgrade).
    pub fn refresh<M: Mem>(&mut self, blocks: &Blocks, m: &M) {
        self.cache = (0..Index::count(blocks, m, self.ix, self.ig))
            .filter(|&p| self.rows_in(blocks, m, p) > 0)
            .map(|p| (p, self.read_centroid(blocks, m, p)))
            .collect();
    }

    fn set_centroid<M: Mem>(&mut self, blocks: &Blocks, m: &mut M, p: u64, c: Vec<f32>) {
        Index::set_centroid(blocks, m, self.ix, self.ig, p, &to_words(&c));
        self.cache.retain(|(q, _)| *q != p);
        self.cache.push((p, c));
    }

    /// An empty partition not in `not`, reused if one exists, else added.
    fn fresh<M: Mem>(&self, blocks: &mut Blocks, m: &mut M, not: &[u64]) -> Option<u64> {
        let n = Index::count(blocks, m, self.ix, self.ig);
        (0..n)
            .find(|p| !not.contains(p) && self.rows_in(blocks, m, *p) == 0)
            .or_else(|| Index::add_partition(blocks, m, self.ix, self.ig))
    }

    /// The cached partition with the nearest centroid; the first of equals. [`Ann::nearest_n`]
    /// for one, without its list.
    fn nearest(&self, v: &[f32]) -> Option<u64> {
        let mut best: Option<(u64, f32)> = None;
        for (p, c) in &self.cache {
            let bound = best.map_or(f32::INFINITY, |(_, d)| d);
            if let Some(d) = l2_within(c, v, bound)
                && (best.is_none() || d < bound)
            {
                best = Some((*p, d));
            }
        }
        best.map(|(p, _)| p)
    }

    /// The `n` cached partitions with the nearest centroids, nearest first; equals keep cache
    /// order. A centroid stops being scored once it is farther than the `n`th best so far.
    fn nearest_n(&self, v: &[f32], n: usize) -> Vec<u64> {
        let n = n.min(self.cache.len());
        if n == 0 {
            return Vec::new();
        }
        let mut best: Vec<(u64, f32)> = Vec::with_capacity(n + 1);
        for (p, c) in &self.cache {
            let full = best.len() == n;
            let bound = if full { best[n - 1].1 } else { f32::INFINITY };
            if let Some(d) = l2_within(c, v, bound)
                && (!full || d < bound)
            {
                let at = best.partition_point(|(_, e)| *e <= d);
                best.insert(at, (*p, d));
                best.truncate(n);
            }
        }
        best.into_iter().map(|(p, _)| p).collect()
    }

    /// Records `v` for `key` at `stamp`, in the partition with the nearest centroid.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Dims`] when `v` has the wrong length, [`CodecError::NotFinite`] when
    /// a component is NaN or infinite, and [`CodecError::ZeroNorm`] for a zero vector in a cosine
    /// index. A full subject table is not an error: it returns `Ok(Outcome::Full)`.
    pub fn upsert<M: Mem>(
        &mut self,
        blocks: &mut Blocks,
        m: &mut M,
        key: Key,
        stamp: u64,
        v: &[f32],
    ) -> Result<Outcome, CodecError> {
        if self.tail_words() > 0 {
            return Err(CodecError::Dims);
        }
        // Place by what is stored, so centroids follow the stored rows.
        let (words, v) = self.codec.encode_placed(v)?;
        Ok(self.place(blocks, m, key, stamp, &words, v.into_owned()))
    }

    /// Records `vectors` as the passages of `vertex` (whose `passage` is ignored) at `stamp`:
    /// passage `i` holds `vectors[i]`, and live passages past the last are removed at `stamp`.
    /// Passage 0's clock stands for the vertex: a delivery older than it changes nothing, so an
    /// older delivery with more passages cannot bring back passages a newer one removed. Live
    /// passages therefore always run `0..n` with no gap.
    ///
    /// The outcome is [`Outcome::Conflict`] if any passage conflicted, else
    /// [`Outcome::Applied`] if any passage changed, else [`Outcome::Ignored`]. A full subject
    /// table stops the delivery with [`Outcome::Full`]; passages written before it keep the new
    /// stamp, and a retry of the same delivery completes it.
    ///
    /// # Errors
    ///
    /// The errors of [`Ann::upsert`] for any vector, checked before anything is written; an empty
    /// `vectors` or more than [`MAX_PASSAGES`] is [`CodecError::Dims`], and so is an index whose
    /// rows carry a tail ([`Ann::upsert_passages_with_tails`]).
    pub fn upsert_passages<M: Mem>(
        &mut self,
        blocks: &mut Blocks,
        m: &mut M,
        vertex: Key,
        stamp: u64,
        vectors: &[&[f32]],
    ) -> Result<Outcome, CodecError> {
        let passages: Vec<(&[f32], &[u32])> = vectors.iter().map(|v| (*v, &[][..])).collect();
        self.upsert_passages_with_tails(blocks, m, vertex, stamp, &passages)
    }

    /// [`Ann::upsert_passages`] where passage `i` is `passages[i]`: its vector and the
    /// [`Ann::tail_words`] words stored after it.
    ///
    /// # Errors
    ///
    /// Those of [`Ann::upsert_passages`]; a tail of the wrong length is [`CodecError::Dims`].
    pub fn upsert_passages_with_tails<M: Mem>(
        &mut self,
        blocks: &mut Blocks,
        m: &mut M,
        vertex: Key,
        stamp: u64,
        passages: &[(&[f32], &[u32])],
    ) -> Result<Outcome, CodecError> {
        if passages.is_empty() || passages.len() > MAX_PASSAGES as usize {
            return Err(CodecError::Dims);
        }
        let tail = self.tail_words() as usize;
        let encoded = passages
            .iter()
            .map(|(v, t)| {
                if t.len() != tail {
                    return Err(CodecError::Dims);
                }
                self.codec.encode_placed(v).map(|(mut w, v)| {
                    w.extend_from_slice(t);
                    (w, v.into_owned())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if self.is_older(blocks, m, vertex, stamp) {
            return Ok(Outcome::Ignored);
        }
        let mut outcomes = Vec::with_capacity(encoded.len());
        for (passage, (words, v)) in (0u32..).zip(encoded) {
            let out = self.place(blocks, m, passage_key(vertex, passage), stamp, &words, v);
            if out == Outcome::Full {
                return Ok(Outcome::Full);
            }
            outcomes.push(out);
        }
        let from = passages.len() as u32;
        outcomes.extend(self.remove_from(blocks, m, vertex, from, stamp));
        Ok(combine(&outcomes))
    }

    /// Records a remove of every passage of `vertex` at `stamp`. Passage 0 always takes the
    /// stamp, as [`Ann::remove`] does for a subject it never saw, so it fences older upserts.
    pub fn remove_passages<M: Mem>(
        &self,
        blocks: &mut Blocks,
        m: &mut M,
        vertex: Key,
        stamp: u64,
    ) -> Outcome {
        if self.is_older(blocks, m, vertex, stamp) {
            return Outcome::Ignored;
        }
        let first = self.remove(blocks, m, passage_key(vertex, 0), stamp);
        if first == Outcome::Full {
            return first;
        }
        let mut outcomes = vec![first];
        outcomes.extend(self.remove_from(blocks, m, vertex, 1, stamp));
        combine(&outcomes)
    }

    /// Whether `stamp` is older than the clock of `vertex`'s passage 0.
    fn is_older<M: Mem>(&self, blocks: &Blocks, m: &M, vertex: Key, stamp: u64) -> bool {
        self.clock_of(blocks, m, passage_key(vertex, 0))
            .is_some_and(|clock| clock.stamp > stamp)
    }

    /// Removes, at `stamp`, the live passages of `vertex` from `from` up to the first that is not
    /// live.
    fn remove_from<M: Mem>(
        &self,
        blocks: &mut Blocks,
        m: &mut M,
        vertex: Key,
        from: u32,
        stamp: u64,
    ) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        for passage in from..MAX_PASSAGES {
            let key = passage_key(vertex, passage);
            if !self
                .clock_of(blocks, m, key)
                .is_some_and(|clock| clock.live)
            {
                break;
            }
            outcomes.push(self.remove(blocks, m, key, stamp));
        }
        outcomes
    }

    /// Puts encoded `words` (placed as `v`) for `key` at `stamp` in the nearest partition.
    fn place<M: Mem>(
        &mut self,
        blocks: &mut Blocks,
        m: &mut M,
        key: Key,
        stamp: u64,
        words: &[u32],
        v: Vec<f32>,
    ) -> Outcome {
        let p = match self.nearest(&v) {
            Some(p) => p,
            None => match self.fresh(blocks, m, &[]) {
                Some(p) => {
                    self.set_centroid(blocks, m, p, v);
                    p
                }
                None => return Outcome::Full,
            },
        };
        let out = Index::apply_upsert(blocks, m, self.ix, self.ig, key, stamp, words, p);
        if out == Outcome::Applied && self.rows_in(blocks, m, p) >= self.hard_cap() {
            self.split(blocks, m, p);
        }
        out
    }

    /// Rows past which an upsert splits its partition itself: all segments but the last full.
    #[must_use]
    pub fn hard_cap(&self) -> u64 {
        (self.ig.pg.maxb - 1) * self.ig.pg.seg.rows
    }

    /// Partitions in use that hold `split_at` rows or more, dead ones included.
    pub fn oversized<M: Mem>(&self, blocks: &Blocks, m: &M) -> Vec<u64> {
        self.cache
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| self.rows_in(blocks, m, *p) >= self.split_at)
            .collect()
    }

    /// Live rows, partitions in use, and the most rows (dead ones included) in one partition.
    pub fn status<M: Mem>(&self, blocks: &Blocks, m: &M) -> (u64, u64, u64) {
        let mut live = 0;
        let mut largest = 0;
        for (p, _) in &self.cache {
            live += self.live_in(blocks, m, *p);
            largest = largest.max(self.rows_in(blocks, m, *p));
        }
        (live, self.cache.len() as u64, largest)
    }

    /// Records a remove of `key` at `stamp`.
    pub fn remove<M: Mem>(&self, blocks: &mut Blocks, m: &mut M, key: Key, stamp: u64) -> Outcome {
        Index::apply_remove(blocks, m, self.ix, self.ig, key, stamp)
    }

    /// One bounded step of clock collection: drops the deleted clocks of the bucket at directory
    /// slot `x` stamped at or below `cutoff(shard)`. Returns the slot to visit next (0 after the
    /// last, so a cursor cycles) and how many clocks were dropped. `cutoff` must be a stamp no
    /// later delivery for that shard can be at or below.
    pub fn collect_step<M: Mem>(
        &self,
        blocks: &mut Blocks,
        m: &mut M,
        x: u64,
        cutoff: impl Fn(u32) -> u64,
    ) -> (u64, u64) {
        let n = SubjectTable::slots(blocks, m, self.ix.d);
        if x >= n {
            return (0, 0);
        }
        let mut dropped = 0;
        for (key, v) in SubjectTable::entries_at(blocks, m, self.ix.d, x) {
            let c = cutoff(key.shard);
            if v.part == DELETED
                && v.stamp <= c
                && Index::collect(blocks, m, self.ix, self.ig, key, c)
            {
                dropped += 1;
            }
        }
        ((x + 1) % n, dropped)
    }

    /// One bounded step of purging shard `shard`: every subject of the shard in the bucket at
    /// slot `x` loses its row and its clock. Returns the next slot, or `None` after the last, and
    /// how many subjects were purged.
    pub fn purge_step<M: Mem>(
        &self,
        blocks: &mut Blocks,
        m: &mut M,
        shard: u32,
        x: u64,
    ) -> (Option<u64>, u64) {
        let n = SubjectTable::slots(blocks, m, self.ix.d);
        if x >= n {
            return (None, 0);
        }
        let mut purged = 0;
        for (key, _) in SubjectTable::entries_at(blocks, m, self.ix.d, x) {
            if key.shard == shard {
                Index::apply_remove(blocks, m, self.ix, self.ig, key, u64::MAX);
                if Index::collect(blocks, m, self.ix, self.ig, key, u64::MAX) {
                    purged += 1;
                }
            }
        }
        ((x + 1 < n).then_some(x + 1), purged)
    }

    /// The stored payload of `key`'s live row.
    pub fn payload_of<M: Mem>(&self, blocks: &Blocks, m: &M, key: Key) -> Option<Vec<u32>> {
        let (_, _, _, v) = SubjectTable::get(blocks, m, self.ix.d, key)?;
        if v.part == DELETED {
            return None;
        }
        let pr = Index::pref_of(blocks, m, self.ix, self.ig, u64::from(v.part));
        let mut buf = vec![0u32; self.ig.pg.seg.pw as usize];
        Partition::payload_into(blocks, m, pr, self.ig.pg, u64::from(v.slot), &mut buf);
        Some(buf)
    }

    /// The tail words of `key`'s live row ([`Ann::tail_words`] of them).
    pub fn tail_of<M: Mem>(&self, blocks: &Blocks, m: &M, key: Key) -> Option<Vec<u32>> {
        let (_, _, _, v) = SubjectTable::get(blocks, m, self.ix.d, key)?;
        if v.part == DELETED {
            return None;
        }
        let pg = self.ig.pg;
        let pr = Index::pref_of(blocks, m, self.ix, self.ig, u64::from(v.part));
        let (b, i) = Partition::locate(blocks, m, pr, pg, u64::from(v.slot));
        let mut buf = vec![0u32; self.tail_words() as usize];
        Segment::payload_part_into(
            blocks,
            m,
            b,
            pg.seg,
            i,
            self.vector_words() as u64,
            &mut buf,
        );
        Some(buf)
    }

    /// The clock held for `key`: its stamp and whether it has a live row.
    pub fn clock_of<M: Mem>(&self, blocks: &Blocks, m: &M, key: Key) -> Option<Clock> {
        SubjectTable::clock_of(blocks, m, self.ix.d, key)
    }

    /// The `top_k` nearest of the vertices `keys` (their `passage` is ignored) to `query`, each
    /// scored by its nearest live passage, exactly; nearest first, ties by key. Vertices without
    /// a live passage are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] when `query` cannot be scored: a wrong length ([`CodecError::Dims`]),
    /// a non-finite component ([`CodecError::NotFinite`]), or zero norm in a cosine index
    /// ([`CodecError::ZeroNorm`]).
    pub fn search_among<M: Mem>(
        &self,
        blocks: &Blocks,
        m: &M,
        keys: &[Key],
        query: &[f32],
        top_k: usize,
    ) -> Result<Vec<(Key, f32)>, CodecError> {
        let q = self.codec.query(query)?;
        let mut top = Top::new(top_k);
        for vertex in keys {
            for passage in 0..MAX_PASSAGES {
                let key = passage_key(*vertex, passage);
                let Some(w) = self.payload_of(blocks, m, key) else {
                    break;
                };
                top.offer(key, self.codec.distance(&w[..self.vector_words()], &q));
            }
        }
        Ok(top.hits)
    }

    /// The `n` live passages of `vertex` (its `passage` is ignored) nearest to `query`, nearest
    /// first, ties by passage.
    ///
    /// # Errors
    ///
    /// Those of [`Ann::search_among`].
    pub fn nearest_passages<M: Mem>(
        &self,
        blocks: &Blocks,
        m: &M,
        vertex: Key,
        query: &[f32],
        n: usize,
    ) -> Result<Vec<(Key, f32)>, CodecError> {
        let q = self.codec.query(query)?;
        let mut found = Vec::new();
        for passage in 0..MAX_PASSAGES {
            let key = passage_key(vertex, passage);
            let Some(w) = self.payload_of(blocks, m, key) else {
                break;
            };
            found.push((key, self.codec.distance(&w[..self.vector_words()], &q)));
        }
        found.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.passage.cmp(&b.0.passage)));
        found.truncate(n);
        Ok(found)
    }

    /// One bounded step of tearing the index down, for an index no one uses any more: step
    /// `c < count` frees partition `c`'s segments; the last step frees the subject table, the
    /// record blocks and the root. Returns the next step, or `None` once everything is freed.
    pub fn retire_step<M: Mem>(&self, blocks: &mut Blocks, m: &mut M, c: u64) -> Option<u64> {
        let n = Index::count(blocks, m, self.ix, self.ig);
        if c < n {
            let pr = Index::pref_of(blocks, m, self.ix, self.ig, c);
            let nb = u64::from(blocks.read_block(m, pr.rb, pr.ro + 2));
            let segs: Vec<u32> = (0..nb)
                .map(|i| blocks.read_block(m, pr.rb, pr.ro + 3 + i))
                .collect();
            for b in segs {
                blocks.free(m, b);
            }
            return Some(c + 1);
        }
        // Every block left: the distinct buckets, the directory, the record blocks, the root.
        let d = self.ix.d;
        let slots = SubjectTable::slots(blocks, m, d);
        let mut owned: Vec<u32> = (0..slots).map(|x| blocks.read_block(m, d, 1 + x)).collect();
        owned.sort_unstable();
        owned.dedup();
        owned.push(d);
        let root = self.ix.root;
        owned.extend((0..n.div_ceil(self.ig.k)).map(|j| blocks.read_block(m, root, 1 + j)));
        owned.push(root);
        for b in owned {
            blocks.free(m, b);
        }
        None
    }

    /// Splits partition `p` in two by 2-means over its live rows. With fewer than two live rows
    /// it moves them to a fresh partition instead, so the dead ones go either way.
    pub fn split<M: Mem>(&mut self, blocks: &mut Blocks, m: &mut M, p: u64) -> bool {
        let pr = Index::pref_of(blocks, m, self.ix, self.ig, p);
        let pg = self.ig.pg;
        let n = Partition::len(blocks, m, pr, pg);
        let mut live: Vec<(u64, Vec<f32>)> = Vec::new();
        let mut buf = vec![0u32; self.vector_words()];
        for s in 0..n {
            if !Partition::is_dead(blocks, m, pr, pg, s) {
                let (b, i) = Partition::locate(blocks, m, pr, pg, s);
                Segment::payload_part_into(blocks, m, b, pg.seg, i, 0, &mut buf);
                live.push((s, self.codec.decode(&buf)));
            }
        }
        if live.len() < 2 {
            if let Some((s, v)) = live.first() {
                let Some(r) = self.fresh(blocks, m, &[p]) else {
                    return false;
                };
                self.set_centroid(blocks, m, r, v.clone());
                if !Index::relocate(blocks, m, self.ix, self.ig, p, *s, r) {
                    return false;
                }
            }
            let cleared = Index::clear_partition(blocks, m, self.ix, self.ig, p);
            if cleared {
                self.cache.retain(|(x, _)| *x != p);
            }
            return cleared;
        }
        let (c1, c2, side) = two_means(&live.iter().map(|(_, v)| v.as_slice()).collect::<Vec<_>>());
        // Rows nearer c2 go to a new partition, the rest to another, then p is cleared.
        let Some(q) = self.fresh(blocks, m, &[p]) else {
            return false;
        };
        self.set_centroid(blocks, m, q, c2);
        let Some(r) = self.fresh(blocks, m, &[p, q]) else {
            return false;
        };
        self.set_centroid(blocks, m, r, c1);
        for (i, (s, _)) in live.iter().enumerate() {
            let to = if side[i] { q } else { r };
            if !Index::relocate(blocks, m, self.ix, self.ig, p, *s, to) {
                return false;
            }
        }
        let cleared = Index::clear_partition(blocks, m, self.ix, self.ig, p);
        if cleared {
            self.cache.retain(|(x, _)| *x != p);
        }
        cleared
    }

    /// The `top_k` nearest live subjects to `query`, scanning the `nprobe` partitions with the
    /// nearest centroids; nearest first, ties by key. Where the codec allows
    /// ([`Codec::scan_part_words`]), a row is read in doubling parts and dropped once a floor on
    /// its distance ([`Codec::scan`]) passes the `top_k`th distance so far: it could not have
    /// ranked, so the answer is the full scan's.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] when `query` cannot be scored: a wrong length ([`CodecError::Dims`]),
    /// a non-finite component ([`CodecError::NotFinite`]), or zero norm in a cosine index
    /// ([`CodecError::ZeroNorm`]).
    pub fn search<M: Mem>(
        &self,
        blocks: &Blocks,
        m: &M,
        query: &[f32],
        top_k: usize,
        nprobe: usize,
    ) -> Result<Vec<(Key, f32)>, CodecError> {
        let q = self.codec.query(query)?;
        let parts = self.nearest_n(&q.v, nprobe);
        let pg = self.ig.pg;
        let pw = self.vector_words();
        let mut top = Top::new(top_k);
        let mut buf = vec![0u32; pw];
        for p in parts {
            let pr = Index::pref_of(blocks, m, self.ix, self.ig, p);
            for s in 0..Partition::len(blocks, m, pr, pg) {
                if Partition::is_dead(blocks, m, pr, pg, s) {
                    continue;
                }
                let bound = top.bound();
                // Until `top_k` rows are in, no row can be dropped: read it whole.
                let part = self
                    .codec
                    .scan_part_words()
                    .filter(|_| bound < f32::INFINITY);
                let d = if let Some(part) = part {
                    let (b, i) = Partition::locate(blocks, m, pr, pg, s);
                    let mut scan = Scan::default();
                    let mut at = 0;
                    // Parts double: a far row stops after the first, a near one is read
                    // in few calls.
                    let mut part = part;
                    loop {
                        let n = part.min(pw - at);
                        part *= 2;
                        let w = &mut buf[..n];
                        Segment::payload_part_into(blocks, m, b, pg.seg, i, at as u64, w);
                        let floor = self.codec.scan(&mut scan, w, at, &q);
                        at += n;
                        if floor > bound || at == pw {
                            break floor;
                        }
                    }
                } else {
                    let (b, i) = Partition::locate(blocks, m, pr, pg, s);
                    Segment::payload_part_into(blocks, m, b, pg.seg, i, 0, &mut buf);
                    self.codec.distance(&buf, &q)
                };
                if d <= bound {
                    top.offer(Partition::key(blocks, m, pr, pg, s), d);
                }
            }
        }
        Ok(top.hits)
    }

    /// How many partitions a search should probe now: [`PROBE_SHARE`] of those in use, between
    /// [`MIN_PROBES`] and [`MAX_PROBES`].
    #[must_use]
    pub fn probes(&self) -> usize {
        self.cache
            .len()
            .div_ceil(PROBE_SHARE)
            .clamp(MIN_PROBES, MAX_PROBES)
    }

    /// Live rows per partition in use, for inspection.
    pub fn sizes<M: Mem>(&self, blocks: &Blocks, m: &M) -> Vec<u64> {
        self.cache
            .iter()
            .map(|(p, _)| self.live_in(blocks, m, *p))
            .collect()
    }
}

/// Nearest first, ties by key.
/// The `k` best hits so far, one per vertex, in [`rank`] order.
struct Top {
    k: usize,
    hits: Vec<(Key, f32)>,
}

impl Top {
    fn new(k: usize) -> Self {
        Top {
            k,
            hits: Vec::with_capacity(k.min(1024) + 1),
        }
    }

    /// A distance past this cannot rank. A distance equal to it may, on its key.
    fn bound(&self) -> f32 {
        if self.k == 0 {
            f32::NEG_INFINITY
        } else if self.hits.len() < self.k {
            f32::INFINITY
        } else {
            self.hits[self.k - 1].1
        }
    }

    /// Offers one passage. A vertex holds one place, its nearest passage's: a passage of a vertex
    /// already in replaces it only when it ranks before it.
    fn offer(&mut self, key: Key, d: f32) {
        let before = |h: &(Key, f32)| rank(h, &(key, d)).is_lt();
        if let Some(i) = self.hits.iter().position(|h| same_vertex(h.0, key)) {
            if before(&self.hits[i]) {
                return;
            }
            self.hits.remove(i);
        }
        let at = self.hits.partition_point(before);
        if at < self.k {
            self.hits.insert(at, (key, d));
            self.hits.truncate(self.k);
        }
    }
}

/// Nearest first, ties by key.
fn rank(a: &(Key, f32), b: &(Key, f32)) -> core::cmp::Ordering {
    a.1.total_cmp(&b.1)
        .then((a.0.shard, a.0.vertex, a.0.passage).cmp(&(b.0.shard, b.0.vertex, b.0.passage)))
}

/// Whether two passages belong to the same vertex.
fn same_vertex(a: Key, b: Key) -> bool {
    a.shard == b.shard && a.vertex == b.vertex
}

/// Passage `passage` of `vertex`.
fn passage_key(vertex: Key, passage: u32) -> Key {
    Key { passage, ..vertex }
}

/// The outcome of a delivery made of several passage outcomes.
fn combine(outcomes: &[Outcome]) -> Outcome {
    if outcomes.contains(&Outcome::Full) {
        Outcome::Full
    } else if outcomes.contains(&Outcome::Conflict) {
        Outcome::Conflict
    } else if outcomes.contains(&Outcome::Applied) {
        Outcome::Applied
    } else {
        Outcome::Ignored
    }
}

/// Most passages one vertex may hold.
pub const MAX_PASSAGES: u32 = 1024;

/// 2-means: seeds are the first point and the point farthest from it; a few Lloyd rounds.
/// Returns the two centres and, per point, whether it belongs to the second.
fn two_means(points: &[&[f32]]) -> (Vec<f32>, Vec<f32>, Vec<bool>) {
    let dims = points[0].len();
    let mut c1 = points[0].to_vec();
    let far = points
        .iter()
        .max_by(|a, b| l2(a, &c1).total_cmp(&l2(b, &c1)))
        .unwrap();
    let mut c2 = far.to_vec();
    let mut side = vec![false; points.len()];
    for _ in 0..8 {
        for (i, x) in points.iter().enumerate() {
            side[i] = l2(x, &c2) < l2(x, &c1);
        }
        let (mut s1, mut s2) = (vec![0f32; dims], vec![0f32; dims]);
        let (mut n1, mut n2) = (0f32, 0f32);
        for (i, x) in points.iter().enumerate() {
            let (s, n) = if side[i] {
                (&mut s2, &mut n2)
            } else {
                (&mut s1, &mut n1)
            };
            for (a, b) in s.iter_mut().zip(x.iter()) {
                *a += b;
            }
            *n += 1.0;
        }
        if n1 == 0.0 || n2 == 0.0 {
            break;
        }
        c1 = s1.iter().map(|a| a / n1).collect();
        c2 = s2.iter().map(|a| a / n2).collect();
    }
    (c1, c2, side)
}

#[cfg(test)]
mod tests {
    use super::{Ann, MAX_PROBES, MIN_PROBES, PROBE_SHARE, rank};
    use crate::blocks::Blocks;
    use crate::bucket::Key;
    use crate::codec::{Codec, Encoding, Metric, l2, l2_within};
    use crate::index::Outcome;
    use crate::mem::VecMem;
    use crate::subject_table::SubjectTable;
    use std::collections::HashMap;

    fn sort_hits(hits: &mut [(Key, f32)]) {
        hits.sort_by(rank);
    }

    fn vertex(v: u32) -> Key {
        Key {
            shard: 1,
            vertex: v,
            passage: 0,
        }
    }

    fn live_passages(ann: &Ann, blocks: &Blocks, m: &VecMem, v: u32) -> Vec<u32> {
        (0..8)
            .filter(|p| {
                ann.payload_of(
                    blocks,
                    m,
                    Key {
                        passage: *p,
                        ..vertex(v)
                    },
                )
                .is_some()
            })
            .collect()
    }

    /// A vertex ranks by its nearest passage and appears once, naming that passage.
    #[test]
    fn a_vertex_ranks_once_by_its_nearest_passage() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create_for(&mut blocks, &mut m, f32_l2(2), 64).expect("create");
        let far: &[f32] = &[100.0, 100.0];
        let near: &[f32] = &[1.0, 0.0];
        let mid: &[f32] = &[3.0, 0.0];
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(1), 5, &[far, near, far])
                .expect("upsert"),
            Outcome::Applied
        );
        ann.upsert_passages(&mut blocks, &mut m, vertex(2), 5, &[mid])
            .expect("upsert");
        let hits = ann
            .search(&blocks, &m, &[0.0, 0.0], 2, usize::MAX)
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].0,
            Key {
                passage: 1,
                ..vertex(1)
            }
        );
        assert_eq!(hits[1].0, vertex(2));
        let among = ann
            .search_among(&blocks, &m, &[vertex(2), vertex(1)], &[0.0, 0.0], 1)
            .expect("search");
        assert_eq!(
            among,
            vec![(
                Key {
                    passage: 1,
                    ..vertex(1)
                },
                1.0
            )]
        );
    }

    /// Tails ride with their passage: stored and read back, kept through splits, compared on a
    /// repeated stamp, removed with the passage, and never seen by search.
    #[test]
    fn a_passage_tail_is_stored_beside_its_vector_and_search_ignores_it() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let codec = f32_l2(2);
        let (rows, maxb) = Ann::geometry_with_tail(codec, 3, 8).expect("geometry");
        let mut ann =
            Ann::create_with_tail(&mut blocks, &mut m, codec, 3, rows, maxb, 8).expect("create");
        assert_eq!(ann.tail_words(), 3);
        let tail = |v: u32, p: u32| [v, p, v ^ p ^ 0xFFFF_FFFF];
        for v in 1..=20u32 {
            let x = [v as f32, 0.0];
            let y = [0.0, v as f32];
            let (tx, ty) = (tail(v, 0), tail(v, 1));
            assert_eq!(
                ann.upsert_passages_with_tails(
                    &mut blocks,
                    &mut m,
                    vertex(v),
                    1,
                    &[(&x[..], &tx[..]), (&y[..], &ty[..])],
                )
                .expect("upsert"),
                Outcome::Applied
            );
        }
        settle(&mut ann, &mut blocks, &mut m);
        for v in 1..=20u32 {
            for p in 0..2 {
                let key = Key {
                    passage: p,
                    ..vertex(v)
                };
                assert_eq!(ann.tail_of(&blocks, &m, key), Some(tail(v, p).to_vec()));
            }
        }
        let hits = ann
            .search(&blocks, &m, &[3.0, 0.0], 1, usize::MAX)
            .expect("search");
        assert_eq!(hits, vec![(vertex(3), 0.0)]);
        let x = [3.0f32, 0.0];
        let other = [9u32, 9, 9];
        assert_eq!(
            ann.upsert_passages_with_tails(
                &mut blocks,
                &mut m,
                vertex(3),
                1,
                &[(&x[..], &other[..])],
            )
            .expect("upsert"),
            Outcome::Conflict,
            "the same stamp with another tail conflicts"
        );
        let short = [1u32];
        assert!(
            ann.upsert_passages_with_tails(
                &mut blocks,
                &mut m,
                vertex(3),
                2,
                &[(&x[..], &short[..])],
            )
            .is_err()
        );
        assert!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(3), 2, &[&x[..]])
                .is_err(),
            "a row with a tail needs one"
        );
        ann.remove_passages(&mut blocks, &mut m, vertex(3), 3);
        assert_eq!(ann.tail_of(&blocks, &m, vertex(3)), None);
    }

    /// Fewer passages remove the rest; an older delivery, even with more passages, changes
    /// nothing; a remove takes every passage and fences older upserts.
    #[test]
    fn passages_follow_the_newest_delivery_of_their_vertex() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create_for(&mut blocks, &mut m, f32_l2(2), 64).expect("create");
        let a: &[f32] = &[1.0, 2.0];
        let b: &[f32] = &[3.0, 4.0];
        ann.upsert_passages(&mut blocks, &mut m, vertex(7), 10, &[a, b, a, b])
            .expect("upsert");
        assert_eq!(live_passages(&ann, &blocks, &m, 7), vec![0, 1, 2, 3]);
        ann.upsert_passages(&mut blocks, &mut m, vertex(7), 20, &[b, a])
            .expect("upsert");
        assert_eq!(live_passages(&ann, &blocks, &m, 7), vec![0, 1]);
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(7), 15, &[a, a, a, a, a])
                .expect("upsert"),
            Outcome::Ignored
        );
        assert_eq!(live_passages(&ann, &blocks, &m, 7), vec![0, 1]);
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(7), 20, &[b, a])
                .expect("retry"),
            Outcome::Ignored
        );
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(7), 20, &[a, a])
                .expect("conflict"),
            Outcome::Conflict
        );
        assert_eq!(
            ann.remove_passages(&mut blocks, &mut m, vertex(7), 30),
            Outcome::Applied
        );
        assert!(live_passages(&ann, &blocks, &m, 7).is_empty());
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(7), 25, &[a])
                .expect("upsert"),
            Outcome::Ignored
        );
        assert!(live_passages(&ann, &blocks, &m, 7).is_empty());
        assert!(
            ann.upsert_passages(&mut blocks, &mut m, vertex(7), 40, &[])
                .is_err()
        );
    }

    /// With every partition probed, search over multi-passage vertices is the brute-force top-k
    /// of each vertex's nearest passage.
    #[test]
    fn multi_passage_search_matches_brute_force() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let codec = f32_l2(6);
        let mut ann = Ann::create_for(&mut blocks, &mut m, codec, 40).expect("create");
        let mut rng = Rng(0x0BAD_5EED_0000_0042);
        let points = data(&mut rng, 900, 6, 12);
        let mut vertices = Vec::new();
        let mut at = 0;
        for v in 0..150u32 {
            let n = 1 + (rng.next() % 9) as usize;
            let passages: Vec<&[f32]> = points[at..at + n].iter().map(Vec::as_slice).collect();
            at += n;
            ann.upsert_passages(&mut blocks, &mut m, vertex(v), 1, &passages)
                .expect("upsert");
            vertices.push((v, passages.iter().map(|p| p.to_vec()).collect::<Vec<_>>()));
            if at + 9 > points.len() {
                break;
            }
        }
        settle(&mut ann, &mut blocks, &mut m);
        for query in data(&mut rng, 5, 6, 3) {
            let q = codec.query(&query).expect("query");
            let mut all: Vec<(Key, f32)> = vertices
                .iter()
                .map(|(v, passages)| {
                    let mut best: Option<(Key, f32)> = None;
                    for (p, w) in (0u32..).zip(passages) {
                        let words = codec.encode_placed(w).expect("encode").0;
                        let hit = (
                            Key {
                                passage: p,
                                ..vertex(*v)
                            },
                            codec.distance(&words, &q),
                        );
                        if best.is_none_or(|b| rank(&hit, &b).is_lt()) {
                            best = Some(hit);
                        }
                    }
                    best.expect("one passage")
                })
                .collect();
            sort_hits(&mut all);
            for k in [1, 10, 40] {
                let got = ann
                    .search(&blocks, &m, &query, k, usize::MAX)
                    .expect("search");
                assert_eq!(got, all[..k].to_vec(), "k {k}");
            }
        }
    }

    /// Runs maintenance until no partition is oversized.
    fn settle(ann: &mut Ann, blocks: &mut Blocks, m: &mut VecMem) {
        loop {
            let over = ann.oversized(blocks, m);
            if over.is_empty() {
                return;
            }
            for p in over {
                assert!(ann.split(blocks, m, p), "split {p}");
            }
        }
    }

    fn f32_l2(dims: usize) -> Codec {
        Codec {
            encoding: Encoding::F32,
            metric: Metric::L2,
            dims: dims as u32,
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn unit(&mut self) -> f32 {
            (self.next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        }
    }

    /// Points around `clusters` random centres.
    fn data(rng: &mut Rng, n: usize, dims: usize, clusters: usize) -> Vec<Vec<f32>> {
        let centres: Vec<Vec<f32>> = (0..clusters)
            .map(|_| (0..dims).map(|_| rng.unit() * 20.0).collect())
            .collect();
        (0..n)
            .map(|i| {
                centres[i % clusters]
                    .iter()
                    .map(|c| c + rng.unit())
                    .collect()
            })
            .collect()
    }

    /// The probe count stays at the floor for a small index and then grows with the partitions
    /// in use, one in [`PROBE_SHARE`] rounded up.
    #[test]
    fn probes_grow_with_partitions_in_use() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create_for(&mut blocks, &mut m, f32_l2(4), 8).expect("create");
        assert_eq!(ann.probes(), MIN_PROBES);
        let mut rng = Rng(0x0BAD_5EED_0000_0004);
        let mut seen = Vec::new();
        for (i, v) in data(&mut rng, 2000, 4, 50).iter().enumerate() {
            let key = Key {
                shard: 0,
                vertex: i as u32,
                passage: 0,
            };
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, key, 1, v),
                Ok(Outcome::Applied)
            );
            settle(&mut ann, &mut blocks, &mut m);
            let parts = ann.sizes(&blocks, &m).len();
            assert_eq!(
                ann.probes(),
                parts.div_ceil(PROBE_SHARE).clamp(MIN_PROBES, MAX_PROBES)
            );
            seen.push(ann.probes());
        }
        assert!(
            seen.iter().any(|p| *p > MIN_PROBES),
            "the index grew past the floor"
        );
    }

    /// Rows of several parts, some dropped early: the answer is still the full scan's, distances
    /// and ties included.
    #[test]
    fn search_stopping_rows_early_matches_a_full_scan() {
        let dims = 300;
        let mut rng = Rng(0x5CA1_AB1E_0000_0300);
        let points = data(&mut rng, 600, dims, 6);
        for (encoding, metric) in [Encoding::F32, Encoding::F16, Encoding::Bf16]
            .into_iter()
            .flat_map(|e| [(e, Metric::L2), (e, Metric::Cosine)])
        {
            let codec = Codec {
                encoding,
                metric,
                dims: dims as u32,
            };
            let mut m = VecMem::new();
            let mut blocks = Blocks::format(&mut m).expect("format");
            let mut ann = Ann::create_for(&mut blocks, &mut m, codec, 64).expect("create");
            let mut keys = Vec::new();
            for (i, v) in points.iter().enumerate() {
                let key = Key {
                    shard: (i % 2) as u32,
                    vertex: i as u32,
                    passage: 0,
                };
                assert_eq!(
                    ann.upsert(&mut blocks, &mut m, key, 1, v),
                    Ok(Outcome::Applied)
                );
                keys.push(key);
            }
            // A duplicate row, to tie on distance.
            let twin = Key {
                shard: 9,
                vertex: 0,
                passage: 0,
            };
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, twin, 1, &points[0]),
                Ok(Outcome::Applied)
            );
            keys.push(twin);
            settle(&mut ann, &mut blocks, &mut m);
            for query in data(&mut rng, 6, dims, 6).iter().chain([&points[0]]) {
                let q = codec.query(query).expect("query");
                let mut all: Vec<(Key, f32)> = keys
                    .iter()
                    .map(|k| {
                        let w = ann.payload_of(&blocks, &m, *k).expect("live");
                        (*k, codec.distance(&w, &q))
                    })
                    .collect();
                sort_hits(&mut all);
                for k in [0, 1, 10, 50] {
                    let got = ann
                        .search(&blocks, &m, query, k, usize::MAX)
                        .expect("search");
                    let want = &all[..k];
                    assert_eq!(got.len(), want.len(), "{encoding:?} {metric:?} k = {k}");
                    for (g, w) in got.iter().zip(want) {
                        assert_eq!(g.0, w.0, "{encoding:?} {metric:?} k = {k}");
                        assert_eq!(
                            g.1.to_bits(),
                            w.1.to_bits(),
                            "{encoding:?} {metric:?} k = {k}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bounded_ranking_matches_a_full_sort() {
        let dims = 300;
        let mut rng = Rng(0x0BAD_5EED_1234_5678);
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create(&mut blocks, &mut m, f32_l2(dims), 32, 16, 256).expect("create");
        let centres = data(&mut rng, 40, dims, 8);
        ann.cache = centres
            .iter()
            .enumerate()
            .map(|(p, c)| (p as u64, c.clone()))
            .collect();
        // Equal centroids, to pin the order of equals.
        ann.cache.push((40, centres[5].clone()));
        ann.cache.push((41, centres[5].clone()));
        for q in data(&mut rng, 20, dims, 8).iter().chain([&centres[5]]) {
            let mut all: Vec<(u64, f32)> = ann
                .cache
                .iter()
                .map(|(p, c)| (*p, l2_within(c, q, f32::INFINITY).expect("unbounded")))
                .collect();
            all.sort_by(|a, b| a.1.total_cmp(&b.1));
            for n in [0, 1, 3, 8, 42, 100] {
                let want: Vec<u64> = all.iter().take(n).map(|(p, _)| *p).collect();
                assert_eq!(ann.nearest_n(q, n), want, "n = {n}");
            }
            assert_eq!(ann.nearest(q), all.first().map(|(p, _)| *p));
        }
    }

    #[test]
    fn search_recalls_the_true_neighbours() {
        let dims = 16;
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let points = data(&mut rng, 3000, dims, 24);
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create(&mut blocks, &mut m, f32_l2(dims), 32, 16, 256).expect("create");
        let mut live: HashMap<Key, Vec<f32>> = HashMap::new();
        for (i, v) in points.iter().enumerate() {
            let key = Key {
                shard: 0,
                vertex: i as u32,
                passage: 0,
            };
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, key, 1, v),
                Ok(Outcome::Applied)
            );
            live.insert(key, v.clone());
        }
        // Remove a slice and move another, so dead rows and moved rows are in play.
        for i in (0..3000u32).step_by(7) {
            let key = Key {
                shard: 0,
                vertex: i,
                passage: 0,
            };
            assert_eq!(ann.remove(&mut blocks, &mut m, key, 2), Outcome::Applied);
            live.remove(&key);
        }
        for i in (1..3000u32).step_by(11) {
            let key = Key {
                shard: 0,
                vertex: i,
                passage: 0,
            };
            if live.contains_key(&key) {
                let v = points[((i * 13) % 3000) as usize].clone();
                assert_eq!(
                    ann.upsert(&mut blocks, &mut m, key, 3, &v),
                    Ok(Outcome::Applied)
                );
                live.insert(key, v);
            }
        }
        settle(&mut ann, &mut blocks, &mut m);
        let sizes = ann.sizes(&blocks, &m);
        assert!(sizes.len() >= 8, "partitions split: {sizes:?}");
        assert_eq!(sizes.iter().sum::<u64>(), live.len() as u64);

        let mut found = 0;
        let mut total = 0;
        for q in 0..60 {
            let query = &points[(q * 41) % 3000];
            let mut truth: Vec<(Key, f32)> = live.iter().map(|(k, v)| (*k, l2(v, query))).collect();
            truth.sort_by(|a, b| {
                a.1.total_cmp(&b.1)
                    .then((a.0.shard, a.0.vertex).cmp(&(b.0.shard, b.0.vertex)))
            });
            truth.truncate(10);
            let got = ann.search(&blocks, &m, query, 10, 4).unwrap();
            // Every hit is a live subject at its exact distance.
            for (k, d) in &got {
                assert_eq!(l2(&live[k], query), *d);
            }
            found += truth
                .iter()
                .filter(|t| got.iter().any(|g| g.0 == t.0))
                .count();
            total += truth.len();
        }
        let recall = found as f64 / total as f64;
        eprintln!(
            "{} partitions, sizes {:?}, recall@10 at nprobe 4: {:.3}",
            sizes.len(),
            sizes,
            recall
        );
        assert!(recall >= 0.9, "recall@10 with nprobe 4: {recall:.3}");
        // A cache rebuilt from stable memory (as after an upgrade) answers the same.
        let mut rebuilt = Ann {
            cache: Vec::new(),
            ..ann.clone()
        };
        rebuilt.refresh(&blocks, &m);
        let mut a = ann.cache.iter().map(|(p, _)| *p).collect::<Vec<_>>();
        let mut b = rebuilt.cache.iter().map(|(p, _)| *p).collect::<Vec<_>>();
        a.sort_unstable();
        b.sort_unstable();
        assert_eq!(a, b);
        assert_eq!(
            rebuilt.search(&blocks, &m, &points[9], 10, 4).unwrap(),
            ann.search(&blocks, &m, &points[9], 10, 4).unwrap()
        );
        // Scanning every partition is exact.
        let query = &points[5];
        let all = ann.search(&blocks, &m, query, 10, usize::MAX).unwrap();
        let mut truth: Vec<(Key, f32)> = live.iter().map(|(k, v)| (*k, l2(v, query))).collect();
        truth.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then((a.0.shard, a.0.vertex).cmp(&(b.0.shard, b.0.vertex)))
        });
        truth.truncate(10);
        assert_eq!(all, truth);
    }

    #[test]
    fn uniform_data_recall_grows_with_nprobe() {
        let dims = 16;
        let mut rng = Rng(0x0F1E_2D3C_4B5A_6978);
        let points: Vec<Vec<f32>> = (0..3000)
            .map(|_| (0..dims).map(|_| rng.unit()).collect())
            .collect();
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create(&mut blocks, &mut m, f32_l2(dims), 32, 16, 256).expect("create");
        for (i, v) in points.iter().enumerate() {
            let key = Key {
                shard: 0,
                vertex: i as u32,
                passage: 0,
            };
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, key, 1, v),
                Ok(Outcome::Applied)
            );
        }
        settle(&mut ann, &mut blocks, &mut m);
        let parts = ann.sizes(&blocks, &m).len();
        let mut last = 0.0;
        for nprobe in [1usize, 2, 4, 8] {
            let mut found = 0;
            for q in 0..60 {
                let query: Vec<f32> = (0..dims).map(|_| rng.unit()).collect();
                let mut truth: Vec<(usize, f32)> = points
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i, l2(v, &query)))
                    .collect();
                truth.sort_by(|a, b| a.1.total_cmp(&b.1));
                let got = ann.search(&blocks, &m, &query, 10, nprobe).unwrap();
                found += truth[..10]
                    .iter()
                    .filter(|t| got.iter().any(|g| g.0.vertex as usize == t.0))
                    .count();
                let _ = q;
            }
            let recall = found as f64 / 600.0;
            eprintln!("uniform: {parts} partitions, nprobe {nprobe}: recall@10 {recall:.3}");
            assert!(
                recall + 0.05 >= last,
                "recall should not fall as nprobe grows"
            );
            last = recall;
        }
        assert!(last >= 0.8, "recall@10 at nprobe 8: {last:.3}");
    }

    /// Every encoding and metric finds its own exact neighbours (under its distance) at a modest
    /// `nprobe`, and scanning everything is exact.
    #[test]
    fn every_encoding_recalls_its_neighbours() {
        let dims = 64;
        let mut rng = Rng(0x5EED_0000_0000_0042);
        let points = data(&mut rng, 1500, dims, 12);
        for enc in [
            Encoding::F32,
            Encoding::F16,
            Encoding::Bf16,
            Encoding::I8,
            Encoding::U8,
            Encoding::Binary,
        ] {
            for metric in [Metric::L2, Metric::Cosine] {
                let codec = Codec {
                    encoding: enc,
                    metric,
                    dims: dims as u32,
                };
                let mut m = VecMem::new();
                let mut blocks = Blocks::format(&mut m).expect("format");
                let mut ann = Ann::create(&mut blocks, &mut m, codec, 32, 16, 256).expect("create");
                for (i, v) in points.iter().enumerate() {
                    let key = Key {
                        shard: 0,
                        vertex: i as u32,
                        passage: 0,
                    };
                    assert_eq!(
                        ann.upsert(&mut blocks, &mut m, key, 1, v),
                        Ok(Outcome::Applied)
                    );
                }
                settle(&mut ann, &mut blocks, &mut m);
                let stored: Vec<Vec<u32>> =
                    points.iter().map(|v| codec.encode(v).unwrap()).collect();
                let mut found = 0;
                for qi in 0..30 {
                    let query = &points[(qi * 37) % points.len()];
                    let q = codec.query(query).unwrap();
                    let mut truth: Vec<(u32, f32)> = stored
                        .iter()
                        .enumerate()
                        .map(|(i, w)| (i as u32, codec.distance(w, &q)))
                        .collect();
                    truth.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
                    let all = ann.search(&blocks, &m, query, 10, usize::MAX).unwrap();
                    assert_eq!(
                        all.iter().map(|h| (h.0.vertex, h.1)).collect::<Vec<_>>(),
                        truth[..10].to_vec(),
                        "{enc:?} {metric:?}: a full scan is exact"
                    );
                    let got = ann.search(&blocks, &m, query, 10, 4).unwrap();
                    // Ties (Binary) make the exact top 10 ambiguous: count by distance.
                    let bound = truth[9].1;
                    found += got.iter().filter(|g| g.1 <= bound).count();
                }
                let recall = found as f64 / 300.0;
                eprintln!("{enc:?} {metric:?}: recall@10 at nprobe 4: {recall:.3}");
                assert!(recall >= 0.9, "{enc:?} {metric:?}: recall {recall:.3}");
            }
        }
    }

    /// Clock collection drops exactly the deleted clocks at or below their shard's cutoff, a
    /// pass over every slot reaches all of them, and searches are unaffected.
    #[test]
    fn collection_drops_old_deleted_clocks_only() {
        let dims = 8;
        let mut rng = Rng(0xC0FF_EE00_1234_5678);
        let points = data(&mut rng, 6000, dims, 4);
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut ann = Ann::create(&mut blocks, &mut m, f32_l2(dims), 32, 16, 256).expect("create");
        let key = |i: usize| Key {
            shard: (i % 3) as u32,
            vertex: i as u32,
            passage: 0,
        };
        for (i, v) in points.iter().enumerate() {
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, key(i), 10, v),
                Ok(Outcome::Applied)
            );
        }
        // Remove every other subject at stamp 20 or 40; subjects never seen get a clock too.
        for i in (0..6000).step_by(2) {
            let stamp = if i % 4 == 0 { 20 } else { 40 };
            assert_eq!(
                ann.remove(&mut blocks, &mut m, key(i), stamp),
                Outcome::Applied
            );
        }
        for i in 6000..7000 {
            assert_eq!(
                ann.remove(&mut blocks, &mut m, key(i), 20),
                Outcome::Applied
            );
        }
        // Shard 0 is safe up to 30, shard 1 up to 50, shard 2 not at all.
        let cutoff = |shard: u32| [30, 50, 0][shard as usize];
        let n = SubjectTable::slots(&blocks, &m, ann.ix.d);
        assert!(n > 1, "the directory grew");
        let (mut x, mut dropped) = (0, 0);
        for _ in 0..n {
            let (next, d) = ann.collect_step(&mut blocks, &mut m, x, cutoff);
            dropped += d;
            x = next;
        }
        assert_eq!(x, 0);
        let mut want = 0;
        for i in 0..7000 {
            let k = key(i);
            let deleted = i >= 6000 || i % 2 == 0;
            let stamp = if i >= 6000 || i % 4 == 0 { 20 } else { 40 };
            let gone = deleted && stamp <= cutoff(k.shard);
            want += u64::from(gone);
            let clock = SubjectTable::clock_of(&blocks, &m, ann.ix.d, k);
            match (deleted, gone) {
                (_, true) => assert_eq!(clock, None, "{i}"),
                (true, false) => assert_eq!(
                    clock.map(|c| (c.stamp, c.live)),
                    Some((stamp, false)),
                    "{i}"
                ),
                (false, _) => assert_eq!(clock.map(|c| (c.stamp, c.live)), Some((10, true)), "{i}"),
            }
        }
        assert_eq!(dropped, want);
        assert!(want > 0);
        // A second pass finds nothing more, and every live subject is still found.
        let mut again = 0;
        for x in 0..n {
            again += ann.collect_step(&mut blocks, &mut m, x, cutoff).1;
        }
        assert_eq!(again, 0);
        let hits = ann
            .search(&blocks, &m, &points[1], 3000, usize::MAX)
            .unwrap();
        assert_eq!(hits.len(), 3000);
        assert!(hits.iter().all(|h| h.0.vertex % 2 == 1));
    }

    /// Purging a shard drops its subjects only; a filtered search sees exactly the live rows it
    /// names; retiring the index gives every block it used back to the allocator.
    #[test]
    fn purge_filter_and_retire() {
        let dims = 24;
        let mut rng = Rng(0xFEED_FACE_0000_0007);
        let points = data(&mut rng, 5000, dims, 8);
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let in_use = |b: &Blocks| b.high_water - 1 - b.free_len;
        let before = in_use(&blocks);
        let codec = Codec {
            encoding: Encoding::I8,
            metric: Metric::Cosine,
            dims: dims as u32,
        };
        let mut ann = Ann::create_for(&mut blocks, &mut m, codec, 400).expect("create");
        let key = |i: usize| Key {
            shard: (i % 2) as u32,
            vertex: i as u32,
            passage: 0,
        };
        for (i, v) in points.iter().enumerate() {
            assert_eq!(
                ann.upsert(&mut blocks, &mut m, key(i), 1, v),
                Ok(Outcome::Applied)
            );
        }
        for i in (0..5000).step_by(5) {
            assert_eq!(ann.remove(&mut blocks, &mut m, key(i), 2), Outcome::Applied);
        }
        // Filtered search: dead and unknown keys are skipped.
        let names: Vec<Key> = (0..40)
            .map(key)
            .chain([Key {
                shard: 9,
                vertex: 9,
                passage: 0,
            }])
            .collect();
        let got = ann
            .search_among(&blocks, &m, &names, &points[3], 100)
            .unwrap();
        assert_eq!(got.len(), 32);
        assert_eq!(got[0].0, key(3));
        assert!(got.iter().all(|(k, _)| k.vertex % 5 != 0));
        // Purge shard 1.
        let (mut x, mut purged) = (Some(0), 0);
        while let Some(at) = x {
            let (next, p) = ann.purge_step(&mut blocks, &mut m, 1, at);
            purged += p;
            x = next;
        }
        assert_eq!(purged, 2500);
        for i in 0..5000 {
            let clock = SubjectTable::clock_of(&blocks, &m, ann.ix.d, key(i));
            assert_eq!(clock.is_some(), i % 2 == 0, "{i}");
            assert_eq!(
                ann.payload_of(&blocks, &m, key(i)).is_some(),
                i % 2 == 0 && i % 5 != 0
            );
        }
        let hits = ann
            .search(&blocks, &m, &points[0], 5000, usize::MAX)
            .unwrap();
        assert_eq!(hits.len(), 2000);
        // Retire.
        let mut c = Some(0);
        while let Some(at) = c {
            c = ann.retire_step(&mut blocks, &mut m, at);
        }
        assert_eq!(in_use(&blocks), before);
        // The freed blocks are reusable.
        let again = Ann::create_for(&mut blocks, &mut m, codec, 400).expect("create again");
        assert!(again.ix.root < blocks.high_water);
    }
}
