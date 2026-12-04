//! Local embedding of prepared chunks.

use devdocs_store::{NewChunk, QuantizedVector};
use fastembed::{
    InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel,
};
use hf_hub::Cache;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

use crate::IngestError;

const MODEL_DIMENSIONS: usize = 384;
const MODEL_REPOSITORY: &str = "Xenova/bge-small-en-v1.5";
// Bump the input version when segmentation or embedding text changes.
const FORMAT_VERSION: &str = "bge-small-en-v1.5/input-v1/cls/fastembed-7.8.0/binary-v1";

fn failure(error: impl std::fmt::Display) -> IngestError {
    IngestError::Embedding(error.to_string())
}

pub(crate) fn embed_chunks(
    chunks: &[NewChunk],
) -> Result<(Vec<QuantizedVector>, String), IngestError> {
    let environment = devdocs_store::init_ort_environment()?;
    let cache = if std::env::var_os("HF_HOME").is_some() {
        Cache::from_env()
    } else {
        Cache::new(fastembed::get_cache_dir().into())
    };
    let repo = cache.model(MODEL_REPOSITORY.to_owned());
    let mut digest = Sha256::new();
    digest.update(FORMAT_VERSION.as_bytes());
    let mut load = |name: &str| -> Result<Vec<u8>, IngestError> {
        let path = repo.get(name).ok_or_else(|| {
            failure(format!(
                "model file {name} is missing from the cache; see README for download instructions"
            ))
        })?;
        let bytes = std::fs::read(path).map_err(failure)?;
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(&bytes);
        Ok(bytes)
    };
    let onnx = load("onnx/model.onnx")?;
    let tokenizer = TokenizerFiles {
        tokenizer_file: load("tokenizer.json")?,
        config_file: load("config.json")?,
        special_tokens_map_file: load("special_tokens_map.json")?,
        tokenizer_config_file: load("tokenizer_config.json")?,
    };
    let hash = digest
        .finalize()
        .iter()
        .fold(String::new(), |mut hash, byte| {
            let _ = write!(hash, "{byte:02x}");
            hash
        });
    let model_id = format!("{FORMAT_VERSION}/{hash}");
    let model = UserDefinedEmbeddingModel::new(onnx, tokenizer).with_pooling(Pooling::Cls);
    let mut embedder = TextEmbedding::try_new_from_user_defined(
        model,
        InitOptionsUserDefined::new().with_environment(environment),
    )
    .map_err(failure)?;
    let texts: Vec<&str> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
    let values = embedder.embed(texts, None).map_err(failure)?;
    if values.len() != chunks.len() || values.iter().any(|value| value.len() != MODEL_DIMENSIONS) {
        return Err(IngestError::Embedding(
            "model returned an unexpected vector count or dimension".to_owned(),
        ));
    }
    let vectors = values
        .iter()
        .map(|value| QuantizedVector::from_f32(value))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((vectors, model_id))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    #[ignore = "requires the model cache and ONNX Runtime"]
    fn real_model_produces_a_quantized_vector() {
        let chunk = NewChunk {
            section_path: vec![],
            symbols: vec![],
            symbol: None,
            text: "An example passage.".to_owned(),
            token_count: 3,
            content_hash: [0; 32],
            ordinal: 0,
            page_url: None,
            quarantined: false,
            review_flagged: false,
            rule_names: vec![],
            code_caution: false,
            extractor: "test".to_owned(),
        };
        let (vectors, identity) = embed_chunks(&[chunk]).unwrap();
        assert_eq!(vectors.len(), 1);
        assert!(identity.starts_with(FORMAT_VERSION));
    }
}
