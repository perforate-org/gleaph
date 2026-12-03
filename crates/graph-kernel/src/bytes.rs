//! Byte-string comparison and hashing eight bytes at a time.
//!
//! The canister target's `memcmp` takes one byte at a time, so a slice comparison of kilobytes
//! costs several instructions per byte. Values that reach that length (posting keys of long
//! values, plan blobs, stored vector rows) compare through these helpers instead; short strings
//! keep the slice comparison, the words' loop costing them more than it saves.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// Bytes from which comparing words beats the target's byte-wise `memcmp`.
pub const WORDWISE_MIN: usize = 32;

/// `a` and `b` ordered as byte strings, as `a.cmp(b)` orders them.
#[inline(always)]
#[must_use]
pub fn bytes_cmp(a: &[u8], b: &[u8]) -> Ordering {
    if a.len().min(b.len()) < WORDWISE_MIN {
        a.cmp(b)
    } else {
        bytes_cmp_long(a, b)
    }
}

/// [`bytes_cmp`] past [`WORDWISE_MIN`] bytes, kept out of line so the short comparisons it sits
/// among compile as they did.
#[inline(never)]
fn bytes_cmp_long(a: &[u8], b: &[u8]) -> Ordering {
    let len = a.len().min(b.len());
    let mut at = 0;
    while at + 8 <= len {
        let (x, y) = (word_be(a, at), word_be(b, at));
        if x != y {
            return x.cmp(&y);
        }
        at += 8;
    }
    a[at..].cmp(&b[at..])
}

/// Whether `a` and `b` are the same bytes, as `a == b` decides.
///
/// It runs [`bytes_cmp`]'s loop: a loop of its own, in native word order, measured slower on the
/// posting-list insert path that calls both (`bench_index_posting_batch_256_max_values`).
#[inline(always)]
#[must_use]
pub fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() < WORDWISE_MIN {
        a == b
    } else {
        a.len() == b.len() && bytes_cmp_long(a, b) == Ordering::Equal
    }
}

/// The length of the longest common prefix of `a` and `b`.
#[must_use]
pub fn shared_prefix(a: &[u8], b: &[u8]) -> usize {
    let len = a.len().min(b.len());
    let mut at = 0;
    while at + 8 <= len {
        let diff = word_le(a, at) ^ word_le(b, at);
        if diff != 0 {
            return at + (diff.trailing_zeros() / 8) as usize;
        }
        at += 8;
    }
    at + a[at..len]
        .iter()
        .zip(&b[at..len])
        .take_while(|(x, y)| x == y)
        .count()
}

/// A hash of `bytes` folded a word at a time, for keys a byte-wise hasher would walk slowly.
///
/// Its quality is that of a multiplicative fold: hashers that see only its result (a
/// `RandomState` map) still mix it, which is all a small in-heap cache needs.
#[must_use]
pub fn bytes_hash(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut hash = bytes.len() as u64;
    let mut at = 0;
    while at + 8 <= bytes.len() {
        hash = (hash.rotate_left(5) ^ word_le(bytes, at)).wrapping_mul(K);
        at += 8;
    }
    let mut tail = [0u8; 8];
    tail[..bytes.len() - at].copy_from_slice(&bytes[at..]);
    (hash.rotate_left(5) ^ u64::from_le_bytes(tail)).wrapping_mul(K)
}

#[inline(always)]
fn word_be(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

#[inline(always)]
fn word_le(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// A borrowed byte string compared with [`bytes_eq`] and hashed with [`bytes_hash`]: the lookup
/// form of [`WordKey`].
#[repr(transparent)]
#[derive(Debug)]
pub struct WordBytes([u8]);

impl WordBytes {
    #[must_use]
    pub fn new(bytes: &[u8]) -> &Self {
        // SAFETY: `WordBytes` is `repr(transparent)` over `[u8]`, so the two references share
        // layout and metadata, and the lifetime carries over unchanged.
        unsafe { &*(std::ptr::from_ref::<[u8]>(bytes) as *const Self) }
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for WordBytes {
    fn eq(&self, other: &Self) -> bool {
        bytes_eq(&self.0, &other.0)
    }
}

impl Eq for WordBytes {}

impl Hash for WordBytes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(bytes_hash(&self.0));
    }
}

/// An owned byte-string map key compared and hashed a word at a time ([`WordBytes`]), looked up
/// by `&WordBytes` without copying the probe.
#[derive(Clone, Debug)]
pub struct WordKey(Vec<u8>);

impl WordKey {
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Borrow<WordBytes> for WordKey {
    fn borrow(&self) -> &WordBytes {
        WordBytes::new(&self.0)
    }
}

impl PartialEq for WordKey {
    fn eq(&self, other: &Self) -> bool {
        bytes_eq(&self.0, &other.0)
    }
}

impl Eq for WordKey {}

impl Hash for WordKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        WordBytes::new(&self.0).hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(mut x: u64) -> impl FnMut() -> u64 {
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    #[test]
    fn comparisons_match_slices() {
        let mut next = xorshift(0x9e37_79b9_7f4a_7c15);
        for _ in 0..8_000 {
            let len = (next() % 80) as usize;
            let a: Vec<u8> = (0..len).map(|_| (next() % 3) as u8).collect();
            let mut b = a.clone();
            if next() % 3 == 0 {
                b.truncate((next() % 81) as usize);
            }
            if !b.is_empty() && next() % 2 == 0 {
                let at = (next() as usize) % b.len();
                b[at] ^= 1 << (next() % 8);
            }
            assert_eq!(bytes_cmp(&a, &b), a.cmp(&b), "{a:?} {b:?}");
            assert_eq!(bytes_eq(&a, &b), a == b, "{a:?} {b:?}");
            let walked = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            assert_eq!(shared_prefix(&a, &b), walked, "{a:?} {b:?}");
            if a == b {
                assert_eq!(bytes_hash(&a), bytes_hash(&b));
            }
        }
    }

    #[test]
    fn hash_tells_lengths_and_tails_apart() {
        assert_ne!(bytes_hash(&[]), bytes_hash(&[0]));
        assert_ne!(bytes_hash(&[0; 8]), bytes_hash(&[0; 9]));
        assert_ne!(
            bytes_hash(&[1; 40]),
            bytes_hash(&[[1; 39].as_slice(), &[2]].concat())
        );
    }

    #[test]
    fn word_key_looks_up_by_borrowed_bytes() {
        let mut map = std::collections::HashMap::new();
        map.insert(WordKey::new(vec![7; 100]), 1);
        assert_eq!(map.get(WordBytes::new(&[7; 100])), Some(&1));
        assert_eq!(map.get(WordBytes::new(&[7; 99])), None);
    }
}
