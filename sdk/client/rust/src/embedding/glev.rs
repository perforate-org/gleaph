//! Document embedding with the deployment's own model (ADR 0148).
//!
//! A vector index that names a model embeds query text in the inference canister; its documents
//! must be embedded by the same model, outside the canister. The image (glev's `GLEVEMB1`:
//! tokenizer JSON and INT8 pack) is the one the active release carries, downloaded from Provision
//! and checked against its SHA-256, and [`GlevEmbedder`] runs it with glev-infer, the code the
//! inference canister runs.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use candid::{Decode, Encode, Principal};
use gleaph_artifact_api::types::{ArtifactError, EmbeddingModelImage};
use gleaph_routing_wire::EmbeddingModelId;
use glev_infer::assets::{HEADER_LEN, Layout};
use glev_infer::text::{Passage, PassageSplitter, TextEmbedder};
use sha2::{Digest, Sha256};

use super::{EMBEDDING_CONTRACT_VERSION, EmbeddingContract, EmbeddingError, EmbeddingProvider};

/// Length of glev's image header, which [`Layout::parse`] takes as an array.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "glev's header length is a 24-byte constant"
)]
const HEADER_BYTES: usize = HEADER_LEN as usize;

/// Default document limit in tokens, special tokens included. Longer text is cut at the end.
pub const DEFAULT_MAX_DOCUMENT_TOKENS: usize = 512;

/// Default passage length in content tokens: with the two special tokens, one 512-token window.
pub const DEFAULT_PASSAGE_TOKENS: usize = 510;

/// Default overlap between consecutive passages, in tokens.
pub const DEFAULT_PASSAGE_OVERLAP: usize = 64;

/// A failure to obtain or load a model image.
#[derive(Debug, thiserror::Error)]
pub enum ModelImageError {
    /// The active release carries no embedding model.
    #[error("the active release carries no embedding model")]
    NoModel,
    /// Provision holds no verified model image with this SHA-256.
    #[error("Provision holds no embedding model image {0}")]
    NoSuchImage(String),
    /// The release names a model this SDK does not know.
    #[error("the release's embedding model {0:?} is unknown to this SDK")]
    UnknownModel(String),
    /// A Provision call failed or was refused.
    #[error("Provision {method}: {message}")]
    Provision {
        /// The method called.
        method: &'static str,
        /// What went wrong.
        message: String,
    },
    /// The downloaded bytes are not the image the release names.
    #[error("the downloaded image does not match the release's SHA-256")]
    DigestMismatch,
    /// The image is not a loadable `GLEVEMB1` image of the model.
    #[error("invalid model image: {0}")]
    Invalid(String),
    /// Reading or writing the local cache failed.
    #[error("model cache {path}: {source}")]
    Cache {
        /// The file involved.
        path: PathBuf,
        /// The I/O failure.
        source: std::io::Error,
    },
}

/// Which of Provision's model images to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageChoice {
    /// The image the active release carries: the one new indexes are embedded with.
    Active,
    /// The image with this SHA-256, such as the one an existing index recorded (ADR 0155), from
    /// any release Provision holds.
    Sha256([u8; 32]),
}

/// A model image whose bytes match the SHA-256 the release names.
pub struct ModelImage {
    model: EmbeddingModelId,
    version: String,
    sha256: [u8; 32],
    bytes: Vec<u8>,
}

impl ModelImage {
    /// The model the image holds.
    #[must_use]
    pub const fn model(&self) -> EmbeddingModelId {
        self.model
    }

    /// SHA-256 of the image, as the release names it.
    #[must_use]
    pub const fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Checks `bytes` (fetched by other means, such as a test harness) against the release's
    /// description of the image.
    ///
    /// # Errors
    ///
    /// [`ModelImageError::UnknownModel`] when the release names no known model, and
    /// `DigestMismatch` when `bytes` are not the image it names.
    pub fn verified(image: &EmbeddingModelImage, bytes: Vec<u8>) -> Result<Self, ModelImageError> {
        let artifact = &image.artifact_id;
        let model = EmbeddingModelId::from_artifact_version(&artifact.semantic_version)
            .ok_or_else(|| ModelImageError::UnknownModel(artifact.semantic_version.clone()))?;
        let length_matches = u64::try_from(bytes.len()).is_ok_and(|len| len == image.byte_length);
        if !length_matches || <[u8; 32]>::from(Sha256::digest(&bytes)) != artifact.sha256 {
            return Err(ModelImageError::DigestMismatch);
        }
        Ok(Self {
            model,
            version: artifact.semantic_version.clone(),
            sha256: artifact.sha256,
            bytes,
        })
    }
}

/// Fetches the model image `choice` names from `provision`, reusing `cache_dir` (one file per
/// image, named by its SHA-256) when it already holds it.
///
/// # Errors
///
/// [`ModelImageError::NoModel`] when the active release has no model, `NoSuchImage` when
/// Provision holds no image with the chosen SHA-256, `Provision` when a call fails,
/// `DigestMismatch` when the bytes do not match the release, and `Cache` for local I/O.
pub async fn fetch_model_image(
    agent: &ic_agent::Agent,
    provision: Principal,
    cache_dir: &Path,
    choice: ImageChoice,
) -> Result<ModelImage, ModelImageError> {
    let image = match choice {
        ImageChoice::Active => query::<Option<EmbeddingModelImage>>(
            agent,
            provision,
            "embedding_model_image",
            Encode!(),
        )
        .await?
        .ok_or(ModelImageError::NoModel)?,
        ImageChoice::Sha256(sha256) => {
            query::<Vec<EmbeddingModelImage>>(agent, provision, "embedding_model_images", Encode!())
                .await?
                .into_iter()
                .find(|image| image.artifact_id.sha256 == sha256)
                .ok_or_else(|| ModelImageError::NoSuchImage(hex(&sha256)))?
        }
    };
    let path = cache_dir.join(format!("{}.glevemb1", hex(&image.artifact_id.sha256)));
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(cached) = ModelImage::verified(&image, bytes)
    {
        return Ok(cached);
    }

    let mut bytes = Vec::with_capacity(usize::try_from(image.byte_length).unwrap_or(0));
    for chunk_index in 0..image.chunk_count {
        let chunk = query::<Result<Vec<u8>, ArtifactError>>(
            agent,
            provision,
            "embedding_model_image_chunk",
            Encode!(&image.artifact_id, &chunk_index),
        )
        .await?
        .map_err(|error| ModelImageError::Provision {
            method: "embedding_model_image_chunk",
            message: format!("{error:?}"),
        })?;
        bytes.extend_from_slice(&chunk);
    }
    let verified = ModelImage::verified(&image, bytes)?;
    write_cache(cache_dir, &path, &verified.bytes)?;
    Ok(verified)
}

/// Writes the image beside its final name and renames it, so a reader never sees half a file.
fn write_cache(cache_dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), ModelImageError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| ModelImageError::Cache { path, source }
    };
    std::fs::create_dir_all(cache_dir).map_err(io(cache_dir))?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, bytes).map_err(io(&partial))?;
    std::fs::rename(&partial, path).map_err(io(path))
}

async fn query<T: candid::CandidType + for<'de> serde::Deserialize<'de>>(
    agent: &ic_agent::Agent,
    canister: Principal,
    method: &'static str,
    args: candid::Result<Vec<u8>>,
) -> Result<T, ModelImageError> {
    let fail = |message: String| ModelImageError::Provision { method, message };
    let args = args.map_err(|error| fail(error.to_string()))?;
    let reply = agent
        .query(&canister, method)
        .with_arg(args)
        .call()
        .await
        .map_err(|error| fail(error.to_string()))?;
    Decode!(&reply, T).map_err(|error| fail(error.to_string()))
}

/// Lower-case hex of `bytes`, as image SHA-256s are written.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// An [`EmbeddingProvider`] that runs a release's model image with glev-infer.
pub struct GlevEmbedder {
    contract: EmbeddingContract,
    model: EmbeddingModelId,
    image: [u8; 32],
    embedder: TextEmbedder,
    max_tokens: usize,
}

impl GlevEmbedder {
    /// Loads `image`; documents longer than `max_tokens` tokens (special tokens included, at least
    /// 2) are cut at the end.
    ///
    /// # Errors
    ///
    /// [`ModelImageError::Invalid`] when the image does not load or embeds a different number of
    /// dimensions than its model.
    pub fn load(image: &ModelImage, max_tokens: usize) -> Result<Self, ModelImageError> {
        if max_tokens < 2 {
            return Err(ModelImageError::Invalid(
                "max_tokens must leave room for the special tokens".to_owned(),
            ));
        }
        let header: [u8; HEADER_BYTES] = image
            .bytes
            .first_chunk::<HEADER_BYTES>()
            .copied()
            .ok_or_else(|| ModelImageError::Invalid("short header".to_owned()))?;
        let layout = Layout::parse(&header).map_err(ModelImageError::Invalid)?;
        let section = |(offset, len): (u64, u64)| {
            let start = usize::try_from(offset).ok()?;
            let end = start.checked_add(usize::try_from(len).ok()?)?;
            image.bytes.get(start..end)
        };
        let (Some(tokenizer), Some(pack)) = (section(layout.tokenizer()), section(layout.pack()))
        else {
            return Err(ModelImageError::Invalid(
                "sections run past the image".to_owned(),
            ));
        };
        let embedder =
            glev_infer::assets::load(tokenizer, pack).map_err(ModelImageError::Invalid)?;
        let model = image.model;
        if embedder.model().dims() != usize::from(model.dims()) {
            return Err(ModelImageError::Invalid(format!(
                "the image embeds {} dimensions, {} has {}",
                embedder.model().dims(),
                model.name(),
                model.dims()
            )));
        }
        let contract = EmbeddingContract {
            contract_version: EMBEDDING_CONTRACT_VERSION,
            model: model.name().to_owned(),
            model_revision: Some(format!("{}#{}", image.version, hex(&image.sha256))),
            dimensions: u32::from(model.dims()),
            query_prefix: String::new(),
            passage_prefix: String::new(),
            pooling: "mean".to_owned(),
            normalized: true,
            similarity: "cosine".to_owned(),
            max_input_tokens: u32::try_from(max_tokens).ok(),
        };
        Ok(Self {
            contract,
            model,
            image: image.sha256,
            embedder,
            max_tokens,
        })
    }

    /// The model, as DDL names it and as `embed ingest --model` claims it.
    #[must_use]
    pub const fn model(&self) -> EmbeddingModelId {
        self.model
    }

    /// SHA-256 of the image, which `embed ingest --model-image` records on the index (ADR 0155).
    #[must_use]
    pub const fn image_sha256(&self) -> [u8; 32] {
        self.image
    }

    /// Embeds `text`, cut to the token limit, and reports whether it was cut.
    ///
    /// # Errors
    ///
    /// [`EmbeddingError::Provider`] when tokenizing or the forward pass fails.
    pub fn embed_document(&self, text: &str) -> Result<Embedded, EmbeddingError> {
        let mut ids = self
            .embedder
            .tokenize(text)
            .map_err(EmbeddingError::Provider)?;
        let truncated = ids.len() > self.max_tokens;
        if truncated {
            // Keep the closing special token, as the tokenizer's own truncation would.
            let last = ids.last().copied();
            ids.truncate(self.max_tokens - 1);
            ids.extend(last);
        }
        let values = self
            .embedder
            .model()
            .embed_ids(&ids)
            .map_err(EmbeddingError::Provider)?;
        Ok(Embedded { values, truncated })
    }
}

impl GlevEmbedder {
    /// A splitter that embeds documents as overlapping passages instead of cutting them: on
    /// MLDR-ja, ranking documents by their best 510-token passage (64 overlap) scored nDCG@10
    /// 0.549, against 0.320 for the first 512 tokens.
    ///
    /// # Errors
    ///
    /// [`EmbeddingError::Provider`] when `overlap` leaves no step or the window does not fit
    /// the document limit given at [`GlevEmbedder::load`].
    pub fn passages(
        &self,
        content_tokens: usize,
        overlap: usize,
    ) -> Result<GlevPassages<'_>, EmbeddingError> {
        if content_tokens.saturating_add(2) > self.max_tokens {
            return Err(EmbeddingError::Provider(format!(
                "passages of {content_tokens} tokens and their special tokens exceed the {} token limit",
                self.max_tokens
            )));
        }
        let splitter = PassageSplitter::new(&self.embedder, content_tokens, overlap)
            .map_err(EmbeddingError::Provider)?;
        Ok(GlevPassages {
            embedder: self,
            splitter,
            threads: std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
            late: PassageTokens::Skip,
        })
    }
}

/// Embeds whole documents as overlapping passages ([`GlevEmbedder::passages`]).
pub struct GlevPassages<'a> {
    embedder: &'a GlevEmbedder,
    splitter: PassageSplitter,
    threads: NonZeroUsize,
    late: PassageTokens,
}

/// Whether each passage also keeps its token vectors for `RERANK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassageTokens {
    Skip,
    Keep,
}

/// One forward pass: the passage vector and, when kept, its packed token vectors.
type Forwarded = Result<(Vec<f32>, Option<Vec<u32>>), EmbeddingError>;

impl GlevPassages<'_> {
    /// Uses at most `threads` threads for the forward passes (default: the machine's available
    /// parallelism). The vectors do not depend on it.
    #[must_use]
    pub fn with_threads(mut self, threads: NonZeroUsize) -> Self {
        self.threads = threads;
        self
    }

    /// Also keeps each passage's token vectors in the image's late-interaction format
    /// ([`EmbeddedPassage::late`]), for an index created with `late_interaction` (ADR 0157).
    ///
    /// # Errors
    ///
    /// [`EmbeddingError::Provider`] when the image has no late-interaction head.
    pub fn with_late_interaction(mut self) -> Result<Self, EmbeddingError> {
        if self.embedder.embedder.model().late().is_none() {
            return Err(EmbeddingError::Provider(
                "this model image has no late-interaction head".into(),
            ));
        }
        self.late = PassageTokens::Keep;
        Ok(self)
    }

    /// The passages of `text`, in order, each with its vector. Empty text gives none.
    ///
    /// # Errors
    ///
    /// [`EmbeddingError::Provider`] when tokenizing or the forward pass fails.
    pub fn embed(&self, text: &str) -> Result<Vec<EmbeddedPassage>, EmbeddingError> {
        self.embed_batch(&[text])
            .pop()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    /// [`Self::embed`] for several documents at once: the passages of all of them are spread
    /// over the threads, so a batch of short documents is as parallel as one long document. The
    /// results are in the order of `texts`.
    #[must_use]
    pub fn embed_batch(&self, texts: &[&str]) -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>> {
        let split: Vec<Result<Vec<Passage>, EmbeddingError>> = texts
            .iter()
            .map(|text| self.splitter.split(text).map_err(EmbeddingError::Provider))
            .collect();
        let jobs: Vec<&Passage> = split
            .iter()
            .filter_map(|passages| passages.as_ref().ok())
            .flatten()
            .collect();
        let mut vectors = self.forward_all(&jobs).into_iter();
        split
            .into_iter()
            .map(|passages| {
                passages?
                    .into_iter()
                    .map(|passage| {
                        let (values, late) = vectors.next().unwrap_or_else(|| {
                            Err(EmbeddingError::Provider(
                                "a passage was not embedded".into(),
                            ))
                        })?;
                        Ok(EmbeddedPassage {
                            values,
                            start: passage.start,
                            end: passage.end,
                            late,
                        })
                    })
                    .collect()
            })
            .collect()
    }

    /// The forward pass of every job, in job order, on up to `self.threads` threads that each
    /// take the next unclaimed job.
    fn forward_all(&self, jobs: &[&Passage]) -> Vec<Forwarded> {
        let model = self.embedder.embedder.model();
        let forward = |passage: &Passage| -> Forwarded {
            match (self.late, model.late()) {
                (PassageTokens::Keep, Some(late)) => {
                    let (values, tokens) = model
                        .embed_ids_with_late(&passage.ids)
                        .map_err(EmbeddingError::Provider)?;
                    Ok((values, Some(late.pack(&tokens))))
                }
                _ => model
                    .embed_ids(&passage.ids)
                    .map(|values| (values, None))
                    .map_err(EmbeddingError::Provider),
            }
        };
        let threads = self.threads.get().min(jobs.len());
        if threads <= 1 {
            return jobs.iter().map(|passage| forward(passage)).collect();
        }
        let next = AtomicUsize::new(0);
        let mut done: Vec<(usize, Forwarded)> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut done = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(passage) = jobs.get(index) else {
                                return done;
                            };
                            done.push((index, forward(passage)));
                        }
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| {
                    worker.join().unwrap_or_else(|_| {
                        vec![(
                            usize::MAX,
                            Err(EmbeddingError::Provider(
                                "an embedding thread panicked".into(),
                            )),
                        )]
                    })
                })
                .collect()
        });
        done.sort_by_key(|(index, _)| *index);
        if done.len() != jobs.len() || done.iter().any(|(index, _)| *index == usize::MAX) {
            let failure = || {
                Err(EmbeddingError::Provider(
                    "an embedding thread panicked".into(),
                ))
            };
            return jobs.iter().map(|_| failure()).collect();
        }
        done.into_iter().map(|(_, vector)| vector).collect()
    }
}

/// One passage of a document and its vector.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedPassage {
    /// The L2-normalized vector.
    pub values: Vec<f32>,
    /// Byte offset in the document where the passage's text starts.
    pub start: usize,
    /// Byte offset in the document where the passage's text ends.
    pub end: usize,
    /// The passage's token vectors in the image's late-interaction format, when
    /// [`GlevPassages::with_late_interaction`] asked for them.
    pub late: Option<Vec<u32>>,
}

/// One document's vector.
#[derive(Debug, Clone, PartialEq)]
pub struct Embedded {
    /// The L2-normalized vector.
    pub values: Vec<f32>,
    /// Whether the text was cut to the token limit.
    pub truncated: bool,
}

impl EmbeddingProvider for GlevEmbedder {
    fn contract(&self) -> &EmbeddingContract {
        &self.contract
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        self.embed_passage(text)
    }

    fn embed_passage(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        self.embed_document(text).map(|embedded| embedded.values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_artifact_api::types::{ArtifactId, CanisterKind};

    fn description(bytes: &[u8], version: &str) -> EmbeddingModelImage {
        EmbeddingModelImage {
            artifact_id: ArtifactId::new(
                CanisterKind::EmbeddingModel,
                version.to_owned(),
                Sha256::digest(bytes).into(),
            ),
            byte_length: u64::try_from(bytes.len()).unwrap(),
            chunk_count: 1,
        }
    }

    #[test]
    fn an_image_is_accepted_only_with_the_release_digest_and_a_known_model() {
        let bytes = b"GLEVEMB1 not really".to_vec();
        let image = description(&bytes, "bekko-embedding-v1-a8m@1");
        let verified = ModelImage::verified(&image, bytes.clone()).expect("verified");
        assert_eq!(verified.model(), EmbeddingModelId::BekkoEmbeddingV1A8m);

        let mut tampered = bytes.clone();
        tampered[0] ^= 1;
        assert!(matches!(
            ModelImage::verified(&image, tampered),
            Err(ModelImageError::DigestMismatch)
        ));
        assert!(matches!(
            ModelImage::verified(&description(&bytes, "other-model"), bytes),
            Err(ModelImageError::UnknownModel(_))
        ));
    }

    #[test]
    fn a_broken_image_does_not_load() {
        let bytes = b"GLEVEMB1".to_vec();
        let image =
            ModelImage::verified(&description(&bytes, "bekko-embedding-v1-a8m"), bytes).unwrap();
        assert!(matches!(
            GlevEmbedder::load(&image, DEFAULT_MAX_DOCUMENT_TOKENS),
            Err(ModelImageError::Invalid(_))
        ));
    }

    #[test]
    fn the_cache_is_written_whole() {
        let dir = std::env::temp_dir().join(format!("gleaph-sdk-glev-{}", std::process::id()));
        let path = dir.join("image.glevemb1");
        write_cache(&dir, &path, b"bytes").expect("write");
        assert_eq!(std::fs::read(&path).expect("read"), b"bytes");
        assert!(!path.with_extension("partial").exists());
        std::fs::remove_dir_all(dir).expect("clean up");
    }
}
