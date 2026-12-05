//! Text embedding for vector indexes that name a model.
//!
//! The model (glev's asset image: tokenizer JSON and INT8 pack, about 141 MB) is too large for the
//! wasm module, so its controllers upload it into stable memory in chunks. Loading it (about
//! 10.7B instructions, mostly the tokenizer JSON) runs once, when the upload is committed and
//! again in `post_upgrade`; queries only read the loaded model.
//!
//! Stable memory holds one record: a 40-byte header (`GLEMB_`, a format byte, the model's tag
//! and the image's SHA-256) followed by the image. The header is written last, after the image
//! has been checked and loaded, so a canister that stops mid-upload holds no model rather than a
//! half-written one.

use std::cell::RefCell;

use gleaph_routing_wire::{
    EmbedTextError, EmbedTextRequest, EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk,
    LoadedEmbeddingModel, MAX_EMBED_TEXT_BYTES, MAX_EMBED_TEXT_TOKENS,
    MAX_EMBEDDING_UPLOAD_CHUNK_BYTES,
};
use glev_infer::assets::{HEADER_LEN, Layout};
use glev_infer::text::TextEmbedder;
use sha2::{Digest, Sha256};

/// The record header's first bytes; the seventh is [`FORMAT`], the eighth the model tag, and the
/// image's SHA-256 follows.
const RECORD_MAGIC: &[u8; 6] = b"GLEMB_";
/// The record layout's version.
const FORMAT: u8 = 2;
/// Bytes before the image.
const RECORD_HEADER: u64 = 40;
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

/// The model in memory, ready for queries.
struct Loaded {
    identity: LoadedEmbeddingModel,
    embedder: TextEmbedder,
}

/// An upload under way: what `begin` declared.
#[derive(Clone)]
struct Pending {
    model: EmbeddingModelId,
    image_len: u64,
    sha256: [u8; 32],
}

thread_local! {
    static LOADED: RefCell<Option<Loaded>> = const { RefCell::new(None) };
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

fn record_header(identity: LoadedEmbeddingModel) -> [u8; RECORD_HEADER as usize] {
    let mut header = [0u8; RECORD_HEADER as usize];
    let (magic, rest) = header.split_at_mut(RECORD_MAGIC.len());
    magic.copy_from_slice(RECORD_MAGIC);
    let (tags, digest) = rest.split_at_mut(2);
    tags.copy_from_slice(&[FORMAT, model_tag(identity.model)]);
    digest.copy_from_slice(&identity.sha256);
    header
}

/// The identity a record header names, or `None` when it holds no committed model.
fn parse_record_header(header: &[u8]) -> Result<Option<LoadedEmbeddingModel>, String> {
    let Some((magic, rest)) = header.split_first_chunk::<6>() else {
        return Err("short record header".into());
    };
    if magic != RECORD_MAGIC {
        return Ok(None);
    }
    let Some(([format, tag], rest)) = rest.split_first_chunk::<2>() else {
        return Err("short record header".into());
    };
    if *format != FORMAT {
        return Err(format!("embedding record format {format} is not {FORMAT}"));
    }
    let model = model_of_tag(*tag).ok_or_else(|| format!("unknown embedding model tag {tag}"))?;
    let sha256 = rest
        .first_chunk::<32>()
        .copied()
        .ok_or("short record header")?;
    Ok(Some(LoadedEmbeddingModel { model, sha256 }))
}

fn read(offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let len = usize::try_from(len).map_err(|_| "image part too large".to_string())?;
    let mut bytes = vec![0u8; len];
    ic_cdk::stable::stable_read(offset, &mut bytes);
    Ok(bytes)
}

/// Grows stable memory to hold `bytes` bytes.
fn ensure_capacity(bytes: u64) -> Result<(), String> {
    let have = ic_cdk::stable::stable_size().saturating_mul(PAGE);
    if have >= bytes {
        return Ok(());
    }
    let pages = (bytes - have).div_ceil(PAGE);
    ic_cdk::stable::stable_grow(pages)
        .map(|_| ())
        .map_err(|error| format!("stable memory: {error:?}"))
}

/// Loads the image at [`RECORD_HEADER`] as `identity`, checking its declared layout fits
/// `image_len`.
fn load_image(identity: LoadedEmbeddingModel, image_len: u64) -> Result<Loaded, String> {
    let model = identity.model;
    let header: [u8; HEADER_LEN as usize] = read(RECORD_HEADER, HEADER_LEN)?
        .try_into()
        .map_err(|_| "short image header".to_string())?;
    let layout = Layout::parse(&header)?;
    if layout.image_len() != image_len {
        return Err("image length does not match its header".into());
    }
    let at = |(offset, len): (u64, u64)| read(RECORD_HEADER + offset, len);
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
    Ok(Loaded { identity, embedder })
}

/// Loads a committed model from stable memory, if there is one (install and upgrade).
///
/// # Errors
///
/// A committed record that no longer loads.
pub(crate) fn restore() -> Result<(), String> {
    if ic_cdk::stable::stable_size() == 0 {
        return Ok(());
    }
    let Some(identity) = parse_record_header(&read(0, RECORD_HEADER)?)? else {
        return Ok(());
    };
    let image: [u8; HEADER_LEN as usize] = read(RECORD_HEADER, HEADER_LEN)?
        .try_into()
        .map_err(|_| "short image header".to_string())?;
    let image_len = Layout::parse(&image)?.image_len();
    let loaded = load_image(identity, image_len)?;
    LOADED.with_borrow_mut(|slot| *slot = Some(loaded));
    Ok(())
}

fn require_controller() -> Result<(), String> {
    if ic_cdk::api::is_controller(&ic_cdk::api::msg_caller()) {
        Ok(())
    } else {
        Err("only a controller may upload an embedding model".into())
    }
}

/// Starts an upload: forgets the committed model (its record header is cleared first) and
/// reserves room for the image.
///
/// # Errors
///
/// The caller is not a controller, the digest is not 32 bytes, or stable memory cannot grow.
pub(crate) fn begin(request: EmbeddingUploadBegin) -> Result<(), String> {
    require_controller()?;
    if request.image_len < HEADER_LEN {
        return Err("image shorter than its header".into());
    }
    ensure_capacity(RECORD_HEADER.saturating_add(request.image_len))?;
    ic_cdk::stable::stable_write(0, &[0u8; RECORD_HEADER as usize]);
    LOADED.with_borrow_mut(|slot| *slot = None);
    PENDING.with_borrow_mut(|slot| {
        *slot = Some(Pending {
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
    ic_cdk::stable::stable_write(RECORD_HEADER + chunk.offset, &chunk.bytes);
    Ok(())
}

/// Checks the pending image against its digest, loads it, and only then writes the record
/// header that makes it the committed model.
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
    let mut digest = Sha256::new();
    let mut at = 0u64;
    while at < pending.image_len {
        let len = (pending.image_len - at).min(4 * 1024 * 1024);
        digest.update(read(RECORD_HEADER + at, len)?);
        at += len;
    }
    if digest.finalize().as_slice() != pending.sha256.as_slice() {
        return Err("image digest does not match".into());
    }
    let identity = LoadedEmbeddingModel {
        model: pending.model,
        sha256: pending.sha256,
    };
    let loaded = load_image(identity, pending.image_len)?;
    ic_cdk::stable::stable_write(0, &record_header(identity));
    LOADED.with_borrow_mut(|slot| *slot = Some(loaded));
    PENDING.with_borrow_mut(|slot| *slot = None);
    Ok(())
}

/// The model queries can use, if one is loaded.
pub(crate) fn loaded_model() -> Option<LoadedEmbeddingModel> {
    LOADED.with_borrow(|slot| slot.as_ref().map(|loaded| loaded.identity))
}

/// Embeds `request.text` with the loaded model.
///
/// # Errors
///
/// See [`EmbedTextError`].
pub(crate) fn embed(request: &EmbedTextRequest) -> Result<Vec<f32>, EmbedTextError> {
    if request.text.len() > MAX_EMBED_TEXT_BYTES {
        return Err(EmbedTextError::TextTooLong);
    }
    LOADED.with_borrow(|slot| {
        let loaded = slot.as_ref().ok_or(EmbedTextError::ModelNotLoaded)?;
        if loaded.identity.model != request.model {
            return Err(EmbedTextError::ModelMismatch {
                loaded: loaded.identity.model,
            });
        }
        let ids = loaded
            .embedder
            .tokenize(&request.text)
            .map_err(EmbedTextError::Inference)?;
        if ids.len() > MAX_EMBED_TEXT_TOKENS {
            return Err(EmbedTextError::TextTooLong);
        }
        loaded
            .embedder
            .model()
            .embed_ids(&ids)
            .map_err(EmbedTextError::Inference)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        EmbeddingModelId, LoadedEmbeddingModel, model_of_tag, model_tag, parse_record_header,
        record_header,
    };

    #[test]
    fn every_model_has_its_own_tag_and_round_trips() {
        for model in EmbeddingModelId::ALL {
            assert_eq!(model_of_tag(model_tag(model)), Some(model));
            let identity = LoadedEmbeddingModel {
                model,
                sha256: [7; 32],
            };
            assert_eq!(
                parse_record_header(&record_header(identity)),
                Ok(Some(identity))
            );
        }
        assert_eq!(model_of_tag(0), None);
        assert_eq!(parse_record_header(&[0; 40]), Ok(None));
        assert!(parse_record_header(b"GLEMB_").is_err());
    }
}
