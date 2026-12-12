//! Dynamic ONNX Runtime loader and process-global environment setup.
//!
//! Resolves the ONNX Runtime shared library without mutating process
//! environment variables (using the operator-selected `ORT_DYLIB_PATH`)
//! and initializes the global `ort` environment fallibly.
//!
//! In `ort =2.0.0-rc.15`:
//! - `ort::init_from` calls `std::env::current_exe().expect(...)` when given a
//!   relative path, so this module always resolves paths to absolute paths
//!   before calling `ort::init_from`.
//! - `ort::init_from` stores the loaded `Library` in a `OnceLock` using
//!   `get_or_try_init`, which does not cache failures.
//! - `EnvironmentBuilder::build()` stores only a `Weak` in `ort`'s global
//!   `CURRENT_ENV` slot and rejects subsequent `.build()` calls. Store the
//!   built [`Environment`] in `ORT_ENV` to keep the process-wide handle and
//!   return clones to callers such as `fastembed`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ort::environment::Environment;

use crate::error::StoreError;

static ORT_ENV: Mutex<Option<Environment>> = Mutex::new(None);

/// Resolves the operator-selected ONNX Runtime shared library path.
///
/// `env_override` must be an absolute path to an existing regular file. The
/// operator must ensure that the path and its parent directories are trusted.
pub fn resolve_ort_library_path(env_override: Option<&OsStr>) -> Result<PathBuf, StoreError> {
    let raw = env_override
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            StoreError::embeddings_runtime(
                "set ORT_DYLIB_PATH to an absolute path to a trusted ONNX Runtime library",
            )
        })?;
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(StoreError::embeddings_runtime(
            "ORT_DYLIB_PATH must be an absolute path to a trusted ONNX Runtime library",
        ));
    }
    if !path.is_file() {
        return Err(StoreError::embeddings_runtime(format!(
            "ORT_DYLIB_PATH points to {}, which is not an existing regular file",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

/// Resolves the ONNX Runtime library path from the process environment and
/// returns the shared ONNX Runtime environment.
pub fn init_ort_environment() -> Result<Environment, StoreError> {
    let env_override = std::env::var_os("ORT_DYLIB_PATH");
    let path = resolve_ort_library_path(env_override.as_deref())?;
    init_ort_environment_from(&path)
}

/// Initializes the global ONNX Runtime environment from `path` and returns
/// a shared handle.
///
/// Repeated calls after initialization return clones of the cached handle
/// for `fastembed::InitOptions::with_environment`. Failed attempts are not
/// cached.
pub fn init_ort_environment_from(path: &Path) -> Result<Environment, StoreError> {
    let mut guard = ORT_ENV.lock().map_err(|_| StoreError::LockPoisoned)?;
    if let Some(env) = guard.as_ref() {
        return Ok(env.clone());
    }

    let cwd = if path.is_absolute() {
        None
    } else {
        Some(std::env::current_dir().map_err(|err| {
            StoreError::embeddings_runtime(format!(
                "cannot resolve relative ONNX Runtime path {}: {err}",
                path.display()
            ))
        })?)
    };
    let abs_path = make_absolute(path, cwd.as_deref(), "ONNX Runtime path")?;

    let builder = ort::init_from(&abs_path).map_err(|err| map_load_error(&abs_path, err))?;
    let env = builder
        .with_name("devdocs")
        .with_telemetry(false)
        .build()
        .map_err(|err| {
            StoreError::embeddings_runtime(format!(
                "failed to build ONNX Runtime environment from {}: {err}",
                abs_path.display()
            ))
        })?;
    *guard = Some(env.clone());
    Ok(env)
}

fn make_absolute(
    path: &Path,
    current_dir: Option<&Path>,
    label: &str,
) -> Result<PathBuf, StoreError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = current_dir.ok_or_else(|| {
        StoreError::embeddings_runtime(format!(
            "cannot resolve relative {label} {}: current working directory is unavailable",
            path.display()
        ))
    })?;
    if !cwd.is_absolute() {
        return Err(StoreError::embeddings_runtime(format!(
            "cannot resolve relative {label} {}: current working directory {} is not absolute",
            path.display(),
            cwd.display()
        )));
    }
    Ok(cwd.join(path))
}

fn map_load_error(path: &Path, err: ort::LoadDynamicError) -> StoreError {
    let detail = match err {
        ort::LoadDynamicError::Dlopen {
            error,
            path: loaded_path,
        } => format!(
            "failed to load ONNX Runtime library from {}: {error}",
            loaded_path.display()
        ),
        ort::LoadDynamicError::MissingApi { path: loaded_path } => format!(
            "ONNX Runtime library {} does not export OrtGetApiBase",
            loaded_path.display()
        ),
        ort::LoadDynamicError::InvalidVersionString => format!(
            "ONNX Runtime library {} returned a malformed version string",
            path.display()
        ),
        ort::LoadDynamicError::BadVersion {
            version_str,
            path: loaded_path,
        } => format!(
            "ONNX Runtime library {} has version {version_str}, expected API >= 1.{}",
            loaded_path.display(),
            ort::MINOR_VERSION
        ),
    };
    StoreError::embeddings_runtime(detail)
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::ffi::OsStr;
    use std::fs;

    use super::{init_ort_environment_from, map_load_error, resolve_ort_library_path};
    use crate::error::StoreError;

    fn touch(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"not-a-real-dylib").unwrap();
    }

    #[test]
    fn explicit_absolute_runtime_path_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ort.lib");
        touch(&path);
        assert_eq!(
            resolve_ort_library_path(Some(path.as_os_str())).unwrap(),
            path
        );
    }

    #[test]
    fn absent_or_empty_runtime_path_is_rejected() {
        for value in [None, Some(OsStr::new(""))] {
            let err = resolve_ort_library_path(value).unwrap_err();
            assert!(matches!(err, StoreError::EmbeddingsRuntime { .. }));
            assert!(err.to_string().contains("ORT_DYLIB_PATH"));
        }
    }

    #[test]
    fn relative_runtime_path_is_rejected() {
        let err = resolve_ort_library_path(Some(OsStr::new("libonnxruntime.dylib"))).unwrap_err();
        assert!(err.to_string().contains("absolute"));
    }

    #[test]
    fn nonexistent_runtime_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.lib");
        let err = resolve_ort_library_path(Some(path.as_os_str())).unwrap_err();
        assert!(err.to_string().contains("not an existing regular file"));
    }

    #[test]
    fn init_ort_environment_from_invalid_file_returns_embeddings_runtime_error() {
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("invalid-ort.dylib");
        touch(&invalid);

        let first = init_ort_environment_from(&invalid).unwrap_err();
        assert!(matches!(first, StoreError::EmbeddingsRuntime { .. }));

        // Failures must not be cached: a second call still runs and reports an error.
        let second = init_ort_environment_from(&invalid).unwrap_err();
        assert!(matches!(second, StoreError::EmbeddingsRuntime { .. }));
    }

    #[test]
    fn map_load_error_covers_all_variants() {
        let dir = tempfile::tempdir().unwrap();
        let sample = dir.path().join("libonnxruntime.dylib");

        let Err(dlopen_err) = ort::init_from(&sample) else {
            panic!("expected ort::init_from to fail for missing library");
        };
        assert!(matches!(dlopen_err, ort::LoadDynamicError::Dlopen { .. }));
        let mapped_dlopen = map_load_error(&sample, dlopen_err);
        assert!(matches!(
            mapped_dlopen,
            StoreError::EmbeddingsRuntime { .. }
        ));
        assert!(mapped_dlopen.to_string().contains("failed to load"));

        let missing_api = map_load_error(
            &sample,
            ort::LoadDynamicError::MissingApi {
                path: sample.clone(),
            },
        );
        assert!(missing_api.to_string().contains("OrtGetApiBase"));

        let invalid_ver = map_load_error(&sample, ort::LoadDynamicError::InvalidVersionString);
        assert!(invalid_ver.to_string().contains("malformed version string"));

        let bad_ver = map_load_error(
            &sample,
            ort::LoadDynamicError::BadVersion {
                version_str: String::from("1.10.0"),
                path: sample.clone(),
            },
        );
        assert!(bad_ver.to_string().contains("1.10.0"));
    }
}
