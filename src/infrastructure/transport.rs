use crate::application::RepositoryError;
use crate::domain::AppInfo;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs;

use super::RuStoreDownloader;

/// Builds a sanitized temporary file path within `base` for `app`.
///
/// `package_name` and `version_name` come from the API response and are
/// untrusted, so each is sanitized via `crate::filenames::SafeFileName` before
/// being joined to `base`. A process id + monotonic counter suffix keeps
/// concurrent runs from colliding.
pub(super) fn temp_path(base: &std::path::Path, app: &AppInfo) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "{}-{}-{}-{}.tmp",
        crate::filenames::SafeFileName::new(&app.package_name).as_str(),
        crate::filenames::SafeFileName::new(&app.version_name).as_str(),
        std::process::id(),
        n
    );
    base.join(name)
}

/// Returns the allowed uncompressed size for the artifact download.
pub(super) fn extract_size_limit(expected: u64) -> u64 {
    const MAX_EXTRACT_CAP: u64 = 8 * 1024 * 1024 * 1024;
    match expected {
        0 => MAX_EXTRACT_CAP,
        n => n.saturating_mul(10).min(MAX_EXTRACT_CAP),
    }
}

/// Absolute ceiling for the streamed download regardless of what the server
/// advertises. `expected == 0` (unknown size) falls back to this cap.
pub(super) const MAX_DOWNLOAD_CAP: u64 = 8 * 1024 * 1024 * 1024;

/// Returns the maximum number of bytes the download stream may produce.
/// `expected == 0` means "unknown" and falls back to the hard cap.
pub(super) fn download_size_limit(expected: u64) -> u64 {
    expected.max(MAX_DOWNLOAD_CAP)
}

/// Creates a temporary file at `path`, failing if the path already exists.
///
/// `create_new(true)` never truncates an existing file and never follows a
/// symlink, so a pre-created symlink at a predicted temp path cannot redirect
/// the write to an attacker-chosen target.
pub(super) async fn create_temp_file(path: &str) -> Result<fs::File, RepositoryError> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|e| RepositoryError::file_system(format!("Cannot create temporary file: {e}"), e))
}

/// Synchronous counterpart of [`create_temp_file`] for the ZIP extract step.
pub(super) fn create_temp_file_sync(path: &str) -> Result<std::fs::File, RepositoryError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| RepositoryError::file_system(format!("Cannot create temporary file: {e}"), e))
}

/// Guard that removes a temporary file on drop unless consumed (renamed).
pub(super) struct TempFileGuard {
    path: String,
    consumed: bool,
}

impl TempFileGuard {
    pub(super) fn new(path: String) -> Self {
        Self {
            path,
            consumed: false,
        }
    }

    pub(super) fn consume(&mut self) {
        self.consumed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.consumed {
            if let Err(e) = std::fs::remove_file(&self.path) {
                log::warn!("Failed to remove temp file '{}': {}", self.path, e);
            } else {
                log::info!("Cleaned up temp file: {}", self.path);
            }
        }
    }
}

/// Maps the configured request timeout (seconds) to a `Duration`.
pub(super) fn request_timeout(config: &crate::config::Config) -> std::time::Duration {
    std::time::Duration::from_secs(config.network.request_timeout_secs)
}

/// Maps the configured read timeout (seconds) to a `Duration`.
pub(super) fn read_timeout(config: &crate::config::Config) -> std::time::Duration {
    std::time::Duration::from_secs(config.network.read_timeout_secs)
}

impl RuStoreDownloader {
    /// Checks that a file path is a single, non-traversing component placed
    /// directly inside `base_dir`.
    ///
    /// The rendered file name is validated up-front (no separators, `..`, or
    /// absolute prefixes), so the final path must be exactly `base_dir` joined
    /// with one file name. The component check runs against the portion of the
    /// path *relative to* `base_dir` — not the whole absolute path — so the
    /// base directory's own root/prefix components don't trip the guard.
    pub(super) fn ensure_within_base(
        &self,
        file_path: &str,
        base_dir: &str,
    ) -> Result<(), RepositoryError> {
        let file = std::path::Path::new(file_path);
        let base = std::path::Path::new(base_dir);

        let bad = match file.strip_prefix(base) {
            Ok(relative) => relative.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            }),
            Err(_) => true,
        };

        if bad || file.parent() != Some(base) {
            return Err(RepositoryError::FileSystem {
                message: format!(
                    "File path '{}' is outside the download directory",
                    file_path
                ),
                source: None,
            });
        }
        Ok(())
    }

    pub(super) fn finalize_apk(
        &self,
        temp_file_path: &str,
        sanitized_download_path: &str,
        app_info: &AppInfo,
        temp_guard: &mut TempFileGuard,
    ) -> Result<String, RepositoryError> {
        let final_file_path = std::path::Path::new(sanitized_download_path)
            .join(crate::filenames::render_file_name(
                &self.file_name_template,
                app_info,
            ))
            .to_string_lossy()
            .to_string();

        self.ensure_within_base(&final_file_path, sanitized_download_path)?;

        match std::fs::rename(temp_file_path, &final_file_path) {
            Ok(()) => {}
            Err(first_err) => {
                if std::path::Path::new(&final_file_path).exists() {
                    // The destination already exists. On Unix `rename` would have
                    // overwritten it atomically, but on Windows it fails instead, so
                    // remove the existing file and retry.
                    std::fs::remove_file(&final_file_path).map_err(|e| {
                        RepositoryError::file_system(
                            format!("Cannot replace existing file: {e}"),
                            e,
                        )
                    })?;
                    std::fs::rename(temp_file_path, &final_file_path).map_err(|e| {
                        log::error!(
                            "Cannot rename temporary file to '{}': {}",
                            final_file_path,
                            e
                        );
                        RepositoryError::file_system(
                            format!("Cannot rename temporary file: {e}"),
                            e,
                        )
                    })?;
                } else {
                    log::error!(
                        "Cannot rename temporary file to '{}': {}",
                        final_file_path,
                        first_err
                    );
                    return Err(RepositoryError::file_system(
                        format!("Cannot rename temporary file: {first_err}"),
                        first_err,
                    ));
                }
            }
        }

        temp_guard.consume();
        log::info!("File renamed to {}", final_file_path);

        Ok(crate::filenames::clean_windows_path(&final_file_path))
    }
}
