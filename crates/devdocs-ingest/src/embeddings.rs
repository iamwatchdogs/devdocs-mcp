//! Local embedding of prepared chunks.

use devdocs_store::{NewChunk, QuantizedVector};
use fastembed::{
    InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel,
};
use hf_hub::Cache;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

use crate::{IngestError, error::EmbeddingError};

const MODEL_DIMENSIONS: usize = 384;
const MODEL_REPOSITORY: &str = "Xenova/bge-small-en-v1.5";
// Bump the input version when segmentation or embedding text changes.
const FORMAT_VERSION: &str = "bge-small-en-v1.5/input-v1/cls/fastembed-7.8.0/binary-v1";

fn read_model_file(path: &std::path::Path) -> Result<Vec<u8>, EmbeddingError> {
    std::fs::read(path).map_err(|source| EmbeddingError::ReadModelFile {
        path: path.to_owned(),
        source,
    })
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
        let path = repo
            .get(name)
            .ok_or_else(|| EmbeddingError::MissingModelFile {
                name: name.to_owned(),
            })?;
        let bytes = read_model_file(&path)?;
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
    .map_err(|error| EmbeddingError::Initialization(error.into()))?;
    let texts: Vec<&str> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
    let values = embedder
        .embed(texts, None)
        .map_err(|error| EmbeddingError::Inference(error.into()))?;
    if values.len() != chunks.len() || values.iter().any(|value| value.len() != MODEL_DIMENSIONS) {
        return Err(EmbeddingError::InvalidOutputShape.into());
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
    fn unreadable_model_file_retains_path_and_io_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.onnx");
        let error = read_model_file(&path).unwrap_err();
        assert!(std::error::Error::source(&error).is_some());
        match error {
            EmbeddingError::ReadModelFile {
                path: actual,
                source,
            } => {
                assert_eq!(actual, path);
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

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
