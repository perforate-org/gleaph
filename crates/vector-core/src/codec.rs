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
            Encoding::F16 => {
                for (i, o) in out[..d].iter_mut().enumerate() {
                    *o = f16::from_bits((w[i / 2] >> (16 * (i % 2))) as u16).to_f32();
                }
            }
            Encoding::Bf16 => {
                for (i, o) in out[..d].iter_mut().enumerate() {
                    *o = bf16::from_bits((w[i / 2] >> (16 * (i % 2))) as u16).to_f32();
                }
            }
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

    /// The distance from a stored payload to `q`. `scratch` holds `dims` components.
    pub fn distance(&self, w: &[u32], q: &Query, scratch: &mut [f32]) -> f32 {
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
            (Encoding::I8 | Encoding::U8, metric) => {
                // With x = k * b: dot = k * sum(b q), and l2 = k^2 sum(b^2) - 2 dot + |q|^2.
                let k = f32::from_bits(w[0]) / 127.0;
                let (bq, bb) = if self.encoding == Encoding::I8 {
                    byte_sums::<true>(&w[1..], &q.v)
                } else {
                    byte_sums::<false>(&w[1..], &q.v)
                };
                match metric {
                    Metric::L2 => (k * k * bb - 2.0 * k * bq + q.sq).max(0.0),
                    Metric::Cosine => 1.0 - k * bq,
                }
            }
            (_, metric) => {
                self.decode_into(w, scratch);
                let s = &scratch[..self.dims as usize];
                match metric {
                    Metric::L2 => l2(s, &q.v),
                    Metric::Cosine => 1.0 - dot(s, &q.v),
                }
            }
        }
    }
}

/// `(sum(b_i q_i), sum(b_i^2))` over the bytes packed four to a word (lowest first), read as
/// `i8` when `SIGNED`, else as `u8 - 128`; eight accumulators, as in [`l2`].
fn byte_sums<const SIGNED: bool>(w: &[u32], q: &[f32]) -> (f32, f32) {
    let byte = |x: u32, i: usize| -> f32 {
        let b = (x >> (8 * i)) as u8;
        if SIGNED {
            b as i8 as f32
        } else {
            b as f32 - 128.0
        }
    };
    let (mut bq, mut bb) = ([0f32; 8], [0f32; 8]);
    let (wh, _) = w.as_chunks::<2>();
    let (qh, _) = q.as_chunks::<8>();
    let n = wh.len().min(qh.len());
    for (x, y) in wh[..n].iter().zip(&qh[..n]) {
        for i in 0..8 {
            let b = byte(x[i / 4], i % 4);
            bq[i] += b * y[i];
            bb[i] += b * b;
        }
    }
    let (mut sq, mut sb): (f32, f32) = (bq.iter().sum(), bb.iter().sum());
    for (i, y) in q.iter().enumerate().skip(n * 8) {
        let b = byte(w[i / 4], i % 4);
        sq += b * y;
        sb += b * b;
    }
    (sq, sb)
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
    use super::{Codec, CodecError, Encoding, Metric, dot, l2, l2_within};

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
        let mut scratch = vec![0f32; dims];
        for enc in ALL {
            for metric in [Metric::L2, Metric::Cosine] {
                let c = Codec {
                    encoding: enc,
                    metric,
                    dims: dims as u32,
                };
                let w = c.encode(&a).unwrap();
                let q = c.query(&b).unwrap();
                let got = c.distance(&w, &q, &mut scratch);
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
