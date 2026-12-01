//! The async-free core of the Gleaph vector canister.
//!
//! Everything here is plain Rust that Verus checks: `cargo verus verify -p gleaph-vector-core`
//! with the pinned stack (`scripts/verus-0.2026.10.18`). The canister crate owns Candid, timers,
//! and inter-canister calls; it calls into this crate for every state change.
#![allow(unused_imports)]

pub mod ann;
pub mod blocks;
pub mod bucket;
pub mod clock;
pub mod codec;
pub mod index;
pub mod mem;
pub mod partition;
pub mod rows;
pub mod stable;
pub mod subject_bucket;
pub mod subject_table;
pub mod table_spec;
