//! [`Valued`]: a member ordered by a value word, then by two 32-bit fields, for lists whose
//! postings carry a value of their own, such as one owner's edges ordered by an edge property.

use crate::Member;
use crate::lists::{read_u64, write_u64, write_u128};
use std::ops::{Sub, SubAssign};

/// A member ordered by `word`, then `target`, then `rank`.
///
/// The gap between two members is not their arithmetic difference: it names the first field that
/// steps and keeps the earlier member's fields below it, so walking back restores them exactly.
/// Packed, a step of the word is its significant bits, shifted by whole bytes of trailing zeros
/// (a timestamp of whole seconds over nanoseconds steps by `s << 32`, one byte), followed by the
/// earlier member's `target`; a step of `target` alone is its own gap. `rank` follows only when it
/// is not zero, since parallel edges are rare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Valued {
    word: u64,
    target: u32,
    rank: u32,
}

impl Valued {
    /// The member of `word`, `target` and `rank`.
    #[must_use]
    pub const fn new(word: u64, target: u32, rank: u32) -> Self {
        Self { word, target, rank }
    }

    /// The value word.
    #[must_use]
    pub const fn word(self) -> u64 {
        self.word
    }

    /// The first field after the word.
    #[must_use]
    pub const fn target(self) -> u32 {
        self.target
    }

    /// The last field.
    #[must_use]
    pub const fn rank(self) -> u32 {
        self.rank
    }
}

/// `self - earlier` for `self > earlier`: the step of the first field that differs, with the
/// earlier member's fields after it.
impl Sub for Valued {
    type Output = Self;

    fn sub(self, earlier: Self) -> Self {
        if self.word != earlier.word {
            Self {
                word: self.word.wrapping_sub(earlier.word),
                ..earlier
            }
        } else if self.target != earlier.target {
            Self {
                word: 0,
                target: self.target.wrapping_sub(earlier.target),
                rank: earlier.rank,
            }
        } else {
            Self {
                word: 0,
                target: 0,
                rank: self.rank.wrapping_sub(earlier.rank),
            }
        }
    }
}

/// `later -= gap` restores the member `gap` was taken from.
impl SubAssign for Valued {
    fn sub_assign(&mut self, gap: Self) {
        *self = if gap.word != 0 {
            Self {
                word: self.word.wrapping_sub(gap.word),
                ..gap
            }
        } else if gap.target != 0 {
            Self {
                word: self.word,
                target: self.target.wrapping_sub(gap.target),
                rank: gap.rank,
            }
        } else {
            Self {
                rank: self.rank.wrapping_sub(gap.rank),
                ..*self
            }
        };
    }
}

/// Bits of a gap's first varint below its payload: whether a rank follows (1) and the step's shape
/// (3).
const HEAD_BITS: u32 = 4;
/// The shape of a gap whose word does not step; shapes below it shift the word's step.
const SAME_WORD: u64 = 7;

impl Member for Valued {
    fn write_gap(self, out: &mut Vec<u8>) {
        let has_rank = u64::from(self.rank != 0);
        let (shape, payload) = if self.word == 0 {
            (SAME_WORD, u64::from(self.target))
        } else {
            let bytes = (self.word.trailing_zeros() / 8).min(6);
            (u64::from(bytes), self.word >> (8 * bytes))
        };
        let head = (u128::from(payload) << HEAD_BITS) | u128::from(shape << 1 | has_rank);
        write_u128(out, head << 1);
        if self.word != 0 {
            write_u64(out, u64::from(self.target));
        }
        if has_rank == 1 {
            write_u64(out, u64::from(self.rank));
        }
    }

    fn read_gap(first: u128, rest: &[u8]) -> (Self, usize) {
        let has_rank = first & 1 == 1;
        let shape = ((first >> 1) & 0b111) as u64;
        let payload = (first >> HEAD_BITS) as u64;
        let mut used = 0;
        let mut field = || {
            let (value, len) = read_u64(&rest[used..]);
            used += len;
            value as u32
        };
        let mut gap = if shape == SAME_WORD {
            Self {
                word: 0,
                target: payload as u32,
                rank: 0,
            }
        } else {
            Self {
                word: payload << (8 * shape),
                target: field(),
                rank: 0,
            }
        };
        if has_rank {
            gap.rank = field();
        }
        (gap, used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lists::read_tag;

    fn round_trip(later: Valued, earlier: Valued) -> usize {
        let gap = later - earlier;
        let mut out = Vec::new();
        gap.write_gap(&mut out);
        let (first, new_list, used) = read_tag(&out);
        assert!(!new_list);
        let (read, rest) = Valued::read_gap(first, &out[used..]);
        assert_eq!(
            (read, used + rest),
            (gap, out.len()),
            "{later:?} after {earlier:?}"
        );
        let mut restored = later;
        restored -= read;
        assert_eq!(restored, earlier);
        out.len()
    }

    #[test]
    fn gaps_restore_the_earlier_member() {
        let mut x = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let draw = |next: &mut dyn FnMut() -> u64| {
            let word = match next() % 4 {
                0 => next(),
                1 => next() % 16,
                2 => (next() % 64) << (8 * (next() % 8)),
                _ => u64::MAX - next() % 4,
            };
            Valued::new(
                word,
                (next() % 5) as u32 * (next() as u32 % 3),
                (next() % 3) as u32,
            )
        };
        for _ in 0..50_000 {
            let (a, b) = (draw(&mut next), draw(&mut next));
            match a.cmp(&b) {
                std::cmp::Ordering::Less => _ = round_trip(b, a),
                std::cmp::Ordering::Greater => _ = round_trip(a, b),
                std::cmp::Ordering::Equal => {}
            }
        }
        let max = Valued::new(u64::MAX, u32::MAX, u32::MAX);
        round_trip(max, Valued::default());
        round_trip(max, Valued::new(u64::MAX, u32::MAX, 0));
        round_trip(max, Valued::new(u64::MAX, 0, u32::MAX));
    }

    #[test]
    fn whole_second_steps_of_a_timestamp_take_a_byte_and_the_target() {
        let at = |seconds: u64, target| Valued::new((1_766_000_000 + seconds) << 32, target, 0);
        assert_eq!(round_trip(at(3, 900_000), at(0, 70)), 2);
        assert_eq!(round_trip(at(0, 900_000), at(0, 70)), 4);
        assert_eq!(round_trip(Valued::new(5, 2, 1), Valued::new(5, 2, 0)), 2);
    }
}
