//! How a vector is stored and scored (not verified: it only decides payload words and distances).
//!
//! Vectors arrive as `f32`. A cosine index stores them unit-normalized (a zero vector is
//! refused), then every index encodes them into payload words:
//!
//! | encoding | payload words | layout |
//! | --- | --- | --- |
//! | `F32` | `dims` | one `f32` bit pattern per word |
//! | `F16`, `Bf16` | `ceil(dims / 2)` | two halves per word, the even component in the low half |
//! | `I8`, `U8` | `1 + ceil(dims / 4)` | the `f32` scale `max_i abs(x_i)`, then four bytes per word, lowest first |
//! | `Binary` | `ceil(dims / 32)` | bit `i` (lowest first) set when `x_i >= 0`; trailing bits zero |
//!
//! `I8` stores `round(127 * x / scale)`, `U8` the same plus 128; both decode to `q * scale / 127`.
//! `Binary` decodes to `+1` and `-1`.
//!
//! Distances are smaller-is-nearer: squared Euclidean for [`Metric::L2`], `1 - dot` against the
//! normalized query for [`Metric::Cosine`]. `Binary` scores by Hamming distance `h`: `4h` for L2
//! (the squared distance between the `+1`/`-1` decodings) and `2h / dims` for cosine.
//!
//! Encoding is deterministic, so the same input always yields the same payload words, which is
//! what the index compares when a delivery repeats a stamp.

use half::{bf16, f16};
use std::borrow::Cow;

/// How components are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    F32,
    F16,
    Bf16,
    I8,
    U8,
    Binary,
}

/// How distance is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Metric {
    L2,
    Cosine,
}

/// Why a vector cannot be stored or searched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// The vector has the wrong number of components.
    Dims,
    /// A component is NaN or infinite.
    NotFinite,
    /// A cosine vector has zero norm.
    ZeroNorm,
}

/// One index's encoding, metric and dimension count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Codec {
    pub encoding: Encoding,
    pub metric: Metric,
    pub dims: u32,
}

/// A query prepared once for scoring many rows.
#[derive(Clone, Debug)]
pub struct Query {
    /// The query as the index sees it: normalized for cosine, `+1`/`-1` for `Binary`.
    pub v: Vec<f32>,
    /// The query's sign bits, for `Binary` indexes.
    bits: Vec<u32>,
    /// The squared norm of `v`.
    sq: f32,
}

impl Codec {
    /// Words a stored row's payload takes.
    pub fn payload_words(&self) -> u64 {
        let d = self.dims as u64;
        match self.encoding {
            Encoding::F32 => d,
            Encoding::F16 | Encoding::Bf16 => d.div_ceil(2),
            Encoding::I8 | Encoding::U8 => 1 + d.div_ceil(4),
            Encoding::Binary => d.div_ceil(32),
        }
    }

    /// The vector as this index stores it, before encoding: checked and, for cosine, normalized.
    fn prepare<'a>(&self, v: &'a [f32]) -> Result<Cow<'a, [f32]>, CodecError> {
        if v.len() != self.dims as usize {
            return Err(CodecError::Dims);
        }
        // No early exit: the fold vectorizes, about a quarter of `any`'s cost.
        if v.iter().fold(false, |bad, x| bad | !x.is_finite()) {
            return Err(CodecError::NotFinite);
        }
        if self.metric == Metric::Cosine {
            let n: f32 = v.iter().map(|x| x * x).sum();
            if n == 0.0 {
                return Err(CodecError::ZeroNorm);
            }
            let inv = 1.0 / n.sqrt();
            Ok(Cow::Owned(v.iter().map(|x| x * inv).collect()))
        } else {
            Ok(Cow::Borrowed(v))
        }
    }

    /// The payload words for `v`.
    pub fn encode(&self, v: &[f32]) -> Result<Vec<u32>, CodecError> {
        Ok(self.encode_prepared(&self.prepare(v)?))
    }

    /// The payload words for `v`, and the components they stand for (what [`Codec::decode`]
    /// would return, without decoding when the encoding is exact).
    pub fn encode_placed<'a>(
        &self,
        v: &'a [f32],
    ) -> Result<(Vec<u32>, Cow<'a, [f32]>), CodecError> {
        let v = self.prepare(v)?;
        let words = self.encode_prepared(&v);
        if self.encoding == Encoding::F32 {
            Ok((words, v))
        } else {
            let placed = self.decode(&words);
            Ok((words, Cow::Owned(placed)))
        }
    }

    fn encode_prepared(&self, v: &[f32]) -> Vec<u32> {
        let mut out = vec![0u32; self.payload_words() as usize];
        match self.encoding {
            Encoding::F32 => {
                for (o, x) in out.iter_mut().zip(v) {
                    *o = x.to_bits();
                }
            }
            Encoding::F16 | Encoding::Bf16 => {
                for (i, x) in v.iter().enumerate() {
                    let h = if self.encoding == Encoding::F16 {
                        f16::from_f32(*x).to_bits()
                    } else {
                        bf16::from_f32(*x).to_bits()
                    };
                    out[i / 2] |= (h as u32) << (16 * (i % 2));
                }
            }
            Encoding::I8 | Encoding::U8 => {
                let scale = v.iter().fold(0f32, |s, x| s.max(x.abs()));
                out[0] = scale.to_bits();
                for (i, x) in v.iter().enumerate() {
                    let q = if scale == 0.0 {
                        0
                    } else {
                        ((127.0 * x / scale).round() as i32).clamp(-127, 127)
                    };
                    let b = if self.encoding == Encoding::I8 {
                        q as i8 as u8
                    } else {
                        (q + 128) as u8
                    };
                    out[1 + i / 4] |= (b as u32) << (8 * (i % 4));
                }
            }
            Encoding::Binary => {
                for (i, x) in v.iter().enumerate() {
                    if *x >= 0.0 {
                        out[i / 32] |= 1 << (i % 32);
                    }
                }
            }
        }
        out
    }

    /// The components a payload stands for. `out` holds `dims` components.
    pub fn decode_into(&self, w: &[u32], out: &mut [f32]) {
        let d = self.dims as usize;
        match self.encoding {
            Encoding::F32 => {
                for (o, x) in out[..d].iter_mut().zip(w) {
                    *o = f32::from_bits(*x);
                }
            }
            Encoding::F16 => decode_halves::<false>(w, &mut out[..d]),
            Encoding::Bf16 => decode_halves::<true>(w, &mut out[..d]),
            Encoding::I8 | Encoding::U8 => {
                let k = f32::from_bits(w[0]) / 127.0;
                let signed = self.encoding == Encoding::I8;
                for (i, o) in out[..d].iter_mut().enumerate() {
                    let b = (w[1 + i / 4] >> (8 * (i % 4))) as u8;
                    let q = if signed {
                        b as i8 as f32
                    } else {
                        b as f32 - 128.0
                    };
                    *o = q * k;
                }
            }
            Encoding::Binary => {
                for (i, o) in out[..d].iter_mut().enumerate() {
                    *o = if (w[i / 32] >> (i % 32)) & 1 == 1 {
                        1.0
                    } else {
                        -1.0
                    };
                }
            }
        }
    }

    /// [`Codec::decode_into`] into a new vector.
    pub fn decode(&self, w: &[u32]) -> Vec<f32> {
        let mut out = vec![0f32; self.dims as usize];
        self.decode_into(w, &mut out);
        out
    }

    /// Prepares `v` as a query.
    pub fn query(&self, v: &[f32]) -> Result<Query, CodecError> {
        if self.encoding == Encoding::Binary {
            let bits = self.encode(v)?;
            let v = self.decode(&bits);
            Ok(Query {
                sq: dot(&v, &v),
                v,
                bits,
            })
        } else {
            let v = self.prepare(v)?.into_owned();
            Ok(Query {
                sq: dot(&v, &v),
                v,
                bits: Vec::new(),
            })
        }
    }

    /// Payload words in the first part a search reads when it may stop a row early: 128
    /// components' worth, for L2 over `F32`, `F16` and `Bf16`, whose running sum only grows.
    /// `None` for the rest, which read whole rows.
    pub fn scan_part_words(&self) -> Option<usize> {
        match (self.encoding, self.metric) {
            (Encoding::F32, Metric::L2) => Some(128),
            (Encoding::F16 | Encoding::Bf16, Metric::L2) => Some(64),
            _ => None,
        }
    }

    /// Feeds the payload words `w`, from word `at` of a row, into an L2 scan whose lanes are
    /// `lanes` (zero for a new row), and returns the running sum: never more than the row's
    /// distance, and once the last words are in, exactly [`Codec::distance`]. Every part but
    /// the last holds a multiple of [`Codec::scan_part_words`] words.
    pub fn scan_l2(&self, lanes: &mut [f32; 8], w: &[u32], at: usize, q: &Query) -> f32 {
        match self.encoding {
            Encoding::F32 => l2_words_from(lanes, w, &q.v[at..]),
            Encoding::F16 => {
                let end = (2 * (at + w.len())).min(q.v.len());
                half_sum_from::<false, false>(lanes, w, &q.v[2 * at..end])
            }
            Encoding::Bf16 => {
                let end = (2 * (at + w.len())).min(q.v.len());
                half_sum_from::<true, false>(lanes, w, &q.v[2 * at..end])
            }
            _ => unreachable!("scan_l2 is for encodings with scan_part_words"),
        }
    }

    /// The distance from a stored payload to `q`, read straight from the packed words.
    pub fn distance(&self, w: &[u32], q: &Query) -> f32 {
        match (self.encoding, self.metric) {
            (Encoding::F32, Metric::L2) => l2_words(w, &q.v),
            (Encoding::F32, Metric::Cosine) => 1.0 - dot_words(w, &q.v),
            (Encoding::Binary, metric) => {
                let h: u32 = w
                    .iter()
                    .zip(&q.bits)
                    .map(|(a, b)| (a ^ b).count_ones())
                    .sum();
                match metric {
                    Metric::L2 => 4.0 * h as f32,
                    Metric::Cosine => 2.0 * h as f32 / self.dims as f32,
                }
            }
            (Encoding::F16, Metric::L2) => half_sum::<false, false>(w, &q.v),
            (Encoding::F16, Metric::Cosine) => 1.0 - half_sum::<false, true>(w, &q.v),
            (Encoding::Bf16, Metric::L2) => half_sum::<true, false>(w, &q.v),
            (Encoding::Bf16, Metric::Cosine) => 1.0 - half_sum::<true, true>(w, &q.v),
            (Encoding::I8 | Encoding::U8, metric) => {
                // With x = k * b: dot = k * sum(b q), and l2 = k^2 sum(b^2) - 2 dot + |q|^2.
                let k = f32::from_bits(w[0]) / 127.0;
                let signed = self.encoding == Encoding::I8;
                match metric {
                    Metric::L2 => {
                        let (bq, bb) = if signed {
                            byte_sums::<true, true>(&w[1..], &q.v)
                        } else {
                            byte_sums::<false, true>(&w[1..], &q.v)
                        };
                        (k * k * bb as f32 - 2.0 * k * bq + q.sq).max(0.0)
                    }
                    Metric::Cosine => {
                        let (bq, _) = if signed {
                            byte_sums::<true, false>(&w[1..], &q.v)
                        } else {
                            byte_sums::<false, false>(&w[1..], &q.v)
                        };
                        1.0 - k * bq
                    }
                }
            }
        }
    }
}

/// The f32 a half stands for: `BF` for bfloat16, else IEEE binary16. The binary16 path is the
/// usual one without tables: shift the exponent and mantissa into place and scale by 2^112, which
/// is exact for normal and subnormal values alike; an all-ones exponent becomes infinity. It
/// agrees with `half` on every non-NaN input, and encoding never stores a NaN.
fn half_to_f32<const BF: bool>(h: u32) -> f32 {
    if BF {
        return f32::from_bits(h << 16);
    }
    let mag = (h & 0x7fff) << 13;
    let x = if h & 0x7c00 == 0x7c00 {
        f32::from_bits(mag | 0x7f80_0000)
    } else {
        f32::from_bits(mag) * F16_SCALE
    };
    f32::from_bits(x.to_bits() | (h & 0x8000) << 16)
}

/// 2^112: binary16's exponent bias against binary32's.
const F16_SCALE: f32 = f32::from_bits((112 + 127) << 23);

/// Halves packed two to a word (lowest first) into `out`.
fn decode_halves<const BF: bool>(w: &[u32], out: &mut [f32]) {
    let (pairs, tail) = out.as_chunks_mut::<2>();
    for (o, x) in pairs.iter_mut().zip(w) {
        o[0] = half_to_f32::<BF>(x & 0xffff);
        o[1] = half_to_f32::<BF>(x >> 16);
    }
    if let Some(o) = tail.first_mut() {
        *o = half_to_f32::<BF>(w[pairs.len()] & 0xffff);
    }
}

/// Over halves packed two to a word and the query `q`: `sum(x q)` when `COS`, else
/// `sum((x - q)^2)`. In each block of eight components, lanes 0..4 take the even ones and lanes
/// 4..8 the odd ones; the lanes then add up in order. wasm SIMD and the scalar fallback round
/// alike, so host tests hold for the canister build.
fn half_sum<const BF: bool, const COS: bool>(w: &[u32], q: &[f32]) -> f32 {
    let mut lanes = [0f32; 8];
    half_sum_from::<BF, COS>(&mut lanes, w, q)
}

/// [`half_sum`] carried on from `lanes`, which keep the whole blocks' sums for a later part.
fn half_sum_from<const BF: bool, const COS: bool>(
    lanes: &mut [f32; 8],
    w: &[u32],
    q: &[f32],
) -> f32 {
    let n = q.len().min(w.len() * 2) / 8;
    half_lanes::<BF, COS>(lanes, &w[..n * 4], &q[..n * 8]);
    let mut sum = 0f32;
    for l in *lanes {
        sum += l;
    }
    for (i, y) in q.iter().enumerate().skip(n * 8) {
        let x = half_to_f32::<BF>((w[i / 2] >> (16 * (i % 2))) & 0xffff);
        sum += if COS { x * y } else { (x - y) * (x - y) };
    }
    sum
}

/// Adds whole blocks of eight components into the eight lanes of [`half_sum`].
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
fn half_lanes<const BF: bool, const COS: bool>(lanes: &mut [f32; 8], w: &[u32], q: &[f32]) {
    use core::arch::wasm32::*;
    let convert = |h: v128| -> v128 {
        if BF {
            return i32x4_shl(h, 16);
        }
        let mag = i32x4_shl(v128_and(h, u32x4_splat(0x7fff)), 13);
        let scaled = f32x4_mul(mag, f32x4_splat(F16_SCALE));
        let exp = v128_and(h, u32x4_splat(0x7c00));
        let inf = i32x4_eq(exp, u32x4_splat(0x7c00));
        let x = v128_bitselect(v128_or(mag, u32x4_splat(0x7f80_0000)), scaled, inf);
        v128_or(x, i32x4_shl(v128_and(h, u32x4_splat(0x8000)), 16))
    };
    let mut even = f32x4(lanes[0], lanes[1], lanes[2], lanes[3]);
    let mut odd = f32x4(lanes[4], lanes[5], lanes[6], lanes[7]);
    for (x, y) in w.as_chunks::<4>().0.iter().zip(q.as_chunks::<8>().0) {
        let words = u32x4(x[0], x[1], x[2], x[3]);
        let xe = convert(v128_and(words, u32x4_splat(0xffff)));
        let xo = convert(u32x4_shr(words, 16));
        let q0 = f32x4(y[0], y[1], y[2], y[3]);
        let q1 = f32x4(y[4], y[5], y[6], y[7]);
        let qe = i32x4_shuffle::<0, 2, 4, 6>(q0, q1);
        let qo = i32x4_shuffle::<1, 3, 5, 7>(q0, q1);
        if COS {
            even = f32x4_add(even, f32x4_mul(xe, qe));
            odd = f32x4_add(odd, f32x4_mul(xo, qo));
        } else {
            let de = f32x4_sub(xe, qe);
            let do_ = f32x4_sub(xo, qo);
            even = f32x4_add(even, f32x4_mul(de, de));
            odd = f32x4_add(odd, f32x4_mul(do_, do_));
        }
    }
    *lanes = [
        f32x4_extract_lane::<0>(even),
        f32x4_extract_lane::<1>(even),
        f32x4_extract_lane::<2>(even),
        f32x4_extract_lane::<3>(even),
        f32x4_extract_lane::<0>(odd),
        f32x4_extract_lane::<1>(odd),
        f32x4_extract_lane::<2>(odd),
        f32x4_extract_lane::<3>(odd),
    ];
}

/// Adds whole blocks of eight components into the eight lanes of [`half_sum`].
#[cfg(not(all(target_family = "wasm", target_feature = "simd128")))]
fn half_lanes<const BF: bool, const COS: bool>(lanes: &mut [f32; 8], w: &[u32], q: &[f32]) {
    for (x, y) in w.as_chunks::<4>().0.iter().zip(q.as_chunks::<8>().0) {
        for l in 0..4 {
            for (lane, h, qy) in [
                (l, x[l] & 0xffff, y[2 * l]),
                (4 + l, x[l] >> 16, y[2 * l + 1]),
            ] {
                let v = half_to_f32::<BF>(h);
                lanes[lane] += if COS { v * qy } else { (v - qy) * (v - qy) };
            }
        }
    }
}

/// Over packed bytes `b` (signed, or unsigned less 128) and the query `q`: `sum(b q)` and, when
/// `SQ`, `sum(b^2)` exactly. Sixteen lanes each sum the components congruent to them mod 16, in
/// order, then add up lane by lane: wasm SIMD and the scalar fallback round alike, so host tests
/// hold for the canister build. `sum(b^2)` stays exact while `dims < 2^17`.
fn byte_sums<const SIGNED: bool, const SQ: bool>(w: &[u32], q: &[f32]) -> (f32, u64) {
    let n = q.len().min(w.len() * 4) / 16;
    let (lanes, sq) = byte_lanes::<SIGNED, SQ>(&w[..n * 4], &q[..n * 16]);
    let mut dot = 0f32;
    for l in lanes {
        dot += l;
    }
    let mut sq = sq;
    for (i, y) in q.iter().enumerate().skip(n * 16) {
        let b = byte_at::<SIGNED>(w, i);
        dot += b as f32 * y;
        if SQ {
            sq += (b * b) as u64;
        }
    }
    (dot, sq)
}

/// Component `i` of packed bytes, as an integer.
fn byte_at<const SIGNED: bool>(w: &[u32], i: usize) -> i32 {
    let b = (w[i / 4] >> (8 * (i % 4))) as u8;
    if SIGNED {
        b as i8 as i32
    } else {
        b as i32 - 128
    }
}

/// The sixteen lanes of [`byte_sums`] over whole blocks of sixteen components.
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
fn byte_lanes<const SIGNED: bool, const SQ: bool>(w: &[u32], q: &[f32]) -> ([f32; 16], u64) {
    use core::arch::wasm32::*;
    let widen = |x: v128| -> (v128, v128) {
        if SIGNED {
            (i16x8_extend_low_i8x16(x), i16x8_extend_high_i8x16(x))
        } else {
            let off = i16x8_splat(128);
            (
                i16x8_sub(u16x8_extend_low_u8x16(x), off),
                i16x8_sub(u16x8_extend_high_u8x16(x), off),
            )
        }
    };
    let mut acc = [f32x4_splat(0.0); 4];
    let mut sq = i32x4_splat(0);
    for (x, y) in w.as_chunks::<4>().0.iter().zip(q.as_chunks::<16>().0) {
        let (lo, hi) = widen(u32x4(x[0], x[1], x[2], x[3]));
        let parts = [
            i32x4_extend_low_i16x8(lo),
            i32x4_extend_high_i16x8(lo),
            i32x4_extend_low_i16x8(hi),
            i32x4_extend_high_i16x8(hi),
        ];
        for (a, (p, ys)) in acc.iter_mut().zip(parts.iter().zip(y.as_chunks::<4>().0)) {
            let b = f32x4_convert_i32x4(*p);
            *a = f32x4_add(*a, f32x4_mul(b, f32x4(ys[0], ys[1], ys[2], ys[3])));
        }
        if SQ {
            sq = i32x4_add(
                sq,
                i32x4_add(i32x4_dot_i16x8(lo, lo), i32x4_dot_i16x8(hi, hi)),
            );
        }
    }
    let mut lanes = [0f32; 16];
    for (k, a) in acc.iter().enumerate() {
        lanes[4 * k] = f32x4_extract_lane::<0>(*a);
        lanes[4 * k + 1] = f32x4_extract_lane::<1>(*a);
        lanes[4 * k + 2] = f32x4_extract_lane::<2>(*a);
        lanes[4 * k + 3] = f32x4_extract_lane::<3>(*a);
    }
    let sq = [
        i32x4_extract_lane::<0>(sq),
        i32x4_extract_lane::<1>(sq),
        i32x4_extract_lane::<2>(sq),
        i32x4_extract_lane::<3>(sq),
    ]
    .iter()
    .map(|&x| x as u32 as u64)
    .sum();
    (lanes, sq)
}

/// The sixteen lanes of [`byte_sums`] over whole blocks of sixteen components.
#[cfg(not(all(target_family = "wasm", target_feature = "simd128")))]
fn byte_lanes<const SIGNED: bool, const SQ: bool>(w: &[u32], q: &[f32]) -> ([f32; 16], u64) {
    let mut lanes = [0f32; 16];
    let mut sq = 0u64;
    for (j, ys) in q.as_chunks::<16>().0.iter().enumerate() {
        for (l, y) in ys.iter().enumerate() {
            let b = byte_at::<SIGNED>(w, 16 * j + l);
            lanes[l] += b as f32 * y;
            if SQ {
                sq += (b * b) as u64;
            }
        }
    }
    (lanes, sq)
}

/// Squared Euclidean distance. Eight independent accumulators let the compiler vectorize the
/// loop (wasm `simd128`); a single running sum would pin the evaluation order.
pub fn l2(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (ah, at) = a.as_chunks::<8>();
    let (bh, bt) = b[..a.len()].as_chunks::<8>();
    for (x, y) in ah.iter().zip(bh) {
        for i in 0..8 {
            let d = x[i] - y[i];
            acc[i] += d * d;
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in at.iter().zip(bt) {
        sum += (x - y) * (x - y);
    }
    sum
}

/// [`l2`], or `None` once the running sum passes `bound`. The sum is [`l2`]'s, in the same
/// order, checked every 128 components, so a far vector stops after a few checks.
pub fn l2_within(a: &[f32], b: &[f32], bound: f32) -> Option<f32> {
    const L2_BLOCK: usize = 128;
    let mut acc = [0f32; 8];
    let (ah, at) = a.as_chunks::<L2_BLOCK>();
    let (bh, bt) = b[..a.len()].as_chunks::<L2_BLOCK>();
    for (j, (xs, ys)) in ah.iter().zip(bh).enumerate() {
        // Checked before a block, never after the last: the final sum decides that one.
        if j > 0 && acc.iter().sum::<f32>() > bound {
            return None;
        }
        for (x, y) in xs.as_chunks::<8>().0.iter().zip(ys.as_chunks::<8>().0) {
            for i in 0..8 {
                let d = x[i] - y[i];
                acc[i] += d * d;
            }
        }
    }
    let (ah, at) = at.as_chunks::<8>();
    let (bh, bt) = bt.as_chunks::<8>();
    for (x, y) in ah.iter().zip(bh) {
        for i in 0..8 {
            let d = x[i] - y[i];
            acc[i] += d * d;
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in at.iter().zip(bt) {
        sum += (x - y) * (x - y);
    }
    (sum <= bound).then_some(sum)
}

/// Dot product, vectorized like [`l2`].
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (ah, at) = a.as_chunks::<8>();
    let (bh, bt) = b[..a.len()].as_chunks::<8>();
    for (x, y) in ah.iter().zip(bh) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in at.iter().zip(bt) {
        sum += x * y;
    }
    sum
}

/// [`l2`] against a vector stored as `f32` bit patterns, without converting it first.
pub fn l2_words(w: &[u32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    l2_words_from(&mut acc, w, b)
}

/// [`l2_words`] carried on from `acc`, which keeps the whole blocks' sums for a later part.
fn l2_words_from(acc: &mut [f32; 8], w: &[u32], b: &[f32]) -> f32 {
    let (wh, wt) = w.as_chunks::<8>();
    let (bh, bt) = b[..w.len()].as_chunks::<8>();
    for (x, y) in wh.iter().zip(bh) {
        for i in 0..8 {
            let d = f32::from_bits(x[i]) - y[i];
            acc[i] += d * d;
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in wt.iter().zip(bt) {
        let d = f32::from_bits(*x) - y;
        sum += d * d;
    }
    sum
}

/// [`dot`] against a vector stored as `f32` bit patterns.
pub fn dot_words(w: &[u32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (wh, wt) = w.as_chunks::<8>();
    let (bh, bt) = b[..w.len()].as_chunks::<8>();
    for (x, y) in wh.iter().zip(bh) {
        for i in 0..8 {
            acc[i] += f32::from_bits(x[i]) * y[i];
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in wt.iter().zip(bt) {
        sum += f32::from_bits(*x) * y;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::{
        Codec, CodecError, Encoding, Metric, byte_sums, dot, half_sum, half_to_f32, l2, l2_within,
    };

    const ALL: [Encoding; 6] = [
        Encoding::F32,
        Encoding::F16,
        Encoding::Bf16,
        Encoding::I8,
        Encoding::U8,
        Encoding::Binary,
    ];

    fn vector(dims: usize, seed: u32) -> Vec<f32> {
        (0..dims)
            .map(|i| (((i as u32).wrapping_mul(2654435761u32) ^ seed) % 2001) as f32 / 1000.0 - 1.0)
            .collect()
    }

    #[test]
    fn a_scan_in_parts_ends_at_the_distance() {
        for encoding in [Encoding::F32, Encoding::F16, Encoding::Bf16] {
            for dims in [1usize, 7, 127, 128, 129, 255, 300, 1536] {
                let c = Codec {
                    encoding,
                    metric: Metric::L2,
                    dims: dims as u32,
                };
                let w = c.encode(&vector(dims, 3)).expect("encode");
                let q = c.query(&vector(dims, 5)).expect("query");
                let part = c.scan_part_words().expect("an L2 scan");
                let mut lanes = [0f32; 8];
                let mut last = 0f32;
                for (i, chunk) in w.chunks(part).enumerate() {
                    let sum = c.scan_l2(&mut lanes, chunk, i * part, &q);
                    assert!(sum >= last, "{encoding:?} {dims}: the running sum shrank");
                    last = sum;
                }
                assert_eq!(
                    last.to_bits(),
                    c.distance(&w, &q).to_bits(),
                    "{encoding:?} {dims}"
                );
            }
        }
    }

    #[test]
    fn halves_convert_as_half_does() {
        for h in 0..=u16::MAX {
            let f16 = half::f16::from_bits(h);
            if !f16.is_nan() {
                assert_eq!(
                    half_to_f32::<false>(h as u32).to_bits(),
                    f16.to_f32().to_bits(),
                    "{h:#x}"
                );
            }
            let bf16 = half::bf16::from_bits(h);
            if !bf16.is_nan() {
                assert_eq!(
                    half_to_f32::<true>(h as u32).to_bits(),
                    bf16.to_f32().to_bits(),
                    "{h:#x}"
                );
            }
        }
    }

    #[test]
    fn half_sums_match_a_plain_sum() {
        for encoding in [Encoding::F16, Encoding::Bf16] {
            for dims in [3usize, 8, 9, 40, 300] {
                let c = Codec {
                    encoding,
                    metric: Metric::L2,
                    dims: dims as u32,
                };
                let w = c.encode(&vector(dims, 7)).expect("encode");
                let x = c.decode(&w);
                let q = vector(dims, 11);
                let bf = encoding == Encoding::Bf16;
                let l2_ref: f64 = x
                    .iter()
                    .zip(&q)
                    .map(|(a, b)| ((a - b) as f64).powi(2))
                    .sum();
                let dot_ref: f64 = x.iter().zip(&q).map(|(a, b)| *a as f64 * *b as f64).sum();
                let (l2_got, dot_got) = if bf {
                    (
                        half_sum::<true, false>(&w, &q),
                        half_sum::<true, true>(&w, &q),
                    )
                } else {
                    (
                        half_sum::<false, false>(&w, &q),
                        half_sum::<false, true>(&w, &q),
                    )
                };
                assert!(
                    (l2_got as f64 - l2_ref).abs() <= 1e-4 * (1.0 + l2_ref),
                    "{encoding:?} {dims}"
                );
                assert!(
                    (dot_got as f64 - dot_ref).abs() <= 1e-4 * (1.0 + dot_ref.abs()),
                    "{encoding:?} {dims}"
                );
            }
        }
    }

    #[test]
    fn byte_sums_match_a_plain_sum() {
        for dims in [3usize, 16, 17, 40, 300] {
            let w: Vec<u32> = (0..dims.div_ceil(4) as u32)
                .map(|i| i.wrapping_mul(2654435761) ^ 0x80ff_017f)
                .collect();
            let q = vector(dims, dims as u32);
            for signed in [true, false] {
                let b = |i: usize| -> i64 {
                    let x = (w[i / 4] >> (8 * (i % 4))) as u8;
                    if signed {
                        x as i8 as i64
                    } else {
                        x as i64 - 128
                    }
                };
                let dot: f64 = (0..dims).map(|i| b(i) as f64 * q[i] as f64).sum();
                let sq: i64 = (0..dims).map(|i| b(i) * b(i)).sum();
                let (got, got_sq) = if signed {
                    byte_sums::<true, true>(&w, &q)
                } else {
                    byte_sums::<false, true>(&w, &q)
                };
                assert!(
                    (got as f64 - dot).abs() <= 1e-3 * (1.0 + dot.abs()),
                    "dims {dims}"
                );
                assert_eq!(got_sq, sq as u64, "dims {dims}");
                let (dot_only, _) = if signed {
                    byte_sums::<true, false>(&w, &q)
                } else {
                    byte_sums::<false, false>(&w, &q)
                };
                assert_eq!(dot_only, got);
            }
        }
    }

    #[test]
    fn l2_within_stops_past_the_bound() {
        let a: Vec<f32> = (0..300).map(|i| i as f32 / 100.0).collect();
        let b = vec![0.0f32; 300];
        let full = l2(&a, &b);
        let d = l2_within(&a, &b, f32::INFINITY).expect("unbounded");
        assert_eq!(d, full);
        assert_eq!(l2_within(&a, &b, d), Some(d));
        assert_eq!(l2_within(&a, &b, full * 0.5), None);
    }

    #[test]
    fn round_trips_within_the_encoding_error() {
        for dims in [1usize, 7, 33, 128] {
            let v = vector(dims, 17);
            let scale = v.iter().fold(0f32, |s, x| s.max(x.abs()));
            for enc in ALL {
                let c = Codec {
                    encoding: enc,
                    metric: Metric::L2,
                    dims: dims as u32,
                };
                let w = c.encode(&v).unwrap();
                assert_eq!(w.len() as u64, c.payload_words());
                let back = c.decode(&w);
                for (x, y) in v.iter().zip(&back) {
                    let tol = match enc {
                        Encoding::F32 => 0.0,
                        Encoding::F16 => 1e-3,
                        Encoding::Bf16 => 1e-2,
                        Encoding::I8 | Encoding::U8 => scale / 127.0,
                        Encoding::Binary => {
                            assert_eq!(*y, if *x >= 0.0 { 1.0 } else { -1.0 });
                            continue;
                        }
                    };
                    assert!((x - y).abs() <= tol, "{enc:?}: {x} vs {y}");
                }
                // Encoding is deterministic.
                assert_eq!(c.encode(&v).unwrap(), w);
            }
        }
    }

    #[test]
    fn distances_follow_the_decoded_vectors() {
        let dims = 45;
        let (a, b) = (vector(dims, 3), vector(dims, 99));
        for enc in ALL {
            for metric in [Metric::L2, Metric::Cosine] {
                let c = Codec {
                    encoding: enc,
                    metric,
                    dims: dims as u32,
                };
                let w = c.encode(&a).unwrap();
                let q = c.query(&b).unwrap();
                let got = c.distance(&w, &q);
                let stored = c.decode(&w);
                let want = match (enc, metric) {
                    (Encoding::Binary, Metric::Cosine) => 1.0 - dot(&stored, &q.v) / dims as f32,
                    (_, Metric::L2) => l2(&stored, &q.v),
                    (_, Metric::Cosine) => 1.0 - dot(&stored, &q.v),
                };
                assert!(
                    (got - want).abs() < 1e-4 * want.abs().max(1.0),
                    "{enc:?} {metric:?}: {got} vs {want}"
                );
            }
        }
    }

    #[test]
    fn refuses_bad_vectors() {
        let c = Codec {
            encoding: Encoding::F32,
            metric: Metric::Cosine,
            dims: 3,
        };
        assert_eq!(c.encode(&[1.0, 2.0]), Err(CodecError::Dims));
        assert_eq!(c.encode(&[1.0, f32::NAN, 0.0]), Err(CodecError::NotFinite));
        assert_eq!(c.encode(&[0.0; 3]), Err(CodecError::ZeroNorm));
        let w = c.encode(&[3.0, 0.0, 4.0]).unwrap();
        assert_eq!(c.decode(&w), vec![0.6, 0.0, 0.8]);
    }
}
