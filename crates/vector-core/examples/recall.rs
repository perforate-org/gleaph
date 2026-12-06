//! Recall and speed of the vector index on real embeddings, against an exact scan.
//!
//! ```sh
//! cargo run --release -p gleaph-vector-core --example recall -- \
//!     --base corpus.fbin --queries queries.fbin [--n 100000,1000000] [--k 10] \
//!     [--nprobe 1,2,4,8,16,32,64] [--encodings f32,f16,bf16,i8,binary] [--split-at 4000] \
//!     [--metric cosine|l2] [--threads 8]
//! ```
//!
//! `.fbin` is the big-ann-benchmarks layout: `u32` count, `u32` dims, then row-major `f32`.
//! For each corpus size (a prefix of `--base`), the example inserts the rows in order through
//! [`Ann::upsert`], runs the canister's maintenance split after every 1,000 upserts, and then
//! reports, per encoding and `nprobe`, recall@k against an exact `f32` scan of the same prefix,
//! the mean query time, the partition count and the mean number of rows a query scores.
//! Output is tab-separated, one row per (n, encoding, nprobe).

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::float_arithmetic,
    clippy::arithmetic_side_effects,
    reason = "a measuring tool: inputs are trusted files and a failure should stop the run"
)]

use gleaph_vector_core::ann::Ann;
use gleaph_vector_core::blocks::Blocks;
use gleaph_vector_core::bucket::Key;
use gleaph_vector_core::codec::{Codec, Encoding, Metric};
use gleaph_vector_core::mem::VecMem;
use std::collections::HashSet;
use std::time::Instant;

struct Args {
    base: String,
    queries: String,
    sizes: Vec<usize>,
    k: usize,
    nprobe: Vec<usize>,
    encodings: Vec<(String, Encoding)>,
    split_at: u64,
    metric: Metric,
    threads: usize,
}

fn list<T: std::str::FromStr>(s: &str) -> Vec<T> {
    s.split(',')
        .map(|x| x.parse().ok().expect("number"))
        .collect()
}

fn encoding(name: &str) -> Encoding {
    match name {
        "f32" => Encoding::F32,
        "f16" => Encoding::F16,
        "bf16" => Encoding::Bf16,
        "i8" => Encoding::I8,
        "u8" => Encoding::U8,
        "binary" => Encoding::Binary,
        other => panic!("unknown encoding {other}"),
    }
}

fn parse() -> Args {
    let mut args = Args {
        base: String::new(),
        queries: String::new(),
        sizes: Vec::new(),
        k: 10,
        nprobe: vec![1, 2, 4, 8, 16, 32, 64],
        encodings: vec![("f32".to_owned(), Encoding::F32)],
        split_at: 4000,
        metric: Metric::Cosine,
        threads: std::thread::available_parallelism().map_or(4, std::num::NonZero::get),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().expect("flag value");
        match flag.as_str() {
            "--base" => args.base = value,
            "--queries" => args.queries = value,
            "--n" => args.sizes = list(&value),
            "--k" => args.k = value.parse().expect("k"),
            "--nprobe" => args.nprobe = list(&value),
            "--encodings" => {
                args.encodings = value
                    .split(',')
                    .map(|e| (e.to_owned(), encoding(e)))
                    .collect();
            }
            "--split-at" => args.split_at = value.parse().expect("split-at"),
            "--metric" => {
                args.metric = match value.as_str() {
                    "cosine" => Metric::Cosine,
                    "l2" => Metric::L2,
                    other => panic!("unknown metric {other}"),
                };
            }
            "--threads" => args.threads = value.parse().expect("threads"),
            other => panic!("unknown flag {other}"),
        }
    }
    args
}

/// Reads an `.fbin` file: (dims, rows).
fn read_fbin(path: &str) -> (usize, Vec<Vec<f32>>) {
    let bytes = std::fs::read(path).expect("read fbin");
    let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    let n = word(0) as usize;
    let d = word(4) as usize;
    let rows = (0..n)
        .map(|r| {
            (0..d)
                .map(|c| f32::from_bits(word(8 + 4 * (r * d + c))))
                .collect()
        })
        .collect();
    (d, rows)
}

fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v {
            *x /= norm;
        }
    }
}

/// Exact top `k` row indexes of `base` for each query, by the metric's order.
fn exact(
    base: &[Vec<f32>],
    queries: &[Vec<f32>],
    k: usize,
    metric: Metric,
    threads: usize,
) -> Vec<Vec<usize>> {
    let score = |q: &[f32], v: &[f32]| -> f32 {
        match metric {
            // Rows and queries are normalized up front, so larger dot = nearer.
            Metric::Cosine => -q.iter().zip(v).map(|(a, b)| a * b).sum::<f32>(),
            Metric::L2 => q.iter().zip(v).map(|(a, b)| (a - b) * (a - b)).sum::<f32>(),
        }
    };
    let chunk = queries.len().div_ceil(threads.max(1)).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .chunks(chunk)
            .map(|qs| {
                s.spawn(move || {
                    qs.iter()
                        .map(|q| {
                            let mut top: Vec<(f32, usize)> = Vec::with_capacity(k + 1);
                            for (i, v) in base.iter().enumerate() {
                                let d = score(q, v);
                                if top.len() < k || d < top[top.len() - 1].0 {
                                    let at = top.partition_point(|(x, _)| *x <= d);
                                    top.insert(at, (d, i));
                                    top.truncate(k);
                                }
                            }
                            top.into_iter().map(|(_, i)| i).collect()
                        })
                        .collect::<Vec<Vec<usize>>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("thread"))
            .collect()
    })
}

fn build(rows: &[Vec<f32>], codec: Codec, split_at: u64) -> (VecMem, Blocks, Ann) {
    let mut m = VecMem::new();
    let mut blocks = Blocks::format(&mut m).expect("format");
    let mut ann = Ann::create_for(&mut blocks, &mut m, codec, split_at).expect("create");
    let maintain = |ann: &mut Ann, blocks: &mut Blocks, m: &mut VecMem| loop {
        let over = ann.oversized(blocks, m);
        if over.is_empty() {
            break;
        }
        for p in over {
            ann.split(blocks, m, p);
        }
    };
    for (i, v) in rows.iter().enumerate() {
        let key = Key {
            shard: 0,
            vertex: i as u32,
            passage: 0,
        };
        ann.upsert(&mut blocks, &mut m, key, 1, v).expect("upsert");
        if (i + 1) % 1000 == 0 {
            maintain(&mut ann, &mut blocks, &mut m);
        }
    }
    maintain(&mut ann, &mut blocks, &mut m);
    (m, blocks, ann)
}

fn main() {
    let args = parse();
    let (d, mut base) = read_fbin(&args.base);
    let (qd, mut queries) = read_fbin(&args.queries);
    assert_eq!(d, qd, "base and queries differ in dims");
    if args.metric == Metric::Cosine {
        for v in &mut base {
            normalize(v);
        }
        for v in &mut queries {
            normalize(v);
        }
    }
    let sizes = if args.sizes.is_empty() {
        vec![base.len()]
    } else {
        args.sizes.clone()
    };
    println!(
        "n\tdims\tencoding\tsplit_at\tpartitions\tmean_partition\tnprobe\trecall@{}\tmean_us\tbuild_s",
        args.k
    );
    for n in sizes {
        let n = n.min(base.len());
        let prefix = &base[..n];
        let t = Instant::now();
        let truth = exact(prefix, &queries, args.k, args.metric, args.threads);
        eprintln!("n={n}: exact scan {:.1}s", t.elapsed().as_secs_f64());
        for (name, enc) in &args.encodings {
            let codec = Codec {
                encoding: *enc,
                metric: args.metric,
                dims: d as u32,
            };
            let t = Instant::now();
            let (m, blocks, ann) = build(prefix, codec, args.split_at);
            let build_s = t.elapsed().as_secs_f64();
            let sizes = ann.sizes(&blocks, &m);
            let parts = sizes.len();
            let mean_part = sizes.iter().sum::<u64>() as f64 / parts.max(1) as f64;
            for &nprobe in &args.nprobe {
                let t = Instant::now();
                let mut found = 0usize;
                for (q, want) in queries.iter().zip(&truth) {
                    let hits = ann.search(&blocks, &m, q, args.k, nprobe).expect("search");
                    let want: HashSet<usize> = want.iter().copied().collect();
                    found += hits
                        .iter()
                        .filter(|(key, _)| want.contains(&(key.vertex as usize)))
                        .count();
                }
                let us = t.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
                let recall = found as f64 / (queries.len() * args.k) as f64;
                println!(
                    "{n}\t{d}\t{name}\t{}\t{parts}\t{mean_part:.0}\t{nprobe}\t{recall:.4}\t{us:.0}\t{build_s:.1}",
                    args.split_at
                );
            }
        }
    }
}
