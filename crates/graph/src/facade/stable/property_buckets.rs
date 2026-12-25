//! Properties packed many scopes to a stored bucket.
//!
//! A property per B-tree entry cost about 210 bytes of stable memory for 15-25 bytes of key and
//! value: each entry carries a fixed node-slot overhead and nodes stay about half full. Here the
//! properties of many scopes share one *bucket*. A vertex bucket holds sixteen consecutive
//! vertices, keyed by the vertex id with its low four bits dropped. An edge bucket holds a run of
//! one owner's edges of one label, ordered by target and rank, from its first target up to the
//! next bucket's: it is named by the owner, the label and that first target, and splits in two at
//! a target once it passes [`SPLIT_BYTES`], so an owner's edges to many targets share a few
//! buckets however their targets are spread. A bucket holds its properties ordered by scope and
//! property id, so walking buckets in key order yields every property in the plain store's key
//! order.
//!
//! The tree holds only each bucket's [`Slot`] in a [`PropertyArena`]: a B-tree saves a node by
//! rewriting every value in it, so bodies in the tree made changing one property rewrite up to
//! eleven buckets. Nor do the buckets need the tree: the arena's table finds a vertex bucket by its
//! dense id, which cut a single-vertex read by half, or an edge bucket through its owner's record
//! ([`BucketedKey::OWNED`]). An owner of one bucket keeps it in the record, after the rest of
//! its id; an owner of more keeps a directory of them there, after [`DIRECTORY_TAG`]: a directory
//! slot cost an owner of few edges more than their properties. A record or bucket of up to seven
//! bytes takes no slot: the word naming it holds it ([`Slot`]). The tree keeps only the
//! out-of-line values.
//!
//! A value whose encoding passes [`INLINE_MAX`] bytes is kept out of line, in a slot of its own
//! found under its full property key, so changing a property never rewrites another one's large
//! body. Bucket keys start with [`BUCKET_TAG`] and out-of-line keys with [`LARGE_TAG`], so the
//! buckets come first and a walk over them ends where the out-of-line values start.
//!
//! Bucket bytes: per property, its scope ([`BucketedKey::write_scope`]: a vertex's offset in one
//! byte; an edge's target as its distance from the previous entry's, then its rank, as varints),
//! its property id and a header (varints). The header is `length << 1` followed by that
//! many bytes of the value's binary encoding, `1` for a value kept out of line, or for a small
//! integer `kind << 2 | 3` followed by the integer as a varint, zigzagged when signed
//! ([`compact`]): the binary encoding keeps an `Int64` in nine bytes, a year in two here.

use super::property_arena::{PropertyArena, Slot};
use super::vertex_properties::StoredPropertyValue;
use gleaph_gql_ic::IcExtensionBinaryDecode;
use gleaph_graph_kernel::entry::PropertyId;
use ic_stable_structures::{Memory, StableBTreeMap, Storable};
use leaph_gql::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::Debug;
use std::ops::{Bound, Range};
use std::rc::Rc;

/// Scope id bits a bucket covers.
pub(crate) const BUCKET_BITS: u32 = 4;

/// Encoded value bytes kept in a bucket; longer values are kept out of line.
const INLINE_MAX: usize = 64;

const BUCKET_TAG: u8 = 0;
const LARGE_TAG: u8 = 1;

/// A property key split into its bucket, its scope in the bucket and its property id.
///
/// A key's scope is the element whose properties it names (a vertex, an edge), as a `u64` that
/// orders as the keys do within a bucket. A dense bucket ([`Self::OWNED`] false) covers a fixed
/// range of scopes. An owned bucket covers a run of its owner's scopes: it is named by the first
/// scope's [unit](Self::unit) and holds every scope from there up to the next bucket's, so an
/// owner's buckets split and grow with what they hold rather than by a fixed stride.
pub(crate) trait BucketedKey: Copy + Ord + Debug {
    /// Writes the id of the bucket the key would start, big-endian so its bytes order as the
    /// buckets do, and returns its length. A dense key's bucket is always this one.
    fn bucket(self, out: &mut [u8]) -> usize;
    /// The key's scope.
    fn scope(self) -> u64;
    fn property_id(self) -> PropertyId;
    /// The key of `scope`'s property `property_id` in the bucket whose id is `bucket`.
    fn from_bucket(bucket: &[u8], scope: u64, property_id: PropertyId) -> Self;
    /// Writes the full key to `out`, big-endian, and returns its length.
    fn encode(self, out: &mut [u8]) -> usize;

    /// Writes `scope` to a bucket's bytes after an entry of scope `previous` (the bucket's
    /// [base](Self::base) for its first entry).
    fn write_scope(previous: u64, scope: u64, out: &mut Vec<u8>);
    /// Reads a scope [`Self::write_scope`] wrote after `previous`.
    fn read_scope(previous: u64, bytes: &[u8], at: &mut usize) -> u64;
    /// The scope the first entry of the bucket whose id is `bucket` is written after.
    fn base(_bucket: &[u8]) -> u64 {
        0
    }

    /// Whether a bucket id is an owner (its first four bytes, a dense `u32`) and the rest: the
    /// arena's table finds the owner's directory of its buckets, sorted by the rest. Otherwise the
    /// bucket id is a dense `u32` the table finds the bucket by.
    const OWNED: bool = false;
    /// Bytes of a bucket id, as [`Self::bucket`] writes it.
    const BUCKET_LEN: usize;
    /// Bytes at the start of an owned bucket id's rest that a key and its bucket share (the edge
    /// label); the rest after them is the bucket's first unit.
    const RUN_PREFIX: usize = 0;

    /// An owned scope's unit: the part of it a bucket never splits (an edge's target, so that all
    /// edges to one target stay in one bucket).
    fn unit(_scope: u64) -> u64 {
        unreachable!("only owned bucket ids have units")
    }

    /// Writes to `out` the rest of an owned bucket id `rest` whose first unit is `unit`.
    fn rest_at_unit(_rest: &[u8], _unit: u64, _out: &mut [u8]) {
        unreachable!("only owned bucket ids have units")
    }

    /// Appends an owned bucket id's rest (after the owner), as its owner's record keeps it when
    /// the record holds that one bucket: packed, since the rest's fields are mostly small, and
    /// never starting with a zero byte, which marks a directory.
    fn pack_rest(_rest: &[u8], _out: &mut Vec<u8>) {
        unreachable!("only owned bucket ids have a rest")
    }

    /// Unpacks a rest [`Self::pack_rest`] wrote at the start of `bytes` into `out`, which is
    /// `BUCKET_LEN - 4` bytes, and returns the bytes it took.
    fn unpack_rest(_bytes: &[u8], _out: &mut [u8]) -> usize {
        unreachable!("only owned bucket ids have a rest")
    }
}

/// Bucket bytes past which an owned bucket splits in two at a unit boundary.
const SPLIT_BYTES: usize = 256;

/// Whether a rewritten bucket stays within [`SPLIT_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fill {
    Within,
    Over,
}

impl Fill {
    const fn of(len: usize) -> Self {
        if len > SPLIT_BYTES {
            Self::Over
        } else {
            Self::Within
        }
    }
}

/// An unpacked bucket id rest, in its first `BUCKET_LEN - 4` bytes.
type RestBytes = [u8; TREE_KEY_MAX];

/// Longest tree key: a tag and an edge property key.
const TREE_KEY_MAX: usize = 19;

/// A tree key: a tag, then a bucket id or a full property key. Kept inline rather than in a `Vec`,
/// since a node load decodes every key it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TreeKey {
    len: u8,
    bytes: [u8; TREE_KEY_MAX],
}

impl TreeKey {
    fn new(tag: u8, payload: &[u8]) -> Self {
        let mut bytes = [0; TREE_KEY_MAX];
        bytes[0] = tag;
        bytes[1..=payload.len()].copy_from_slice(payload);
        Self {
            len: (payload.len() + 1) as u8,
            bytes,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// The bucket id or property key after the tag.
    fn payload(&self) -> &[u8] {
        &self.as_slice()[1..]
    }
}

impl PartialOrd for TreeKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TreeKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

impl Storable for TreeKey {
    const BOUND: ic_stable_structures::storable::Bound =
        ic_stable_structures::storable::Bound::Bounded {
            max_size: TREE_KEY_MAX as u32,
            is_fixed_size: false,
        };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self.as_slice())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert!(
            !bytes.is_empty() && bytes.len() <= TREE_KEY_MAX,
            "property tree key length"
        );
        let mut out = [0; TREE_KEY_MAX];
        out[..bytes.len()].copy_from_slice(bytes);
        Self {
            len: bytes.len() as u8,
            bytes: out,
        }
    }
}

fn bucket_key<K: BucketedKey>(key: K) -> TreeKey {
    let mut payload = [0; TREE_KEY_MAX - 1];
    let len = key.bucket(&mut payload);
    TreeKey::new(BUCKET_TAG, &payload[..len])
}

fn large_key<K: BucketedKey>(key: K) -> TreeKey {
    let mut payload = [0; TREE_KEY_MAX - 1];
    let len = key.encode(&mut payload);
    TreeKey::new(LARGE_TAG, &payload[..len])
}

pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn read_varint(bytes: &[u8], at: &mut usize) -> u64 {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = bytes[*at];
        *at += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
    }
    panic!("property bucket: corrupt varint");
}

/// One property of a bucket: where its inline value lies in the bucket's bytes, or `None` when it
/// is kept out of line.
#[derive(Clone, Debug)]
struct Entry {
    scope: u64,
    property_id: u32,
    /// How the value is kept: see the module's bucket bytes.
    header: u64,
    inline: Option<Range<usize>>,
}

impl Entry {
    fn order(&self) -> (u64, u32) {
        (self.scope, self.property_id)
    }

    /// The entry's value as its bucket `bytes` keep it.
    fn body<'a>(&self, bytes: &'a [u8]) -> Body<'a> {
        match &self.inline {
            Some(range) => Body::Inline(self.header, &bytes[range.clone()]),
            None => Body::Large,
        }
    }
}

/// The properties of the bytes of the bucket whose id is `bucket`, in order.
fn entries<'a, K: BucketedKey>(bucket: &[u8], bytes: &'a [u8]) -> Entries<'a, K> {
    Entries {
        bytes,
        at: 0,
        previous: K::base(bucket),
        key: std::marker::PhantomData,
    }
}

struct Entries<'a, K> {
    bytes: &'a [u8],
    at: usize,
    previous: u64,
    key: std::marker::PhantomData<K>,
}

impl<K: BucketedKey> Iterator for Entries<'_, K> {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        let bytes = self.bytes;
        if self.at >= bytes.len() {
            return None;
        }
        let scope = K::read_scope(self.previous, bytes, &mut self.at);
        self.previous = scope;
        let property_id = read_varint(bytes, &mut self.at) as u32;
        let header = read_varint(bytes, &mut self.at);
        let inline = if header & 1 == 0 {
            let start = self.at;
            self.at += (header >> 1) as usize;
            Some(start..self.at)
        } else if header == LARGE_HEADER {
            None
        } else {
            let start = self.at;
            read_varint(bytes, &mut self.at);
            Some(start..self.at)
        };
        Some(Entry {
            scope,
            property_id,
            header,
            inline,
        })
    }
}

/// A bucket's bytes being written, entry by entry in order.
struct Writer<K> {
    out: Vec<u8>,
    previous: u64,
    key: std::marker::PhantomData<K>,
}

impl<K: BucketedKey> Writer<K> {
    /// A writer of the bucket whose id is `bucket`.
    fn new(bucket: &[u8], capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            previous: K::base(bucket),
            key: std::marker::PhantomData,
        }
    }

    fn push(&mut self, scope: u64, property_id: u32, body: Body<'_>) {
        K::write_scope(self.previous, scope, &mut self.out);
        self.previous = scope;
        write_varint(&mut self.out, u64::from(property_id));
        match body {
            Body::Inline(header, bytes) => {
                write_varint(&mut self.out, header);
                self.out.extend_from_slice(bytes);
            }
            Body::Large => write_varint(&mut self.out, LARGE_HEADER),
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.out
    }
}

/// A property's value as a bucket keeps it.
enum Body<'a> {
    /// A header other than [`LARGE_HEADER`] and the bytes it heads.
    Inline(u64, &'a [u8]),
    Large,
}

/// The header of a value kept out of line.
const LARGE_HEADER: u64 = 1;

/// Small integers kept as varints rather than in their binary encoding, by kind.
mod compact {
    use super::Value;

    const INT8: u64 = 0;
    const INT16: u64 = 1;
    const INT32: u64 = 2;
    const INT64: u64 = 3;
    const UINT8: u64 = 4;
    const UINT16: u64 = 5;
    const UINT32: u64 = 6;
    const UINT64: u64 = 7;
    const DATE: u64 = 8;

    fn zigzag(value: i64) -> u64 {
        ((value << 1) ^ (value >> 63)) as u64
    }

    fn unzigzag(raw: u64) -> i64 {
        ((raw >> 1) as i64) ^ -((raw & 1) as i64)
    }

    /// `value`'s header and varint, when it is an integer kind kept compactly.
    pub(super) fn encode(value: &Value) -> Option<(u64, Vec<u8>)> {
        let (kind, raw) = match *value {
            Value::Int8(v) => (INT8, zigzag(v.into())),
            Value::Int16(v) => (INT16, zigzag(v.into())),
            Value::Int32(v) => (INT32, zigzag(v.into())),
            Value::Int64(v) => (INT64, zigzag(v)),
            Value::Uint8(v) => (UINT8, v.into()),
            Value::Uint16(v) => (UINT16, v.into()),
            Value::Uint32(v) => (UINT32, v.into()),
            Value::Uint64(v) => (UINT64, v),
            Value::Date(v) => (DATE, zigzag(v.into())),
            _ => return None,
        };
        let mut bytes = Vec::with_capacity(10);
        super::write_varint(&mut bytes, raw);
        Some(((kind << 2) | 3, bytes))
    }

    /// The integer a compact `header` heads, its varint being `bytes`.
    pub(super) fn decode(header: u64, bytes: &[u8]) -> Value {
        let raw = super::read_varint(bytes, &mut 0);
        let narrow = "property bucket: compact integer fits its kind";
        match header >> 2 {
            INT8 => Value::Int8(i8::try_from(unzigzag(raw)).expect(narrow)),
            INT16 => Value::Int16(i16::try_from(unzigzag(raw)).expect(narrow)),
            INT32 => Value::Int32(i32::try_from(unzigzag(raw)).expect(narrow)),
            INT64 => Value::Int64(unzigzag(raw)),
            UINT8 => Value::Uint8(u8::try_from(raw).expect(narrow)),
            UINT16 => Value::Uint16(u16::try_from(raw).expect(narrow)),
            UINT32 => Value::Uint32(u32::try_from(raw).expect(narrow)),
            UINT64 => Value::Uint64(raw),
            DATE => Value::Date(i32::try_from(unzigzag(raw)).expect(narrow)),
            kind => panic!("property bucket: unknown compact kind {kind}"),
        }
    }
}

/// The value an inline `header` heads, its bytes being `bytes`.
fn decode_inline(header: u64, bytes: &[u8]) -> Value {
    if header & 1 == 1 {
        return compact::decode(header, bytes);
    }
    Value::from_binary_bytes_with_extensions(bytes, &IcExtensionBinaryDecode::INSTANCE)
        .expect("property bucket: value decode")
}

fn decode_large(bytes: Vec<u8>) -> Value {
    StoredPropertyValue::from_bytes(Cow::Owned(bytes)).into_value()
}

/// What a walk does with a key it reaches.
pub(crate) enum Visit {
    /// Read the value and go on.
    Take,
    /// Go on without reading the value.
    Skip,
    /// End the walk.
    Stop,
}

/// A body as read: its slot and bytes.
type Loaded = (Slot, Rc<Vec<u8>>);

/// Where a bucket's bytes live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// In a slot of their own.
    Own(Slot),
    /// In their owner's record, after its tag and the bucket id's rest: an owner of one bucket.
    Direct(Slot),
}

/// A bucket as read: where it lives and its bytes.
type Bucket = (Place, Rc<Vec<u8>>);

/// An owner record's first byte when it is a directory of two or more buckets. A record holding its
/// owner's one bucket starts instead with the rest of the bucket id, packed
/// ([`BucketedKey::pack_rest`]), which never starts with this byte, then the bucket's bytes: an
/// owner of one edge with a small property then fits a record of seven bytes, which its table
/// entry holds itself.
const DIRECTORY_TAG: u8 = 0x00;

pub(crate) struct PropertyBuckets<K: BucketedKey, M: Memory> {
    /// Each bucket's and out-of-line value's slot in [`Self::arena`].
    tree: StableBTreeMap<TreeKey, Slot, M>,
    arena: PropertyArena<M>,
    /// The bucket last read or written (`None`: absent). Every change goes through this store, so
    /// it stays the tree's: a change prepared by a read, or the next property of the same vertex,
    /// finds its bucket without another descent.
    last: RefCell<Option<(TreeKey, Option<Bucket>)>>,
    /// The owner record last read or written, for [`BucketedKey::OWNED`] keys.
    directory: RefCell<Option<(u32, Option<Loaded>)>>,
    /// Where the last [`Self::get`] stopped: the next property it reads in the same bucket bytes,
    /// as an expansion reads its edges' in order, resumes there instead of walking the bucket
    /// from its start.
    cursor: RefCell<Option<Cursor>>,
    /// The bucket the last [`Self::locate`] found and the rests it holds: the next key of the
    /// same owner between them finds it without searching the owner's directory again.
    located: RefCell<Option<Located>>,
    key: std::marker::PhantomData<K>,
}

/// A bucket of an owner's record, and the rests from `lower` (its own) up to `upper` (the next
/// bucket's, if any) that fall in it when they share its run. It holds the record it was found
/// in, so a rewritten record - new bytes - never matches it.
struct Located {
    record: Rc<Vec<u8>>,
    lower: RestBytes,
    upper: Option<RestBytes>,
    len: usize,
    bucket: TreeKey,
}

impl Located {
    /// Whether a key whose bucket id's rest is `rest`, of the owner whose record is `record`,
    /// lies in this bucket, whose runs are told apart by their first `run` bytes.
    fn covers(&self, record: &Rc<Vec<u8>>, rest: &[u8], run: usize) -> bool {
        let lower = &self.lower[..self.len];
        Rc::ptr_eq(&self.record, record)
            && rest.len() == self.len
            && rest[..run] == lower[..run]
            && lower <= rest
            && self
                .upper
                .as_ref()
                .is_none_or(|upper| rest < &upper[..self.len])
    }
}

/// A position in a bucket's bytes, past every entry ordered at or before `order`. It holds the
/// bytes it is a position in, so a rewritten bucket - new bytes - never matches it.
struct Cursor {
    bytes: Rc<Vec<u8>>,
    at: usize,
    previous: u64,
    order: (u64, u32),
}

/// Bytes of a directory entry's slot word.
const WORD: usize = 8;

/// The entry of `rest` in a directory whose entries are `rest` then a slot word: its index, or
/// where it would go.
fn directory_find(directory: &[u8], rest: &[u8]) -> Result<usize, usize> {
    let width = rest.len() + WORD;
    let count = directory.len() / width;
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = usize::midpoint(low, high);
        match directory[middle * width..middle * width + rest.len()].cmp(rest) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => return Ok(middle),
        }
    }
    Err(low)
}

fn directory_slot(directory: &[u8], at: usize, rest_len: usize) -> Slot {
    let start = at * (rest_len + WORD) + rest_len;
    Slot::from_word(u64::from_le_bytes(
        directory[start..start + WORD]
            .try_into()
            .expect("directory word"),
    ))
    .expect("directory entry names a slot")
}

impl<K: BucketedKey, M: Memory> PropertyBuckets<K, M> {
    pub(crate) fn init(tree_memory: M, arena_memory: M) -> Self {
        Self {
            tree: StableBTreeMap::init(tree_memory),
            arena: PropertyArena::init(arena_memory),
            last: RefCell::new(None),
            directory: RefCell::new(None),
            cursor: RefCell::new(None),
            located: RefCell::new(None),
            key: std::marker::PhantomData,
        }
    }

    /// The tree's memory and the arena's.
    pub(crate) fn into_memories(self) -> (M, M) {
        (self.tree.into_memory(), self.arena.into_memory())
    }

    /// A dense bucket's id.
    fn dense_id(bucket: &TreeKey) -> u32 {
        u32::from_be_bytes(bucket.payload().try_into().expect("dense bucket id"))
    }

    /// An owned bucket's owner and the rest of its id.
    fn owner_and_rest(bucket: &TreeKey) -> (u32, &[u8]) {
        let payload = bucket.payload();
        (
            u32::from_be_bytes(payload[..4].try_into().expect("bucket owner")),
            &payload[4..],
        )
    }

    fn no_buckets(&self) -> bool {
        self.arena.table_len() == 0
    }

    /// `owner`'s record, from [`Self::directory`] when it is that one.
    fn load_directory(&self, owner: u32) -> Option<Loaded> {
        if let Some((last, loaded)) = &*self.directory.borrow()
            && *last == owner
        {
            return loaded.clone();
        }
        let loaded = self
            .arena
            .table_get(owner)
            .map(|slot| (slot, Rc::new(self.arena.read(slot))));
        *self.directory.borrow_mut() = Some((owner, loaded.clone()));
        loaded
    }

    /// Writes `record` as `owner`'s, in its slot `old` when it still fits, or removes the record.
    fn write_record(
        &mut self,
        owner: u32,
        old: Option<Slot>,
        record: Option<Vec<u8>>,
    ) -> Option<Slot> {
        let kept = match (old, record) {
            (Some(old), None) => {
                self.arena.free(old);
                self.arena.table_set(owner, None);
                None
            }
            (None, None) => None,
            (old, Some(record)) => {
                let moved = match old {
                    Some(old) => self.arena.replace(old, &record),
                    None => self.arena.put(&record),
                };
                if Some(moved) != old {
                    self.arena.table_set(owner, Some(moved));
                }
                Some((moved, Rc::new(record)))
            }
        };
        let slot = kept.as_ref().map(|(slot, _)| *slot);
        *self.directory.get_mut() = Some((owner, kept));
        slot
    }

    /// A direct record of the bucket whose id's rest is `rest`.
    fn direct_record(rest: &[u8], bytes: &[u8]) -> Vec<u8> {
        let mut record = Vec::with_capacity(rest.len() + bytes.len());
        K::pack_rest(rest, &mut record);
        debug_assert_ne!(record[0], DIRECTORY_TAG);
        record.extend_from_slice(bytes);
        record
    }

    /// A direct record's bucket id rest, unpacked, and where its bucket's bytes start.
    fn direct_parts(record: &[u8]) -> (RestBytes, usize) {
        let mut rest = [0; TREE_KEY_MAX];
        let at = K::unpack_rest(record, &mut rest[..K::BUCKET_LEN - 4]);
        (rest, at)
    }

    /// The bucket at `bucket`, read from the arena.
    fn read_bucket(&self, bucket: &TreeKey) -> Option<Bucket> {
        if !K::OWNED {
            let slot = self.arena.table_get(Self::dense_id(bucket))?;
            return Some((Place::Own(slot), Rc::new(self.arena.read(slot))));
        }
        let (owner, rest) = Self::owner_and_rest(bucket);
        let (record_slot, record) = self.load_directory(owner)?;
        if record[0] == DIRECTORY_TAG {
            let directory = &record[1..];
            let at = directory_find(directory, rest).ok()?;
            let slot = directory_slot(directory, at, rest.len());
            return Some((Place::Own(slot), Rc::new(self.arena.read(slot))));
        }
        let (stored, at) = Self::direct_parts(&record);
        (stored[..rest.len()] == *rest)
            .then(|| (Place::Direct(record_slot), Rc::new(record[at..].to_vec())))
    }

    /// Points `owner`'s directory entry for `rest` at `slot`, or drops it. An owner left with one
    /// bucket keeps it in its record.
    fn set_directory_entry(&mut self, owner: u32, rest: &[u8], slot: Option<Slot>) {
        let (record_slot, record) = self
            .load_directory(owner)
            .expect("an owned bucket in a slot has a directory");
        debug_assert_eq!(record[0], DIRECTORY_TAG);
        let mut directory = record[1..].to_vec();
        let width = rest.len() + WORD;
        match (directory_find(&directory, rest), slot) {
            (Ok(at), Some(slot)) => directory[at * width + rest.len()..(at + 1) * width]
                .copy_from_slice(&slot.to_word().to_le_bytes()),
            (Ok(at), None) => {
                directory.drain(at * width..(at + 1) * width);
            }
            (Err(at), Some(slot)) => {
                let mut entry = rest.to_vec();
                entry.extend_from_slice(&slot.to_word().to_le_bytes());
                directory.splice(at * width..at * width, entry);
            }
            (Err(_), None) => return,
        }
        let record = if directory.len() == width {
            // One bucket left: it moves into the record, and its own slot goes.
            let only = directory_slot(&directory, 0, rest.len());
            let bytes = self.arena.read(only);
            self.arena.free(only);
            self.forget_owner(owner);
            Self::direct_record(&directory[..rest.len()], &bytes)
        } else {
            let mut record = Vec::with_capacity(1 + directory.len());
            record.push(DIRECTORY_TAG);
            record.extend_from_slice(&directory);
            record
        };
        self.write_record(owner, Some(record_slot), Some(record));
    }

    /// Clears [`Self::last`] when it holds a bucket of `owner`, whose place is about to change.
    fn forget_owner(&mut self, owner: u32) {
        if let Some((last, _)) = self.last.get_mut()
            && Self::owner_and_rest(last).0 == owner
        {
            *self.last.get_mut() = None;
        }
    }

    /// The bucket at `bucket`, from [`Self::last`] when it is that one.
    fn load(&self, bucket: &TreeKey) -> Option<Bucket> {
        if let Some((last, loaded)) = &*self.last.borrow()
            && last == bucket
        {
            return loaded.clone();
        }
        if self.no_buckets() {
            return None;
        }
        let loaded = self.read_bucket(bucket);
        *self.last.borrow_mut() = Some((*bucket, loaded.clone()));
        loaded
    }

    /// Writes `bytes` as the bucket at `bucket`, where it lives (`old`) when they still fit.
    fn store(&mut self, bucket: TreeKey, old: Option<Place>, bytes: Vec<u8>) {
        let place = match old {
            Some(Place::Own(old)) => {
                let slot = self.arena.replace(old, &bytes);
                if slot != old {
                    if K::OWNED {
                        let (owner, rest) = Self::owner_and_rest(&bucket);
                        let rest = rest.to_vec();
                        self.set_directory_entry(owner, &rest, Some(slot));
                    } else {
                        self.arena.table_set(Self::dense_id(&bucket), Some(slot));
                    }
                }
                Place::Own(slot)
            }
            Some(Place::Direct(record_slot)) => {
                let (owner, rest) = Self::owner_and_rest(&bucket);
                let record = Self::direct_record(rest, &bytes);
                let slot = self.write_record(owner, Some(record_slot), Some(record));
                Place::Direct(slot.expect("a written record"))
            }
            None if !K::OWNED => {
                let slot = self.arena.put(&bytes);
                self.arena.table_set(Self::dense_id(&bucket), Some(slot));
                Place::Own(slot)
            }
            None => self.add_owned_bucket(&bucket, &bytes),
        };
        *self.last.get_mut() = Some((bucket, Some((place, Rc::new(bytes)))));
    }

    /// Adds the owned bucket `bucket` holding `bytes`: in its owner's record when it is the owner's
    /// first, else in a slot of its own the owner's directory names.
    fn add_owned_bucket(&mut self, bucket: &TreeKey, bytes: &[u8]) -> Place {
        let (owner, rest) = Self::owner_and_rest(bucket);
        let rest = rest.to_vec();
        let Some((record_slot, record)) = self.load_directory(owner) else {
            let slot = self.write_record(owner, None, Some(Self::direct_record(&rest, bytes)));
            return Place::Direct(slot.expect("a written record"));
        };
        let slot = self.arena.put(bytes);
        if record[0] == DIRECTORY_TAG {
            self.set_directory_entry(owner, &rest, Some(slot));
            return Place::Own(slot);
        }
        // The owner's one bucket moves out of its record, which becomes a directory of both.
        let (other_rest, at) = Self::direct_parts(&record);
        let other_rest = other_rest[..rest.len()].to_vec();
        let other = self.arena.put(&record[at..]);
        self.forget_owner(owner);
        let entry = |rest: &[u8], slot: Slot| {
            let mut entry = rest.to_vec();
            entry.extend_from_slice(&slot.to_word().to_le_bytes());
            entry
        };
        let (first, second) = if other_rest < rest {
            (entry(&other_rest, other), entry(&rest, slot))
        } else {
            (entry(&rest, slot), entry(&other_rest, other))
        };
        let mut directory = vec![DIRECTORY_TAG];
        directory.extend_from_slice(&first);
        directory.extend_from_slice(&second);
        self.write_record(owner, Some(record_slot), Some(directory));
        Place::Own(slot)
    }

    fn drop_bucket(&mut self, bucket: TreeKey, place: Place) {
        match place {
            Place::Own(slot) => {
                if K::OWNED {
                    let (owner, rest) = Self::owner_and_rest(&bucket);
                    let rest = rest.to_vec();
                    self.set_directory_entry(owner, &rest, None);
                } else {
                    self.arena.table_set(Self::dense_id(&bucket), None);
                }
                self.arena.free(slot);
            }
            Place::Direct(record_slot) => {
                let (owner, _) = Self::owner_and_rest(&bucket);
                self.write_record(owner, Some(record_slot), None);
            }
        }
        *self.last.get_mut() = Some((bucket, None));
    }

    fn large_get(&self, key: K) -> Value {
        let slot = self
            .tree
            .get(&large_key(key))
            .expect("property bucket: out-of-line value missing");
        decode_large(self.arena.read(slot))
    }

    /// Keeps `bytes` out of line as `key`'s value; the bytes it replaced, if any.
    fn large_put(&mut self, key: K, bytes: &[u8]) -> Option<Vec<u8>> {
        let tree_key = large_key(key);
        if let Some(slot) = self.tree.get(&tree_key) {
            let old = self.arena.read(slot);
            let moved = self.arena.replace(slot, bytes);
            if moved != slot {
                self.tree.insert(tree_key, moved);
            }
            Some(old)
        } else {
            let slot = self.arena.put(bytes);
            self.tree.insert(tree_key, slot);
            None
        }
    }

    fn large_remove(&mut self, key: K) -> Vec<u8> {
        let slot = self
            .tree
            .remove(&large_key(key))
            .expect("property bucket: out-of-line value missing");
        let bytes = self.arena.read(slot);
        self.arena.free(slot);
        bytes
    }

    /// Whether no property is held, told without a walk.
    pub(crate) fn is_empty(&self) -> bool {
        self.arena.table_len() == 0 && self.tree.is_empty()
    }

    /// Buckets and out-of-line values held.
    pub(crate) fn entry_count(&self) -> u64 {
        let buckets = if K::OWNED {
            let mut buckets = 0;
            let rest_len = K::BUCKET_LEN - 4;
            self.arena.table_walk(0, |_, slot| {
                let record = self.arena.read(slot);
                buckets += if record[0] == DIRECTORY_TAG {
                    ((record.len() - 1) / (rest_len + WORD)) as u64
                } else {
                    1
                };
                false
            });
            buckets
        } else {
            self.arena.table_len()
        };
        buckets + self.tree.len()
    }

    fn value_of(&self, key: K, bytes: &[u8], entry: &Entry) -> Value {
        match &entry.inline {
            Some(range) => decode_inline(entry.header, &bytes[range.clone()]),
            None => self.large_get(key),
        }
    }

    /// Where an owned key whose bucket id's rest would be `rest` lies among the buckets of its
    /// owner's `record`: the rest of the bucket holding its scope (`Ok`), else of the next bucket
    /// of its run, which starts past it (`Err(Some)`), else none.
    fn find_run(record: &[u8], rest: &[u8]) -> Result<RestBytes, Option<RestBytes>> {
        let run = &rest[..K::RUN_PREFIX];
        let owned = |found: &[u8]| {
            let mut out = [0; TREE_KEY_MAX];
            out[..found.len()].copy_from_slice(found);
            out
        };
        if record[0] != DIRECTORY_TAG {
            let (stored, _) = Self::direct_parts(record);
            let stored = &stored[..rest.len()];
            return if stored[..K::RUN_PREFIX] != *run {
                Err(None)
            } else if stored <= rest {
                Ok(owned(stored))
            } else {
                Err(Some(owned(stored)))
            };
        }
        let directory = &record[1..];
        let width = rest.len() + WORD;
        let entry = |at: usize| &directory[at * width..at * width + rest.len()];
        let at = match directory_find(directory, rest) {
            Ok(at) => return Ok(owned(entry(at))),
            Err(at) => at,
        };
        if at > 0 && entry(at - 1)[..K::RUN_PREFIX] == *run {
            return Ok(owned(entry(at - 1)));
        }
        if at < directory.len() / width && entry(at)[..K::RUN_PREFIX] == *run {
            return Err(Some(owned(entry(at))));
        }
        Err(None)
    }

    /// The bucket id of `owner` and `rest`.
    fn owned_bucket(owner: u32, rest: &[u8]) -> TreeKey {
        let mut payload = [0; TREE_KEY_MAX - 1];
        payload[..4].copy_from_slice(&owner.to_be_bytes());
        payload[4..4 + rest.len()].copy_from_slice(rest);
        TreeKey::new(BUCKET_TAG, &payload[..4 + rest.len()])
    }

    /// The bucket that holds `key`'s scope, when one can.
    fn locate(&self, key: K) -> Option<TreeKey> {
        let own = bucket_key(key);
        if !K::OWNED {
            return Some(own);
        }
        if self.no_buckets() {
            return None;
        }
        let (owner, rest) = Self::owner_and_rest(&own);
        let (_, record) = self.load_directory(owner)?;
        if let Some(located) = &*self.located.borrow()
            && located.covers(&record, rest, K::RUN_PREFIX)
        {
            return Some(located.bucket);
        }
        let found = Self::find_run(&record, rest).ok()?;
        let len = rest.len();
        let bucket = Self::owned_bucket(owner, &found[..len]);
        *self.located.borrow_mut() = Some(Located {
            upper: Self::next_bucket(&record, &found[..len]),
            record,
            lower: found,
            len,
            bucket,
        });
        Some(bucket)
    }

    /// The rest of the bucket after `rest`'s in `owner`'s `record`, of any run.
    fn next_bucket(record: &[u8], rest: &[u8]) -> Option<RestBytes> {
        if record.first() != Some(&DIRECTORY_TAG) {
            return None;
        }
        let directory = &record[1..];
        let width = rest.len() + WORD;
        let next = directory_find(directory, rest).ok()? + 1;
        let entry = directory.get(next * width..next * width + rest.len())?;
        let mut out = [0; TREE_KEY_MAX];
        out[..entry.len()].copy_from_slice(entry);
        Some(out)
    }

    /// The bucket `key`'s scope is to be written in: the one holding it, else the next of its run
    /// started from `key`'s unit instead, else a new one.
    fn locate_for_write(&mut self, key: K) -> TreeKey {
        let own = bucket_key(key);
        if !K::OWNED || self.no_buckets() {
            return own;
        }
        // The bucket last written is often the key's own, which holds its scope.
        if let Some((last, Some(_))) = self.last.get_mut()
            && *last == own
        {
            return own;
        }
        let (owner, rest) = Self::owner_and_rest(&own);
        let mut kept: RestBytes = [0; TREE_KEY_MAX];
        let len = rest.len();
        kept[..len].copy_from_slice(rest);
        let rest = &kept[..len];
        let Some((_, record)) = self.load_directory(owner) else {
            return own;
        };
        match Self::find_run(&record, rest) {
            Ok(found) => Self::owned_bucket(owner, &found[..len]),
            Err(Some(next)) => {
                self.rebase(owner, &next[..len], rest);
                own
            }
            Err(None) => own,
        }
    }

    /// Renames `owner`'s bucket `from` to `to`, an earlier first unit of the same run with no
    /// bucket between them.
    fn rebase(&mut self, owner: u32, from: &[u8], to: &[u8]) {
        let old = Self::owned_bucket(owner, from);
        let new = Self::owned_bucket(owner, to);
        let (place, bytes) = self.load(&old).expect("a directory names a bucket");
        let mut writer = Writer::<K>::new(new.payload(), bytes.len() + 8);
        for entry in entries::<K>(old.payload(), &bytes) {
            writer.push(entry.scope, entry.property_id, entry.body(&bytes));
        }
        let bytes = writer.into_bytes();
        self.forget_owner(owner);
        let place = match place {
            Place::Direct(record_slot) => {
                let record = Self::direct_record(to, &bytes);
                let slot = self.write_record(owner, Some(record_slot), Some(record));
                Place::Direct(slot.expect("a written record"))
            }
            Place::Own(slot) => {
                let moved = self.arena.replace(slot, &bytes);
                self.rename_directory_entry(owner, from, to, moved);
                Place::Own(moved)
            }
        };
        *self.last.get_mut() = Some((new, Some((place, Rc::new(bytes)))));
    }

    /// Renames `owner`'s directory entry `from` to `to`, which sorts in its place, and points it
    /// at `slot`.
    fn rename_directory_entry(&mut self, owner: u32, from: &[u8], to: &[u8], slot: Slot) {
        let (record_slot, record) = self
            .load_directory(owner)
            .expect("an owned bucket in a slot has a directory");
        let mut directory = record[1..].to_vec();
        let width = from.len() + WORD;
        let at = directory_find(&directory, from).expect("the renamed bucket's entry");
        directory[at * width..at * width + to.len()].copy_from_slice(to);
        directory[at * width + to.len()..(at + 1) * width]
            .copy_from_slice(&slot.to_word().to_le_bytes());
        let mut record = Vec::with_capacity(1 + directory.len());
        record.push(DIRECTORY_TAG);
        record.extend_from_slice(&directory);
        self.write_record(owner, Some(record_slot), Some(record));
    }

    /// Splits the owned bucket `bucket` in two at the unit boundary nearest its middle once its
    /// bytes pass [`SPLIT_BYTES`], and each half again while it does.
    fn split_if_full(&mut self, bucket: TreeKey) {
        if !K::OWNED {
            return;
        }
        let Some((place, bytes)) = self.load(&bucket) else {
            return;
        };
        if bytes.len() <= SPLIT_BYTES {
            return;
        }
        let mut starts = Vec::new();
        let mut walk = entries::<K>(bucket.payload(), &bytes);
        loop {
            let start = walk.at;
            let Some(entry) = walk.next() else { break };
            starts.push((start, entry));
        }
        let middle = bytes.len() / 2;
        let Some(cut) = (1..starts.len())
            .filter(|&at| K::unit(starts[at].1.scope) != K::unit(starts[at - 1].1.scope))
            .min_by_key(|&at| starts[at].0.abs_diff(middle))
        else {
            return;
        };
        let (owner, rest) = Self::owner_and_rest(&bucket);
        let mut second_rest = [0; TREE_KEY_MAX];
        K::rest_at_unit(
            rest,
            K::unit(starts[cut].1.scope),
            &mut second_rest[..rest.len()],
        );
        let second = Self::owned_bucket(owner, &second_rest[..rest.len()]);
        let write = |bucket: &TreeKey, part: &[(usize, Entry)]| {
            let mut writer = Writer::<K>::new(bucket.payload(), bytes.len());
            for (_, entry) in part {
                writer.push(entry.scope, entry.property_id, entry.body(&bytes));
            }
            writer.into_bytes()
        };
        let (first_bytes, second_bytes) = (
            write(&bucket, &starts[..cut]),
            write(&second, &starts[cut..]),
        );
        self.store(bucket, Some(place), first_bytes);
        self.store(second, None, second_bytes);
        self.split_if_full(bucket);
        self.split_if_full(second);
    }

    pub(crate) fn get(&self, key: K) -> Option<Value> {
        let bucket = self.locate(key)?;
        let (_, bytes) = self.load(&bucket)?;
        let wanted = (key.scope(), key.property_id().raw());
        let mut walk = self
            .resume(&bytes, wanted)
            .unwrap_or_else(|| entries::<K>(bucket.payload(), &bytes));
        let mut passed = None;
        let found = loop {
            let Some(entry) = walk.next() else { break None };
            let order = entry.order();
            if order > wanted {
                break None;
            }
            passed = Some((walk.at, walk.previous, order));
            if order == wanted {
                break Some(entry);
            }
        };
        if let Some((at, previous, order)) = passed {
            *self.cursor.borrow_mut() = Some(Cursor {
                bytes: Rc::clone(&bytes),
                at,
                previous,
                order,
            });
        }
        Some(self.value_of(key, &bytes, &found?))
    }

    /// The walk of `bytes` from [`Self::cursor`], when it stopped in these very bytes before an
    /// entry ordered at or before `wanted`.
    fn resume<'a>(&self, bytes: &'a Rc<Vec<u8>>, wanted: (u64, u32)) -> Option<Entries<'a, K>> {
        let cursor = self.cursor.borrow();
        let cursor = cursor.as_ref()?;
        (Rc::ptr_eq(&cursor.bytes, bytes) && cursor.order < wanted).then(|| Entries {
            bytes: bytes.as_slice(),
            at: cursor.at,
            previous: cursor.previous,
            key: std::marker::PhantomData,
        })
    }

    /// Writes `value` (already validated) under `key` and returns the value it replaced.
    pub(crate) fn insert(&mut self, key: K, value: Value) -> Option<Value> {
        let bucket = self.locate_for_write(key);
        let (replaced, fill) = self.insert_in(bucket, key, value);
        if fill == Fill::Over {
            self.split_if_full(bucket);
        }
        replaced
    }

    /// [`Self::insert`] in `bucket`, the bucket `key`'s scope is written in: the value it
    /// replaced, and whether the bucket outgrew [`SPLIT_BYTES`].
    fn insert_in(&mut self, bucket: TreeKey, key: K, value: Value) -> (Option<Value>, Fill) {
        let (header, encoded) = encoded(&value);
        let large = encoded.len() > INLINE_MAX;
        let wanted = (key.scope(), key.property_id().raw());
        let loaded = self.load(&bucket);
        let old_place = loaded.as_ref().map(|(place, _)| *place);
        let old_bytes = loaded.map(|(_, bytes)| bytes);
        let mut out = Writer::<K>::new(
            bucket.payload(),
            old_bytes.as_ref().map_or(0, |bytes| bytes.len()) + encoded.len().min(INLINE_MAX) + 12,
        );
        let mut previous = None;
        let mut placed = false;
        let new_body = |out: &mut Writer<K>| {
            let body = if large {
                Body::Large
            } else {
                Body::Inline(header, &encoded)
            };
            out.push(wanted.0, wanted.1, body);
        };
        if let Some(bytes) = &old_bytes {
            for entry in entries::<K>(bucket.payload(), bytes) {
                let order = entry.order();
                if !placed && order >= wanted {
                    new_body(&mut out);
                    placed = true;
                    if order == wanted {
                        previous = Some(entry);
                        continue;
                    }
                }
                out.push(entry.scope, entry.property_id, entry.body(bytes));
            }
        }
        if !placed {
            new_body(&mut out);
        }
        // The previous value, read where it was before it is overwritten.
        let previous = match previous {
            Some(Entry {
                header,
                inline: Some(range),
                ..
            }) => Some(decode_inline(
                header,
                &old_bytes.as_ref().expect("entry's bucket")[range],
            )),
            Some(Entry { inline: None, .. }) if large => None,
            Some(Entry { inline: None, .. }) => Some(decode_large(self.large_remove(key))),
            None => None,
        };
        let replaced_large = if large {
            self.large_put(key, &StoredPropertyValue::V1(value).into_bytes())
                .map(decode_large)
        } else {
            None
        };
        let bytes = out.into_bytes();
        let fill = Fill::of(bytes.len());
        self.store(bucket, old_place, bytes);
        (previous.or(replaced_large), fill)
    }

    /// Writes `values` (already validated), one rewrite for each run of them sharing a bucket,
    /// and returns the values they replaced, in order. Written one at a time, a set of properties
    /// rewrote its bucket, and moved it to a larger slot, once a property.
    pub(crate) fn insert_all(&mut self, values: &[(K, Value)]) -> Vec<Option<Value>> {
        let mut replaced = Vec::with_capacity(values.len());
        let mut at = 0;
        while at < values.len() {
            let bucket = self.locate_for_write(values[at].0);
            let mut end = at + 1;
            // A key no bucket holds yet goes to its own, which the run's first may be about to
            // start.
            while end < values.len()
                && self
                    .locate(values[end].0)
                    .unwrap_or_else(|| bucket_key(values[end].0))
                    == bucket
            {
                end += 1;
            }
            replaced.extend(self.insert_run(bucket, &values[at..end]));
            self.split_if_full(bucket);
            at = end;
        }
        replaced
    }

    /// [`Self::insert_all`] for one run of `values` in one bucket, `bucket`.
    fn insert_run(&mut self, bucket: TreeKey, values: &[(K, Value)]) -> Vec<Option<Value>> {
        let order = |key: K| (key.scope(), key.property_id().raw());
        let distinct = values.len() > 1 && {
            let mut orders: Vec<(u64, u32)> = values.iter().map(|(key, _)| order(*key)).collect();
            orders.sort_unstable();
            orders.windows(2).all(|pair| pair[0] != pair[1])
        };
        if !distinct {
            // One property, or one written twice whose later value must win: one at a time.
            return values
                .iter()
                .map(|(key, value)| self.insert_in(bucket, *key, value.clone()).0)
                .collect();
        }
        // The new properties in bucket order, each with its place in `values`.
        let mut news: Vec<((u64, u32), u64, Vec<u8>, usize)> = values
            .iter()
            .enumerate()
            .map(|(at, (key, value))| {
                let (header, encoded) = encoded(value);
                (order(*key), header, encoded, at)
            })
            .collect();
        news.sort_unstable_by_key(|new| new.0);
        let loaded = self.load(&bucket);
        let old_place = loaded.as_ref().map(|(place, _)| *place);
        let old_bytes = loaded.map(|(_, bytes)| bytes);
        let extra: usize = news
            .iter()
            .map(|new| new.2.len().min(INLINE_MAX) + 12)
            .sum();
        let mut out = Writer::<K>::new(
            bucket.payload(),
            old_bytes.as_ref().map_or(0, |bytes| bytes.len()) + extra,
        );
        let mut previous: Vec<Option<Entry>> = vec![None; values.len()];
        let push_new = |out: &mut Writer<K>, new: &((u64, u32), u64, Vec<u8>, usize)| {
            let body = if new.2.len() > INLINE_MAX {
                Body::Large
            } else {
                Body::Inline(new.1, &new.2)
            };
            out.push(new.0.0, new.0.1, body);
        };
        let mut next = 0;
        if let Some(bytes) = &old_bytes {
            for entry in entries::<K>(bucket.payload(), bytes) {
                while next < news.len() && news[next].0 < entry.order() {
                    push_new(&mut out, &news[next]);
                    next += 1;
                }
                if next < news.len() && news[next].0 == entry.order() {
                    push_new(&mut out, &news[next]);
                    previous[news[next].3] = Some(entry);
                    next += 1;
                    continue;
                }
                out.push(entry.scope, entry.property_id, entry.body(bytes));
            }
        }
        for new in &news[next..] {
            push_new(&mut out, new);
        }
        let mut large = vec![false; values.len()];
        for new in &news {
            large[new.3] = new.2.len() > INLINE_MAX;
        }
        let mut replaced = Vec::with_capacity(values.len());
        for (at, (key, value)) in values.iter().enumerate() {
            // The previous value, read where it was before it is overwritten.
            let before = match previous[at].take() {
                Some(Entry {
                    header,
                    inline: Some(range),
                    ..
                }) => Some(decode_inline(
                    header,
                    &old_bytes.as_ref().expect("entry's bucket")[range],
                )),
                Some(Entry { inline: None, .. }) if large[at] => None,
                Some(Entry { inline: None, .. }) => Some(decode_large(self.large_remove(*key))),
                None => None,
            };
            let replaced_large = if large[at] {
                self.large_put(*key, &StoredPropertyValue::V1(value.clone()).into_bytes())
                    .map(decode_large)
            } else {
                None
            };
            replaced.push(before.or(replaced_large));
        }
        self.store(bucket, old_place, out.into_bytes());
        replaced
    }

    /// Removes `key`'s property and returns its value; writes nothing when it is absent.
    pub(crate) fn remove(&mut self, key: K) -> Option<Value> {
        let bucket = self.locate(key)?;
        let (place, bytes) = self.load(&bucket)?;
        let wanted = (key.scope(), key.property_id().raw());
        let all: Vec<Entry> = entries::<K>(bucket.payload(), &bytes).collect();
        let at = all.iter().position(|e| e.order() == wanted)?;
        let removed = match &all[at].inline {
            Some(range) => decode_inline(all[at].header, &bytes[range.clone()]),
            None => decode_large(self.large_remove(key)),
        };
        self.rewrite_without(&bucket, place, &bytes, &all, |i, _| i == at);
        Some(removed)
    }

    /// Rewrites the bucket at `bucket` without the entries `drop` names, or removes it when none
    /// remain.
    fn rewrite_without(
        &mut self,
        bucket: &TreeKey,
        place: Place,
        bytes: &[u8],
        all: &[Entry],
        drop: impl Fn(usize, &Entry) -> bool,
    ) {
        let mut out = Writer::<K>::new(bucket.payload(), bytes.len());
        for (i, entry) in all.iter().enumerate() {
            if drop(i, entry) {
                continue;
            }
            out.push(entry.scope, entry.property_id, entry.body(bytes));
        }
        let out = out.into_bytes();
        if out.is_empty() {
            self.drop_bucket(*bucket, place);
        } else {
            self.store(*bucket, Some(place), out);
        }
    }

    /// Calls `f` with each property of `scope`'s scope (any property id), in property order.
    pub(crate) fn for_each_in_scope(&self, scope: K, mut f: impl FnMut(PropertyId, Value)) {
        let Some(bucket) = self.locate(scope) else {
            return;
        };
        let Some((_, bytes)) = self.load(&bucket) else {
            return;
        };
        let wanted = scope.scope();
        for entry in entries::<K>(bucket.payload(), &bytes)
            .skip_while(|entry| entry.scope < wanted)
            .take_while(|entry| entry.scope == wanted)
        {
            let property_id = PropertyId::from_raw(entry.property_id);
            let key = K::from_bucket(bucket.payload(), wanted, property_id);
            f(property_id, self.value_of(key, &bytes, &entry));
        }
    }

    /// Removes every property of `scope`'s scope and returns how many there were.
    pub(crate) fn remove_scope(&mut self, scope: K) -> u32 {
        let Some(bucket) = self.locate(scope) else {
            return 0;
        };
        let Some((place, bytes)) = self.load(&bucket) else {
            return 0;
        };
        let wanted = scope.scope();
        let all: Vec<Entry> = entries::<K>(bucket.payload(), &bytes).collect();
        let mut removed = 0u32;
        for entry in all.iter().filter(|entry| entry.scope == wanted) {
            removed += 1;
            if entry.inline.is_none() {
                let key = K::from_bucket(
                    bucket.payload(),
                    wanted,
                    PropertyId::from_raw(entry.property_id),
                );
                self.large_remove(key);
            }
        }
        if removed > 0 {
            self.rewrite_without(&bucket, place, &bytes, &all, |_, entry| {
                entry.scope == wanted
            });
        }
        removed
    }

    /// Walks the properties from `from` in key order, asking `select` of each key whether to read
    /// its value for `take`, skip it, or stop.
    pub(crate) fn walk(
        &self,
        from: Bound<K>,
        mut select: impl FnMut(K) -> Visit,
        mut take: impl FnMut(K, Value),
    ) {
        let start = match from {
            Bound::Included(key) | Bound::Excluded(key) => bucket_key(key),
            Bound::Unbounded => TreeKey::new(BUCKET_TAG, &[]),
        };
        // Visits one bucket's properties; `true` once the walk is to stop.
        let mut visit = |bucket: &[u8], bytes: &[u8]| -> bool {
            for item in entries::<K>(bucket, bytes) {
                let key =
                    K::from_bucket(bucket, item.scope, PropertyId::from_raw(item.property_id));
                let after_start = match from {
                    Bound::Included(lower) => key >= lower,
                    Bound::Excluded(lower) => key > lower,
                    Bound::Unbounded => true,
                };
                if !after_start {
                    continue;
                }
                match select(key) {
                    Visit::Take => take(key, self.value_of(key, bytes, &item)),
                    Visit::Skip => {}
                    Visit::Stop => return true,
                }
            }
            false
        };
        if !K::OWNED {
            let id = if start.payload().is_empty() {
                0
            } else {
                Self::dense_id(&start)
            };
            self.arena.table_walk(id, |found, slot| {
                visit(&found.to_be_bytes(), &self.arena.read(slot))
            });
            return;
        }
        let (first_owner, first_rest) = if start.payload().is_empty() {
            (0, &[][..])
        } else {
            Self::owner_and_rest(&start)
        };
        let first_rest = first_rest.to_vec();
        self.arena.table_walk(first_owner, |owner, record_slot| {
            let record = self.arena.read(record_slot);
            let rest_len = K::BUCKET_LEN - 4;
            let mut bucket = owner.to_be_bytes().to_vec();
            if record[0] != DIRECTORY_TAG {
                let (rest, at) = Self::direct_parts(&record);
                bucket.extend_from_slice(&rest[..rest_len]);
                return visit(&bucket, &record[at..]);
            }
            let directory = &record[1..];
            let width = rest_len + WORD;
            // A bucket holds its run from its first unit on, so the walk starts at the last one
            // starting at or before `from`.
            let from = if owner == first_owner && !first_rest.is_empty() {
                directory_find(directory, &first_rest).unwrap_or_else(|at| at.saturating_sub(1))
            } else {
                0
            };
            for at in from..directory.len() / width {
                bucket.truncate(4);
                bucket.extend_from_slice(&directory[at * width..at * width + rest_len]);
                let bytes = self.arena.read(directory_slot(directory, at, rest_len));
                if visit(&bucket, &bytes) {
                    return true;
                }
            }
            false
        });
    }
}

/// `value`'s header and the bytes it heads in a bucket (before the out-of-line cut).
fn encoded(value: &Value) -> (u64, Vec<u8>) {
    compact::encode(value).unwrap_or_else(|| {
        let encoded = value
            .to_binary_bytes()
            .expect("validated property value encodes");
        ((encoded.len() as u64) << 1, encoded)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::edge_properties::{EdgePropertyKey, PropertyEdge};
    use crate::facade::stable::vertex_properties::VertexPropertyKey;
    use gleaph_graph_kernel::entry::{VertexId, VertexRef};
    use ic_stable_structures::VectorMemory;
    use std::collections::BTreeMap;

    fn value(seed: u64) -> Value {
        match seed % 4 {
            0 => Value::Int64(seed as i64),
            1 => Value::Text(format!("v{seed}")),
            2 => Value::Text("long ".repeat(20 + (seed % 7) as usize)),
            _ => Value::Null,
        }
    }

    /// Drives buckets and a reference map through the same operations.
    fn buckets_answer_like_a_map<K: BucketedKey>(random_key: fn(&mut dyn FnMut() -> u64) -> K) {
        let mut buckets =
            PropertyBuckets::<K, _>::init(VectorMemory::default(), VectorMemory::default());
        let mut model: BTreeMap<K, Value> = BTreeMap::new();
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for step in 0..20_000 {
            let key = random_key(&mut next);
            match next() % 10 {
                0..=5 => {
                    let v = value(next());
                    assert_eq!(
                        buckets.insert(key, v.clone()),
                        model.insert(key, v),
                        "insert at {step}"
                    );
                }
                6..=7 => assert_eq!(buckets.remove(key), model.remove(&key), "remove at {step}"),
                8 => assert_eq!(buckets.get(key), model.get(&key).cloned(), "get at {step}"),
                _ => {
                    let removed = buckets.remove_scope(key);
                    let doomed: Vec<K> = model
                        .keys()
                        .copied()
                        .filter(|k| bucket_key(*k) == bucket_key(key) && k.scope() == key.scope())
                        .collect();
                    for k in &doomed {
                        model.remove(k);
                    }
                    assert_eq!(removed as usize, doomed.len(), "remove_scope at {step}");
                }
            }
            if step % 500 == 0 {
                let scope = random_key(&mut next);
                let mut got = Vec::new();
                buckets.for_each_in_scope(scope, |pid, v| got.push((pid, v)));
                let want: Vec<_> = model
                    .iter()
                    .filter(|(k, _)| {
                        bucket_key(**k) == bucket_key(scope) && k.scope() == scope.scope()
                    })
                    .map(|(k, v)| (k.property_id(), v.clone()))
                    .collect();
                assert_eq!(got, want, "scope at {step}");
                let from = random_key(&mut next);
                for bound in [
                    Bound::Included(from),
                    Bound::Excluded(from),
                    Bound::Unbounded,
                ] {
                    let mut got = Vec::new();
                    buckets.walk(
                        bound,
                        |k| {
                            if k.scope() % 3 == 0 {
                                Visit::Skip
                            } else {
                                Visit::Take
                            }
                        },
                        |k, v| got.push((k, v)),
                    );
                    let want: Vec<_> = model
                        .range((bound, Bound::Unbounded))
                        .filter(|(k, _)| k.scope() % 3 != 0)
                        .map(|(k, v)| (*k, v.clone()))
                        .collect();
                    assert_eq!(got, want, "walk at {step}");
                }
            }
        }
        // Every out-of-line value belongs to a bucket entry, and nothing else is left over.
        let large = model
            .values()
            .filter(|v| v.to_binary_bytes().unwrap().len() > INLINE_MAX)
            .count() as u64;
        let starts: std::collections::BTreeSet<TreeKey> =
            model.keys().map(|k| bucket_key(*k)).collect();
        let held = buckets.entry_count() - large;
        if K::OWNED {
            // An owner's run of buckets splits at units, never more often than they change.
            let runs: std::collections::BTreeSet<Vec<u8>> = starts
                .iter()
                .map(|key| key.payload()[..4 + K::RUN_PREFIX].to_vec())
                .collect();
            assert!(
                (runs.len() as u64..=starts.len() as u64).contains(&held),
                "{held} buckets for {} runs of {} units",
                runs.len(),
                starts.len()
            );
        } else {
            assert_eq!(held, starts.len() as u64);
        }
    }

    #[test]
    fn vertex_buckets_answer_like_a_map() {
        buckets_answer_like_a_map(|next| {
            VertexPropertyKey::new(
                VertexId::from((next() % 300) as u32),
                PropertyId::from_raw(1 + (next() % 4) as u32),
            )
        });
    }

    #[test]
    fn a_scope_written_at_once_matches_one_property_at_a_time() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut at_once = PropertyBuckets::<EdgePropertyKey, _>::init(
            VectorMemory::default(),
            VectorMemory::default(),
        );
        let mut one_by_one = PropertyBuckets::<EdgePropertyKey, _>::init(
            VectorMemory::default(),
            VectorMemory::default(),
        );
        for round in 0..600u64 {
            let scope = PropertyEdge::new(
                VertexId::from((next() % 5) as u32),
                (next() % 2) as u16,
                VertexRef::local(VertexId::from((next() % 3) as u32)),
                (next() % 40) as u32,
            );
            let count = (next() % 6) as usize;
            // Edges of one owner and label: neighbouring slots share a bucket, far ones do not.
            let keyed: Vec<(EdgePropertyKey, Value)> = (0..count)
                .map(|_| {
                    let slot = scope.slot_index() + [0, 1, 2, 20][(next() % 4) as usize];
                    (
                        EdgePropertyKey::new(
                            scope.at_slot(slot),
                            PropertyId::from_raw(1 + (next() % 6) as u32),
                        ),
                        value(next()),
                    )
                })
                .collect();
            let expected: Vec<Option<Value>> = keyed
                .iter()
                .map(|(key, value)| one_by_one.insert(*key, value.clone()))
                .collect();
            assert_eq!(at_once.insert_all(&keyed), expected, "round {round}");
            if round % 7 == 0 {
                let key =
                    EdgePropertyKey::new(scope, PropertyId::from_raw(1 + (next() % 6) as u32));
                assert_eq!(at_once.remove(key), one_by_one.remove(key));
            }
        }
        let mut walked = (Vec::new(), Vec::new());
        at_once.walk(
            Bound::Unbounded,
            |_| Visit::Take,
            |k, v| walked.0.push((k, v)),
        );
        one_by_one.walk(
            Bound::Unbounded,
            |_| Visit::Take,
            |k, v| walked.1.push((k, v)),
        );
        assert_eq!(walked.0, walked.1);
        assert_eq!(at_once.entry_count(), one_by_one.entry_count());
    }

    #[test]
    fn an_owners_run_splits_by_target_and_starts_earlier_for_a_lower_target() {
        let mut buckets = PropertyBuckets::<EdgePropertyKey, _>::init(
            VectorMemory::default(),
            VectorMemory::default(),
        );
        let key = |target: u32, rank: u32| {
            EdgePropertyKey::new(
                PropertyEdge::new(
                    VertexId::from(7),
                    3,
                    VertexRef::local(VertexId::from(target)),
                    rank,
                ),
                PropertyId::from_raw(1),
            )
        };
        // Descending targets: each new lowest target restarts the run's first bucket.
        let keys: Vec<_> = (0..300u32)
            .rev()
            .flat_map(|target| (0..2).map(move |rank| key(target * 3, rank)))
            .collect();
        for (at, key) in keys.iter().enumerate() {
            assert_eq!(buckets.insert(*key, Value::Int64(at as i64)), None);
        }
        let held = buckets.entry_count();
        assert!(!buckets.is_empty());
        assert!(held > 4, "600 edges split into {held} buckets");
        assert!(held < 60, "buckets stay full: {held}");
        for (at, key) in keys.iter().enumerate() {
            assert_eq!(buckets.get(*key), Some(Value::Int64(at as i64)));
        }
        assert_eq!(buckets.get(key(1, 0)), None, "no edge to target 1");
        let mut walked = Vec::new();
        buckets.walk(
            Bound::Included(key(450, 0)),
            |_| Visit::Take,
            |k, _| walked.push(k),
        );
        let mut want: Vec<_> = keys.iter().copied().filter(|k| *k >= key(450, 0)).collect();
        want.sort();
        assert_eq!(walked, want);
        for key in &keys {
            assert!(buckets.remove(*key).is_some());
        }
        assert_eq!(buckets.entry_count(), 0);
        assert!(buckets.is_empty());
    }

    #[test]
    fn compact_integers_keep_their_kind_and_extremes() {
        let values = [
            Value::Int8(i8::MIN),
            Value::Int8(i8::MAX),
            Value::Int16(i16::MIN),
            Value::Int32(-1),
            Value::Int32(i32::MAX),
            Value::Int64(0),
            Value::Int64(2_024),
            Value::Int64(i64::MIN),
            Value::Int64(i64::MAX),
            Value::Uint8(u8::MAX),
            Value::Uint16(u16::MAX),
            Value::Uint32(u32::MAX),
            Value::Uint64(u64::MAX),
            Value::Date(-719_528),
            Value::Date(i32::MAX),
        ];
        let (tree, arena) = (VectorMemory::default(), VectorMemory::default());
        let mut buckets =
            PropertyBuckets::<VertexPropertyKey, _>::init(tree.clone(), arena.clone());
        let key = |i: usize| {
            VertexPropertyKey::new(
                VertexId::from(i as u32 / 3),
                PropertyId::from_raw(1 + i as u32 % 3),
            )
        };
        for (i, value) in values.iter().enumerate() {
            assert_eq!(buckets.insert(key(i), value.clone()), None);
        }
        let reopened = PropertyBuckets::<VertexPropertyKey, _>::init(tree, arena);
        for (i, value) in values.iter().enumerate() {
            assert_eq!(reopened.get(key(i)).as_ref(), Some(value), "value {i}");
        }
        // A small Int64 takes a header and two bytes, not its nine-byte binary encoding.
        let (header, bytes) = compact::encode(&Value::Int64(2_024)).expect("compact");
        assert_eq!((header & 3, bytes.len()), (3, 2));
        assert!(compact::encode(&Value::Text("2024".into())).is_none());
    }

    #[test]
    fn edge_buckets_answer_like_a_map() {
        buckets_answer_like_a_map(|next| {
            let edge = PropertyEdge::new(
                VertexId::from((next() % 20) as u32),
                (next() % 3) as u16,
                VertexRef::from_raw((next() % 4) as u32 * 0x1000_0000 + (next() % 60) as u32),
                if next() % 16 == 0 {
                    u32::MAX - (next() % 3) as u32
                } else {
                    (next() % 40) as u32
                },
            );
            EdgePropertyKey::new(edge, PropertyId::from_raw(1 + (next() % 4) as u32))
        });
    }
}
