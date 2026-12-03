//! Builds the stable-memory image the benchmarks read (see the crate documentation).
//!
//! ```sh
//! cargo run --release -p gleaph-morph-dict-bench --example stable_memory -- \
//!     --ipadic DIR --ko-dic DIR --thai DIR --corpora DIR --out FILE
//! ```

#![expect(
    clippy::expect_used,
    reason = "a host tool that stops on the first missing input"
)]

#[expect(dead_code, reason = "the canister's half of the layout")]
#[path = "../src/layout.rs"]
mod layout;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// MIRACL documents per short batch.
const SHORT_DOCUMENTS: usize = 100;
/// MLDR documents per long batch.
const LONG_DOCUMENTS: usize = 3;

/// The morph-dict container of the compiled dictionary in `dir`.
fn container(dir: &Path) -> Vec<u8> {
    let images: Vec<(&str, Vec<u8>)> = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"]
        .into_iter()
        .map(|name| {
            let path = dir.join(name);
            let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            (name, bytes)
        })
        .collect();
    morph_dict::container::build(&images).expect("the dictionary packs")
}

/// The first `count` documents of a BEIR-style `corpus.jsonl`: title, newline, text.
fn corpus(path: &Path, count: usize) -> Vec<u8> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let documents: Vec<String> = text
        .lines()
        .take(count)
        .map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
            let field = |name: &str| {
                row.get(name)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
            };
            format!("{}\n{}", field("title"), field("text"))
        })
        .collect();
    layout::texts(&documents).expect("the documents encode")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags: HashMap<&str, PathBuf> = args
        .chunks(2)
        .filter_map(|pair| match pair {
            [flag, value] => Some((flag.as_str(), PathBuf::from(value))),
            _ => None,
        })
        .collect();
    let flag = |name: &str| {
        flags
            .get(name)
            .unwrap_or_else(|| panic!("missing {name} (see the crate documentation)"))
    };
    let corpora = flag("--corpora");
    let text = |name: &'static str, count| {
        (
            name,
            corpus(
                &corpora
                    .join(name.trim_start_matches("text/"))
                    .join("corpus.jsonl"),
                count,
            ),
        )
    };
    let sections = vec![
        ("dict/ipadic", container(flag("--ipadic"))),
        ("dict/ko-dic", container(flag("--ko-dic"))),
        ("dict/thai", container(flag("--thai"))),
        text("text/miracl-ja", SHORT_DOCUMENTS),
        text("text/mldr-ja", LONG_DOCUMENTS),
        text("text/miracl-ko", SHORT_DOCUMENTS),
        text("text/mldr-ko", LONG_DOCUMENTS),
        text("text/miracl-th", SHORT_DOCUMENTS),
        text("text/mldr-th", LONG_DOCUMENTS),
    ];
    let image = layout::build(&sections).expect("the image fits its directory");
    let out = flag("--out");
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).expect("the output directory");
    }
    std::fs::write(out, &image).expect("the image is written");
    println!("{} bytes -> {}", image.len(), out.display());
}
