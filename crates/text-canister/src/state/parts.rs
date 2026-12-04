//! Documents that arrive in parts ([`TextPart`]): what each writer has sent of one so far.
//!
//! A document longer than one part travels as consecutive parts, each analyzed in the message
//! that brings it. Until the last one arrives its parts wait here, one entry per writer and key:
//! the analyzed units of each part in the blob arena, or only the fact that the document is
//! left out. The last part turns the entry into one pending op for the whole document, so the
//! index sees it whole: searchable to its end, with its whole length.
//!
//! [`Staging::expect`] reads an entry as the next part must find it; [`Staging::accept`] files a
//! part that [`Staging::expect`] let through. A part that does not follow the entry (another
//! value's part, or one after a lost part) is refused before anything changes, and the writer
//! sends the document again from part 0, which always starts afresh.

use candid::Principal;
use gleaph_graph_kernel::text_wire::TextPart;
use ic_stable_structures::BTreeMap;
use serde::{Deserialize, Serialize};

use super::arena::{BlobArena, BlobRef};
use crate::analyzer::Analyzed;

/// Who sends a document's parts. Each writer's parts are staged apart, so a backfill page and
/// a shard's delivery of the same key never interleave.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Writer {
    /// A caller of `ingest_text` (an attached Graph shard, or the controller).
    Caller(Principal),
    /// The canister's own backfill, whose pages arrive in order.
    Backfill,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct StagedKey {
    writer: Writer,
    key: u64,
}

gleaph_graph_kernel::bincode_storable!(StagedKey, "StagedKey");

/// One document whose last part has not arrived.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Staged {
    /// The part the next one must follow.
    last: TextPart,
    body: Body,
}

gleaph_graph_kernel::bincode_storable!(Staged, "Staged");

/// What a staged document holds so far.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    /// The analyzed units of each part so far, in order, and how many units they hold.
    Collecting { units: u64, parts: Vec<BlobRef> },
    /// The document is left out of the index: its parts are not analyzed.
    LeftOut,
}

impl Body {
    const fn units(&self) -> Option<u64> {
        match self {
            Self::Collecting { units, .. } => Some(*units),
            Self::LeftOut => None,
        }
    }
}

/// What a part finds before it: where the document stands when the part may follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Before {
    /// Part 0: nothing.
    Start,
    /// The units of the parts so far.
    Collecting(u64),
    /// The document is left out.
    LeftOut,
}

/// What one accepted part carries into the index.
#[derive(Debug)]
pub(crate) enum Content {
    /// Its analyzed units.
    Units(Analyzed),
    /// Nothing: the document is left out.
    LeftOut,
}

/// What a part completed: nothing until the last part, then the whole document.
#[derive(Debug)]
pub(crate) enum Completed {
    /// More parts are to come.
    Pending,
    /// The whole document's units.
    Document(Analyzed),
    /// The document is left out of the index.
    LeftOut,
}

/// The staged documents of every writer.
pub(crate) struct Staging<M: ic_stable_structures::Memory> {
    map: BTreeMap<StagedKey, Staged, M>,
}

impl<M> Staging<M>
where
    M: ic_stable_structures::Memory + Clone + 'static,
{
    pub(crate) fn init(memory: M) -> Self {
        Self {
            map: BTreeMap::init(memory),
        }
    }

    /// Documents waiting for parts.
    pub(crate) fn len(&self) -> u64 {
        self.map.len()
    }

    /// Where `part` of `key` from `writer` finds the document, or `None` when it does not follow
    /// what came before (`staged`, when the same call already moved past the stored entry).
    pub(crate) fn expect(
        &self,
        writer: Writer,
        key: u64,
        part: TextPart,
        staged: Option<(TextPart, Before)>,
    ) -> Option<Before> {
        if part.index == 0 {
            return Some(Before::Start);
        }
        let (last, before) = staged.or_else(|| {
            self.map.get(&StagedKey { writer, key }).map(|staged| {
                let before = staged
                    .body
                    .units()
                    .map_or(Before::LeftOut, Before::Collecting);
                (staged.last, before)
            })
        })?;
        (last.version == part.version
            && last.count == part.count
            && last.document_bytes == part.document_bytes
            && last.index.checked_add(1) == Some(part.index))
        .then_some(before)
    }

    /// Files `part` of `key`, which [`Self::expect`] let through: part 0 drops whatever the
    /// writer staged for the key before; the last part takes the document out of staging and
    /// hands back the whole of it.
    pub(crate) fn accept(
        &mut self,
        arena: &mut BlobArena<M>,
        writer: Writer,
        key: u64,
        part: TextPart,
        content: Content,
    ) -> Completed {
        let staged_key = StagedKey { writer, key };
        let mut body = if part.index == 0 {
            self.discard(arena, writer, key);
            Body::Collecting {
                units: 0,
                parts: Vec::new(),
            }
        } else {
            self.map
                .remove(&staged_key)
                .map_or(Body::LeftOut, |staged| staged.body)
        };
        body = match (body, content) {
            (Body::Collecting { parts, .. }, Content::LeftOut) => {
                free(arena, &parts);
                Body::LeftOut
            }
            (Body::LeftOut, _) => Body::LeftOut,
            (Body::Collecting { parts, .. }, Content::Units(analyzed)) if part.is_last() => {
                let mut whole = Analyzed::default();
                for blob in &parts {
                    whole.append(decode(&arena.read(*blob)));
                }
                free(arena, &parts);
                whole.append(analyzed);
                return Completed::Document(whole);
            }
            (Body::Collecting { units, mut parts }, Content::Units(analyzed)) => {
                let added = u64::try_from(analyzed.units().len()).unwrap_or(u64::MAX);
                parts.push(arena.put(&encode(&analyzed)));
                Body::Collecting {
                    units: units.saturating_add(added),
                    parts,
                }
            }
        };
        if part.is_last() {
            return Completed::LeftOut;
        }
        self.map.insert(staged_key, Staged { last: part, body });
        Completed::Pending
    }

    /// Drops what `writer` staged for `key`, if anything: a new value or a delete supersedes it.
    pub(crate) fn discard(&mut self, arena: &mut BlobArena<M>, writer: Writer, key: u64) {
        if let Some(staged) = self.map.remove(&StagedKey { writer, key })
            && let Body::Collecting { parts, .. } = staged.body
        {
            free(arena, &parts);
        }
    }
}

fn free<M: ic_stable_structures::Memory>(arena: &mut BlobArena<M>, parts: &[BlobRef]) {
    for blob in parts {
        arena.free(*blob);
    }
}

fn encode(analyzed: &Analyzed) -> Vec<u8> {
    gleaph_graph_kernel::stable_record::encode(analyzed, "Analyzed")
}

fn decode(bytes: &[u8]) -> Analyzed {
    gleaph_graph_kernel::stable_record::decode(bytes, "Analyzed")
}
