use crate::application::{AppArtifactSource, AppMetadataSource, RepositoryError};
use crate::domain::{AppInfo, PackageName, Rating};
use crate::util;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use zip::ZipArchive;

use super::RuStoreDownloader;
use super::transport::{
    TempFileGuard, create_temp_file, create_temp_file_sync, download_size_limit,
    extract_size_limit, temp_path,
};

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
    app_coins: Option<bool>,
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

/// HTTP header name for the RuStore version code.
pub const HEADER_RUSTORE_VER_CODE: &str = "ruStoreVerCode";

/// HTTP content type for JSON API requests.
const CONTENT_TYPE_JSON: &str = "application/json; charset=utf-8";

/// API path: fetches app metadata by package name.
const OVERALL_INFO_PATH: &str = "/applicationData/overallInfo";

/// API path: requests a download link with device-specific parameters.
const DOWNLOAD_LINK_PATH: &str = "/v3/showcase/apps/download-link";

/// Maximum number of bytes read from a non-success response body when building
/// an error message, so a hostile or broken server cannot force unbounded
/// memory allocation via its error page.
pub(super) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Reads up to [`MAX_ERROR_BODY_BYTES`] bytes from `response` as lossy UTF-8,
/// for inclusion in an error message. Never reads beyond the cap, so the memory
/// consumed is bounded even if the server streams an unbounded error body.
pub(super) async fn read_error_body(response: reqwest::Response) -> String {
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
pub(super) fn redacted_url(url: &str) -> &str {
    url.split_once('?').map(|(before, _)| before).unwrap_or(url)
}

impl AppMetadataSource for RuStoreDownloader {
    /// Fetches app metadata. Purely a metadata read: it never requests a
    /// download link.
    async fn get_app_info(&self, package_name: &PackageName) -> Result<AppInfo, RepositoryError> {
        log::info!(
            "Attempting to get app info for package: {}",
            package_name.as_str()
        );

        let url = format!(
            "{}{}/{}",
            self.base_url,
            OVERALL_INFO_PATH,
            package_name.as_str()
        );
        let response = self.client.get(&url).send().await.map_err(|e| {
            RepositoryError::network(
                format!(
                    "Failed to get application info for package '{}': request failed: {}",
                    package_name.as_str(),
                    e
                ),
                e,
            )
        })?;

        let status_code = response.status();
        log::info!("Overall info request status: {}", status_code);

        if !status_code.is_success() {
            return Err(RepositoryError::Api {
                message: format!(
                    "Failed to get application info for package '{}'. Request returned status code: {}",
                    package_name.as_str(),
                    status_code
                ),
                source: None,
            });
        }

        let info: OverallInfoResponse = response
            .json()
            .await
            .map_err(|e| RepositoryError::api(format!("Invalid response format: {}", e), e))?;

        let body = info.body;

        // Defense-in-depth: the API response is untrusted, so reject a package
        // name that could be used to build a path outside the download dir.
        // `PackageName::parse` returns a `domain::DomainError`; at this port
        // boundary we adapt it into the repository's Validation variant.
        let package_name = PackageName::parse(&body.package_name)
            .map_err(|e| RepositoryError::Validation(e.to_string()))?;

        log::info!(
            "Successfully found app: {}, version: {}, company: {}",
            package_name.as_str(),
            util::sanitize_for_display(&body.version_name),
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
            rating: body.rating.map(|r| Rating {
                average: r.average.unwrap_or_default(),
                votes: r.votes.unwrap_or_default(),
            }),
            whats_new: body.whats_new,
            age_restriction: body.age_restriction.and_then(|a| a.category),
            app_ver_updated_at: body.app_ver_updated_at,
            signature: body.signature,
        })
    }
}

impl AppArtifactSource for RuStoreDownloader {
    async fn fetch_download_link(&self, app_id: i64) -> Result<(String, u64), RepositoryError> {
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
                RepositoryError::network(format!("Download link request failed: {}", e), e)
            })?;

        let download_status = download_response.status();
        log::info!("Download link request status: {}", download_status);

        if !download_status.is_success() {
            return Err(RepositoryError::Api {
                message: format!(
                    "Failed to get application download link. HTTP {}",
                    download_status
                ),
                source: None,
            });
        }

        let dl: DownloadLinkResponse = download_response.json().await.map_err(|e| {
            RepositoryError::api(format!("Invalid download response format: {}", e), e)
        })?;

        if dl.download_urls.len() > 1 {
            return Err(RepositoryError::Download {
                message: "download link returned multiple URLs; expected exactly one".to_string(),
                source: None,
            });
        }

        dl.download_urls
            .first()
            .map(|du| (du.url.clone(), du.size.unwrap_or_default()))
            .ok_or_else(|| {
                RepositoryError::Unavailable(
                    "No downloadable APK found for this app. It may be loaded from an external source and require installation through the RuStore mobile app.".to_string(),
                )
            })
    }

    /// Downloads `download_url` (already obtained via [`fetch_download_link`])
    /// to a temp file inside `download_path`, classifies it as an APK or a ZIP
    /// container, extracts exactly one APK if needed, validates it, and
    /// atomically renames it into place. Returns the final `.apk` path.
    async fn download_to_temp(
        &self,
        download_url: &str,
        expected_size: u64,
        download_path: &str,
        app_info: &AppInfo,
    ) -> Result<String, RepositoryError> {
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
                RepositoryError::file_system(format!("Cannot create download directory: {}", e), e)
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

        // Download the file
        log::info!("Downloading from: {}", redacted_url(download_url));
        let response = self
            .client
            .get(download_url)
            .timeout(std::time::Duration::from_secs(self.download_timeout_secs))
            .send()
            .await
            .map_err(|e| {
                RepositoryError::network(
                    format!(
                        "Download request failed for '{}': {}",
                        redacted_url(download_url),
                        e
                    ),
                    e,
                )
            })?;

        let status = response.status();
        if !status.is_success() {
            return if status == 401 {
                Err(RepositoryError::Download {
                    message: format!(
                        "Failed to download application. Unauthorized access. Request returned status code: {}",
                        status
                    ),
                    source: None,
                })
            } else {
                let response_text = read_error_body(response).await;
                Err(RepositoryError::Download {
                    message: format!(
                        "Failed to download application. Request returned status code: {}, Response: {}",
                        status, response_text
                    ),
                    source: None,
                })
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
                RepositoryError::download(format!("Error reading download stream: {}", e), e)
            })?;
            // Enforce the live cap BEFORE writing: abort when this chunk would
            // push the running total past the limit.
            let new_total = downloaded + chunk.len() as u64;
            if new_total > limit {
                return Err(RepositoryError::Download {
                    message: format!("Download exceeded size limit of {} bytes", limit),
                    source: None,
                });
            }
            downloaded = new_total;
            file.write_all(&chunk).await.map_err(|e| {
                log::error!("Error writing to file '{}': {}", temp_file_path, e);
                RepositoryError::file_system(format!("Error writing to file: {}", e), e)
            })?;
        }

        file.flush().await.map_err(|e| {
            log::error!("Error flushing file '{}': {}", temp_file_path, e);
            RepositoryError::file_system(format!("Error flushing file: {}", e), e)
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
        // `util::calculate_file_hash` returns a raw `io::Result`; classify any
        // failure as a repository FileSystem error at this boundary, preserving
        // the underlying io::Error as the `source`.
        let file_hash = util::calculate_file_hash(&temp_file_path)
            .await
            .map_err(|e| {
                RepositoryError::file_system(format!("Cannot hash downloaded file: {e}"), e)
            })?;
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
                RepositoryError::file_system(format!("Cannot open ZIP file: {}", e), e)
            })?;

            let mut archive = ZipArchive::new(zip_file).map_err(|e| {
                RepositoryError::Validation(format!("Cannot read ZIP archive: {}", e))
            })?;

            // Find APK files in the archive
            let mut apk_files = Vec::new();
            for i in 0..archive.len() {
                let file = archive.by_index(i).map_err(|e| {
                    RepositoryError::Validation(format!("Cannot access ZIP entry: {}", e))
                })?;

                let file_name = file
                    .name()
                    .map_err(|e| {
                        RepositoryError::Validation(format!("Cannot read ZIP entry name: {}", e))
                    })?
                    .into_owned();
                if file_name.to_lowercase().ends_with(".apk") {
                    apk_files.push(file_name);
                }
            }

            if apk_files.is_empty() {
                return Err(RepositoryError::Download {
                    message: "No APK file found inside the ZIP archive".to_string(),
                    source: None,
                });
            }

            if apk_files.len() > 1 {
                return Err(RepositoryError::Validation(
                    "ZIP archive contains multiple APK files; expected exactly one".to_string(),
                ));
            }

            // Take the single APK file found
            let apk_filename = &apk_files[0];

            // Check for dangerous file paths
            if crate::artifact::is_dangerous_entry_name(apk_filename) {
                return Err(RepositoryError::Validation(format!(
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
                    RepositoryError::Validation(format!("Cannot find APK in ZIP: {}", e))
                })?;

                let declared = apk_file_in_zip.size();
                if declared > extract_size_limit(expected_size) {
                    return Err(RepositoryError::Validation(
                        "ZIP entry exceeds extraction size limit".to_string(),
                    ));
                }

                let mut out_file = create_temp_file_sync(&extract_temp)?;

                std::io::copy(&mut apk_file_in_zip, &mut out_file).map_err(|e| {
                    RepositoryError::file_system(format!("Cannot extract APK from ZIP: {}", e), e)
                })?;
            } // End scope to drop the ZipFile before async operations

            // Verify the extracted APK before touching the final path; on
            // failure the temp guard removes the partial temp file.
            if !crate::artifact::is_valid_apk_file(&extract_temp)? {
                return Err(RepositoryError::Validation(format!(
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
            Err(RepositoryError::Validation(format!(
                "Downloaded file is not a valid APK: {}",
                temp_file_path
            )))
        }
    }
}
