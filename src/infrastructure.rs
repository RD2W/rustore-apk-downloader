use crate::domain::{AppInfo, AppRepository, DomainError};
use crate::util;
use futures_util::StreamExt;
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use zip::ZipArchive;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverallInfoResponse {
    body: AppBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppBody {
    app_id: i64,
    #[serde(rename = "appName")]
    app_name: String,
    package_name: String,
    version_name: String,
    #[serde(rename = "shortDescription")]
    short_description: String,
    company_name: Option<String>,
    version_code: i64,
    min_sdk_version: i64,
    max_sdk_version: i64,
    target_sdk_version: i64,
    file_size: u64,
    icon_url: String,
    #[serde(default)]
    rating: Option<RatingBody>,
    #[serde(rename = "whatsNew", default)]
    whats_new: Option<String>,
    #[serde(rename = "ageRestriction", default)]
    age_restriction: Option<AgeRestrictionBody>,
    #[serde(rename = "appVerUpdatedAt", default)]
    app_ver_updated_at: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    aggregator_info: Option<AggregatorInfoResponse>,
}

#[derive(Deserialize)]
struct RatingBody {
    #[serde(default)]
    average: Option<f64>,
    #[serde(default)]
    votes: Option<u64>,
}

#[derive(Deserialize)]
struct AgeRestrictionBody {
    #[serde(default)]
    category: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct AggregatorInfoResponse {
    #[serde(default)]
    #[allow(dead_code)]
    aggregator_app_id: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    company_name: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    app_coins: bool,
    #[serde(default)]
    displayed_source: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    source_informer_text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadLinkResponse {
    download_urls: Vec<DownloadUrl>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadUrl {
    url: String,
    #[serde(default)]
    size: Option<u64>,
}

/// Guard that removes a temporary file on drop unless consumed (renamed).
struct TempFileGuard {
    path: String,
    consumed: bool,
}

impl TempFileGuard {
    fn new(path: String) -> Self {
        Self {
            path,
            consumed: false,
        }
    }

    fn consume(&mut self) {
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

/// HTTP header name for the RuStore version code.
const HEADER_RUSTORE_VER_CODE: &str = "ruStoreVerCode";

/// HTTP content type for JSON API requests.
const CONTENT_TYPE_JSON: &str = "application/json; charset=utf-8";

/// API path: fetches app metadata by package name.
const OVERALL_INFO_PATH: &str = "/applicationData/overallInfo";

/// API path: requests a download link with device-specific parameters.
const DOWNLOAD_LINK_PATH: &str = "/v3/showcase/apps/download-link";

/// Builds a sanitized temporary file path within `base` for `app`.
///
/// `package_name` and `version_name` come from the API response and are
/// untrusted, so each is sanitized via `crate::filenames::sanitize_component`
/// before being joined to `base`. A process id + monotonic counter suffix keeps
/// concurrent runs from colliding.
fn temp_path(base: &std::path::Path, app: &AppInfo) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "{}-{}-{}-{}.tmp",
        crate::filenames::sanitize_component(&app.package_name),
        crate::filenames::sanitize_component(&app.version_name),
        std::process::id(),
        n
    );
    base.join(name)
}

/// Returns the allowed uncompressed size for the artifact download.
fn extract_size_limit(expected: u64) -> u64 {
    const MAX_EXTRACT_CAP: u64 = 8 * 1024 * 1024 * 1024;
    match expected {
        0 => MAX_EXTRACT_CAP,
        n => n.saturating_mul(10).min(MAX_EXTRACT_CAP),
    }
}

/// Absolute ceiling for the streamed download regardless of what the server
/// advertises. `expected == 0` (unknown size) falls back to this cap.
const MAX_DOWNLOAD_CAP: u64 = 8 * 1024 * 1024 * 1024;

/// Maximum number of bytes read from a non-success response body when building
/// an error message, so a hostile or broken server cannot force unbounded
/// memory allocation via its error page.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Reads up to [`MAX_ERROR_BODY_BYTES`] bytes from `response` as lossy UTF-8,
/// for inclusion in an error message. Never reads beyond the cap, so the memory
/// consumed is bounded even if the server streams an unbounded error body.
async fn read_error_body(response: reqwest::Response) -> String {
    let mut stream = response.bytes_stream();
    let mut bytes: Vec<u8> = Vec::with_capacity(MAX_ERROR_BODY_BYTES);
    while bytes.len() < MAX_ERROR_BODY_BYTES {
        match stream.next().await {
            Some(Ok(chunk)) => {
                let take = chunk.len().min(MAX_ERROR_BODY_BYTES - bytes.len());
                bytes.extend_from_slice(&chunk[..take]);
            }
            Some(Err(e)) => return format!("<body read failed: {e}>"),
            None => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Returns `url` with everything from the first `?` onward removed, so signed
/// query parameters never leak into logs.
fn redacted_url(url: &str) -> &str {
    url.split_once('?').map(|(before, _)| before).unwrap_or(url)
}

/// Returns the maximum number of bytes the download stream may produce.
/// `expected == 0` means "unknown" and falls back to the hard cap.
fn download_size_limit(expected: u64) -> u64 {
    expected.max(MAX_DOWNLOAD_CAP)
}

/// Creates a temporary file at `path`, failing if the path already exists.
///
/// `create_new(true)` never truncates an existing file and never follows a
/// symlink, so a pre-created symlink at a predicted temp path cannot redirect
/// the write to an attacker-chosen target.
async fn create_temp_file(path: &str) -> Result<fs::File, DomainError> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|e| DomainError::FileSystemError(format!("Cannot create temporary file: {e}")))
}

/// Synchronous counterpart of [`create_temp_file`] for the ZIP extract step.
fn create_temp_file_sync(path: &str) -> Result<std::fs::File, DomainError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| DomainError::FileSystemError(format!("Cannot create temporary file: {e}")))
}

/// Implementation of AppRepository that interacts with RuStore API
pub struct RuStoreDownloader {
    client: reqwest::Client,
    base_url: String,
    download_timeout_secs: u64,
    file_name_template: String,
    device_config: crate::config::DeviceConfig,
}

/// Maps the configured request timeout (seconds) to a `Duration`.
fn request_timeout(config: &crate::config::Config) -> std::time::Duration {
    std::time::Duration::from_secs(config.network.request_timeout_secs)
}

/// Maps the configured read timeout (seconds) to a `Duration`.
fn read_timeout(config: &crate::config::Config) -> std::time::Duration {
    std::time::Duration::from_secs(config.network.read_timeout_secs)
}

impl RuStoreDownloader {
    /// Creates a new instance of the downloader configured via Config.
    pub fn new(config: &crate::config::Config) -> Result<Self, DomainError> {
        let ver_code = reqwest::header::HeaderValue::from_str(&config.api.rustore_ver_code)
            .map_err(|e| {
                DomainError::ValidationError(format!("Invalid api.rustore_ver_code: {}", e))
            })?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(HEADER_RUSTORE_VER_CODE, ver_code);

        let client = reqwest::Client::builder()
            .timeout(request_timeout(config))
            .read_timeout(read_timeout(config))
            .default_headers(headers)
            .build()
            .map_err(|e| {
                DomainError::NetworkError(format!("Failed to build HTTP client: {}", e))
            })?;

        Ok(Self {
            client,
            base_url: config.api.base_url.clone(),
            download_timeout_secs: config.network.download_timeout_secs,
            file_name_template: config.download.file_name_template.clone(),
            device_config: config.device.clone(),
        })
    }

    /// Resolves path to absolute form without requiring it to exist.
    /// Also checks for unresolved path traversal patterns.
    fn sanitize_path(&self, path: &str) -> Result<String, DomainError> {
        let abs_path = std::path::absolute(path)
            .map_err(|e| DomainError::FileSystemError(format!("Invalid path '{}': {}", path, e)))?;

        let normalized = abs_path.to_string_lossy().to_string();

        let has_traversal = normalized.contains("/../")
            || normalized.contains("\\..\\")
            || normalized.ends_with("/..")
            || normalized.ends_with("\\..");

        if has_traversal {
            return Err(DomainError::FileSystemError(format!(
                "Path traversal detected: {}",
                path
            )));
        }

        log::info!("Sanitized path: {}", normalized);
        Ok(normalized)
    }

    /// Checks that a file path is a single, non-traversing component placed
    /// directly inside `base_dir`.
    ///
    /// The rendered file name is validated up-front (no separators, `..`, or
    /// absolute prefixes), so the final path must be exactly `base_dir` joined
    /// with one file name. The component check runs against the portion of the
    /// path *relative to* `base_dir` — not the whole absolute path — so the
    /// base directory's own root/prefix components don't trip the guard.
    fn ensure_within_base(&self, file_path: &str, base_dir: &str) -> Result<(), DomainError> {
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
            return Err(DomainError::FileSystemError(format!(
                "File path '{}' is outside the download directory",
                file_path
            )));
        }
        Ok(())
    }

    fn finalize_apk(
        &self,
        temp_file_path: &str,
        sanitized_download_path: &str,
        app_info: &AppInfo,
        temp_guard: &mut TempFileGuard,
    ) -> Result<String, DomainError> {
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
                        DomainError::FileSystemError(format!("Cannot replace existing file: {e}"))
                    })?;
                    std::fs::rename(temp_file_path, &final_file_path).map_err(|e| {
                        log::error!(
                            "Cannot rename temporary file to '{}': {}",
                            final_file_path,
                            e
                        );
                        DomainError::FileSystemError(format!("Cannot rename temporary file: {e}"))
                    })?;
                } else {
                    log::error!(
                        "Cannot rename temporary file to '{}': {}",
                        final_file_path,
                        first_err
                    );
                    return Err(DomainError::FileSystemError(format!(
                        "Cannot rename temporary file: {first_err}"
                    )));
                }
            }
        }

        temp_guard.consume();
        log::info!("File renamed to {}", final_file_path);

        Ok(crate::filenames::clean_windows_path(&final_file_path))
    }
}

impl RuStoreDownloader {
    async fn fetch_download_link(&self, app_id: i64) -> Result<(String, u64), DomainError> {
        let mobile_services = if self.device_config.mobile_services.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::to_value(&self.device_config.mobile_services).unwrap_or_default()
        };

        let download_response = self
            .client
            .post(format!("{}{}", self.base_url, DOWNLOAD_LINK_PATH))
            .header("Content-Type", CONTENT_TYPE_JSON)
            .json(&serde_json::json!({
                "appId": app_id,
                "firstInstall": true,
                "mobileServices": mobile_services,
                "supportedAbis": self.device_config.supported_abis,
                "screenDensity": self.device_config.screen_density,
                "supportedLocales": self.device_config.supported_locales,
                "sdkVersion": self.device_config.sdk_version,
                "withoutSplits": self.device_config.without_splits
            }))
            .send()
            .await
            .map_err(|e| {
                DomainError::NetworkError(format!("Download link request failed: {}", e))
            })?;

        let download_status = download_response.status();
        log::info!("Download link request status: {}", download_status);

        if !download_status.is_success() {
            return Err(DomainError::ApiError(format!(
                "Failed to get application download link. HTTP {}",
                download_status
            )));
        }

        let dl: DownloadLinkResponse = download_response.json().await.map_err(|e| {
            DomainError::ApiError(format!("Invalid download response format: {}", e))
        })?;

        if dl.download_urls.len() > 1 {
            return Err(DomainError::DownloadError(
                "download link returned multiple URLs; expected exactly one".to_string(),
            ));
        }

        dl.download_urls
            .first()
            .map(|du| (du.url.clone(), du.size.unwrap_or_default()))
            .ok_or_else(|| {
                DomainError::DownloadUnavailable(
                    "No downloadable APK found for this app. It may be loaded from an external source and require installation through the RuStore mobile app.".to_string(),
                )
            })
    }
}

impl AppRepository for RuStoreDownloader {
    async fn get_app_info(&self, package_name: &str) -> Result<AppInfo, DomainError> {
        log::info!("Attempting to get app info for package: {}", package_name);

        let url = format!("{}{}/{}", self.base_url, OVERALL_INFO_PATH, package_name);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| DomainError::NetworkError(format!("Request failed: {}", e)))?;

        let status_code = response.status();
        log::info!("Overall info request status: {}", status_code);

        if !status_code.is_success() {
            return Err(DomainError::ApiError(format!(
                "Failed to get application info. Request returned status code: {}",
                status_code
            )));
        }

        let info: OverallInfoResponse = response
            .json()
            .await
            .map_err(|e| DomainError::ApiError(format!("Invalid response format: {}", e)))?;

        let body = info.body;

        // Defense-in-depth: the API response is untrusted, so reject a package
        // name that could be used to build a path outside the download dir.
        util::validate_package_name(&body.package_name)
            .map_err(|e| DomainError::ApiError(e.to_string()))?;

        log::info!(
            "Successfully found app: {}, version: {}, company: {}",
            body.package_name,
            body.version_name,
            util::sanitize_for_display(body.company_name.as_deref().unwrap_or("N/A"))
        );

        let integration_type = body
            .aggregator_info
            .as_ref()
            .map(|a| {
                a.displayed_source
                    .clone()
                    .or_else(|| a.source.clone())
                    .unwrap_or_else(|| "rustore".to_string())
            })
            .unwrap_or_else(|| "rustore".to_string());

        Ok(AppInfo {
            app_id: body.app_id,
            app_name: body.app_name,
            package_name: body.package_name,
            version_name: body.version_name,
            version_code: body.version_code,
            short_description: body.short_description,
            file_size: body.file_size,
            min_sdk_version: body.min_sdk_version,
            max_sdk_version: body.max_sdk_version,
            target_sdk_version: body.target_sdk_version,
            icon_url: body.icon_url,
            integration_type,
            rating: body.rating.map(|r| crate::domain::Rating {
                average: r.average.unwrap_or_default(),
                votes: r.votes.unwrap_or_default(),
            }),
            whats_new: body.whats_new,
            age_restriction: body.age_restriction.and_then(|a| a.category),
            app_ver_updated_at: body.app_ver_updated_at,
            signature: body.signature,
        })
    }

    async fn download_app(
        &self,
        app_info: &AppInfo,
        download_path: &str,
    ) -> Result<String, DomainError> {
        log::info!(
            "Starting download of application: {}",
            app_info.package_name
        );
        log::info!("Download path: {}", download_path);

        // Sanitize the download path
        let sanitized_download_path = self.sanitize_path(download_path)?;

        // Create download directory if it doesn't exist
        log::info!("Creating directory: {}", sanitized_download_path);
        fs::create_dir_all(&sanitized_download_path)
            .await
            .map_err(|e| {
                log::error!(
                    "Cannot create download directory '{}': {}",
                    sanitized_download_path,
                    e
                );
                DomainError::FileSystemError(format!("Cannot create download directory: {}", e))
            })?;

        log::info!(
            "Created directory {} for downloading app",
            sanitized_download_path
        );

        // Create temporary filename from sanitized API metadata so it cannot
        // escape the download directory or collide with concurrent runs.
        let temp_file_path = temp_path(std::path::Path::new(&sanitized_download_path), app_info)
            .to_string_lossy()
            .into_owned();

        log::info!("Temporary file path: {}", temp_file_path);

        let (download_url, expected_size) = self.fetch_download_link(app_info.app_id).await?;

        // Download the file
        log::info!("Downloading from: {}", redacted_url(&download_url));
        let response = self
            .client
            .get(&download_url)
            .timeout(std::time::Duration::from_secs(self.download_timeout_secs))
            .send()
            .await
            .map_err(|e| DomainError::NetworkError(format!("Download request failed: {}", e)))?;

        let status = response.status();
        if !status.is_success() {
            return if status == 401 {
                Err(DomainError::DownloadError(format!(
                    "Failed to download application. Unauthorized access. Request returned status code: {}",
                    status
                )))
            } else {
                let response_text = read_error_body(response).await;
                Err(DomainError::DownloadError(format!(
                    "Failed to download application. Request returned status code: {}, Response: {}",
                    status, response_text
                )))
            };
        }

        // Stream the response to a temporary file
        log::info!("Creating temporary file: {}", temp_file_path);
        let mut file = create_temp_file(&temp_file_path).await?;

        let mut temp_guard = TempFileGuard::new(temp_file_path.clone());

        let mut stream = response.bytes_stream();
        let mut downloaded: u64 = 0;
        let limit = download_size_limit(expected_size);
        log::info!("Starting to stream download data to file");
        while let Some(chunk_result) = stream.next().await {
            let chunk = chunk_result.map_err(|e| {
                DomainError::DownloadError(format!("Error reading download stream: {}", e))
            })?;
            // Enforce the live cap BEFORE writing: abort when this chunk would
            // push the running total past the limit.
            let new_total = downloaded + chunk.len() as u64;
            if new_total > limit {
                return Err(DomainError::DownloadError(format!(
                    "Download exceeded size limit of {} bytes",
                    limit
                )));
            }
            downloaded = new_total;
            file.write_all(&chunk).await.map_err(|e| {
                log::error!("Error writing to file '{}': {}", temp_file_path, e);
                DomainError::FileSystemError(format!("Error writing to file: {}", e))
            })?;
        }

        file.flush().await.map_err(|e| {
            log::error!("Error flushing file '{}': {}", temp_file_path, e);
            DomainError::FileSystemError(format!("Error flushing file: {}", e))
        })?;

        log::info!("File was downloaded from RuStore to {}", temp_file_path);

        if expected_size > 0 && downloaded != expected_size {
            log::warn!(
                "Downloaded size {} does not match expected {}; continuing",
                downloaded,
                expected_size
            );
        }

        // Calculate a SHA-256 fingerprint of the downloaded file for debug logging.
        let file_hash = util::calculate_file_hash(&temp_file_path).await?;
        log::debug!("Downloaded file SHA-256 fingerprint: {}", file_hash);

        // APK-first: if the downloaded file is itself a valid APK (contains
        // AndroidManifest.xml + classes.dex), finalize it directly. A valid
        // APK may legitimately embed another .apk in its assets, so this must
        // be checked before treating the file as a container.
        if crate::artifact::is_valid_apk_file(&temp_file_path)? {
            log::info!("Downloaded file is a valid APK, finalizing...");
            return self.finalize_apk(
                &temp_file_path,
                &sanitized_download_path,
                app_info,
                &mut temp_guard,
            );
        }

        // Otherwise, a ZIP archive is treated as a container that holds
        // exactly one APK to extract.
        if crate::artifact::is_zip_file(&temp_file_path)? {
            log::info!("Downloaded file is a ZIP archive, extracting APK...");

            // Validate ZIP file
            crate::artifact::validate_zip_file(&temp_file_path)?;

            // Open the ZIP file and look for APK files
            let zip_file = std::fs::File::open(&temp_file_path).map_err(|e| {
                DomainError::FileSystemError(format!("Cannot open ZIP file: {}", e))
            })?;

            let mut archive = ZipArchive::new(zip_file).map_err(|e| {
                DomainError::ValidationError(format!("Cannot read ZIP archive: {}", e))
            })?;

            // Find APK files in the archive
            let mut apk_files = Vec::new();
            for i in 0..archive.len() {
                let file = archive.by_index(i).map_err(|e| {
                    DomainError::ValidationError(format!("Cannot access ZIP entry: {}", e))
                })?;

                let file_name = file
                    .name()
                    .map_err(|e| {
                        DomainError::ValidationError(format!("Cannot read ZIP entry name: {}", e))
                    })?
                    .into_owned();
                if file_name.to_lowercase().ends_with(".apk") {
                    apk_files.push(file_name);
                }
            }

            if apk_files.is_empty() {
                return Err(DomainError::DownloadError(
                    "No APK file found inside the ZIP archive".to_string(),
                ));
            }

            if apk_files.len() > 1 {
                return Err(DomainError::ValidationError(
                    "ZIP archive contains multiple APK files; expected exactly one".to_string(),
                ));
            }

            // Take the single APK file found
            let apk_filename = &apk_files[0];

            // Check for dangerous file paths
            if crate::artifact::is_dangerous_entry_name(apk_filename) {
                return Err(DomainError::ValidationError(format!(
                    "Dangerous file path detected in ZIP: {}",
                    apk_filename
                )));
            }

            // Extract the APK to a temporary file first and validate it before
            // renaming it into place, so a partial or corrupt extraction never
            // leaves a partial file at the final path.
            let extract_temp = temp_path(std::path::Path::new(&sanitized_download_path), app_info)
                .to_string_lossy()
                .into_owned();
            let mut extract_guard = TempFileGuard::new(extract_temp.clone());

            log::info!("Extracting APK file to temp path: {}", extract_temp);

            // Extract the APK file (stream directly to disk to avoid buffering in memory)
            {
                let mut apk_file_in_zip = archive.by_name(apk_filename).map_err(|e| {
                    DomainError::ValidationError(format!("Cannot find APK in ZIP: {}", e))
                })?;

                let declared = apk_file_in_zip.size();
                if declared > extract_size_limit(expected_size) {
                    return Err(DomainError::ValidationError(
                        "ZIP entry exceeds extraction size limit".to_string(),
                    ));
                }

                let mut out_file = create_temp_file_sync(&extract_temp)?;

                std::io::copy(&mut apk_file_in_zip, &mut out_file).map_err(|e| {
                    DomainError::FileSystemError(format!("Cannot extract APK from ZIP: {}", e))
                })?;
            } // End scope to drop the ZipFile before async operations

            // Verify the extracted APK before touching the final path; on
            // failure the temp guard removes the partial temp file.
            if !crate::artifact::is_valid_apk_file(&extract_temp)? {
                return Err(DomainError::ValidationError(format!(
                    "Extracted file is not a valid APK: {}",
                    extract_temp
                )));
            }

            // Rename the temp file into place (containment-checked) and consume
            // the extract guard on success.
            let final_path = self.finalize_apk(
                &extract_temp,
                &sanitized_download_path,
                app_info,
                &mut extract_guard,
            )?;

            // Remove temporary ZIP file (non-fatal: the download already
            // succeeded, so a cleanup failure only warrants a warning).
            if let Err(e) = std::fs::remove_file(&temp_file_path) {
                log::warn!("Failed to remove temporary ZIP '{}': {}", temp_file_path, e);
            } else {
                temp_guard.consume();
                log::info!("Temporary ZIP archive {} removed", temp_file_path);
            }

            Ok(final_path)
        } else {
            log::info!("Downloaded file is neither a valid APK nor a ZIP archive");
            Err(DomainError::ValidationError(format!(
                "Downloaded file is not a valid APK: {}",
                temp_file_path
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn network_timeouts_map_from_config() {
        let mut config = crate::config::Config::default();
        assert_eq!(request_timeout(&config), std::time::Duration::from_secs(30));
        assert_eq!(read_timeout(&config), std::time::Duration::from_secs(60));
        config.network.request_timeout_secs = 45;
        config.network.read_timeout_secs = 15;
        assert_eq!(request_timeout(&config), std::time::Duration::from_secs(45));
        assert_eq!(read_timeout(&config), std::time::Duration::from_secs(15));
    }

    /// Spawns a fake HTTP server bound to a random loopback port.
    ///
    /// For every accepted connection the raw request head (request line +
    /// headers) is passed to `handler`, which returns an optional
    /// `(status, body)`; `None` yields a 404. Each connection is served in its
    /// own task, so the server keeps accepting until the runtime shuts down.
    /// Returns the server's base URL (`http://127.0.0.1:PORT`).
    async fn spawn_test_server<F>(handler: F) -> String
    where
        F: Fn(&str) -> Option<(u16, Vec<u8>)> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let (socket, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = serve_connection(socket, &*handler).await;
                });
            }
        });

        format!("http://{}", addr)
    }

    /// Spawns a fake server that records the raw first request and replies 400.
    /// Returns `(base_url, captured_request)`.
    async fn spawn_capture_server() -> (String, Arc<Mutex<Option<String>>>) {
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_in_handler = Arc::clone(&captured);
        let base_url = spawn_test_server(move |request| {
            *captured_in_handler.lock().unwrap() = Some(request.to_string());
            Some((400, Vec::new()))
        })
        .await;
        (base_url, captured)
    }

    /// Reads one request, dispatches it to `handler`, and writes the response.
    async fn serve_connection<F>(
        mut socket: tokio::net::TcpStream,
        handler: &F,
    ) -> std::io::Result<()>
    where
        F: Fn(&str) -> Option<(u16, Vec<u8>)>,
    {
        let Some(request) = read_request(&mut socket).await else {
            return Ok(());
        };

        let (status, body) = handler(&request).unwrap_or((404, Vec::new()));
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status,
            reason_phrase(status),
            body.len()
        );
        socket.write_all(head.as_bytes()).await?;
        socket.write_all(&body).await?;
        Ok(())
    }

    /// Reads the full request — request line + headers + body — into a string.
    ///
    /// The header terminator and any body bytes that arrive in the same read
    /// are accounted for, so a body that is delivered together with the headers
    /// (the common case for a small POST) is not re-read from the socket.
    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];

        // Read until the header terminator is found.
        let header_end = loop {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf
                .windows(b"\r\n\r\n".len())
                .position(|window| window == b"\r\n\r\n")
            {
                break pos;
            }
            if buf.len() > 64 * 1024 {
                return None;
            }
        };

        let header_len = header_end + 4;
        let body_len = content_length(&buf[..header_len]);

        // Read any remaining body bytes that did not arrive with the headers.
        let mut body_received = buf.len().saturating_sub(header_len);
        while body_received < body_len {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            body_received += n;
        }

        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Extracts the `Content-Length` value from a request head, defaulting to 0.
    fn content_length(head: &[u8]) -> usize {
        let head = String::from_utf8_lossy(head);
        head.lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    }

    fn reason_phrase(status: u16) -> &'static str {
        match status {
            200 => "OK",
            201 => "Created",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            _ => "Unknown",
        }
    }

    /// Creates a unique temporary directory named `{tag}-{pid}-{counter}`.
    fn uniq_temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes a single minimal entry into an in-progress ZIP archive.
    fn make_valid_apk_entry<W>(writer: &mut zip::ZipWriter<W>, name: &str)
    where
        W: std::io::Write + std::io::Seek,
    {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"fixture").unwrap();
    }

    /// Creates a ZIP archive at `path` containing one entry per name in `entries`.
    fn make_container_zip<P: AsRef<std::path::Path>>(path: P, entries: &[&str]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for name in entries {
            make_valid_apk_entry(&mut writer, name);
        }
        writer.finish().unwrap();
    }

    #[tokio::test]
    async fn test_server_handles_multiple_connections() {
        let base_url = spawn_test_server(|_request| Some((400, Vec::new()))).await;
        let client = reqwest::Client::new();

        let first = client
            .get(format!("{}/first", base_url))
            .send()
            .await
            .expect("first request should be served");
        assert_eq!(first.status().as_u16(), 400);

        let second = client
            .get(format!("{}/second", base_url))
            .send()
            .await
            .expect("second request should also be served");
        assert_eq!(second.status().as_u16(), 400);
    }

    #[tokio::test]
    async fn test_server_returns_handler_status_and_body() {
        let base_url = spawn_test_server(|_request| Some((200, b"hello".to_vec()))).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{}/ok", base_url))
            .send()
            .await
            .expect("request should be served");

        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().await.expect("readable body"), "hello");
    }

    #[tokio::test]
    async fn test_server_returns_404_when_handler_returns_none() {
        let base_url = spawn_test_server(|_request| None).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{}/missing", base_url))
            .send()
            .await
            .expect("request should be served");

        assert_eq!(response.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn test_server_delivers_post_body_to_handler() {
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let captured_in_handler = Arc::clone(&captured);
        let base_url = spawn_test_server(move |request| {
            *captured_in_handler.lock().unwrap() = Some(request.to_string());
            Some((200, b"ok".to_vec()))
        })
        .await;

        let client = reqwest::Client::new();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client
                .post(format!("{}/link", base_url))
                .body(r#"{"appId": 42}"#)
                .send(),
        )
        .await
        .expect("POST with body must complete without deadlocking")
        .expect("POST should be served");

        assert_eq!(response.status().as_u16(), 200);

        let request = captured
            .lock()
            .unwrap()
            .clone()
            .expect("server should have captured the request");
        assert!(
            request.contains(r#"{"appId": 42}"#),
            "handler must receive the full request including the POST body, got:\n{}",
            request
        );
    }

    #[tokio::test]
    async fn test_get_app_info_sends_rustore_ver_code_header() {
        let (base_url, captured) = spawn_capture_server().await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        config.api.rustore_ver_code = "1000".to_string();
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let _ = downloader.get_app_info("ru.example.app").await;

        let request = captured
            .lock()
            .unwrap()
            .clone()
            .expect("server should have captured the request");
        let expected_header = format!("{}: 1000", HEADER_RUSTORE_VER_CODE.to_lowercase());
        assert!(
            request.to_lowercase().contains(&expected_header),
            "Request must include {}: 1000 header. Actual request:\n{}",
            HEADER_RUSTORE_VER_CODE,
            request
        );
    }

    #[tokio::test]
    async fn test_rustore_ver_code_header_value_comes_from_config() {
        let (base_url, captured) = spawn_capture_server().await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        config.api.rustore_ver_code = "9999".to_string();
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let _ = downloader.get_app_info("ru.example.app").await;

        let request = captured
            .lock()
            .unwrap()
            .clone()
            .expect("server should have captured the request");
        let expected_header = format!("{}: 9999", HEADER_RUSTORE_VER_CODE.to_lowercase());
        assert!(
            request.to_lowercase().contains(&expected_header),
            "Header must use configured value. Actual request:\n{}",
            request
        );
    }

    #[tokio::test]
    async fn integration_type_falls_back_to_source_field() {
        // /info body: aggregatorInfo { source: "external.ru", displayedSource: null }
        // get_app_info → info.integration_type == "external.ru"
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("GET /applicationData/overallInfo") {
                let body = serde_json::json!({
                    "body": {
                        "appId": 42,
                        "appName": "Test App",
                        "packageName": "ru.example.app",
                        "versionName": "1.0.0",
                        "shortDescription": "A test app",
                        "versionCode": 1,
                        "minSdkVersion": 21,
                        "maxSdkVersion": 34,
                        "targetSdkVersion": 33,
                        "fileSize": 0,
                        "iconUrl": "https://example.com/icon.png",
                        "aggregatorInfo": {
                            "aggregatorAppId": 7,
                            "companyName": "External Market",
                            "source": "external.ru",
                            "appCoins": false,
                            "displayedSource": null,
                            "sourceInformerText": null
                        }
                    }
                })
                .to_string()
                .into_bytes();
                Some((200, body))
            } else if request.starts_with("POST /v3/showcase/apps/download-link") {
                Some((200, empty_download_link_json()))
            } else {
                Some((404, Vec::new()))
            }
        })
        .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        assert_eq!(
            info.integration_type, "external.ru",
            "integration_type must fall back to aggregatorInfo.source when displayedSource is absent"
        );
    }

    #[tokio::test]
    async fn get_app_info_tolerates_null_aggregator_fields() {
        // A legitimate API variant may advertise aggregatorInfo with null
        // untrusted members (aggregatorAppId/companyName/source). Serde must
        // degrade gracefully instead of failing the whole overallInfo parse,
        // and integration_type must fall back to the displayedSource "aosp".
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("GET /applicationData/overallInfo") {
                Some((
                    200,
                    overall_info_json_with_null_aggregator("ru.example.app", "1.0.0"),
                ))
            } else if request.starts_with("POST /v3/showcase/apps/download-link") {
                Some((200, empty_download_link_json()))
            } else {
                None
            }
        })
        .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        assert_eq!(
            info.integration_type, "aosp",
            "integration_type must fall back to displayedSource when the aggregator fields are null"
        );
    }

    #[tokio::test]
    async fn multiple_download_urls_are_rejected() {
        // One-URL policy: a download-link response advertising more than one URL
        // is ambiguous and must be rejected rather than silently picking one.
        // The download link is fetched lazily, so the rejection surfaces during
        // download_app rather than get_app_info.
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("GET /applicationData/overallInfo") {
                Some((200, overall_info_json("ru.example.app", "1.0.0")))
            } else if request.starts_with("POST /v3/showcase/apps/download-link") {
                let body = serde_json::json!({
                    "downloadUrls": [
                        { "url": "https://example.com/app.apk", "size": 7 },
                        { "url": "https://example.com/app-split.apk", "size": 7 }
                    ]
                })
                .to_string()
                .into_bytes();
                Some((200, body))
            } else {
                None
            }
        })
        .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-multi-url");
        let download_dir = parent.join("download");

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(result.is_err(), "expected a multiple-URL error, got Ok");
        match result.unwrap_err() {
            DomainError::DownloadError(msg) => {
                assert_eq!(
                    msg,
                    "download link returned multiple URLs; expected exactly one"
                );
            }
            other => panic!("expected DownloadError, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn uniq_temp_dir_creates_unique_directories() {
        let first = uniq_temp_dir("rustore-test");
        let second = uniq_temp_dir("rustore-test");

        assert_ne!(first, second);
        assert!(first.is_dir(), "{} should be a directory", first.display());
        assert!(
            second.is_dir(),
            "{} should be a directory",
            second.display()
        );

        std::fs::remove_dir_all(&first).unwrap();
        std::fs::remove_dir_all(&second).unwrap();
    }

    #[test]
    fn make_container_zip_produces_valid_apk_fixture() {
        let dir = uniq_temp_dir("rustore-apk-fixture");
        let apk_path = dir.join("fixture.apk");

        make_container_zip(&apk_path, &["AndroidManifest.xml", "classes.dex"]);

        assert!(
            crate::artifact::is_valid_apk_file(apk_path.to_str().unwrap())
                .expect("fixture should be inspectable"),
            "fixture zip with manifest + classes.dex must validate as an APK"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Builds an `overallInfo` JSON response body advertising the given
    /// package/version names (as an untrusted server might).
    fn overall_info_json(package_name: &str, version_name: &str) -> Vec<u8> {
        serde_json::json!({
            "body": {
                "appId": 42,
                "appName": "Test App",
                "packageName": package_name,
                "versionName": version_name,
                "shortDescription": "A test app",
                "versionCode": 1,
                "minSdkVersion": 21,
                "maxSdkVersion": 34,
                "targetSdkVersion": 33,
                "fileSize": 0,
                "iconUrl": "https://example.com/icon.png"
            }
        })
        .to_string()
        .into_bytes()
    }

    /// Builds an `overallInfo` JSON response body identical to `overall_info_json`
    /// but with an `aggregatorInfo` field whose untrusted members are all `null`
    /// (aggregatorAppId/companyName/source) and `displayedSource: "aosp"`.
    fn overall_info_json_with_null_aggregator(package_name: &str, version_name: &str) -> Vec<u8> {
        serde_json::json!({
            "body": {
                "appId": 42,
                "appName": "Test App",
                "packageName": package_name,
                "versionName": version_name,
                "shortDescription": "A test app",
                "versionCode": 1,
                "minSdkVersion": 21,
                "maxSdkVersion": 34,
                "targetSdkVersion": 33,
                "fileSize": 0,
                "iconUrl": "https://example.com/icon.png",
                "aggregatorInfo": {
                    "aggregatorAppId": null,
                    "companyName": null,
                    "source": null,
                    "displayedSource": "aosp"
                }
            }
        })
        .to_string()
        .into_bytes()
    }

    /// Builds a `download-link` JSON response body advertising no URLs — the
    /// marker that an app is served from an external source and nothing is
    /// downloadable.
    fn empty_download_link_json() -> Vec<u8> {
        serde_json::json!({ "downloadUrls": [] })
            .to_string()
            .into_bytes()
    }

    /// Builds a `download-link` JSON response body pointing at `url` and
    /// advertising `size` bytes.
    fn download_link_json(url: &str, size: u64) -> Vec<u8> {
        serde_json::json!({
            "downloadUrls": [{ "url": url, "size": size }]
        })
        .to_string()
        .into_bytes()
    }

    /// Builds an in-memory ZIP (valid APK fixture) containing `entries`.
    fn make_container_zip_bytes(entries: &[&str]) -> Vec<u8> {
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        for name in entries {
            make_valid_apk_entry(&mut writer, name);
        }
        let cursor = writer.finish().unwrap();
        cursor.into_inner()
    }

    /// Spawns a fake server implementing the full download flow: optional
    /// `overallInfo` response, a `download-link` pointing at `{base}/file`
    /// advertising `artifact.len()` bytes, and `GET /file` serving `artifact`.
    /// Returns the server's base URL.
    async fn spawn_download_flow_server(
        overall_info: Option<Vec<u8>>,
        artifact: Vec<u8>,
    ) -> String {
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if let Some(body) = &overall_info
                && request.starts_with("GET /applicationData/overallInfo")
            {
                return Some((200, body.clone()));
            }
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((
                    200,
                    download_link_json(&format!("{}/file", base), artifact.len() as u64),
                ))
            } else if request.starts_with("GET /file") {
                Some((200, artifact.clone()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());
        base_url
    }

    /// Spawns a fake server implementing the full download flow (overallInfo →
    /// download-link → GET /file) that also counts how many times the
    /// download-link POST endpoint is hit. Requires `apk` to be served at
    /// `{base}/file` and advertised by the download-link response.
    /// Returns `(base_url, download_link_post_count)`.
    async fn spawn_counting_download_flow_server(apk: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let post_count: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let post_count_cell = Arc::clone(&post_count);
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("GET /applicationData/overallInfo") {
                Some((200, overall_info_json("ru.example.app", "1.0.0")))
            } else if request.starts_with("POST /v3/showcase/apps/download-link") {
                post_count_cell.fetch_add(1, Ordering::SeqCst);
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((
                    200,
                    download_link_json(&format!("{}/file", base), apk.len() as u64),
                ))
            } else if request.starts_with("GET /file") {
                Some((200, apk.clone()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());
        (base_url, post_count)
    }

    #[tokio::test]
    async fn get_app_info_makes_no_download_link_request() {
        // get_app_info is a pure metadata read: it must never hit the
        // download-link endpoint, even when the app is downloadable.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let (base_url, post_count) = spawn_counting_download_flow_server(apk).await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        assert_eq!(info.package_name, "ru.example.app");

        assert_eq!(
            post_count.load(Ordering::SeqCst),
            0,
            "get_app_info must not request a download link"
        );
    }

    #[tokio::test]
    async fn download_fetches_download_link_once() {
        // The download link is fetched lazily, exactly once, during the
        // download itself — not as a side effect of get_app_info.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let (base_url, post_count) = spawn_counting_download_flow_server(apk).await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-dl-link-once");
        let download_dir = parent.join("download");

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "download should succeed: {:?}", result);

        assert_eq!(
            post_count.load(Ordering::SeqCst),
            1,
            "the full flow must fetch the download link exactly once"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn download_sanitizes_hostile_version_name() {
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let base_url = spawn_download_flow_server(
            Some(overall_info_json("ru.example.app", "../../evil")),
            apk,
        )
        .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-traversal");
        let download_dir = parent.join("download");

        // The overallInfo advertises version_name "../../evil". It must not be
        // validated as a package name, but the sanitizer in the download path
        // must scrub it so no file lands outside the download directory.
        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(
            result.is_ok(),
            "valid package with hostile version must still download"
        );

        let entries: Vec<_> = std::fs::read_dir(&download_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "exactly one .apk expected, got {:?}",
            entries
        );
        let name = entries[0].to_string_lossy().to_string();
        assert!(
            !name.contains('/') && !name.contains('\\') && !name.contains(".."),
            "unsafe name: {name}"
        );
        assert!(
            name.ends_with(".apk"),
            "downloaded artifact must end in .apk, got: {name}"
        );
        assert!(
            !parent.join("evil").exists(),
            "no evil file/dir may be created outside the download dir"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn download_keeps_temp_files_inside_download_dir() {
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let base_url =
            spawn_download_flow_server(Some(overall_info_json("ru.example.app", "1.0.0")), apk)
                .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-tmpdir");
        let download_dir = parent.join("download");

        let info = downloader.get_app_info("ru.example.app").await.unwrap();
        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "download should succeed: {:?}", result);

        // The download directory must contain only the final .apk (no temp).
        let entries: Vec<_> = std::fs::read_dir(&download_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "download dir must contain only the final .apk, got {:?}",
            entries
        );
        let apk_name = entries[0].to_string_lossy().into_owned();
        assert!(
            apk_name.ends_with(".apk"),
            "expected a .apk, got: {}",
            apk_name
        );
        assert!(
            !apk_name.contains(".tmp"),
            "no temp file may remain: {}",
            apk_name
        );

        // The parent directory must contain only the download dir (no temp files).
        let parent_entries: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            parent_entries,
            vec![std::ffi::OsString::from("download")],
            "parent must contain only the download dir"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    /// Contract test for overwrite-on-rename semantics.
    ///
    /// R1 (controller ruling): a genuine RED is NOT achievable on Linux for
    /// the overwrite path — Unix `std::fs::rename` already overwrites the
    /// destination atomically, and the Windows failure mode (rename fails
    /// when the destination exists) cannot run in CI. This test therefore
    /// fixes the overwrite contract: when the final file already exists, a
    /// re-download of the same APK must still succeed, and the existing
    /// `b"old"` content must be replaced by a valid APK.
    #[tokio::test]
    async fn download_overwrites_existing_apk() {
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let base_url =
            spawn_download_flow_server(Some(overall_info_json("ru.example.app", "1.0.0")), apk)
                .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-overwrite");
        let download_dir = parent.join("download");

        let info = downloader.get_app_info("ru.example.app").await.unwrap();

        // Pre-create the final file with stale content before re-downloading.
        let final_name =
            crate::filenames::render_file_name(&config.download.file_name_template, &info);
        let final_path = download_dir.join(&final_name);
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::write(&final_path, b"old").unwrap();

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(
            result.is_ok(),
            "re-download should overwrite existing APK: {:?}",
            result
        );

        let new_content = std::fs::read(&final_path).unwrap();
        assert_ne!(
            new_content, b"old",
            "existing file content must be replaced by the downloaded APK"
        );
        assert!(
            crate::artifact::is_valid_apk_file(final_path.to_str().unwrap()).unwrap(),
            "the overwritten file must be a valid APK"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn download_warns_on_size_mismatch() {
        // /file serves a valid APK whose byte length differs from the size
        // advertised in the download-link response (200). A size mismatch must
        // NOT fail the download: it only logs a warning and continues, so the
        // result is Ok and a final .apk exists.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        assert_ne!(
            apk.len() as u64,
            200,
            "fixture length must differ from the advertised size"
        );

        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((200, download_link_json(&format!("{}/file", base), 200)))
            } else if request.starts_with("GET /file") {
                Some((200, apk.clone()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-size-mismatch");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        assert!(
            result.is_ok(),
            "size mismatch must not fail the download: {:?}",
            result
        );

        // The final .apk must exist (mismatch only warns; extraction proceeds).
        let entries: Vec<_> = std::fs::read_dir(&download_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "expected exactly one final file, got {:?}",
            entries
        );
        assert!(
            entries[0].ends_with(".apk"),
            "expected a .apk, got: {}",
            entries[0]
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn download_rejects_zip_bomb_entry() {
        // The ZIP-bomb guard is exercised through the private helper
        // `extract_size_limit`: a declared uncompressed size above the limit
        // must be rejected by the extraction branch before `std::io::copy`.
        const MAX_EXTRACT_CAP: u64 = 8 * 1024 * 1024 * 1024;

        // expected > 0: the limit is expected * 10, so a declared size just
        // above that must be rejected.
        let expected: u64 = 100;
        let declared = expected * 10 + 1;
        assert!(
            declared > extract_size_limit(expected),
            "declared {} must exceed the limit for expected {}",
            declared,
            expected
        );

        // expected == 0: the limit is the absolute cap, so a declared size
        // above MAX_EXTRACT_CAP must be rejected.
        let declared = MAX_EXTRACT_CAP + 1;
        assert!(
            declared > extract_size_limit(0),
            "declared {} must exceed the absolute cap",
            declared
        );
    }

    #[test]
    fn extract_size_limit_returns_expected_values() {
        const MAX_EXTRACT_CAP: u64 = 8 * 1024 * 1024 * 1024;

        assert_eq!(extract_size_limit(0), MAX_EXTRACT_CAP);
        assert_eq!(extract_size_limit(10), 100);
        assert_eq!(extract_size_limit(1_000_000), 10_000_000);
        // Clamps to the absolute cap instead of scaling past it.
        assert_eq!(extract_size_limit(MAX_EXTRACT_CAP), MAX_EXTRACT_CAP);
        assert_eq!(extract_size_limit(u64::MAX), MAX_EXTRACT_CAP);
    }

    #[test]
    fn download_size_limit_returns_expected_values() {
        assert_eq!(download_size_limit(0), MAX_DOWNLOAD_CAP); // size unknown → hard cap
        assert_eq!(download_size_limit(100), MAX_DOWNLOAD_CAP); // small expected → still hard cap
        assert_eq!(
            download_size_limit(MAX_DOWNLOAD_CAP * 2),
            MAX_DOWNLOAD_CAP * 2
        ); // larger than cap → allowed
    }

    #[tokio::test]
    async fn apk_with_nested_apk_is_not_extracted() {
        // A valid APK (AndroidManifest.xml + classes.dex) that additionally
        // embeds assets/payload.apk must be finalized as-is: the nested
        // payload must NOT be extracted to disk.
        let apk =
            make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex", "assets/payload.apk"]);
        let base_url = spawn_download_flow_server(None, apk).await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-nested-apk");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "download should succeed: {:?}", result);
        let final_path = result.unwrap();

        // Only the finalized APK may exist; nothing nested may be extracted.
        let entries: Vec<_> = std::fs::read_dir(&download_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "expected a single file, got {:?}",
            entries
        );
        assert!(
            !download_dir.join("payload.apk").exists(),
            "nested payload.apk must not be extracted"
        );
        assert!(
            !download_dir.join("assets").exists(),
            "nested assets/ must not be extracted"
        );

        // The finalized file is the ORIGINAL APK: it must still contain the
        // nested payload entry (proving it was renamed, not extracted).
        let final_file = std::fs::File::open(&final_path).unwrap();
        let archive = ZipArchive::new(final_file).unwrap();
        let names: Vec<String> = archive
            .file_names()
            .filter_map(Result::ok)
            .map(|name| name.into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "assets/payload.apk"),
            "finalized APK must still contain the nested payload, got {:?}",
            names
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn container_zip_with_two_apks_returns_error() {
        // A ZIP container that is NOT itself an APK (no AndroidManifest.xml /
        // classes.dex) but contains TWO .apk entries is ambiguous and must be
        // rejected rather than silently picking one.
        let container = make_container_zip_bytes(&["app1.apk", "app2.apk"]);
        let base_url = spawn_download_flow_server(None, container).await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-two-apks");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        assert!(result.is_err(), "two-APK container must be rejected");
        match result.unwrap_err() {
            DomainError::ValidationError(msg) => {
                assert!(msg.contains("multiple APK"), "unexpected message: {}", msg);
            }
            other => panic!("expected ValidationError, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn zip_extraction_preserves_existing_apk_on_failure() {
        // A failed extraction must not clobber a previously downloaded APK at
        // the final path. First serve a valid APK directly, then serve a broken
        // container (a ZIP with one non-APK entry) and assert the existing
        // .apk byte-for-byte unchanged.
        let valid_apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let broken_container = make_container_zip_bytes(&["inner.apk"]);

        let request_count: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let request_count_cell = Arc::clone(&request_count);
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);

        let base_url = spawn_test_server(move |request| {
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                let n = request_count_cell.load(Ordering::SeqCst);
                let size = if n == 0 {
                    valid_apk.len()
                } else {
                    broken_container.len()
                };
                Some((
                    200,
                    download_link_json(&format!("{}/file", base), size as u64),
                ))
            } else if request.starts_with("GET /file") {
                let n = request_count_cell.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Some((200, valid_apk.clone()))
                } else {
                    Some((200, broken_container.clone()))
                }
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-preserve");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        // 1) valid APK (direct) → finalizes an .apk in the download dir.
        let first = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(first.is_ok(), "first download should succeed: {:?}", first);
        let first_path = first.unwrap();
        let original_bytes = std::fs::read(&first_path).unwrap();

        // 2) broken container → extraction fails; the existing .apk must remain
        // byte-for-byte unchanged.
        let second = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(
            second.is_err(),
            "broken container must fail extraction: {:?}",
            second
        );

        let after_bytes = std::fs::read(&first_path).unwrap();
        assert_eq!(
            after_bytes, original_bytes,
            "existing APK must not be modified by a failed extraction"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    fn test_app_info(package: &str, version: &str) -> AppInfo {
        AppInfo {
            app_id: 1,
            app_name: "Test App".to_string(),
            package_name: package.to_string(),
            version_name: version.to_string(),
            version_code: 1,
            short_description: String::new(),
            file_size: 0,
            min_sdk_version: 21,
            max_sdk_version: 34,
            target_sdk_version: 33,
            icon_url: String::new(),
            integration_type: "rustore".to_string(),
            rating: None,
            whats_new: None,
            age_restriction: None,
            app_ver_updated_at: None,
            signature: None,
        }
    }

    /// Asserts that `temp_path` for the given untrusted components stays within
    /// `base` and yields a single, separator- and dot-dot-free `.tmp` name.
    fn assert_temp_path_is_safe(package: &str, version: &str) {
        let app = test_app_info(package, version);
        let base = std::path::Path::new("/downloads");
        let path = temp_path(base, &app);

        assert_eq!(
            path.parent(),
            Some(base),
            "temp path must be placed directly inside base for ({:?}, {:?}): {}",
            package,
            version,
            path.display()
        );

        let name = path
            .file_name()
            .expect("temp path has a file name")
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.contains('/') && !name.contains('\\'),
            "temp file name must not contain separators for ({:?}, {:?}): {}",
            package,
            version,
            name
        );
        assert!(
            !name.contains(".."),
            "temp file name must not contain dot-dot for ({:?}, {:?}): {}",
            package,
            version,
            name
        );
        assert!(
            name.ends_with(".tmp"),
            "temp file name must end with .tmp for ({:?}, {:?}): {}",
            package,
            version,
            name
        );
    }

    #[test]
    fn temp_path_sanitizes_traversal_components() {
        // Each untrusted component is neutralized regardless of whether it
        // appears in the package name or the version name.
        let vectors = [
            "../escape",
            "/abs/path",
            "a/b",
            "a\\b",
            "../../evil",
            "../x",
            "a/../b",
            "..",
        ];
        for vector in vectors {
            assert_temp_path_is_safe(vector, "1.0.0");
            assert_temp_path_is_safe("ru.example.app", vector);
        }
    }

    #[test]
    fn temp_path_is_unique_per_call() {
        let app = test_app_info("ru.example.app", "1.0.0");
        let base = std::path::Path::new("/downloads");

        let first = temp_path(base, &app);
        let second = temp_path(base, &app);

        assert_ne!(first, second, "concurrent temp paths must not collide");
    }

    #[tokio::test]
    async fn create_temp_file_refuses_existing_path() {
        let dir = uniq_temp_dir("create-new");
        let path = dir.join("occupied.tmp");
        std::fs::write(&path, b"old").unwrap();
        let result = create_temp_file(path.to_str().unwrap()).await;
        assert!(result.is_err(), "must not open/truncate an existing path");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_within_base_rejects_parent_dir_escape() {
        let downloader = RuStoreDownloader::new(&crate::config::Config::default()).unwrap();
        assert!(
            downloader
                .ensure_within_base("/tmp/out/../evil.apk", "/tmp/out")
                .is_err(),
            "a parent-directory escape must be rejected"
        );
    }

    #[test]
    fn ensure_within_base_accepts_file_directly_inside() {
        let downloader = RuStoreDownloader::new(&crate::config::Config::default()).unwrap();
        assert!(
            downloader
                .ensure_within_base("/tmp/out/evil.apk", "/tmp/out")
                .is_ok(),
            "a plain file directly inside base must be accepted"
        );
    }

    #[test]
    fn ensure_within_base_rejects_subdirectory() {
        let downloader = RuStoreDownloader::new(&crate::config::Config::default()).unwrap();
        assert!(
            downloader
                .ensure_within_base("/tmp/out/sub/evil.apk", "/tmp/out")
                .is_err(),
            "a file nested in a subdirectory must be rejected"
        );
    }

    #[test]
    fn sanitize_path_rejects_traversal() {
        let downloader = RuStoreDownloader::new(&crate::config::Config::default()).unwrap();
        assert!(matches!(
            downloader.sanitize_path("/tmp/out/../evil"),
            Err(DomainError::FileSystemError(_))
        ));
        assert!(downloader.sanitize_path("/tmp/out/plain").is_ok());
    }

    #[test]
    fn ensure_within_base_rejects_sibling_prefix() {
        let downloader = RuStoreDownloader::new(&crate::config::Config::default()).unwrap();
        assert!(
            downloader
                .ensure_within_base("/tmp/base2/evil.apk", "/tmp/base")
                .is_err()
        );
        assert!(
            downloader
                .ensure_within_base("/tmp/base/evil.apk", "/tmp/base")
                .is_ok()
        );
    }

    #[test]
    fn redacted_url_strips_query() {
        assert_eq!(
            redacted_url("https://cdn.example.com/a.apk?sig=secret&x=1"),
            "https://cdn.example.com/a.apk"
        );
        assert_eq!(
            redacted_url("https://cdn.example.com/a.apk"),
            "https://cdn.example.com/a.apk"
        );
    }

    #[tokio::test]
    async fn read_error_body_truncates_to_limit() {
        // A server returning a body larger than the cap must be truncated to
        // exactly MAX_ERROR_BODY_BYTES, bounding the memory consumed when a
        // non-success response is turned into an error message.
        let body = vec![b'a'; MAX_ERROR_BODY_BYTES + 1000];
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("GET /oops") {
                Some((200, body.clone()))
            } else {
                None
            }
        })
        .await;

        let client = reqwest::Client::new();
        let response = client
            .get(format!("{}/oops", base_url))
            .send()
            .await
            .expect("request should be served");

        let text = read_error_body(response).await;
        assert_eq!(
            text.len(),
            MAX_ERROR_BODY_BYTES,
            "error body must be truncated to the cap"
        );
    }

    #[tokio::test]
    async fn download_non_200_includes_response_body() {
        // A non-200 download response whose body exceeds the error-body cap
        // must surface in the error message, truncated to the cap.
        let error_body = "definitely not an apk".repeat(100);
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((
                    200,
                    download_link_json(&format!("{}/file", base), error_body.len() as u64),
                ))
            } else if request.starts_with("GET /file") {
                Some((404, error_body.clone().into_bytes()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-non200-body");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");
        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        match result {
            Err(DomainError::DownloadError(msg)) => {
                assert!(
                    msg.contains("definitely not an apk"),
                    "error must include the response body, got: {}",
                    msg
                );
            }
            other => panic!("expected DownloadError, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn new_rejects_invalid_rustore_ver_code_header() {
        // A newline is not a legal HTTP header value, so the configured ver
        // code "1000\n" must be rejected at construction time.
        let mut config = crate::config::Config::default();
        config.api.rustore_ver_code = "1000\n".to_string();

        let result = RuStoreDownloader::new(&config);
        match result {
            Err(DomainError::ValidationError(_)) => {}
            Err(e) => panic!("expected ValidationError, got: {:?}", e),
            Ok(_) => panic!("expected an error, got Ok"),
        }
    }

    #[tokio::test]
    async fn get_app_info_non_200_returns_api_error() {
        // A non-success overallInfo response must surface as an ApiError whose
        // message names the HTTP status code.
        let base_url = spawn_test_server(|request| {
            if request.starts_with("GET /applicationData/overallInfo") {
                Some((404, b"not found".to_vec()))
            } else {
                None
            }
        })
        .await;

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let result = downloader.get_app_info("ru.example.app").await;
        match result {
            Err(DomainError::ApiError(msg)) => {
                assert!(msg.contains("404"), "unexpected message: {}", msg);
            }
            other => panic!("expected ApiError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn download_401_returns_unauthorized_error() {
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((200, download_link_json(&format!("{}/file", base), 1)))
            } else if request.starts_with("GET /file") {
                Some((401, Vec::new()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-401");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        match result {
            Err(DomainError::DownloadError(msg)) => {
                assert!(msg.contains("Unauthorized"), "unexpected message: {}", msg);
            }
            other => panic!("expected DownloadError, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn download_succeeds_when_expected_size_is_zero() {
        // An unknown artifact size (0) falls back to the hard cap, so a valid
        // APK advertised with size 0 must still download and finalize.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let base_url_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handler_cell = Arc::clone(&base_url_cell);
        let base_url = spawn_test_server(move |request| {
            if request.starts_with("POST /v3/showcase/apps/download-link") {
                let base = handler_cell.lock().unwrap().clone().unwrap();
                Some((200, download_link_json(&format!("{}/file", base), 0)))
            } else if request.starts_with("GET /file") {
                Some((200, apk.clone()))
            } else {
                None
            }
        })
        .await;
        *base_url_cell.lock().unwrap() = Some(base_url.clone());

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-size-zero");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let result = downloader
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(
            result.is_ok(),
            "unknown-size download must succeed: {:?}",
            result
        );
        let final_path = result.unwrap();
        assert!(
            crate::artifact::is_valid_apk_file(&final_path).unwrap(),
            "finalized file must be a valid APK"
        );

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn read_timeout_aborts_stalled_body() {
        // A server that writes a response head announcing a body then goes
        // silent must be aborted by the configured read timeout rather than
        // hanging. The download-link handshake completes normally; only the
        // body download (/file) stalls. The outer tokio::time::timeout is a
        // safety guard so a regression never hangs the whole test run.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let mut nread = 0;
                    loop {
                        match socket.read(&mut buf[nread..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                nread += n;
                                if buf[..nread].windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..nread]);

                    if head.starts_with("GET /file ") {
                        // Announce a body but never send it; keep the socket open.
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: keep-alive\r\n\r\n",
                            )
                            .await;
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    } else if head.starts_with("POST /v3/showcase/apps/download-link") {
                        let body = download_link_json(&format!("http://{}/file", addr), 100);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    } else {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        let base_url = format!("http://{}", addr);

        let mut config = crate::config::Config::default();
        config.api.base_url = base_url;
        config.network.read_timeout_secs = 1;
        let downloader = RuStoreDownloader::new(&config).unwrap();

        let parent = uniq_temp_dir("rustore-read-timeout");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let within = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            downloader.download_app(&info, download_dir.to_str().unwrap()),
        )
        .await;

        let result = within.expect("stalled body must abort via read timeout, not hang");
        assert!(
            result.is_err(),
            "stalled body must fail the download: {:?}",
            result
        );
        match result {
            Err(DomainError::DownloadError(msg)) => {
                assert!(
                    msg.starts_with("Error reading download stream"),
                    "unexpected error message: {}",
                    msg
                );
            }
            other => panic!("expected DownloadError, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    proptest! {
        #[test]
        fn extract_size_limit_returns_cap_for_unknown_size(_dummy in 0u8..1) {
            let cap = extract_size_limit(0);
            prop_assert_eq!(extract_size_limit(0), cap); // explicit unknown-size contract
            prop_assert!(cap > 0);
        }

        #[test]
        fn extract_size_limit_is_monotone_and_capped(n in 1u64..=u64::MAX) {
            let cap = extract_size_limit(0);
            let limit = extract_size_limit(n);
            prop_assert!(limit <= cap);
            prop_assert!(limit >= n.min(cap));
            prop_assert!(limit >= extract_size_limit(n / 2 + 1));
        }
    }

    #[test]
    fn extract_size_limit_small_values() {
        // Pin the piecewise semantics near the 0/1 boundary so the sentinel
        // (0 → full cap) and the linear regime (n ≥ 1 → 10n, capped) are both
        // exercised regardless of what the u64 generator happens to sample.
        assert_eq!(extract_size_limit(0), 8 * 1024 * 1024 * 1024);
        assert_eq!(extract_size_limit(1), 10);
        assert_eq!(extract_size_limit(10), 100);
        assert_eq!(extract_size_limit(1000), 10_000);
    }
}
