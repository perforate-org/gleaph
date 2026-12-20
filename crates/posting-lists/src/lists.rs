//! The postings themselves: chunks, their runs, and the set over them.

use crate::sweep::{Reach, Sweep};
use gleaph_graph_kernel::bytes::{bytes_eq, shared_prefix};
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap, Memory, Storable};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds, Sub, SubAssign};

/// Postings a chunk holds at most.
pub(crate) const CHUNK_POSTINGS: usize = 128;

/// Bytes of a chunk's entries, after its last posting's key, that a chunk of more than one posting
/// stays within: a run of unique values' keys, front-coded against each other, stays a few
/// hundred bytes, and a B-tree node saves every key it holds.
const CHUNK_BYTES: usize = 768;

/// Bytes of entries a chunk of lone postings stays within: reading one of them walks the chunk
/// back to it, so these chunks stay shorter.
const MIXED_BYTES: usize = 192;

/// Chunk changes a sweep holds before applying them and reopening its scan; small under test so
/// the model test reopens often.
const SWEEP_BATCH: usize = if cfg!(test) { 4 } else { 256 };

/// A posting key that splits into the list it belongs to and its member within that list, the
/// member ordering as the key does within the list.
pub trait ListKey: Clone + Ord + Debug {
    /// What follows the list in a key: the part whose gaps pack within a list.
    type Member: Member;

    /// The key's bytes, as a chunk stores them.
    fn encode(&self) -> Vec<u8>;
    /// The key `bytes` encode, if they are one.
    fn decode(bytes: &[u8]) -> Option<Self>;
    /// The key's member within its list.
    fn member(&self) -> Self::Member;
    /// Makes this the key of `member` in its list.
    fn set_member(&mut self, member: Self::Member);
    /// Whether `other` belongs to the same list.
    fn same_list(&self, other: &Self) -> bool;

    /// Bytes of the encoded key at the front of `bytes`.
    fn tail_len(bytes: &[u8]) -> usize;
    /// Orders two encoded keys as `Ord` orders the keys, reading their fields in place.
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering;
    /// Bytes at the front of an encoded key that name its list.
    fn list_len(key: &[u8]) -> usize;
    /// The member an encoded key names.
    fn member_encoded(key: &[u8]) -> Self::Member;
    /// Makes an encoded key name `member` instead.
    fn set_member_encoded(key: &mut [u8], member: Self::Member);
    /// The key at the front of `bytes`, reusing their buffer where it can.
    fn decode_owned(bytes: Vec<u8>) -> Self;
}

/// A list member: an unsigned integer whose gaps pack as varints. A chunk entry's first varint
/// carries a tag in its low bit, `0` for a gap in the same list, so a gap's first varint is
/// shifted left one bit; the chunk reads that varint and the tag first.
pub trait Member: Copy + Ord + Debug + Sub<Output = Self> + SubAssign {
    /// Reads an entry: `Ok` with a gap and the bytes it took, or `Err` with the shared prefix
    /// length of a new list's key and the bytes its tag took.
    ///
    /// # Errors
    ///
    /// `Err` is not a failure: it is the entry that starts another list.
    #[inline(always)]
    fn read_entry(bytes: &[u8]) -> Result<(Self, usize), (usize, usize)> {
        let (first, new_list, used) = read_tag(bytes);
        if new_list {
            return Err((first as usize, used));
        }
        let (gap, rest) = Self::read_gap(first, &bytes[used..]);
        Ok((gap, used + rest))
    }

    /// Appends this gap, its first varint shifted left one bit for the tag.
    fn write_gap(self, out: &mut Vec<u8>);
    /// The gap whose first varint, untagged, is `first`, its other varints in `rest`; and the
    /// bytes of `rest` it took.
    fn read_gap(first: u128, rest: &[u8]) -> (Self, usize);
}

macro_rules! varint {
    ($write:ident, $read:ident, $ty:ty) => {
        pub(crate) fn $write(out: &mut Vec<u8>, mut value: $ty) {
            while value >= 0x80 {
                out.push((value as u8) | 0x80);
                value >>= 7;
            }
            out.push(value as u8);
        }

        pub(crate) fn $read(bytes: &[u8]) -> ($ty, usize) {
            let mut value: $ty = 0;
            for (index, &byte) in bytes
                .iter()
                .enumerate()
                .take(<$ty>::BITS.div_ceil(7) as usize)
            {
                value |= <$ty>::from(byte & 0x7F) << (7 * index);
                if byte & 0x80 == 0 {
                    return (value, index + 1);
                }
            }
            panic!("posting chunk: corrupt varint");
        }
    };
}

varint!(write_u64, read_u64, u64);
varint!(write_u128, read_u128, u128);

/// An entry's first varint: its value without the tag, whether the tag marks a new list, and its
/// length.
pub(crate) fn read_tag(bytes: &[u8]) -> (u128, bool, usize) {
    // Nearly every tag fits one byte; wasm32 makes `u128` arithmetic dear.
    if let Some(&byte) = bytes.first()
        && byte < 0x80
    {
        return (u128::from(byte >> 1), byte & 1 == 1, 1);
    }
    let (value, used) = read_u128(bytes);
    (value >> 1, value & 1 == 1, used)
}

impl Member for u64 {
    #[inline(always)]
    fn read_entry(bytes: &[u8]) -> Result<(Self, usize), (usize, usize)> {
        // A gap below 64 is one byte: the common step in a dense list.
        let byte = bytes[0];
        if byte < 0x80 {
            return if byte & 1 == 0 {
                Ok((u64::from(byte >> 1), 1))
            } else {
                Err((usize::from(byte >> 1), 1))
            };
        }
        if bytes.len() >= 9 && bytes[..9].iter().any(|&b| b < 0x80) {
            let (value, used) = read_u64(bytes);
            return if value & 1 == 0 {
                Ok((value >> 1, used))
            } else {
                Err(((value >> 1) as usize, used))
            };
        }
        let (first, new_list, used) = read_tag(bytes);
        if new_list {
            Err((first as usize, used))
        } else {
            Ok((first as u64, used))
        }
    }

    fn write_gap(self, out: &mut Vec<u8>) {
        write_u128(out, u128::from(self) << 1);
    }

    fn read_gap(first: u128, _rest: &[u8]) -> (Self, usize) {
        (first as u64, 0)
    }
}

/// An edge member's low 32 bits are its slot, which restarts as the target above it steps: the
/// gap to the next owner's slot 0 is `2^32 - slot`, five varint bytes. So a gap packs as its part
/// above the low 32 bits, rounded to nearest, and the signed rest, zigzagged: two bytes for the
/// usual step to the next owner or slot.
impl Member for u128 {
    fn write_gap(self, out: &mut Vec<u8>) {
        let high = (self + (1 << 31)) >> 32;
        let low = (self as i128 - (high << 32) as i128) as i64;
        write_u128(out, high << 1);
        write_u64(out, ((low << 1) ^ (low >> 63)) as u64);
    }

    fn read_gap(first: u128, rest: &[u8]) -> (Self, usize) {
        let (zigzag, used) = read_u64(rest);
        let low = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        (((first << 32) as i128 + i128::from(low)) as u128, used)
    }
}
/// One chunk, as the bytes it is stored as: its last posting's encoded key, the count of postings
/// before it (a varint), then those postings walking back from the last. A B-tree search decodes
/// every key it compares and saves every key of a node it changes, so a chunk is kept as those
/// bytes: loading it is one copy, saving it none, and comparing reads the last posting's fields
/// where they lie.
///
/// Walking back, a posting of the same list as the one after it is its member's gap (tag `0`); one
/// of an earlier list is its key against the key after it, front-coded (tag `1`): the shared prefix
/// length in the tag varint, then the rest's length and bytes. So a chunk holds a run of
/// consecutive postings whatever their lists: a dense list's members at a byte or two each, and
/// lists of one posting, such as a unique value's, side by side rather than a B-tree entry each.
#[derive(Clone, Debug)]
pub(crate) struct Chunk<K> {
    bytes: Vec<u8>,
    /// Bytes of the last posting's key.
    tail_len: usize,
    list: PhantomData<K>,
}

impl<K: ListKey> PartialEq for Chunk<K> {
    fn eq(&self, other: &Self) -> bool {
        bytes_eq(self.tail_bytes(), other.tail_bytes())
    }
}

impl<K: ListKey> Eq for Chunk<K> {}

impl<K: ListKey> PartialOrd for Chunk<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// By the last posting alone: a chunk is found by it, whatever postings precede it.
impl<K: ListKey> Ord for Chunk<K> {
    #[inline(always)]
    fn cmp(&self, other: &Self) -> Ordering {
        K::cmp_encoded(&self.bytes, &other.bytes)
    }
}

impl<K: ListKey> Storable for Chunk<K> {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.bytes)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self::from_vec(bytes.into_owned())
    }
}

/// The postings of one list within a chunk: any of its keys, encoded too, and its members
/// ascending.
#[derive(Clone, Debug)]
pub(crate) struct Run<K: ListKey> {
    pub(crate) key: K,
    bytes: Vec<u8>,
    pub(crate) members: Vec<K::Member>,
}

impl<K: ListKey> Run<K> {
    fn of(key: K, members: Vec<K::Member>) -> Self {
        let bytes = key.encode();
        Self {
            key,
            bytes,
            members,
        }
    }

    /// The encoded key of the run's `at`th member.
    fn posting_bytes(&self, at: usize) -> Vec<u8> {
        let mut bytes = self.bytes.clone();
        K::set_member_encoded(&mut bytes, self.members[at]);
        bytes
    }
}

/// Whether two encoded keys are of one list.
fn same_list_encoded<K: ListKey>(a: &[u8], b: &[u8]) -> bool {
    bytes_eq(&a[..K::list_len(a)], &b[..K::list_len(b)])
}

fn postings_of<K: ListKey>(runs: &[Run<K>]) -> usize {
    runs.iter().map(|run| run.members.len()).sum()
}

/// `runs` split before their `at`th posting.
fn split_runs<K: ListKey>(mut runs: Vec<Run<K>>, mut at: usize) -> (Vec<Run<K>>, Vec<Run<K>>) {
    let mut index = 0;
    while at >= runs[index].members.len() {
        at -= runs[index].members.len();
        index += 1;
    }
    let mut high = runs.split_off(index);
    if at > 0 {
        let rest = high[0].members.split_off(at);
        let (key, bytes) = (high[0].key.clone(), high[0].bytes.clone());
        runs.push(high.remove(0));
        high.insert(
            0,
            Run {
                key,
                bytes,
                members: rest,
            },
        );
    }
    (runs, high)
}

impl<K: ListKey> Chunk<K> {
    fn from_vec(bytes: Vec<u8>) -> Self {
        let tail_len = K::tail_len(&bytes);
        assert!(tail_len <= bytes.len(), "posting chunk: truncated key");
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }

    /// The chunk a lookup for `key` compares against.
    pub(crate) fn probe(key: &K) -> Self {
        Self::from_vec(key.encode())
    }

    fn tail_bytes(&self) -> &[u8] {
        &self.bytes[..self.tail_len]
    }

    /// This chunk's last posting alone: what removing the chunk finds it by.
    fn tail_only(mut self) -> Self {
        self.bytes.truncate(self.tail_len);
        self
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tail(&self) -> K {
        K::decode(self.tail_bytes()).expect("posting chunk: tail decode")
    }

    /// The last posting, decoded from this chunk's own buffer.
    pub(crate) fn into_tail(self) -> K {
        K::decode_owned(self.bytes)
    }

    /// Postings before the last, and where their entries start.
    fn count_and_entries(&self) -> (usize, usize) {
        if self.bytes.len() == self.tail_len {
            return (0, self.tail_len);
        }
        let (count, used) = read_u64(&self.bytes[self.tail_len..]);
        (count as usize, self.tail_len + used)
    }

    /// Bytes after the last posting's key: what [`CHUNK_BYTES`] bounds.
    pub(crate) fn entry_bytes(&self) -> usize {
        self.bytes.len() - self.tail_len
    }

    /// Postings before the last.
    pub(crate) fn before_count(&self) -> usize {
        self.count_and_entries().0
    }

    /// Whether the chunk holds lists of one posting side by side: its first entry is a key, not
    /// a gap. A chunk of one posting is neither this nor a list's.
    fn is_mixed(&self) -> bool {
        let (count, start) = self.count_and_entries();
        count > 0 && read_tag(&self.bytes[start..]).1
    }

    /// The bytes of entries the chunk stays within.
    pub(crate) fn byte_cap(&self) -> usize {
        if self.is_mixed() {
            MIXED_BYTES
        } else {
            CHUNK_BYTES
        }
    }

    /// Whether the chunk is `key`'s list's alone (`key` encoded).
    fn is_list_of(&self, key: &[u8]) -> bool {
        !self.is_mixed() && same_list_encoded::<K>(self.tail_bytes(), key)
    }

    /// Calls `f` with each posting walking back from the last, as the encoded key of its list,
    /// its member, and whether it starts a new list walking back (the last posting does), until
    /// `f` returns `false`. The key names the run's first member walked, not the posting's.
    fn walk_back(&self, mut f: impl FnMut(&[u8], K::Member, bool) -> bool) {
        let mut key = self.tail_bytes().to_vec();
        let mut member = K::member_encoded(&key);
        if !f(&key, member, true) {
            return;
        }
        let (_, start) = self.count_and_entries();
        let entries = &self.bytes[start..];
        let mut at = 0;
        while at < entries.len() {
            let entry = K::Member::read_entry(&entries[at..]);
            let new_list = entry.is_err();
            match entry {
                Ok((gap, used)) => {
                    at += used;
                    member -= gap;
                }
                Err((shared, used)) => {
                    at += used;
                    let (len, used) = read_u64(&entries[at..]);
                    at += used;
                    let len = len as usize;
                    K::set_member_encoded(&mut key, member);
                    key.truncate(shared);
                    key.extend_from_slice(&entries[at..at + len]);
                    at += len;
                    member = K::member_encoded(&key);
                }
            }
            if !f(&key, member, new_list) {
                return;
            }
        }
    }

    /// The chunk's postings as runs of their lists, ascending.
    pub(crate) fn runs(&self) -> Vec<Run<K>> {
        self.runs_within(&Bound::Unbounded, &Bound::Unbounded).0
    }

    /// The chunk's runs, ascending, leaving out those of lists wholly outside the bounds (encoded
    /// keys): their keys are compared encoded, not decoded. And whether a run past `upper` was
    /// left out, so no later chunk is within.
    fn runs_within(&self, lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>) -> (Vec<Run<K>>, bool) {
        let mut runs: Vec<Run<K>> = Vec::new();
        let mut taking = true;
        let mut past_upper = false;
        self.walk_back(|key, member, new_list| {
            if new_list {
                if let Bound::Included(bound) | Bound::Excluded(bound) = lower
                    && !same_list_encoded::<K>(key, bound)
                    && K::cmp_encoded(key, bound) == Ordering::Less
                {
                    // Walking back, every later run is below the bound too.
                    return false;
                }
                taking = !matches!(upper, Bound::Included(bound) | Bound::Excluded(bound)
                    if !same_list_encoded::<K>(key, bound)
                        && K::cmp_encoded(key, bound) == Ordering::Greater);
                past_upper |= !taking;
                if taking {
                    runs.push(Run {
                        key: K::decode(key).expect("posting chunk: run key"),
                        bytes: key.to_vec(),
                        members: vec![member],
                    });
                }
            } else if taking {
                runs.last_mut()
                    .expect("a run before its gaps")
                    .members
                    .push(member);
            }
            true
        });
        runs.reverse();
        for run in &mut runs {
            run.members.reverse();
        }
        (runs, past_upper)
    }

    /// The runs of [`Self::runs_within`] for reading, taking the chunk: a chunk of one list
    /// decodes its members alone and its last key from its own buffer, as a list's chunk always
    /// did, and the runs keep no key bytes.
    fn into_runs_within(
        self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
    ) -> (Vec<Run<K>>, bool) {
        if self.is_mixed() {
            let (mut runs, past_upper) = self.runs_within(lower, upper);
            for run in &mut runs {
                run.bytes = Vec::new();
            }
            return (runs, past_upper);
        }
        let tail = self.tail_bytes();
        if let Bound::Included(bound) | Bound::Excluded(bound) = lower
            && !same_list_encoded::<K>(tail, bound)
            && K::cmp_encoded(tail, bound) == Ordering::Less
        {
            return (Vec::new(), false);
        }
        if let Bound::Included(bound) | Bound::Excluded(bound) = upper
            && !same_list_encoded::<K>(tail, bound)
            && K::cmp_encoded(tail, bound) == Ordering::Greater
        {
            return (Vec::new(), true);
        }
        let (count, start) = self.count_and_entries();
        let mut members = Vec::with_capacity(count + 1);
        let mut member = K::member_encoded(tail);
        members.push(member);
        let mut at = start;
        while at < self.bytes.len() {
            let (gap, used) =
                K::Member::read_entry(&self.bytes[at..]).expect("a list's chunk holds gaps alone");
            at += used;
            member -= gap;
            members.push(member);
        }
        members.reverse();
        (
            vec![Run {
                key: self.into_tail(),
                bytes: Vec::new(),
                members,
            }],
            false,
        )
    }

    fn holds(&self, wanted: &[u8]) -> bool {
        let wanted_member = K::member_encoded(wanted);
        if !self.is_mixed() {
            // One list's chunk: its members alone, walking back from the last.
            if !same_list_encoded::<K>(self.tail_bytes(), wanted) {
                return false;
            }
            let mut member = K::member_encoded(self.tail_bytes());
            let (_, mut at) = self.count_and_entries();
            loop {
                if member <= wanted_member {
                    return member == wanted_member;
                }
                if at >= self.bytes.len() {
                    return false;
                }
                let (gap, used) = K::Member::read_entry(&self.bytes[at..])
                    .expect("a list's chunk holds gaps alone");
                at += used;
                member -= gap;
            }
        }
        let mut found = false;
        // Whether the run walked is `wanted`'s list: its members then compare alone.
        let mut in_list = false;
        self.walk_back(|key, member, new_list| {
            if new_list {
                in_list = same_list_encoded::<K>(key, wanted);
                // A run of a list before `wanted`'s ends the search.
                if !in_list && K::cmp_encoded(key, wanted) == Ordering::Less {
                    return false;
                }
            }
            if !in_list {
                return true;
            }
            if member == wanted_member {
                found = true;
            }
            member > wanted_member
        });
        found
    }

    /// The chunk of `runs` (ascending, each non-empty, at least one).
    fn of(runs: &[Run<K>]) -> Self {
        let last = runs.last().expect("a chunk holds a posting");
        let mut bytes = last.posting_bytes(last.members.len() - 1);
        let tail_len = bytes.len();
        write_u64(&mut bytes, (postings_of(runs) - 1) as u64);
        for (index, run) in runs.iter().enumerate().rev() {
            if index + 1 < runs.len() {
                // Walking back into this run from the next one's first posting.
                let after = runs[index + 1].posting_bytes(0);
                let before = run.posting_bytes(run.members.len() - 1);
                push_front_coded(&mut bytes, &after, &before);
            }
            for pair in run.members.windows(2).rev() {
                (pair[1] - pair[0]).write_gap(&mut bytes);
            }
        }
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }

    /// This chunk with `key`, which follows its last posting, appended: the entry of the old last
    /// posting goes in front of the others, which stay as they are.
    fn appended(&self, key: &K) -> Self {
        let (count, start) = self.count_and_entries();
        let mut bytes = key.encode();
        let tail_len = bytes.len();
        bytes.reserve(self.bytes.len() - self.tail_len + 16);
        write_u64(&mut bytes, count as u64 + 1);
        if K::list_len(self.tail_bytes()) == K::list_len(&bytes[..tail_len])
            && bytes_eq(
                &self.bytes[..K::list_len(self.tail_bytes())],
                &bytes[..K::list_len(self.tail_bytes())],
            )
        {
            (key.member() - K::member_encoded(self.tail_bytes())).write_gap(&mut bytes);
        } else {
            let after = bytes[..tail_len].to_vec();
            push_front_coded(&mut bytes, &after, self.tail_bytes());
        }
        bytes.extend_from_slice(&self.bytes[start..]);
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }
}

/// The entry of the posting `before`, walking back from the one `after` it of another list.
fn push_front_coded(out: &mut Vec<u8>, after: &[u8], before: &[u8]) {
    let shared = shared_prefix(after, before);
    write_u128(out, ((shared as u128) << 1) | 1);
    write_u64(out, (before.len() - shared) as u64);
    out.extend_from_slice(&before[shared..]);
}

/// The chunks of `runs`, split in halves until each is within [`CHUNK_POSTINGS`] postings and,
/// holding more than one, [`CHUNK_BYTES`] bytes of entries.
fn pieces<K: ListKey>(runs: Vec<Run<K>>, out: &mut Vec<Chunk<K>>) {
    // A list of more than one posting takes chunks of its own: its postings then pack as gaps
    // alone, and changing it rewrites no other list. Lists of one posting share chunks.
    let mut lone: Vec<Run<K>> = Vec::new();
    for run in runs {
        if run.members.len() == 1 {
            lone.push(run);
            continue;
        }
        if !lone.is_empty() {
            halves(std::mem::take(&mut lone), MIXED_BYTES, out);
        }
        halves(vec![run], CHUNK_BYTES, out);
    }
    if !lone.is_empty() {
        halves(lone, MIXED_BYTES, out);
    }
}

/// The chunks of `runs`, halved until each is within [`CHUNK_POSTINGS`] and, holding more than
/// one posting, `cap` bytes of entries.
fn halves<K: ListKey>(runs: Vec<Run<K>>, cap: usize, out: &mut Vec<Chunk<K>>) {
    let total = postings_of(&runs);
    if total > CHUNK_POSTINGS {
        let (low, high) = split_runs(runs, total / 2);
        halves(low, cap, out);
        halves(high, cap, out);
        return;
    }
    let chunk = Chunk::of(&runs);
    if total > 1 && chunk.entry_bytes() > cap {
        let (low, high) = split_runs(runs, total / 2);
        halves(low, cap, out);
        halves(high, cap, out);
    } else {
        out.push(chunk);
    }
}

/// The posting of `member` in `like`'s list.
pub(crate) fn posting<K: ListKey>(like: &K, member: K::Member) -> K {
    let mut key = like.clone();
    key.set_member(member);
    key
}

/// The chunk bound a scan from `lower` starts at: the first posting at or after a bound lives in
/// the first chunk ending there or later.
fn chunk_lower<K: ListKey>(lower: &Bound<K>) -> Bound<Chunk<K>> {
    match lower {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(key) | Bound::Excluded(key) => Bound::Included(Chunk::probe(key)),
    }
}

/// The span `[start, end)` of `run`'s members within the bounds, and whether the run reaches past
/// `upper`, so no later posting is within. A bound of another list cuts a run whole: before it,
/// or not at all.
fn run_span<K: ListKey>(run: &Run<K>, lower: &Bound<K>, upper: &Bound<K>) -> (usize, usize, bool) {
    let members = &run.members;
    let start = match lower {
        Bound::Included(bound) | Bound::Excluded(bound) if run.key.same_list(bound) => {
            let inclusive = matches!(lower, Bound::Included(_));
            members.partition_point(|&m| {
                if inclusive {
                    m < bound.member()
                } else {
                    m <= bound.member()
                }
            })
        }
        Bound::Included(bound) | Bound::Excluded(bound) if run.key < *bound => members.len(),
        Bound::Included(_) | Bound::Excluded(_) | Bound::Unbounded => 0,
    };
    let (end, past_upper) = match upper {
        Bound::Included(bound) | Bound::Excluded(bound) if run.key.same_list(bound) => {
            let inclusive = matches!(upper, Bound::Included(_));
            let end = members.partition_point(|&m| {
                if inclusive {
                    m <= bound.member()
                } else {
                    m < bound.member()
                }
            });
            (end, end < members.len())
        }
        Bound::Included(bound) | Bound::Excluded(bound) if run.key > *bound => (0, true),
        Bound::Included(_) | Bound::Excluded(_) | Bound::Unbounded => (members.len(), false),
    };
    (start.min(end), end, past_upper)
}

/// A posting set over chunks of consecutive postings.
pub struct PostingLists<K: ListKey, M: Memory> {
    pub(crate) chunks: BTreeMap<Chunk<K>, (), M>,
    /// The last chunk, ending every posting, as the last insert left it while nothing else has
    /// changed the tree: a later posting appends to it with no search.
    open: Option<Chunk<K>>,
}

impl<K: ListKey, M: Memory> PostingLists<K, M> {
    /// The set stored in `memory`, empty if `memory` is.
    pub fn init(memory: M) -> Self {
        Self {
            chunks: BTreeMap::init(memory),
            open: None,
        }
    }

    /// The first chunk ending at or after `probe`'s key: the chunk the key belongs in, if any.
    fn chunk_of(&self, probe: &Chunk<K>) -> Option<Chunk<K>> {
        Some(
            self.chunks
                .range((Bound::Included(probe.clone()), Bound::Unbounded))
                .next()?
                .into_pair()
                .0,
        )
    }

    /// Replaces `old` with the chunks of `runs`: none when empty, halves past the limits.
    fn rewrite(&mut self, old: &Chunk<K>, runs: Vec<Run<K>>) {
        self.open = None;
        self.chunks.remove(old);
        if runs.is_empty() {
            return;
        }
        let mut out = Vec::new();
        pieces(runs, &mut out);
        for chunk in out {
            self.chunks.insert(chunk, ());
        }
    }

    /// Adds `key`; `false` when it was already present.
    pub fn insert(&mut self, key: K) -> bool {
        let probe = Chunk::probe(&key);
        if let Some(open) = self.open.take()
            && probe > open
        {
            // `key` follows every posting, the last chunk being `open`.
            return self.insert_after(&open, None, key, probe);
        }
        let next = self.chunk_of(&probe);
        if let Some(next) = &next {
            if next.is_list_of(&probe.bytes) {
                return self.insert_into(next, key);
            }
            // Present as a lone posting: no other chunk to look at.
            if next.holds(&probe.bytes) {
                return false;
            }
        }
        let previous = self
            .chunks
            .range(..probe.clone())
            .next_back()
            .map(|entry| entry.into_pair().0);
        match (previous, next) {
            (Some(previous), next)
                if same_list_encoded::<K>(previous.tail_bytes(), &probe.bytes) =>
            {
                self.insert_after(&previous, next.as_ref(), key, probe)
            }
            // `key`'s list is absent or a lone posting in `next`.
            (_, Some(next)) if next.is_mixed() || next.before_count() == 0 => {
                self.insert_into(&next, key)
            }
            (Some(previous), next) => self.insert_after(&previous, next.as_ref(), key, probe),
            (None, _) => {
                self.chunks.insert(probe, ());
                true
            }
        }
    }

    /// Inserts `key` into `chunk` wherever it falls among its postings.
    fn insert_into(&mut self, chunk: &Chunk<K>, key: K) -> bool {
        if chunk.holds(&key.encode()) {
            return false;
        }
        let mut runs = chunk.runs();
        if !insert_into_runs(&mut runs, key) {
            return false;
        }
        self.rewrite(chunk, runs);
        true
    }

    /// Inserts `key`, which follows every posting of `previous` and precedes every one of `next`
    /// (absent: `key` follows every posting), by appending it to `previous` when that keeps lists
    /// of more than one posting apart and the limits hold, else as a chunk of its own.
    fn insert_after(
        &mut self,
        previous: &Chunk<K>,
        next: Option<&Chunk<K>>,
        key: K,
        probe: Chunk<K>,
    ) -> bool {
        let same = same_list_encoded::<K>(previous.tail_bytes(), &probe.bytes);
        let mixed = previous.is_mixed();
        if same && mixed {
            // A lone posting gains a second: its list moves to a chunk of its own.
            let last = next.is_none();
            let inserted = self.insert_into(previous, key);
            if last {
                self.open = None;
            }
            return inserted;
        }
        let fits = previous.before_count() == 0 || same != mixed;
        let appended = (fits && previous.before_count() + 1 < CHUNK_POSTINGS)
            .then(|| previous.appended(&key))
            .filter(|appended| appended.entry_bytes() <= appended.byte_cap());
        let ended = match appended {
            Some(appended) => {
                self.chunks.remove(previous);
                appended
            }
            None => probe,
        };
        self.chunks.insert(ended.clone(), ());
        self.open = next.is_none().then_some(ended);
        true
    }

    /// Removes `key`; `false` when it was absent.
    pub fn remove(&mut self, key: &K) -> bool {
        let Some(chunk) = self.chunk_of(&Chunk::probe(key)) else {
            return false;
        };
        let mut runs = chunk.runs();
        let Some(index) = runs.iter().position(|run| run.key.same_list(key)) else {
            return false;
        };
        let Ok(at) = runs[index].members.binary_search(&key.member()) else {
            return false;
        };
        runs[index].members.remove(at);
        if runs[index].members.is_empty() {
            runs.remove(index);
        }
        self.rewrite(&chunk, runs);
        true
    }

    /// Examines up to `budget` postings of `range` in order and removes those `matches` accepts,
    /// a chunk at a time: a chunk whose postings all go is removed in one step, one losing some
    /// is rewritten once.
    pub(crate) fn sweep_chunks(
        &mut self,
        (lower, upper): (Bound<K>, Bound<K>),
        budget: u32,
        matches: impl Fn(&K) -> bool,
    ) -> Sweep<K> {
        self.open = None;
        let mut sweep = Sweep::begin();
        let mut lower = lower;
        let mut changed: Vec<(Chunk<K>, Vec<Run<K>>)> = Vec::new();
        loop {
            // The tree cannot change under its iterator: the changes of up to `SWEEP_BATCH`
            // chunks are held, applied, and the scan reopened after the last posting examined.
            let mut reopen = false;
            'chunks: for entry in self.chunks.range((chunk_lower(&lower), Bound::Unbounded)) {
                let chunk = entry.into_pair().0;
                let runs = chunk.runs();
                let chunk_lower = std::mem::replace(&mut lower, Bound::Unbounded);
                let held = postings_of(&runs);
                let mut kept: Vec<Run<K>> = Vec::with_capacity(runs.len());
                let mut stop_after = false;
                let mut budget_hit = false;
                for run in runs {
                    if stop_after || budget_hit {
                        kept.push(run);
                        continue;
                    }
                    let (start, end, past_upper) = run_span(&run, &chunk_lower, &upper);
                    let left = (budget - sweep.examined) as usize;
                    if start < end && left == 0 {
                        budget_hit = true;
                        kept.push(run);
                        continue;
                    }
                    let stop = start + (end - start).min(left);
                    let mut probe = run.key.clone();
                    let mut members = Vec::with_capacity(run.members.len());
                    members.extend_from_slice(&run.members[..start]);
                    for &at in &run.members[start..stop] {
                        probe.set_member(at);
                        if !matches(&probe) {
                            members.push(at);
                        }
                    }
                    members.extend_from_slice(&run.members[stop..]);
                    if stop > start {
                        sweep.examined += (stop - start) as u32;
                        sweep.removed += (run.members.len() - members.len()) as u32;
                        sweep.last = Some(probe);
                    }
                    if stop < end {
                        budget_hit = true;
                    }
                    if past_upper {
                        stop_after = true;
                    }
                    if !members.is_empty() {
                        kept.push(Run {
                            key: run.key,
                            bytes: run.bytes,
                            members,
                        });
                    }
                }
                let left = postings_of(&kept);
                if left == 0 {
                    // Removed whole: found by its tail alone.
                    changed.push((chunk.tail_only(), kept));
                } else if left != held {
                    changed.push((chunk, kept));
                }
                if budget_hit {
                    sweep.reach = Reach::Stopped;
                    break 'chunks;
                }
                if stop_after {
                    break 'chunks;
                }
                if changed.len() == SWEEP_BATCH {
                    if let Some(last) = &sweep.last {
                        lower = Bound::Excluded(last.clone());
                        reopen = true;
                    }
                    break 'chunks;
                }
            }
            for (chunk, kept) in changed.drain(..) {
                self.rewrite(&chunk, kept);
            }
            if !reopen {
                break;
            }
        }
        sweep
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &K) -> bool {
        let probe = Chunk::probe(key);
        self.chunk_of(&probe)
            .is_some_and(|chunk| chunk.holds(&probe.bytes))
    }

    /// Postings held, counted over every chunk.
    #[cfg(any(test, feature = "testing"))]
    pub fn len(&self) -> u64 {
        self.chunks
            .iter()
            .map(|entry| 1 + entry.key().before_count() as u64)
            .sum()
    }

    /// Whether no posting is held.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Removes every posting.
    pub fn clear(&mut self) {
        self.open = None;
        self.chunks.clear_new();
    }

    /// Every posting within `range`, in key order.
    pub fn range<R: RangeBounds<K>>(&self, range: R) -> ListRange<'_, K, M> {
        let lower = range.start_bound().cloned();
        let upper = range.end_bound().cloned();
        ListRange {
            chunks: self.chunks.range((chunk_lower(&lower), Bound::Unbounded)),
            lower,
            chunk_lower: Bound::Unbounded,
            upper_bytes: encoded_bound(&upper),
            chunk_lower_bytes: Bound::Unbounded,
            upper,
            runs: Vec::new(),
            run: 0,
            at: 0,
            span: None,
            done: false,
        }
    }

    /// Every posting within `range`, from the last down.
    pub fn range_back<R: RangeBounds<K>>(&self, range: R) -> ListRangeBack<'_, K, M> {
        let lower = range.start_bound().cloned();
        let upper = range.end_bound().cloned();
        // The chunk holding the upper bound ends the walk's first step; past every chunk, the
        // walk starts at the last one.
        let top = match &upper {
            Bound::Included(key) | Bound::Excluded(key) => self
                .chunk_of(&Chunk::probe(key))
                .map_or(Bound::Unbounded, Bound::Included),
            Bound::Unbounded => Bound::Unbounded,
        };
        let bottom = chunk_lower(&lower);
        // An upper bound below the lower one holds nothing; the tree is not asked for an inverted
        // range.
        let inverted =
            matches!((&bottom, &top), (Bound::Included(low), Bound::Included(high)) if low > high);
        ListRangeBack {
            chunks: if inverted {
                None
            } else {
                Some(self.chunks.range((bottom, top)))
            },
            lower_bytes: encoded_bound(&lower),
            upper_bytes: encoded_bound(&upper),
            lower,
            upper,
            held: Vec::new(),
        }
    }
}

fn encoded_bound<K: ListKey>(bound: &Bound<K>) -> Bound<Vec<u8>> {
    match bound {
        Bound::Included(key) => Bound::Included(key.encode()),
        Bound::Excluded(key) => Bound::Excluded(key.encode()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Inserts `key` into `runs` (ascending); `false` when it is there already.
fn insert_into_runs<K: ListKey>(runs: &mut Vec<Run<K>>, key: K) -> bool {
    let member = key.member();
    for index in 0..runs.len() {
        if runs[index].key.same_list(&key) {
            let members = &mut runs[index].members;
            return match members.binary_search(&member) {
                Ok(_) => false,
                Err(at) => {
                    members.insert(at, member);
                    true
                }
            };
        }
        if key < posting(&runs[index].key, runs[index].members[0]) {
            runs.insert(index, Run::of(key, vec![member]));
            return true;
        }
    }
    runs.push(Run::of(key, vec![member]));
    true
}

/// The postings of [`PostingLists::range`]: each chunk decoded into its runs, each run cut once by
/// a search over its members, and a posting built only for a member it yields.
pub struct ListRange<'a, K: ListKey, M: Memory> {
    chunks: ic_stable_structures::btreemap::Iter<'a, Chunk<K>, (), M>,
    /// The lower bound, for the first chunk only.
    lower: Bound<K>,
    /// The bound the current chunk's runs are cut by.
    chunk_lower: Bound<K>,
    upper: Bound<K>,
    /// The bounds encoded, for leaving out runs undecoded.
    chunk_lower_bytes: Bound<Vec<u8>>,
    upper_bytes: Bound<Vec<u8>>,
    runs: Vec<Run<K>>,
    run: usize,
    at: usize,
    /// The current run's end within the bounds, and whether it reaches past the upper bound;
    /// `None` until the run is cut.
    span: Option<(usize, bool)>,
    done: bool,
}

impl<K: ListKey, M: Memory> Iterator for ListRange<'_, K, M> {
    type Item = K;

    fn next(&mut self) -> Option<K> {
        loop {
            while self.run < self.runs.len() {
                let run = &self.runs[self.run];
                let (end, past_upper) = *self.span.get_or_insert_with(|| {
                    let (start, end, past_upper) = run_span(run, &self.chunk_lower, &self.upper);
                    self.at = start;
                    (end, past_upper)
                });
                if self.at < end {
                    let member = run.members[self.at];
                    self.at += 1;
                    return Some(posting(&run.key, member));
                }
                if past_upper {
                    self.done = true;
                    self.runs.clear();
                    return None;
                }
                self.run += 1;
                self.span = None;
            }
            if self.done {
                return None;
            }
            let chunk = self.chunks.next()?.into_pair().0;
            self.chunk_lower = std::mem::replace(&mut self.lower, Bound::Unbounded);
            if chunk.before_count() == 0 {
                // One posting: the chunk's own key.
                let posting = chunk.into_tail();
                let past_lower = match &self.chunk_lower {
                    Bound::Included(bound) => posting >= *bound,
                    Bound::Excluded(bound) => posting > *bound,
                    Bound::Unbounded => true,
                };
                let within_upper = match &self.upper {
                    Bound::Included(bound) => posting <= *bound,
                    Bound::Excluded(bound) => posting < *bound,
                    Bound::Unbounded => true,
                };
                if !within_upper {
                    self.done = true;
                    return None;
                }
                if past_lower {
                    return Some(posting);
                }
                continue;
            }
            self.chunk_lower_bytes = encoded_bound(&self.chunk_lower);
            let (runs, past_upper) =
                chunk.into_runs_within(&self.chunk_lower_bytes, &self.upper_bytes);
            self.runs = runs;
            self.run = 0;
            self.span = None;
            // A run past the upper bound was left out: nothing after this chunk is within.
            self.done = past_upper;
        }
    }
}

/// The postings of [`PostingLists::range_back`]: each chunk, walking back, decoded into the
/// postings it holds within the bounds, which are handed out from the last.
pub struct ListRangeBack<'a, K: ListKey, M: Memory> {
    /// `None` when the bounds hold nothing.
    chunks: Option<ic_stable_structures::btreemap::Iter<'a, Chunk<K>, (), M>>,
    lower: Bound<K>,
    upper: Bound<K>,
    lower_bytes: Bound<Vec<u8>>,
    upper_bytes: Bound<Vec<u8>>,
    /// The current chunk's postings within the bounds, ascending.
    held: Vec<K>,
}

impl<K: ListKey, M: Memory> Iterator for ListRangeBack<'_, K, M> {
    type Item = K;

    fn next(&mut self) -> Option<K> {
        loop {
            if let Some(posting) = self.held.pop() {
                return Some(posting);
            }
            // Chunks end in key order and the walk began at the one holding the upper bound, so
            // the next one back ends lower; the first chunk ending below the lower bound was never
            // in the walk.
            let chunk = self.chunks.as_mut()?.next_back()?.into_pair().0;
            let (runs, _) = chunk.into_runs_within(&self.lower_bytes, &self.upper_bytes);
            for run in &runs {
                let (start, end, _) = run_span(run, &self.lower, &self.upper);
                self.held.extend(
                    run.members[start..end]
                        .iter()
                        .map(|&member| posting(&run.key, member)),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{encoded_order_matches, lists_answer_like_a_set};

    /// A list named by bytes, as a value names a property index's list, with a `u64` member.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct NamedKey {
        list: Vec<u8>,
        member: u64,
    }

    impl NamedKey {
        fn split(bytes: &[u8]) -> (&[u8], u64) {
            let len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
            let member = u64::from_be_bytes(bytes[2 + len..10 + len].try_into().unwrap());
            (&bytes[2..2 + len], member)
        }
    }

    impl ListKey for NamedKey {
        type Member = u64;

        fn encode(&self) -> Vec<u8> {
            let mut out = u16::try_from(self.list.len())
                .unwrap()
                .to_le_bytes()
                .to_vec();
            out.extend_from_slice(&self.list);
            out.extend_from_slice(&self.member.to_be_bytes());
            out
        }

        fn decode(bytes: &[u8]) -> Option<Self> {
            let (list, member) = Self::split(bytes);
            Some(Self {
                list: list.to_vec(),
                member,
            })
        }

        fn member(&self) -> u64 {
            self.member
        }

        fn set_member(&mut self, member: u64) {
            self.member = member;
        }

        fn same_list(&self, other: &Self) -> bool {
            self.list == other.list
        }

        fn tail_len(bytes: &[u8]) -> usize {
            Self::list_len(bytes) + 8
        }

        fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
            Self::split(a).cmp(&Self::split(b))
        }

        fn list_len(key: &[u8]) -> usize {
            2 + usize::from(u16::from_le_bytes([key[0], key[1]]))
        }

        fn member_encoded(key: &[u8]) -> u64 {
            Self::split(key).1
        }

        fn set_member_encoded(key: &mut [u8], member: u64) {
            let at = Self::list_len(key);
            key[at..at + 8].copy_from_slice(&member.to_be_bytes());
        }

        fn decode_owned(bytes: Vec<u8>) -> Self {
            Self::decode(&bytes).unwrap()
        }
    }

    impl Storable for NamedKey {
        const BOUND: StorableBound = StorableBound::Unbounded;

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(self.encode())
        }

        fn into_bytes(self) -> Vec<u8> {
            self.encode()
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            Self::decode(&bytes).unwrap()
        }
    }

    /// A list named by a `u16`, with a `u128` member spanning three `u32` fields.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct WideKey {
        list: u16,
        member: u128,
    }

    impl ListKey for WideKey {
        type Member = u128;

        fn encode(&self) -> Vec<u8> {
            let mut out = self.list.to_be_bytes().to_vec();
            out.extend_from_slice(&self.member.to_be_bytes());
            out
        }

        fn decode(bytes: &[u8]) -> Option<Self> {
            Some(Self {
                list: u16::from_be_bytes(bytes[..2].try_into().ok()?),
                member: u128::from_be_bytes(bytes[2..18].try_into().ok()?),
            })
        }

        fn member(&self) -> u128 {
            self.member
        }

        fn set_member(&mut self, member: u128) {
            self.member = member;
        }

        fn same_list(&self, other: &Self) -> bool {
            self.list == other.list
        }

        fn tail_len(_bytes: &[u8]) -> usize {
            18
        }

        fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
            a[..18].cmp(&b[..18])
        }

        fn list_len(_key: &[u8]) -> usize {
            2
        }

        fn member_encoded(key: &[u8]) -> u128 {
            u128::from_be_bytes(key[2..18].try_into().unwrap())
        }

        fn set_member_encoded(key: &mut [u8], member: u128) {
            key[2..18].copy_from_slice(&member.to_be_bytes());
        }

        fn decode_owned(bytes: Vec<u8>) -> Self {
            Self::decode(&bytes).unwrap()
        }
    }

    impl Storable for WideKey {
        const BOUND: StorableBound = StorableBound::Unbounded;

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(self.encode())
        }

        fn into_bytes(self) -> Vec<u8> {
            self.encode()
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            Self::decode(&bytes).unwrap()
        }
    }

    const LISTS: [&[u8]; 4] = [b"", b"a", b"ab", b"b"];

    fn named_key(next: &mut dyn FnMut() -> u64) -> NamedKey {
        NamedKey {
            list: LISTS[(next() % 4) as usize].to_vec(),
            member: ((next() % 3) << 32) | (next() % 600),
        }
    }

    /// Lists mostly of one posting, some long enough that a chunk fills its bytes before its
    /// postings.
    fn lone_key(next: &mut dyn FnMut() -> u64) -> NamedKey {
        let n = next() % 3000;
        NamedKey {
            list: if n % 50 == 0 {
                format!("{n:0>300}").into_bytes()
            } else {
                format!("name-{n}").into_bytes()
            },
            member: ((next() % 2) << 32) | (next() % 4),
        }
    }

    fn wide_key(next: &mut dyn FnMut() -> u64) -> WideKey {
        // Mostly the low field near 0, with the occasional far one so gaps span every field.
        let low = if next() % 8 == 0 {
            u32::MAX - (next() % 3) as u32
        } else {
            (next() % 3) as u32
        };
        WideKey {
            list: (next() % 6) as u16,
            member: (u128::from(next() % 3) << 64)
                | (u128::from(next() % 200) << 32)
                | u128::from(low),
        }
    }

    #[test]
    fn encoded_order_matches_key_order() {
        encoded_order_matches(named_key);
        encoded_order_matches(lone_key);
        encoded_order_matches(wide_key);
    }

    #[test]
    fn named_lists_answer_like_a_set() {
        lists_answer_like_a_set(named_key, |key| key.member % 2 == 1);
    }

    #[test]
    fn lone_lists_answer_like_a_set() {
        lists_answer_like_a_set(lone_key, |key| key.member % 2 == 1);
    }

    #[test]
    fn wide_lists_answer_like_a_set() {
        lists_answer_like_a_set(wide_key, |key| (key.member >> 32) % 2 == 1);
    }

    #[test]
    fn chunks_round_trip_and_a_single_posting_keeps_its_key_bytes() {
        let tail = NamedKey {
            list: b"value".to_vec(),
            member: (7 << 32) | 0xFFFF_FFFF,
        };
        let single = Chunk::probe(&tail);
        assert_eq!(
            single.bytes,
            tail.encode(),
            "a one-member chunk is the plain key"
        );
        let members = [
            0,
            (2 << 32) | 0xA,
            (2 << 32) | 0xC8,
            (7 << 32) | 0x3,
            tail.member,
        ];
        // A list's chunk: its members as gaps alone.
        let chunk = Chunk::of(&[Run::of(tail.clone(), members.to_vec())]);
        let decoded = Chunk::<NamedKey>::from_bytes(chunk.to_bytes());
        assert!(!decoded.is_mixed());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.runs()[0].members, members);
        assert!(
            members
                .iter()
                .all(|&m| decoded.holds(&posting(&tail, m).encode()))
        );
        assert!(!decoded.holds(&posting(&tail, 1).encode()));
        assert!(!decoded.holds(&posting(&tail, (2 << 32) | 0xB).encode()));
        // Lone postings side by side, front-coded.
        let lone: Vec<NamedKey> = ["another value", "value", "value-2", "zz"]
            .iter()
            .enumerate()
            .map(|(n, list)| NamedKey {
                list: list.as_bytes().to_vec(),
                member: n as u64,
            })
            .collect();
        let runs: Vec<Run<NamedKey>> = lone
            .iter()
            .map(|key| Run::of(key.clone(), vec![key.member]))
            .collect();
        let mixed = Chunk::<NamedKey>::from_bytes(Chunk::of(&runs).to_bytes());
        assert!(mixed.is_mixed());
        assert_eq!(mixed.before_count(), lone.len() - 1);
        let round: Vec<NamedKey> = mixed
            .runs()
            .iter()
            .map(|run| posting(&run.key, run.members[0]))
            .collect();
        assert_eq!(round, lone);
        assert!(lone.iter().all(|key| mixed.holds(&key.encode())));
        let absent = NamedKey {
            member: 9,
            ..lone[1].clone()
        };
        assert!(!mixed.holds(&absent.encode()));
    }

    #[test]
    fn wide_gaps_round_trip_at_their_extremes() {
        let max =
            (u128::from(u32::MAX) << 64) | (u128::from(u32::MAX) << 32) | u128::from(u32::MAX);
        for gap in [
            1,
            (1 << 31) - 1,
            1 << 31,
            (1 << 32) - 5,
            1 << 32,
            (1 << 32) + 7,
            max - (1 << 30),
            max,
        ] {
            let mut out = Vec::new();
            gap.write_gap(&mut out);
            let (first, new_list, used) = read_tag(&out);
            assert!(!new_list);
            let (read, rest) = u128::read_gap(first, &out[used..]);
            assert_eq!((read, used + rest), (gap, out.len()), "gap {gap:#x}");
        }
        let mut out = Vec::new();
        ((1u128 << 32) - 5).write_gap(&mut out);
        assert_eq!(
            out.len(),
            2,
            "the step to the next field's 0 takes two bytes"
        );
    }

    #[test]
    fn wide_chunks_round_trip_across_every_member_field() {
        let tail = WideKey {
            list: 4,
            member: (u128::from(u32::MAX) << 64)
                | (u128::from(u32::MAX) << 32)
                | u128::from(u32::MAX),
        };
        let members = [0, 1, 1 << 32, (5 << 64) | (9 << 32) | 2, tail.member];
        let chunk = Chunk::of(&[Run::of(tail.clone(), members.to_vec())]);
        let decoded = Chunk::<WideKey>::from_bytes(chunk.to_bytes());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.runs()[0].members, members);
        assert_eq!(Chunk::probe(&tail).bytes, tail.encode());
    }
}
