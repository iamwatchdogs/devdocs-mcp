//! Compact binary vectors used by the optional embedding index.

use crate::StoreError;

/// Sign bits followed by an IEEE 754 little-endian f32 norm.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantizedVector {
    pub(crate) bytes: Vec<u8>,
    pub(crate) dims: usize,
}

impl QuantizedVector {
    /// Quantizes a finite, non-empty embedding. Bit zero represents the first dimension.
    pub fn from_f32(values: &[f32]) -> Result<Self, StoreError> {
        if values.is_empty() || values.iter().any(|v| !v.is_finite()) {
            return Err(StoreError::InvalidEmbeddings(
                "embedding must be non-empty and finite",
            ));
        }
        let norm = values
            .iter()
            .fold(0.0_f32, |norm, value| norm.hypot(*value));
        if !norm.is_finite() {
            return Err(StoreError::InvalidEmbeddings(
                "embedding norm is not finite",
            ));
        }
        let mut bytes = vec![0; values.len().div_ceil(8)];
        for (index, value) in values.iter().enumerate() {
            if *value >= 0.0 {
                bytes[index / 8] |= 1 << (index % 8);
            }
        }
        bytes.extend_from_slice(&norm.to_le_bytes());
        Ok(Self {
            bytes,
            dims: values.len(),
        })
    }
}
