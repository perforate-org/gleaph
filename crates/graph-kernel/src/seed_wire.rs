//! The bytes of a [`SeedBindingsWire`] carried in `ExecutePlanArgs.seed_bindings_blob`.
//!
//! The Router encodes one per dispatched operation and the Graph decodes it before planning, so the
//! form is a compact one of this type alone rather than Candid: a Candid blob carries a type table
//! that both ends build and check on every message, which cost a single bound mutation target
//! about 240K instructions on each side (`bench_seed_wire_*`).
//!
//! Layout, every integer an unsigned LEB128 varint:
//!
//! ```text
//! seeds   = flags:u8 [entries] [rows] | 8 target | 16 walked | 32 merging
//!           flags: 1 entries, 2 rows, 4 complete_prefix_rows, 8 target, 16 walked, 32 merging
//! entries = count { str count{vertex} count{owner label slot} }
//! rows    = count { count{binding} count{str f64-le} }
//! target  = binding
//! walked  = the walk rows' Candid bytes, to the end of the blob
//! merging = 0 (matches only) | 1 count{row}, rows strictly ascending (creates unless)
//! binding = str vertex count{label}
//! str     = len utf-8
//! ```
//!
//! A relation sets only flags 1, 2 and 4; a mutation target sets flag 8 alone, so the two never
//! mix. An absent section is an empty one, so each value has one encoding. Decoding takes time linear
//! in the blob: every count is checked against the bytes left before anything is allocated, and
//! the blob must end with the last section.

use crate::plan_exec::{
    LocalEdgePosting, MergeShareV1, SeedBindingEntry, SeedBindingsWire, SeedFloat64Binding,
    SeedRelationWire, SeedRowWire, SeedVertexBinding,
};

const ENTRIES: u8 = 1;
const ROWS: u8 = 2;
const COMPLETE_PREFIX_ROWS: u8 = 4;
const TARGET: u8 = 8;
const WALKED: u8 = 16;
const MERGING: u8 = 32;

/// The `seed_bindings_blob` bytes of `seeds`.
#[must_use]
pub fn encode_seed_bindings(seeds: &SeedBindingsWire) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    match seeds {
        SeedBindingsWire::Relation(relation) => put_relation(&mut out, relation),
        SeedBindingsWire::MutationTarget(target) => {
            out.push(TARGET);
            put_binding(&mut out, target);
        }
        SeedBindingsWire::Walked(rows) => {
            out.push(WALKED);
            out.extend_from_slice(rows);
        }
        SeedBindingsWire::Merging(share) => {
            out.push(MERGING);
            match share {
                MergeShareV1::MatchesOnly => out.push(0),
                MergeShareV1::CreatesUnless(rows) => {
                    out.push(1);
                    put_len(&mut out, rows.len());
                    for &row in rows {
                        put_varint(&mut out, row.into());
                    }
                }
            }
        }
    }
    out
}

fn put_relation(out: &mut Vec<u8>, seeds: &SeedRelationWire) {
    let mut flags = 0;
    for (present, flag) in [
        (!seeds.entries.is_empty(), ENTRIES),
        (!seeds.rows.is_empty(), ROWS),
        (seeds.complete_prefix_rows, COMPLETE_PREFIX_ROWS),
    ] {
        if present {
            flags |= flag;
        }
    }
    out.push(flags);
    if !seeds.entries.is_empty() {
        put_len(out, seeds.entries.len());
        for entry in &seeds.entries {
            put_str(out, &entry.variable);
            put_len(out, entry.local_vertex_ids.len());
            for &vertex in &entry.local_vertex_ids {
                put_varint(out, vertex.into());
            }
            put_len(out, entry.local_edge_postings.len());
            for posting in &entry.local_edge_postings {
                put_varint(out, posting.owner_vertex_id.into());
                put_varint(out, posting.label_id.into());
                put_varint(out, posting.target.into());
                put_varint(out, posting.slot_index.into());
            }
        }
    }
    if !seeds.rows.is_empty() {
        put_len(out, seeds.rows.len());
        for row in &seeds.rows {
            put_len(out, row.vertex_bindings.len());
            for binding in &row.vertex_bindings {
                put_binding(out, binding);
            }
            put_len(out, row.float64_bindings.len());
            for binding in &row.float64_bindings {
                put_str(out, &binding.variable);
                out.extend_from_slice(&binding.value.to_le_bytes());
            }
        }
    }
}

/// The seeds of a `seed_bindings_blob`.
pub fn decode_seed_bindings(bytes: &[u8]) -> Result<SeedBindingsWire, String> {
    let mut reader = Reader { bytes, at: 0 };
    let seeds = reader.seeds().map_err(ToString::to_string)?;
    if reader.at != bytes.len() {
        return Err(format!(
            "seed bindings: {} trailing bytes",
            bytes.len() - reader.at
        ));
    }
    Ok(seeds)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_len(out: &mut Vec<u8>, len: usize) {
    put_varint(out, len as u64);
}

fn put_str(out: &mut Vec<u8>, text: &str) {
    put_len(out, text.len());
    out.extend_from_slice(text.as_bytes());
}

fn put_binding(out: &mut Vec<u8>, binding: &SeedVertexBinding) {
    put_str(out, &binding.variable);
    put_varint(out, binding.local_vertex_id.into());
    put_len(out, binding.required_vertex_label_ids.len());
    for &label in &binding.required_vertex_label_ids {
        put_varint(out, label.into());
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn seeds(&mut self) -> Result<SeedBindingsWire, &'static str> {
        let flags = self.byte()?;
        if flags == TARGET {
            return Ok(SeedBindingsWire::MutationTarget(self.binding()?));
        }
        if flags == WALKED {
            let rows = self.bytes.get(self.at..).unwrap_or_default().to_vec();
            self.at = self.bytes.len();
            return Ok(SeedBindingsWire::Walked(rows));
        }
        if flags == MERGING {
            return Ok(SeedBindingsWire::Merging(match self.byte()? {
                0 => MergeShareV1::MatchesOnly,
                1 => {
                    let rows = self.list(Reader::u32)?;
                    if !rows.iter().zip(rows.iter().skip(1)).all(|(a, b)| a < b) {
                        return Err("seed bindings: merge rows not strictly ascending");
                    }
                    MergeShareV1::CreatesUnless(rows)
                }
                _ => return Err("seed bindings: unknown merge share"),
            }));
        }
        if flags & !(ENTRIES | ROWS | COMPLETE_PREFIX_ROWS) != 0 {
            return Err("seed bindings: unknown flags, or a target mixed with a relation");
        }
        let mut entries = Vec::new();
        if flags & ENTRIES != 0 {
            entries = self.nonempty_list(|reader| {
                Ok(SeedBindingEntry {
                    variable: reader.string()?,
                    local_vertex_ids: reader.list(Reader::u32)?,
                    local_edge_postings: reader.list(|reader| {
                        Ok(LocalEdgePosting {
                            owner_vertex_id: reader.u32()?,
                            label_id: reader.u16()?,
                            target: reader.u32()?,
                            slot_index: reader.u32()?,
                        })
                    })?,
                })
            })?;
        }
        let mut rows = Vec::new();
        if flags & ROWS != 0 {
            rows = self.nonempty_list(|reader| {
                Ok(SeedRowWire {
                    vertex_bindings: reader.list(Reader::binding)?,
                    float64_bindings: reader.list(|reader| {
                        Ok(SeedFloat64Binding {
                            variable: reader.string()?,
                            value: f64::from_le_bytes(reader.take(8)?.try_into().expect("8")),
                        })
                    })?,
                })
            })?;
        }
        Ok(SeedBindingsWire::Relation(SeedRelationWire {
            entries,
            rows,
            complete_prefix_rows: flags & COMPLETE_PREFIX_ROWS != 0,
        }))
    }

    fn binding(&mut self) -> Result<SeedVertexBinding, &'static str> {
        Ok(SeedVertexBinding {
            variable: self.string()?,
            local_vertex_id: self.u32()?,
            required_vertex_label_ids: self.list(Reader::u16)?,
        })
    }

    fn byte(&mut self) -> Result<u8, &'static str> {
        let byte = *self.bytes.get(self.at).ok_or("seed bindings: truncated")?;
        self.at += 1;
        Ok(byte)
    }

    fn take(&mut self, len: usize) -> Result<&[u8], &'static str> {
        if len > self.bytes.len() - self.at {
            return Err("seed bindings: truncated");
        }
        let taken = &self.bytes[self.at..self.at + len];
        self.at += len;
        Ok(taken)
    }

    fn varint(&mut self) -> Result<u64, &'static str> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7f);
            if shift == 63 && bits > 1 {
                return Err("seed bindings: varint overflow");
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                if byte == 0 && shift != 0 {
                    return Err("seed bindings: overlong varint");
                }
                return Ok(value);
            }
        }
        Err("seed bindings: varint overflow")
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        u32::try_from(self.varint()?).map_err(|_| "seed bindings: u32 out of range")
    }

    fn u16(&mut self) -> Result<u16, &'static str> {
        u16::try_from(self.varint()?).map_err(|_| "seed bindings: u16 out of range")
    }

    /// A count of items each at least one byte long, so no count can exceed the bytes left.
    fn len(&mut self) -> Result<usize, &'static str> {
        let len = self.varint()?;
        if len > (self.bytes.len() - self.at) as u64 {
            return Err("seed bindings: count past the end");
        }
        Ok(len as usize)
    }

    fn string(&mut self) -> Result<String, &'static str> {
        let len = self.len()?;
        let text = std::str::from_utf8(self.take(len)?).map_err(|_| "seed bindings: not utf-8")?;
        Ok(text.to_owned())
    }

    fn list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, &'static str>,
    ) -> Result<Vec<T>, &'static str> {
        let len = self.len()?;
        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            items.push(item(self)?);
        }
        Ok(items)
    }

    /// A section its flag marks present, which therefore holds at least one item.
    fn nonempty_list<T>(
        &mut self,
        item: impl FnMut(&mut Self) -> Result<T, &'static str>,
    ) -> Result<Vec<T>, &'static str> {
        let items = self.list(item)?;
        if items.is_empty() {
            return Err("seed bindings: empty flagged section");
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SeedBindingsWire {
        SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![SeedBindingEntry {
                variable: "u".into(),
                local_vertex_ids: vec![0, 127, 128, u32::MAX],
                local_edge_postings: vec![LocalEdgePosting {
                    owner_vertex_id: 9,
                    label_id: u16::MAX,
                    target: 8,
                    slot_index: 300,
                }],
            }],
            rows: vec![SeedRowWire {
                vertex_bindings: vec![SeedVertexBinding {
                    variable: "doc".into(),
                    local_vertex_id: 77,
                    required_vertex_label_ids: vec![1, 2],
                }],
                float64_bindings: vec![SeedFloat64Binding {
                    variable: "score".into(),
                    value: -0.25,
                }],
            }],
            complete_prefix_rows: true,
        })
    }

    fn target() -> SeedBindingsWire {
        SeedBindingsWire::MutationTarget(SeedVertexBinding {
            variable: "v".into(),
            local_vertex_id: 4_096,
            required_vertex_label_ids: Vec::new(),
        })
    }

    #[test]
    fn round_trips() {
        let empty = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: Vec::new(),
            complete_prefix_rows: false,
        });
        let walked = SeedBindingsWire::Walked(vec![1, 2, 3]);
        let matches_only = SeedBindingsWire::Merging(MergeShareV1::MatchesOnly);
        let creates = SeedBindingsWire::Merging(MergeShareV1::CreatesUnless(vec![0, 2, 300]));
        let creates_all = SeedBindingsWire::Merging(MergeShareV1::CreatesUnless(Vec::new()));
        for seeds in [
            sample(),
            target(),
            empty,
            walked,
            matches_only,
            creates,
            creates_all,
        ] {
            let bytes = encode_seed_bindings(&seeds);
            assert_eq!(decode_seed_bindings(&bytes), Ok(seeds));
        }
    }

    #[test]
    fn a_mutation_target_is_a_few_bytes() {
        assert_eq!(
            encode_seed_bindings(&target()),
            [TARGET, 1, b'v', 0x80, 0x20, 0]
        );
    }

    #[test]
    fn every_truncation_and_extension_is_rejected() {
        let bytes = encode_seed_bindings(&sample());
        for len in 0..bytes.len() {
            assert!(decode_seed_bindings(&bytes[..len]).is_err(), "prefix {len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode_seed_bindings(&longer).is_err());
    }

    #[test]
    fn malformed_fields_are_rejected() {
        let cases: [&[u8]; 13] = [
            &[0x40],                                         // unknown flag
            &[WALKED | ROWS, 0],                             // walked rows mixed with a relation
            &[TARGET | ENTRIES, 1, 0, 0, 0, 1, b'v', 0, 0],  // target mixed with a relation
            &[TARGET | COMPLETE_PREFIX_ROWS, 1, b'v', 0, 0], // target marked complete
            &[ENTRIES, 0],                                   // flagged section with no items
            &[TARGET, 1, 0xff, 0, 0],                        // not utf-8
            &[TARGET, 0, 0x80, 0x80, 0x80, 0x80, 0x10, 0],   // vertex past u32
            &[TARGET, 0, 0, 1, 0x80, 0x80, 0x04],            // label past u16
            &[TARGET, 0, 0x80, 0x00, 0],                     // overlong varint
            &[ROWS, 0xff, 0xff, 0xff, 0x0f],                 // count past the end
            &[MERGING, 2],                                   // unknown merge share
            &[MERGING, 1, 2, 3, 3],                          // merge rows repeated
            &[MERGING | ROWS, 0],                            // merge mixed with a relation
        ];
        for bytes in cases {
            assert!(decode_seed_bindings(bytes).is_err(), "{bytes:?}");
        }
    }
}
