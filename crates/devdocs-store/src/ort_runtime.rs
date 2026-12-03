//! Dynamic ONNX Runtime loader and process-global environment setup.
//!
//! Resolves the ONNX Runtime shared library without mutating process
//! environment variables (`ORT_DYLIB_PATH` first, then sibling files next to
//! the executable) and initializes the global `ort` environment fallibly.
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

#[cfg(target_os = "macos")]
const CANDIDATE_NAMES: &[&str] = &["libonnxruntime.1.31.0.dylib", "libonnxruntime.dylib"];
#[cfg(target_os = "linux")]
const CANDIDATE_NAMES: &[&str] = &["libonnxruntime.so.1.31.0", "libonnxruntime.so"];
#[cfg(target_os = "windows")]
const CANDIDATE_NAMES: &[&str] = &["onnxruntime.dll"];
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const CANDIDATE_NAMES: &[&str] = &[];

static ORT_ENV: Mutex<Option<Environment>> = Mutex::new(None);

/// Resolves the ONNX Runtime shared library path from an explicit override or
/// the executable directory.
///
/// Precedence:
/// 1. Non-empty `env_override` (`ORT_DYLIB_PATH`), resolved against
///    `current_dir` when relative.
/// 2. Sibling library in the parent directory of `current_exe`, checked in
///    platform candidate order.
pub fn resolve_ort_library_path(
    env_override: Option<&OsStr>,
    current_exe: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<PathBuf, StoreError> {
    if let Some(raw_override) = env_override.filter(|value| !value.is_empty()) {
        let candidate = Path::new(raw_override);
        let resolved = make_absolute(candidate, current_dir, "ORT_DYLIB_PATH")?;
        if resolved.is_file() {
            return Ok(resolved);
        }
        return Err(StoreError::embeddings_runtime(format!(
            "ORT_DYLIB_PATH points to {}, which is not an existing regular file",
            resolved.display()
        )));
    }

    let exe = current_exe.ok_or_else(|| {
        StoreError::embeddings_runtime(
            "cannot resolve ONNX Runtime library next to executable: current executable path is unavailable; set ORT_DYLIB_PATH",
        )
    })?;
    let abs_exe = make_absolute(exe, current_dir, "current executable path")?;
    let exe_dir = abs_exe.parent().ok_or_else(|| {
        StoreError::embeddings_runtime(format!(
            "cannot resolve ONNX Runtime library: executable {} has no parent directory; set ORT_DYLIB_PATH",
            abs_exe.display()
        ))
    })?;

    for name in CANDIDATE_NAMES {
        let candidate = exe_dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(StoreError::embeddings_runtime(format!(
        "ONNX Runtime library not found in executable directory {} (tried: {}); set ORT_DYLIB_PATH",
        exe_dir.display(),
        CANDIDATE_NAMES.join(", ")
    )))
}

/// Resolves the ONNX Runtime library path from the process environment and
/// returns the shared ONNX Runtime environment.
pub fn init_ort_environment() -> Result<Environment, StoreError> {
    let env_override = std::env::var_os("ORT_DYLIB_PATH");
    let current_exe = std::env::current_exe().ok();
    let current_dir = std::env::current_dir().ok();
    let path = resolve_ort_library_path(
        env_override.as_deref(),
        current_exe.as_deref(),
        current_dir.as_deref(),
    )?;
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
    use std::path::PathBuf;

    use super::{
        CANDIDATE_NAMES, init_ort_environment_from, map_load_error, resolve_ort_library_path,
    };
    use crate::error::StoreError;

    fn touch(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"not-a-real-dylib").unwrap();
    }

    #[test]
    fn ort_dylib_path_takes_precedence_over_sibling_library() {
        let dir = tempfile::tempdir().unwrap();
        let override_path = dir.path().join("custom").join("ort-override.lib");
        let exe_path = dir.path().join("bin").join("devdocs");
        let sibling = dir.path().join("bin").join(CANDIDATE_NAMES[0]);
        touch(&override_path);
        touch(&sibling);

        let resolved = resolve_ort_library_path(
            Some(override_path.as_os_str()),
            Some(&exe_path),
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(resolved, override_path);
    }

    #[test]
    fn empty_ort_dylib_path_falls_back_to_sibling_library() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("bin").join("devdocs");
        let sibling = dir.path().join("bin").join(CANDIDATE_NAMES[0]);
        touch(&sibling);

        let resolved =
            resolve_ort_library_path(Some(OsStr::new("")), Some(&exe_path), Some(dir.path()))
                .unwrap();
        assert_eq!(resolved, sibling);
    }

    #[test]
    fn relative_ort_dylib_path_resolves_against_current_dir() {
        let dir = tempfile::tempdir().unwrap();
        let rel = PathBuf::from("libs").join("custom-ort.bin");
        let abs = dir.path().join(&rel);
        touch(&abs);

        let resolved =
            resolve_ort_library_path(Some(rel.as_os_str()), None, Some(dir.path())).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, abs);
    }

    #[test]
    fn sibling_lookup_prefers_versioned_name_and_falls_back_to_unversioned() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("bin").join("devdocs");
        let last = *CANDIDATE_NAMES.last().unwrap();
        let unversioned = dir.path().join("bin").join(last);
        touch(&unversioned);

        let resolved = resolve_ort_library_path(None, Some(&exe_path), Some(dir.path())).unwrap();
        assert_eq!(resolved, unversioned);

        if CANDIDATE_NAMES.len() > 1 {
            let versioned = dir.path().join("bin").join(CANDIDATE_NAMES[0]);
            touch(&versioned);
            let preferred =
                resolve_ort_library_path(None, Some(&exe_path), Some(dir.path())).unwrap();
            assert_eq!(preferred, versioned);
        }
    }

    #[test]
    fn missing_ort_dylib_path_target_returns_embeddings_runtime_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.dylib");

        let err = resolve_ort_library_path(Some(missing.as_os_str()), None, Some(dir.path()))
            .unwrap_err();
        assert!(matches!(err, StoreError::EmbeddingsRuntime { .. }));
        assert!(err.to_string().contains("ORT_DYLIB_PATH"));
    }

    #[test]
    fn missing_sibling_library_returns_embeddings_runtime_error() {
        let dir = tempfile::tempdir().unwrap();
        let exe_dir = dir.path().join("bin");
        fs::create_dir_all(&exe_dir).unwrap();
        let exe_path = exe_dir.join("devdocs");

        let err = resolve_ort_library_path(None, Some(&exe_path), Some(dir.path())).unwrap_err();
        assert!(matches!(err, StoreError::EmbeddingsRuntime { .. }));
        let msg = err.to_string();
        assert!(msg.contains(&exe_dir.display().to_string()));
        assert!(msg.contains("ORT_DYLIB_PATH"));
        for candidate in CANDIDATE_NAMES {
            assert!(
                msg.contains(candidate),
                "missing candidate {candidate} in {msg}"
            );
        }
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

    #[test]
    fn relative_ort_dylib_path_without_current_dir_returns_error() {
        let err = resolve_ort_library_path(Some(OsStr::new("libonnxruntime.dylib")), None, None)
            .unwrap_err();
        assert!(matches!(err, StoreError::EmbeddingsRuntime { .. }));
        assert!(err.to_string().contains("current working directory"));
    }
}
