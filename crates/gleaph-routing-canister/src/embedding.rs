//! Text embedding for vector indexes that name a model.
//!
//! A model image (glev's asset image: tokenizer JSON and INT8 pack, about 141 MB) is too large for
//! the wasm module, so its controllers upload it into stable memory in chunks. Loading it (about
//! 10.7B instructions, mostly the tokenizer JSON) runs once, when the upload is committed and
//! again in `post_upgrade`; queries only read the loaded models.
//!
//! The canister holds up to [`MAX_EMBEDDING_IMAGES`] images side by side (ADR 0155): when a new
//! image is installed, indexes embedded with the old one keep searching with it until they are
//! embedded again and the old image is retired. The newest committed image is the default, which
//! embeds text for an index that has no vectors yet.
//!
//! Each image has a fixed slot in stable memory, [`SLOT_SPAN`] bytes apart: a 48-byte header
//! (`GLEMB_`, a format byte, the model's tag, the image's SHA-256 and the commit sequence that
//! orders images by age) followed by the image. The header is written last, after the image has
//! been checked and loaded, so a canister that stops mid-upload holds no image in that slot rather
//! than a half-written one.

use std::cell::RefCell;

use gleaph_routing_wire::{
    EmbedTextError, EmbedTextLate, EmbedTextRequest, EmbeddingImages, EmbeddingModelId,
    EmbeddingUploadBegin, EmbeddingUploadChunk, LateScoreRequest, LoadedEmbeddingModel,
    MAX_EMBED_TEXT_BYTES, MAX_EMBED_TEXT_TOKENS, MAX_EMBEDDING_IMAGES,
    MAX_EMBEDDING_UPLOAD_CHUNK_BYTES, MAX_LATE_SCORE_PASSAGES,
};
use glev_infer::assets::{HEADER_LEN, Layout};
use glev_infer::text::TextEmbedder;
use sha2::{Digest, Sha256};

/// The record header's first bytes; the seventh is [`FORMAT`], the eighth the model tag, then the
/// image's SHA-256 and the little-endian commit sequence.
const RECORD_MAGIC: &[u8; 6] = b"GLEMB_";
/// The record layout's version. Format 2 (one image, a 40-byte header, before ADR 0155) reads as
/// an empty slot: Provision uploads the release's image again after the upgrade.
const FORMAT: u8 = 3;
/// Bytes before the image in a slot.
const RECORD_HEADER: u64 = 48;
/// Bytes reserved for one slot (header and image).
const SLOT_SPAN: u64 = 512 * 1024 * 1024;
/// Bytes of one stable-memory page.
const PAGE: u64 = 64 * 1024;

/// Deterministic getrandom backend for wasm32-unknown-unknown: the tokenizer's hash maps need a
/// seed but no unpredictability, and a canister has no entropy source in a query.
#[cfg(target_family = "wasm")]
#[expect(
    unsafe_code,
    reason = "getrandom 0.3's custom backend is an unmangled extern function it calls"
)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "getrandom 0.3 fixes this signature"
)]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    // SAFETY: getrandom hands us a valid writable buffer of `len` bytes.
    unsafe { core::ptr::write_bytes(dest, 0, len) };
    Ok(())
}

/// An image in memory, ready for queries.
struct Loaded {
    identity: LoadedEmbeddingModel,
    /// Commit order: the highest is the default image.
    sequence: u64,
    embedder: TextEmbedder,
}

/// An upload under way: what `begin` declared, and the slot it writes.
#[derive(Clone)]
struct Pending {
    slot: usize,
    model: EmbeddingModelId,
    image_len: u64,
    sha256: [u8; 32],
}

/// A slot's committed record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    identity: LoadedEmbeddingModel,
    sequence: u64,
}

thread_local! {
    static LOADED: RefCell<[Option<Loaded>; MAX_EMBEDDING_IMAGES]> =
        const { RefCell::new([const { None }; MAX_EMBEDDING_IMAGES]) };
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

fn model_tag(model: EmbeddingModelId) -> u8 {
    match model {
        EmbeddingModelId::BekkoEmbeddingV1A8m => 1,
    }
}

fn model_of_tag(tag: u8) -> Option<EmbeddingModelId> {
    EmbeddingModelId::ALL
        .into_iter()
        .find(|model| model_tag(*model) == tag)
}

/// Where slot `slot` starts in stable memory.
fn slot_base(slot: usize) -> u64 {
    u64::try_from(slot).map_or(u64::MAX, |slot| slot.saturating_mul(SLOT_SPAN))
}

fn record_header(record: Record) -> [u8; RECORD_HEADER as usize] {
    let mut header = [0u8; RECORD_HEADER as usize];
    let (magic, rest) = header.split_at_mut(RECORD_MAGIC.len());
    magic.copy_from_slice(RECORD_MAGIC);
    let (tags, rest) = rest.split_at_mut(2);
    tags.copy_from_slice(&[FORMAT, model_tag(record.identity.model)]);
    let (digest, sequence) = rest.split_at_mut(32);
    digest.copy_from_slice(&record.identity.sha256);
    sequence.copy_from_slice(&record.sequence.to_le_bytes());
    header
}

/// The record a slot header names, or `None` when the slot holds no committed image (including
/// a format 2 record from before image slots).
fn parse_record_header(header: &[u8]) -> Result<Option<Record>, String> {
    let Some((magic, rest)) = header.split_first_chunk::<6>() else {
        return Err("short record header".into());
    };
    if magic != RECORD_MAGIC {
        return Ok(None);
    }
    let Some(([format, tag], rest)) = rest.split_first_chunk::<2>() else {
        return Err("short record header".into());
    };
    if *format == 2 {
        return Ok(None);
    }
    if *format != FORMAT {
        return Err(format!("embedding record format {format} is not {FORMAT}"));
    }
    let model = model_of_tag(*tag).ok_or_else(|| format!("unknown embedding model tag {tag}"))?;
    let Some((sha256, rest)) = rest.split_first_chunk::<32>() else {
        return Err("short record header".into());
    };
    let sequence = rest
        .first_chunk::<8>()
        .map(|bytes| u64::from_le_bytes(*bytes))
        .ok_or("short record header")?;
    Ok(Some(Record {
        identity: LoadedEmbeddingModel {
            model,
            sha256: *sha256,
        },
        sequence,
    }))
}

fn read(offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let len = usize::try_from(len).map_err(|_| "image part too large".to_string())?;
    let mut bytes = vec![0u8; len];
    ic_cdk::stable::stable_read(offset, &mut bytes);
    Ok(bytes)
}

/// Bytes of stable memory the canister has.
fn stable_bytes() -> u64 {
    ic_cdk::stable::stable_size().saturating_mul(PAGE)
}

/// Grows stable memory to hold `bytes` bytes.
fn ensure_capacity(bytes: u64) -> Result<(), String> {
    let have = stable_bytes();
    if have >= bytes {
        return Ok(());
    }
    let pages = (bytes - have).div_ceil(PAGE);
    ic_cdk::stable::stable_grow(pages)
        .map(|_| ())
        .map_err(|error| format!("stable memory: {error:?}"))
}

/// Loads slot `slot`'s image as `record`, checking its declared layout fits `image_len` when
/// given.
fn load_image(slot: usize, record: Record, image_len: Option<u64>) -> Result<Loaded, String> {
    let model = record.identity.model;
    let image_at = slot_base(slot).saturating_add(RECORD_HEADER);
    let header: [u8; HEADER_LEN as usize] = read(image_at, HEADER_LEN)?
        .try_into()
        .map_err(|_| "short image header".to_string())?;
    let layout = Layout::parse(&header)?;
    if image_len.is_some_and(|len| layout.image_len() != len) {
        return Err("image length does not match its header".into());
    }
    let at = |(offset, len): (u64, u64)| read(image_at.saturating_add(offset), len);
    let pack = at(layout.pack())?;
    let tokenizer = at(layout.tokenizer())?;
    let embedder = glev_infer::assets::load(&tokenizer, &pack)?;
    let dims = embedder.model().dims();
    if dims != usize::from(model.dims()) {
        return Err(format!(
            "the image embeds {dims} dimensions, {} has {}",
            model.name(),
            model.dims()
        ));
    }
    Ok(Loaded {
        identity: record.identity,
        sequence: record.sequence,
        embedder,
    })
}

/// Loads every committed image from stable memory (install and upgrade).
///
/// # Errors
///
/// A committed record that no longer loads.
pub(crate) fn restore() -> Result<(), String> {
    for slot in 0..MAX_EMBEDDING_IMAGES {
        let base = slot_base(slot);
        if stable_bytes() < base.saturating_add(RECORD_HEADER) {
            break;
        }
        let Some(record) = parse_record_header(&read(base, RECORD_HEADER)?)? else {
            continue;
        };
        let loaded = load_image(slot, record, None)?;
        LOADED.with_borrow_mut(|slots| {
            if let Some(entry) = slots.get_mut(slot) {
                *entry = Some(loaded);
            }
        });
    }
    Ok(())
}

fn require_controller() -> Result<(), String> {
    if ic_cdk::api::is_controller(&ic_cdk::api::msg_caller()) {
        Ok(())
    } else {
        Err("only a controller may manage embedding model images".into())
    }
}

/// The slot holding the image whose SHA-256 is `sha256`.
fn slot_of(sha256: &[u8; 32]) -> Option<usize> {
    LOADED.with_borrow(|slots| {
        slots.iter().position(|loaded| {
            loaded
                .as_ref()
                .is_some_and(|loaded| &loaded.identity.sha256 == sha256)
        })
    })
}

/// The next commit sequence: above every loaded image's.
fn next_sequence() -> u64 {
    LOADED.with_borrow(|slots| {
        slots
            .iter()
            .flatten()
            .map(|loaded| loaded.sequence)
            .max()
            .map_or(1, |sequence| sequence.saturating_add(1))
    })
}

/// Starts an upload into a free slot and reserves room for the image. A pending upload that was
/// never committed is abandoned.
///
/// # Errors
///
/// The caller is not a controller, the image is already loaded, every slot holds an image (one
/// must be retired first), the image does not fit a slot, or stable memory cannot grow.
pub(crate) fn begin(request: EmbeddingUploadBegin) -> Result<(), String> {
    require_controller()?;
    if request.image_len < HEADER_LEN {
        return Err("image shorter than its header".into());
    }
    if request.image_len > SLOT_SPAN - RECORD_HEADER {
        return Err(format!(
            "image of {} bytes exceeds the {} byte slot",
            request.image_len,
            SLOT_SPAN - RECORD_HEADER
        ));
    }
    if slot_of(&request.sha256).is_some() {
        return Err("the canister already holds this image".into());
    }
    let slot = LOADED
        .with_borrow(|slots| slots.iter().position(Option::is_none))
        .ok_or_else(|| {
            format!("all {MAX_EMBEDDING_IMAGES} image slots hold images; retire one first")
        })?;
    let base = slot_base(slot);
    ensure_capacity(
        base.saturating_add(RECORD_HEADER)
            .saturating_add(request.image_len),
    )?;
    ic_cdk::stable::stable_write(base, &[0u8; RECORD_HEADER as usize]);
    PENDING.with_borrow_mut(|pending| {
        *pending = Some(Pending {
            slot,
            model: request.model,
            image_len: request.image_len,
            sha256: request.sha256,
        });
    });
    Ok(())
}

/// Writes one chunk of the pending image.
///
/// # Errors
///
/// The caller is not a controller, no upload is pending, or the chunk is too large or falls
/// outside the declared image.
pub(crate) fn put(chunk: EmbeddingUploadChunk) -> Result<(), String> {
    require_controller()?;
    let pending = PENDING
        .with_borrow(Clone::clone)
        .ok_or("no embedding upload is pending")?;
    if chunk.bytes.len() > MAX_EMBEDDING_UPLOAD_CHUNK_BYTES {
        return Err("chunk too large".into());
    }
    let len = u64::try_from(chunk.bytes.len()).map_err(|_| "chunk too large".to_string())?;
    let end = chunk.offset.checked_add(len).ok_or("chunk overflows")?;
    if end > pending.image_len {
        return Err("chunk falls outside the image".into());
    }
    let at = slot_base(pending.slot)
        .saturating_add(RECORD_HEADER)
        .saturating_add(chunk.offset);
    ic_cdk::stable::stable_write(at, &chunk.bytes);
    Ok(())
}

/// Checks the pending image against its digest, loads it, and only then writes the slot header
/// that commits it as the newest (default) image.
///
/// # Errors
///
/// The caller is not a controller, no upload is pending, the digest differs, or the image does
/// not load as the declared model.
pub(crate) fn commit() -> Result<(), String> {
    require_controller()?;
    let pending = PENDING
        .with_borrow(Clone::clone)
        .ok_or("no embedding upload is pending")?;
    let image_at = slot_base(pending.slot).saturating_add(RECORD_HEADER);
    let mut digest = Sha256::new();
    let mut at = 0u64;
    while at < pending.image_len {
        let len = (pending.image_len - at).min(4 * 1024 * 1024);
        digest.update(read(image_at.saturating_add(at), len)?);
        at += len;
    }
    if digest.finalize().as_slice() != pending.sha256.as_slice() {
        return Err("image digest does not match".into());
    }
    let record = Record {
        identity: LoadedEmbeddingModel {
            model: pending.model,
            sha256: pending.sha256,
        },
        sequence: next_sequence(),
    };
    let loaded = load_image(pending.slot, record, Some(pending.image_len))?;
    ic_cdk::stable::stable_write(slot_base(pending.slot), &record_header(record));
    LOADED.with_borrow_mut(|slots| {
        if let Some(entry) = slots.get_mut(pending.slot) {
            *entry = Some(loaded);
        }
    });
    PENDING.with_borrow_mut(|slot| *slot = None);
    Ok(())
}

/// Makes the loaded image `sha256` the default, as if it had just been committed.
///
/// # Errors
///
/// The caller is not a controller or the canister does not hold the image.
pub(crate) fn promote(sha256: [u8; 32]) -> Result<(), String> {
    require_controller()?;
    let slot = slot_of(&sha256).ok_or("the canister does not hold this image")?;
    let sequence = next_sequence();
    LOADED.with_borrow_mut(|slots| {
        if let Some(Some(loaded)) = slots.get_mut(slot) {
            loaded.sequence = sequence;
            ic_cdk::stable::stable_write(
                slot_base(slot),
                &record_header(Record {
                    identity: loaded.identity,
                    sequence,
                }),
            );
        }
    });
    Ok(())
}

/// Drops the image `sha256` and frees its slot. Texts for indexes embedded with it fail with
/// [`EmbedTextError::ImageNotLoaded`] afterwards, so whoever retires it checks first that no
/// index still uses it.
///
/// # Errors
///
/// The caller is not a controller or the canister does not hold the image.
pub(crate) fn retire(sha256: [u8; 32]) -> Result<(), String> {
    require_controller()?;
    let slot = slot_of(&sha256).ok_or("the canister does not hold this image")?;
    if loaded_model().is_some_and(|default| default.sha256 == sha256) {
        return Err("this image is the default; promote or upload another image first".into());
    }
    ic_cdk::stable::stable_write(slot_base(slot), &[0u8; RECORD_HEADER as usize]);
    LOADED.with_borrow_mut(|slots| {
        if let Some(entry) = slots.get_mut(slot) {
            *entry = None;
        }
    });
    Ok(())
}

/// Every loaded image, newest (the default) first.
pub(crate) fn images() -> EmbeddingImages {
    let mut records: Vec<(u64, LoadedEmbeddingModel)> = LOADED.with_borrow(|slots| {
        slots
            .iter()
            .flatten()
            .map(|loaded| (loaded.sequence, loaded.identity))
            .collect()
    });
    records.sort_by_key(|record| std::cmp::Reverse(record.0));
    EmbeddingImages {
        images: records.into_iter().map(|(_, identity)| identity).collect(),
        numerics: glev_infer::embedding::EMBEDDING_NUMERICS,
    }
}

/// The default image, if one is loaded.
pub(crate) fn loaded_model() -> Option<LoadedEmbeddingModel> {
    images().images.first().copied()
}

/// Runs `f` on the requested image's embedder (the default when none is named), after checking it
/// holds `model`.
fn with_image<T>(
    model: EmbeddingModelId,
    image: Option<[u8; 32]>,
    f: impl FnOnce(&TextEmbedder) -> Result<T, EmbedTextError>,
) -> Result<T, EmbedTextError> {
    let image = match image {
        Some(image) => image,
        None => loaded_model().ok_or(EmbedTextError::ModelNotLoaded)?.sha256,
    };
    let slot = slot_of(&image).ok_or(EmbedTextError::ImageNotLoaded { image })?;
    LOADED.with_borrow(|slots| {
        let loaded = slots
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or(EmbedTextError::ImageNotLoaded { image })?;
        if loaded.identity.model != model {
            return Err(EmbedTextError::ModelMismatch {
                loaded: loaded.identity.model,
            });
        }
        f(&loaded.embedder)
    })
}

/// A search text's token ids, within the query limits.
fn query_ids(embedder: &TextEmbedder, text: &str) -> Result<Vec<u32>, EmbedTextError> {
    if text.len() > MAX_EMBED_TEXT_BYTES {
        return Err(EmbedTextError::TextTooLong);
    }
    let ids = embedder.tokenize(text).map_err(EmbedTextError::Inference)?;
    if ids.len() > MAX_EMBED_TEXT_TOKENS {
        return Err(EmbedTextError::TextTooLong);
    }
    Ok(ids)
}

/// Embeds `request.text` with the requested image (the default when none is named).
///
/// # Errors
///
/// See [`EmbedTextError`].
pub(crate) fn embed(request: &EmbedTextRequest) -> Result<Vec<f32>, EmbedTextError> {
    if request.text.len() > MAX_EMBED_TEXT_BYTES {
        return Err(EmbedTextError::TextTooLong);
    }
    with_image(request.model, request.image, |embedder| {
        let ids = query_ids(embedder, &request.text)?;
        embedder
            .model()
            .embed_ids(&ids)
            .map_err(EmbedTextError::Inference)
    })
}

/// Embeds `request.text` and projects its tokens for `RERANK`, in one forward pass.
///
/// # Errors
///
/// See [`EmbedTextError`]; [`EmbedTextError::LateInteractionMissing`] for an image without a
/// late-interaction head.
pub(crate) fn embed_late(request: &EmbedTextRequest) -> Result<EmbedTextLate, EmbedTextError> {
    if request.text.len() > MAX_EMBED_TEXT_BYTES {
        return Err(EmbedTextError::TextTooLong);
    }
    with_image(request.model, request.image, |embedder| {
        if embedder.model().late().is_none() {
            return Err(EmbedTextError::LateInteractionMissing);
        }
        let ids = query_ids(embedder, &request.text)?;
        let (vector, tokens) = embedder
            .model()
            .embed_ids_with_late(&ids)
            .map_err(EmbedTextError::Inference)?;
        Ok(EmbedTextLate { vector, tokens })
    })
}

/// `MaxSim` of each stored tail against the query's projected tokens.
///
/// # Errors
///
/// See [`EmbedTextError`]; a tail or query of the wrong shape is
/// [`EmbedTextError::Inference`].
pub(crate) fn late_scores(request: &LateScoreRequest) -> Result<Vec<f32>, EmbedTextError> {
    if request.tails.len() > MAX_LATE_SCORE_PASSAGES {
        return Err(EmbedTextError::Inference(format!(
            "{} passages exceed the limit of {MAX_LATE_SCORE_PASSAGES}",
            request.tails.len()
        )));
    }
    with_image(request.model, request.image, |embedder| {
        let late = embedder
            .model()
            .late()
            .ok_or(EmbedTextError::LateInteractionMissing)?;
        let dims = late.config().dims;
        if request.query.is_empty()
            || !request.query.len().is_multiple_of(dims)
            || request.query.len() / dims > MAX_EMBED_TEXT_TOKENS
        {
            return Err(EmbedTextError::Inference(
                "query token vectors do not fit the head".into(),
            ));
        }
        request
            .tails
            .iter()
            .map(|tail| {
                late.score(&request.query, tail)
                    .map_err(EmbedTextError::Inference)
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        EmbeddingModelId, LoadedEmbeddingModel, Record, SLOT_SPAN, model_of_tag, model_tag,
        parse_record_header, record_header, slot_base,
    };

    #[test]
    fn every_model_has_its_own_tag_and_round_trips() {
        for model in EmbeddingModelId::ALL {
            assert_eq!(model_of_tag(model_tag(model)), Some(model));
            let record = Record {
                identity: LoadedEmbeddingModel {
                    model,
                    sha256: [7; 32],
                },
                sequence: 0x0102_0304_0506_0708,
            };
            assert_eq!(
                parse_record_header(&record_header(record)),
                Ok(Some(record))
            );
        }
        assert_eq!(model_of_tag(0), None);
        assert_eq!(parse_record_header(&[0; 48]), Ok(None));
        assert!(parse_record_header(b"GLEMB_").is_err());
    }

    #[test]
    fn a_format_2_record_reads_as_an_empty_slot() {
        let mut header = [0u8; 48];
        header[..6].copy_from_slice(b"GLEMB_");
        header[6] = 2;
        header[7] = 1;
        assert_eq!(parse_record_header(&header), Ok(None));
        header[6] = 9;
        assert!(parse_record_header(&header).is_err());
    }

    #[test]
    fn slots_do_not_overlap() {
        assert_eq!(slot_base(0), 0);
        assert_eq!(slot_base(1), SLOT_SPAN);
    }
}
