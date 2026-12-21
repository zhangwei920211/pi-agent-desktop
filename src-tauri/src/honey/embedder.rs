use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

use crate::honey::error::{HoneyError, HoneyResult};

/// Fixed embedding vector width matching `AllMiniLML6V2` and `vec0` (`float[384]`) schemas.
pub const EMBEDDING_DIM: usize = 384;

/// Abstraction over dense text embedding generation for offline tests and production ONNX inference.
pub trait Embedder: Send + Sync {
    fn embed_texts(&self, texts: &[String]) -> HoneyResult<Vec<Vec<f32>>>;

    fn embed_query(&self, query: &str) -> HoneyResult<Vec<f32>> {
        let single = [query.to_owned()];
        let mut results = self.embed_texts(&single)?;
        results.pop().ok_or_else(|| {
            HoneyError::Internal("embedder returned zero vectors for query".to_owned())
        })
    }
}

/// Production local embedder backed by `fastembed-rs` (`AllMiniLML6V2`, 384-d) with lazy initialization.
///
/// Initialization is guarded separately from inference so callers waiting on ONNX model loading do not
/// share a coarse `Option` lock; `TextEmbedding::embed(&mut self, ...)` requires exclusive mutable access
/// in `fastembed 7.8`, so the inference guard is released immediately after `embed` before L2 normalization.
pub struct FastEmbedder {
    models_dir: PathBuf,
    init_lock: Mutex<Option<Arc<Mutex<TextEmbedding>>>>,
}

impl FastEmbedder {
    pub fn new(models_dir: PathBuf) -> Self {
        Self {
            models_dir,
            init_lock: Mutex::new(None),
        }
    }

    pub fn arc(honey_dir: &Path) -> Arc<dyn Embedder> {
        Arc::new(Self::new(honey_dir.join("models")))
    }

    fn get_or_init_model(&self) -> HoneyResult<Arc<Mutex<TextEmbedding>>> {
        let mut guard = self
            .init_lock
            .lock()
            .map_err(|err| HoneyError::Internal(format!("embedder init mutex poisoned: {err}")))?;
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        std::fs::create_dir_all(&self.models_dir)?;
        let options = TextInitOptions::new(EmbeddingModel::AllMiniLML6V2)
            .with_cache_dir(self.models_dir.clone())
            .with_show_download_progress(false);
        let initialized = TextEmbedding::try_new(options).map_err(|err| {
            HoneyError::Internal(format!(
                "failed to initialize fastembed AllMiniLML6V2 in {}: {err}",
                self.models_dir.display()
            ))
        })?;
        let model = Arc::new(Mutex::new(initialized));
        *guard = Some(Arc::clone(&model));
        Ok(model)
    }
}

impl Embedder for FastEmbedder {
    fn embed_texts(&self, texts: &[String]) -> HoneyResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let model_lock = self.get_or_init_model()?;
        let embeddings = {
            let mut model = model_lock.lock().map_err(|err| {
                HoneyError::Internal(format!("embedder inference mutex poisoned: {err}"))
            })?;
            model
                .embed(texts, None)
                .map_err(|err| HoneyError::Internal(format!("fastembed inference failed: {err}")))?
        };

        let mut normalized = Vec::with_capacity(embeddings.len());
        for vec in embeddings {
            if vec.len() != EMBEDDING_DIM {
                return Err(HoneyError::Internal(format!(
                    "expected {EMBEDDING_DIM}-d embedding, got {}-d",
                    vec.len()
                )));
            }
            normalized.push(l2_normalize(vec));
        }
        Ok(normalized)
    }
}

/// Normalizes a dense float vector onto the unit hypersphere when its norm is positive.
pub fn l2_normalize(mut vec: Vec<f32>) -> Vec<f32> {
    let sum_sq: f64 = vec.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
    if sum_sq > f64::EPSILON {
        let inv_norm = (1.0 / sum_sq.sqrt()) as f32;
        for component in &mut vec {
            *component *= inv_norm;
        }
    }
    vec
}

/// Deterministic offline 384-d embedder for unit tests (zero network downloads).
///
/// Maps domain concept clusters and subword/token hashes into separate dimension bands
/// so paraphrases exhibit low L2 distance while unrelated negative-control queries remain near-orthogonal.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct DeterministicMockEmbedder;

#[cfg(test)]
impl DeterministicMockEmbedder {
    pub fn arc() -> Arc<dyn Embedder> {
        Arc::new(Self)
    }

    fn encode(text: &str) -> Vec<f32> {
        const CONCEPT_BAND: usize = 64;
        const LEXICAL_BAND_START: usize = 64;
        const LEXICAL_BAND_LEN: usize = EMBEDDING_DIM - LEXICAL_BAND_START;

        let mut vec = vec![0.0_f32; EMBEDDING_DIM];
        let mut tokens = Vec::new();
        let mut current = String::new();
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    current.push(lower);
                }
            } else if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            tokens.push(current);
        }

        for token in &tokens {
            if let Some(concept_idx) = domain_concept_bucket(token) {
                vec[concept_idx % CONCEPT_BAND] += 2.5;
            } else if !is_noise_word(token) {
                let hash = fnv1a_64(token.as_bytes());
                let idx = LEXICAL_BAND_START + (hash as usize % LEXICAL_BAND_LEN);
                let sign = if (hash >> 32) & 1 == 0 { 1.0 } else { -1.0 };
                vec[idx] += sign;
            }
        }

        if vec.iter().all(|v| *v == 0.0) {
            let fallback = fnv1a_64(text.as_bytes()) as usize % LEXICAL_BAND_LEN;
            vec[LEXICAL_BAND_START + fallback] = 1.0;
        }

        l2_normalize(vec)
    }
}

#[cfg(test)]
impl Embedder for DeterministicMockEmbedder {
    fn embed_texts(&self, texts: &[String]) -> HoneyResult<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| Self::encode(t)).collect())
    }
}

#[cfg(test)]
fn domain_concept_bucket(token: &str) -> Option<usize> {
    match token {
        "pline" | "polyline" | "multisegment" | "segment" | "segments" | "connected" | "curve"
        | "curves" | "vertex" | "vertices" => Some(0),
        "extrude" | "extrusion" | "solid" | "solids" | "height" | "depth" | "3d" | "loft" => {
            Some(4)
        }
        "layer" | "layers" | "freeze" | "thaw" | "visibility" | "color" => Some(8),
        "plot" | "plotter" | "print" | "printing" | "paper" | "margin" | "layout" => Some(12),
        "offset" | "parallel" | "concentric" | "duplicate" => Some(16),
        "dimension" | "dim" | "measure" | "annotation" | "linear" => Some(20),
        "trim" | "extend" | "clip" | "shorten" => Some(24),
        "block" | "insert" | "symbol" | "library" => Some(28),
        "ribbon" | "toolbar" | "menu" | "panel" | "button" => Some(32),
        _ => None,
    }
}

#[cfg(test)]
fn is_noise_word(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "the"
            | "to"
            | "of"
            | "in"
            | "on"
            | "for"
            | "with"
            | "and"
            | "or"
            | "is"
            | "are"
            | "was"
            | "be"
            | "how"
            | "what"
            | "when"
            | "where"
            | "why"
            | "do"
            | "does"
            | "can"
            | "use"
            | "using"
            | "via"
            | "from"
            | "by"
            | "this"
            | "that"
            | "it"
            | "make"
            | "create"
            | "draw"
            | "command"
            | "tool"
    )
}

#[cfg(test)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cosine(a: &[f32], b: &[f32]) -> f64 {
        a.iter()
            .zip(b.iter())
            .map(|(x, y)| f64::from(*x) * f64::from(*y))
            .sum()
    }

    #[test]
    fn fast_embedder_construction_is_lazy_and_empty_batch_makes_no_io() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_models = dir.path().join("nonexistent-models-cache");
        let embedder = FastEmbedder::new(missing_models.clone());
        assert!(!missing_models.exists());
        let empty = embedder.embed_texts(&[]).expect("empty batch");
        assert!(empty.is_empty());
        assert!(!missing_models.exists());
    }

    #[test]
    fn mock_embedder_produces_unit_384d_vectors_and_separates_paraphrase_from_noise() {
        let embedder = DeterministicMockEmbedder::arc();
        let vectors = embedder
            .embed_texts(&[
                "Create a connected multi-segment polyline with PLINE".to_owned(),
                "how to construct continuous curve segments".to_owned(),
                "sourdough bread starter fermentation baking recipe".to_owned(),
            ])
            .expect("mock embed");

        assert_eq!(vectors.len(), 3);
        for vec in &vectors {
            assert_eq!(vec.len(), EMBEDDING_DIM);
            let norm: f64 = vec
                .iter()
                .map(|v| f64::from(*v) * f64::from(*v))
                .sum::<f64>()
                .sqrt();
            assert!((norm - 1.0).abs() < 1e-4, "expected unit norm, got {norm}");
        }

        let sim_paraphrase = cosine(&vectors[0], &vectors[1]);
        let sim_noise = cosine(&vectors[0], &vectors[2]);
        assert!(
            sim_paraphrase > 0.7 && sim_noise.abs() < 0.05,
            "paraphrase sim ({sim_paraphrase}) must dwarf negative control ({sim_noise})"
        );
    }
}
