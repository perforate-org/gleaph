//! The stable-memory image the benchmarks read: named sections behind a directory.
//!
//! ```text
//! offset  size  field
//! 0       8     magic "MDBENCH1"
//! 8       4     section count n, u32 LE
//! 12      ...   n entries: name length u8, name (UTF-8), offset u64 LE, length u64 LE
//! ...           the sections, each starting on a 64 KiB page
//! ```
//!
//! A dictionary section is a morph-dict container; a text section is a sequence of documents,
//! each a `u32 LE` byte length and its UTF-8 bytes. The builder (`examples/stable_memory.rs`)
//! and the canister share this file.

/// The image's first bytes.
const MAGIC: &[u8; 8] = b"MDBENCH1";

/// Sections start on a stable-memory page.
const PAGE: usize = 64 * 1024;

/// One section: where it sits in the image.
#[derive(Clone, Debug)]
pub(crate) struct Section {
    name: String,
    offset: u64,
    len: u64,
}

impl Section {
    /// Its first byte in the image.
    pub(crate) const fn offset(&self) -> u64 {
        self.offset
    }

    /// Its length in bytes.
    pub(crate) const fn len(&self) -> u64 {
        self.len
    }
}

/// The directory of `read`'s image (`read(offset, buf)` fills `buf` from the image), or `None`
/// when the image does not start with one.
pub(crate) fn directory(read: impl Fn(u64, &mut [u8])) -> Option<Vec<Section>> {
    let mut magic = [0u8; 8];
    read(0, &mut magic);
    if &magic != MAGIC {
        return None;
    }
    let mut count = [0u8; 4];
    read(8, &mut count);
    let mut at = 12u64;
    let mut sections = Vec::new();
    for _ in 0..u32::from_le_bytes(count) {
        let mut name_len = [0u8; 1];
        read(at, &mut name_len);
        let mut name = vec![0u8; usize::from(name_len[0])];
        read(at.checked_add(1)?, &mut name);
        at = at
            .checked_add(1)?
            .checked_add(u64::try_from(name.len()).ok()?)?;
        let mut fields = [0u8; 16];
        read(at, &mut fields);
        at = at.checked_add(16)?;
        let (offset, len) = fields.split_at(8);
        sections.push(Section {
            name: String::from_utf8(name).ok()?,
            offset: u64::from_le_bytes(offset.try_into().ok()?),
            len: u64::from_le_bytes(len.try_into().ok()?),
        });
    }
    Some(sections)
}

/// The section named `name` in `sections`.
pub(crate) fn find<'s>(sections: &'s [Section], name: &str) -> Option<&'s Section> {
    sections.iter().find(|section| section.name == name)
}

/// The image of `sections`, each named and padded to a page.
pub(crate) fn build(sections: &[(&str, Vec<u8>)]) -> Option<Vec<u8>> {
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&u32::try_from(sections.len()).ok()?.to_le_bytes());
    let header_len = sections
        .iter()
        .map(|(name, _)| 17usize.checked_add(name.len()))
        .try_fold(header.len(), |sum, entry| sum.checked_add(entry?))?;
    let mut offset = header_len.next_multiple_of(PAGE);
    for (name, bytes) in sections {
        header.push(u8::try_from(name.len()).ok()?);
        header.extend_from_slice(name.as_bytes());
        header.extend_from_slice(&u64::try_from(offset).ok()?.to_le_bytes());
        header.extend_from_slice(&u64::try_from(bytes.len()).ok()?.to_le_bytes());
        offset = offset.checked_add(bytes.len())?.next_multiple_of(PAGE);
    }
    let mut image = header;
    for (_, bytes) in sections {
        image.resize(image.len().next_multiple_of(PAGE), 0);
        image.extend_from_slice(bytes);
    }
    image.resize(image.len().next_multiple_of(PAGE), 0);
    Some(image)
}

/// A text section holding `documents`.
pub(crate) fn texts(documents: &[String]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for document in documents {
        out.extend_from_slice(&u32::try_from(document.len()).ok()?.to_le_bytes());
        out.extend_from_slice(document.as_bytes());
    }
    Some(out)
}

/// The documents of a text section.
pub(crate) fn documents(mut bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    while let Some((len, rest)) = bytes.split_first_chunk::<4>() {
        let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
        let (document, rest) = rest.split_at_checked(len)?;
        out.push(String::from_utf8(document.to_vec()).ok()?);
        bytes = rest;
    }
    Some(out)
}
