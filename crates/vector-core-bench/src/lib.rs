//! canbench benchmarks for the vector core on real stable memory.
//!
//! Each benchmark builds its fixture through the public API on a fresh canister (canbench runs
//! every benchmark on clean state) and measures one operation. Fixtures mirror the vector
//! canister's benches where a comparison is meaningful: 1,024 rows at d128 for writes, 4,096
//! clustered rows at d1536 for search.

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use canbench_rs::{BenchResult, bench, bench_fn};
use gleaph_vector_core::ann::Ann;
use gleaph_vector_core::blocks::Blocks;
use gleaph_vector_core::bucket::{Key, Val};
use gleaph_vector_core::codec::{Codec, Encoding, Metric};
use gleaph_vector_core::index::Outcome;
use gleaph_vector_core::stable::StableWords;
use gleaph_vector_core::subject_table::SubjectTable;
use std::hint::black_box;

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

/// `n` points around `clusters` centres spread `20` apart per axis.
fn clustered(n: usize, dims: usize, clusters: usize) -> Vec<Vec<f32>> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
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

struct Fixture {
    m: StableWords,
    blocks: Blocks,
    ann: Ann,
    points: Vec<Vec<f32>>,
}

/// An `F32`/L2 index of `dims`-dim vectors holding `n` clustered rows, splitting at `split_at`.
fn fixture(dims: usize, n: usize, clusters: usize, rows: u64, maxb: u64, split_at: u64) -> Fixture {
    fixture_with(
        Encoding::F32,
        Metric::L2,
        dims,
        n,
        clusters,
        rows,
        maxb,
        split_at,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the fixture takes each measured parameter separately"
)]
fn fixture_with(
    encoding: Encoding,
    metric: Metric,
    dims: usize,
    n: usize,
    clusters: usize,
    rows: u64,
    maxb: u64,
    split_at: u64,
) -> Fixture {
    let mut m = StableWords::open();
    let mut blocks = Blocks::format(&mut m).expect("format");
    let codec = Codec {
        encoding,
        metric,
        dims: dims as u32,
    };
    let mut ann = Ann::create(&mut blocks, &mut m, codec, rows, maxb, split_at).expect("create");
    let points = clustered(n, dims, clusters);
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
    // Split every oversized partition, as the canister's maintenance would.
    loop {
        let over = ann.oversized(&blocks, &m);
        if over.is_empty() {
            break;
        }
        for p in over {
            ann.split(&mut blocks, &mut m, p);
        }
    }
    Fixture {
        m,
        blocks,
        ann,
        points,
    }
}

/// d128: 125 rows per segment (a full block with three-word keys), splits at 256 rows.
fn fixture_d128() -> Fixture {
    fixture(128, 1024, 16, 125, 4, 256)
}

/// d1536: 10 rows per segment, splits at 128 rows.
fn fixture_d1536() -> Fixture {
    fixture(1536, 4096, 64, 10, 16, 128)
}

#[bench(raw)]
fn core_upsert_new_d128() -> BenchResult {
    let mut f = fixture_d128();
    let v = f.points[3].iter().map(|x| x + 0.25).collect::<Vec<f32>>();
    bench_fn(|| {
        let key = Key {
            shard: 0,
            vertex: 1_000_000,
            passage: 0,
        };
        let _ = black_box(f.ann.upsert(&mut f.blocks, &mut f.m, key, 2, black_box(&v)));
    })
}

#[bench(raw)]
fn core_upsert_replace_d128() -> BenchResult {
    let mut f = fixture_d128();
    let v = f.points[3].iter().map(|x| x + 0.25).collect::<Vec<f32>>();
    bench_fn(|| {
        let key = Key {
            shard: 0,
            vertex: 3,
            passage: 0,
        };
        let _ = black_box(f.ann.upsert(&mut f.blocks, &mut f.m, key, 2, black_box(&v)));
    })
}

#[bench(raw)]
fn core_upsert_new_d1536() -> BenchResult {
    let mut f = fixture_d1536();
    let v = f.points[3].iter().map(|x| x + 0.25).collect::<Vec<f32>>();
    bench_fn(|| {
        let key = Key {
            shard: 0,
            vertex: 1_000_000,
            passage: 0,
        };
        let _ = black_box(f.ann.upsert(&mut f.blocks, &mut f.m, key, 2, black_box(&v)));
    })
}

#[bench(raw)]
fn core_relocate_d1536() -> BenchResult {
    let mut f = fixture(1536, 100, 2, 10, 16, 128);
    let to = gleaph_vector_core::index::Index::add_partition(
        &mut f.blocks,
        &mut f.m,
        f.ann.ix,
        f.ann.ig,
    )
    .expect("partition");
    bench_fn(|| {
        black_box(gleaph_vector_core::index::Index::relocate(
            &mut f.blocks,
            &mut f.m,
            f.ann.ix,
            f.ann.ig,
            0,
            5,
            to,
        ));
    })
}

#[bench(raw)]
fn core_remove_d128() -> BenchResult {
    let mut f = fixture_d128();
    bench_fn(|| {
        let key = Key {
            shard: 0,
            vertex: 0,
            passage: 0,
        };
        black_box(f.ann.remove(&mut f.blocks, &mut f.m, key, 2));
    })
}

#[bench(raw)]
fn core_table_get_d128() -> BenchResult {
    let f = fixture_d128();
    bench_fn(|| {
        let key = Key {
            shard: 0,
            vertex: 517,
            passage: 0,
        };
        black_box(SubjectTable::get(
            &f.blocks,
            &f.m,
            f.ann.ix.d,
            black_box(key),
        ));
    })
}

#[bench(raw)]
fn core_table_insert_d128() -> BenchResult {
    let mut f = fixture_d128();
    bench_fn(|| {
        let key = Key {
            shard: 7,
            vertex: 7,
            passage: 0,
        };
        let val = Val {
            stamp: 1,
            part: 0,
            slot: 0,
        };
        black_box(SubjectTable::insert(
            &mut f.blocks,
            &mut f.m,
            f.ann.ix.d,
            key,
            val,
        ));
    })
}

#[bench(raw)]
fn core_split_d1536() -> BenchResult {
    let mut f = fixture(1536, 127, 2, 10, 16, 128);
    bench_fn(|| {
        black_box(f.ann.split(&mut f.blocks, &mut f.m, 0));
    })
}

fn search_bench(nprobe: usize) -> BenchResult {
    search_bench_on(fixture_d1536(), nprobe)
}

fn search_bench_on(f: Fixture, nprobe: usize) -> BenchResult {
    let query = f.points[0].iter().map(|x| x + 0.1).collect::<Vec<f32>>();
    bench_fn(|| {
        let _ = black_box(f.ann.search(&f.blocks, &f.m, black_box(&query), 10, nprobe));
    })
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe1() -> BenchResult {
    search_bench(1)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4() -> BenchResult {
    search_bench(4)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4_i8_cosine() -> BenchResult {
    let f = fixture_with(Encoding::I8, Metric::Cosine, 1536, 4096, 64, 10, 16, 128);
    search_bench_on(f, 4)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4_binary() -> BenchResult {
    let f = fixture_with(Encoding::Binary, Metric::L2, 1536, 4096, 64, 10, 16, 128);
    search_bench_on(f, 4)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4_cosine() -> BenchResult {
    let f = fixture_with(Encoding::F32, Metric::Cosine, 1536, 4096, 64, 10, 16, 128);
    search_bench_on(f, 4)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4_f16() -> BenchResult {
    let f = fixture_with(Encoding::F16, Metric::L2, 1536, 4096, 64, 10, 16, 128);
    search_bench_on(f, 4)
}

#[bench(raw)]
fn core_search_d1536_n4096_nprobe4_bf16_cosine() -> BenchResult {
    let f = fixture_with(Encoding::Bf16, Metric::Cosine, 1536, 4096, 64, 10, 16, 128);
    search_bench_on(f, 4)
}

/// d384 cosine (a multilingual-e5-small or bekko vector), 20,000 rows split at the canister's
/// 4,000 and probed at [`Ann::probes`]: every partition, so instructions / 20,000 is the cost of
/// scoring one row. Points spread over 2,000 loose clusters so early abandon rarely helps.
fn search_d384_n20000(encoding: Encoding) -> BenchResult {
    let codec = Codec {
        encoding,
        metric: Metric::Cosine,
        dims: 384,
    };
    let (rows, maxb) = Ann::geometry(codec, 4000).expect("geometry");
    let f = fixture_with(
        encoding,
        Metric::Cosine,
        384,
        20_000,
        2000,
        rows,
        maxb,
        4000,
    );
    let nprobe = f.ann.probes();
    search_bench_on(f, nprobe)
}

#[bench(raw)]
fn core_search_d384_n20000_probes_cosine() -> BenchResult {
    search_d384_n20000(Encoding::F32)
}

#[bench(raw)]
fn core_search_d384_n20000_probes_i8_cosine() -> BenchResult {
    search_d384_n20000(Encoding::I8)
}

/// The same 20,000 i8 cosine rows as 1,000 vertices of 20 passages each (ADR 0152): a search
/// keeps one place per vertex.
#[bench(raw)]
fn core_search_d384_v1000x20_passages_i8_cosine() -> BenchResult {
    let codec = Codec {
        encoding: Encoding::I8,
        metric: Metric::Cosine,
        dims: 384,
    };
    let (rows, maxb) = Ann::geometry(codec, 4000).expect("geometry");
    let mut m = StableWords::open();
    let mut blocks = Blocks::format(&mut m).expect("format");
    let mut ann = Ann::create(&mut blocks, &mut m, codec, rows, maxb, 4000).expect("create");
    let points = clustered(20_000, 384, 2000);
    for (vertex, passages) in (0u32..).zip(points.chunks(20)) {
        let passages: Vec<&[f32]> = passages.iter().map(Vec::as_slice).collect();
        let key = Key {
            shard: 0,
            vertex,
            passage: 0,
        };
        assert_eq!(
            ann.upsert_passages(&mut blocks, &mut m, key, 1, &passages),
            Ok(Outcome::Applied)
        );
    }
    loop {
        let over = ann.oversized(&blocks, &m);
        if over.is_empty() {
            break;
        }
        for p in over {
            ann.split(&mut blocks, &mut m, p);
        }
    }
    let nprobe = ann.probes();
    search_bench_on(
        Fixture {
            m,
            blocks,
            ann,
            points,
        },
        nprobe,
    )
}

/// Replacing one vertex's 21 passages (a 9,000-token document) with 21 new ones.
#[bench(raw)]
fn core_upsert_passages_d384_21_i8_cosine() -> BenchResult {
    let codec = Codec {
        encoding: Encoding::I8,
        metric: Metric::Cosine,
        dims: 384,
    };
    let (rows, maxb) = Ann::geometry(codec, 4000).expect("geometry");
    let mut m = StableWords::open();
    let mut blocks = Blocks::format(&mut m).expect("format");
    let mut ann = Ann::create(&mut blocks, &mut m, codec, rows, maxb, 4000).expect("create");
    let points = clustered(42, 384, 4);
    let key = Key {
        shard: 0,
        vertex: 7,
        passage: 0,
    };
    let first: Vec<&[f32]> = points[..21].iter().map(Vec::as_slice).collect();
    let second: Vec<&[f32]> = points[21..].iter().map(Vec::as_slice).collect();
    assert_eq!(
        ann.upsert_passages(&mut blocks, &mut m, key, 1, &first),
        Ok(Outcome::Applied)
    );
    bench_fn(|| {
        black_box(ann.upsert_passages(&mut blocks, &mut m, key, 2, &second)).expect("upsert");
    })
}

/// One collection step over a bucket full of deleted clocks, all collectable.
#[bench(raw)]
fn core_collect_step_full_bucket() -> BenchResult {
    let mut f = fixture_d128();
    for i in 0..1024u32 {
        let key = Key {
            shard: 0,
            vertex: i,
            passage: 0,
        };
        f.ann.remove(&mut f.blocks, &mut f.m, key, 2);
    }
    bench_fn(|| {
        black_box(f.ann.collect_step(&mut f.blocks, &mut f.m, 0, |_| 2));
    })
}
