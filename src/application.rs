use crate::domain::{AppInfo, DomainError, PackageName};

/// Port for reading app metadata. Implemented by the infrastructure adapter.
///
/// Metadata-only read: it must never fetch a download link (that is a side
/// effect of downloading, not of inspecting an app).
// Allow `async fn in trait`: these are internal service seams used only within
// this crate; the returned futures are not required to be `Send` and the traits
// are never used as `dyn`.
#[allow(async_fn_in_trait)]
pub trait AppMetadataSource {
    async fn get_app_info(&self, package_name: &PackageName) -> Result<AppInfo, DomainError>;
}

/// Port for downloading an app artifact (fetch link → stream to temp →
/// classify/extract/finalize).
///
/// `download_to_temp` returns the final, validated `.apk` path inside `dir`.
/// The adapter owns the transport (streaming, live size caps, ZIP/APK
/// classification, extraction and atomic-rename finalization); the application
/// owns the *sequence*: fetch the link exactly once, then download.
// Allow `async fn in trait`: see `AppMetadataSource` above — internal seam, no
// `Send` futures required, never used as `dyn`.
#[allow(async_fn_in_trait)]
pub trait AppArtifactSource {
    async fn fetch_download_link(&self, app_id: i64) -> Result<(String, u64), DomainError>;
    async fn download_to_temp(
        &self,
        url: &str,
        expected: u64,
        dir: &str,
        app: &AppInfo,
    ) -> Result<String, DomainError>;
}

/// Application use-cases that orchestrate the metadata and artifact ports.
pub struct AppDownloadService<M: AppMetadataSource, A: AppArtifactSource> {
    metadata: M,
    artifact: A,
}

impl<M: AppMetadataSource, A: AppArtifactSource> AppDownloadService<M, A> {
    pub fn new(metadata: M, artifact: A) -> Self {
        Self { metadata, artifact }
    }

    /// Fetches app metadata only. Never requests a download link.
    pub async fn get_app_info(&self, package_name: &PackageName) -> Result<AppInfo, DomainError> {
        log::info!("Fetching app info for: {}", package_name.as_str());
        let info = self.metadata.get_app_info(package_name).await?;
        log::info!("Retrieved app info: {}", info);
        Ok(info)
    }

    /// Downloads the artifact for an already-fetched `app_info`.
    ///
    /// The download link is fetched lazily, exactly once, before the artifact
    /// bytes are streamed to a temp file. A failed link fetch aborts before any
    /// download work begins.
    pub async fn download_app(
        &self,
        app_info: &AppInfo,
        download_path: &str,
    ) -> Result<String, DomainError> {
        log::info!("Downloading {} to {}", app_info.package_name, download_path);
        let (url, expected) = self.artifact.fetch_download_link(app_info.app_id).await?;
        let path = self
            .artifact
            .download_to_temp(&url, expected, download_path, app_info)
            .await?;
        log::info!("Downloaded app to: {}", path);
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AppInfo, DomainError, PackageName};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pkg(name: &str) -> PackageName {
        PackageName::parse(name).unwrap()
    }

    fn mock_app_info() -> AppInfo {
        AppInfo {
            app_id: 1,
            app_name: "Test App".to_string(),
            package_name: "com.test.app".to_string(),
            version_name: "1.0.0".to_string(),
            version_code: 1,
            short_description: "A test app".to_string(),
            file_size: 1000,
            min_sdk_version: 21,
            max_sdk_version: 34,
            target_sdk_version: 33,
            icon_url: "https://example.com/icon.png".to_string(),
            integration_type: "rustore".to_string(),
            rating: None,
            whats_new: None,
            age_restriction: None,
            app_ver_updated_at: None,
            signature: None,
        }
    }

    struct MockMetadata {
        get_info_calls: AtomicUsize,
        should_fail_get_info: bool,
    }

    impl MockMetadata {
        fn new() -> Self {
            Self {
                get_info_calls: AtomicUsize::new(0),
                should_fail_get_info: false,
            }
        }

        fn failing() -> Self {
            Self {
                get_info_calls: AtomicUsize::new(0),
                should_fail_get_info: true,
            }
        }
    }

    impl AppMetadataSource for MockMetadata {
        async fn get_app_info(&self, _package_name: &PackageName) -> Result<AppInfo, DomainError> {
            self.get_info_calls.fetch_add(1, Ordering::SeqCst);
            if self.should_fail_get_info {
                return Err(DomainError::ApiError("Mock: app not found".to_string()));
            }
            Ok(mock_app_info())
        }
    }

    struct MockArtifact {
        link_calls: AtomicUsize,
        download_calls: AtomicUsize,
        should_fail_link: bool,
        should_fail_download: bool,
    }

    impl MockArtifact {
        fn new() -> Self {
            Self {
                link_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_link: false,
                should_fail_download: false,
            }
        }

        fn failing_link() -> Self {
            Self {
                link_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_link: true,
                should_fail_download: false,
            }
        }

        fn failing_download() -> Self {
            Self {
                link_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_link: false,
                should_fail_download: true,
            }
        }
    }

    impl AppArtifactSource for MockArtifact {
        async fn fetch_download_link(&self, _app_id: i64) -> Result<(String, u64), DomainError> {
            self.link_calls.fetch_add(1, Ordering::SeqCst);
            if self.should_fail_link {
                return Err(DomainError::DownloadError(
                    "Mock: failed to fetch link".to_string(),
                ));
            }
            Ok(("https://example.com/app.apk".to_string(), 1000))
        }

        async fn download_to_temp(
            &self,
            url: &str,
            expected: u64,
            _dir: &str,
            _app: &AppInfo,
        ) -> Result<String, DomainError> {
            self.download_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(url, "https://example.com/app.apk");
            assert_eq!(expected, 1000);
            if self.should_fail_download {
                return Err(DomainError::DownloadError(
                    "Mock: download failed".to_string(),
                ));
            }
            Ok("/mock/path/app-1.0.0.apk".to_string())
        }
    }

    #[tokio::test]
    async fn test_successful_download_runs_full_sequence() {
        let metadata = MockMetadata::new();
        let artifact = MockArtifact::new();
        let service = AppDownloadService::new(metadata, artifact);

        let info = service.get_app_info(&pkg("com.test.app")).await.unwrap();
        assert_eq!(info.package_name, "com.test.app");

        let path = service.download_app(&info, "/tmp/downloads").await.unwrap();
        assert_eq!(path, "/mock/path/app-1.0.0.apk");

        // The application drives: info fetched once, link fetched once, download once.
        assert_eq!(service.metadata.get_info_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.artifact.link_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.artifact.download_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_get_app_info_never_fetches_download_link() {
        let metadata = MockMetadata::new();
        let artifact = MockArtifact::new();
        let service = AppDownloadService::new(metadata, artifact);

        let _ = service.get_app_info(&pkg("com.test.app")).await.unwrap();

        assert_eq!(service.metadata.get_info_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            service.artifact.link_calls.load(Ordering::SeqCst),
            0,
            "get_app_info must not request a download link"
        );
        assert_eq!(service.artifact.download_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_download_fetches_link_exactly_once() {
        let metadata = MockMetadata::new();
        let artifact = MockArtifact::new();
        let service = AppDownloadService::new(metadata, artifact);

        let info = mock_app_info();
        let path = service.download_app(&info, "/tmp/downloads").await.unwrap();
        assert_eq!(path, "/mock/path/app-1.0.0.apk");

        assert_eq!(
            service.artifact.link_calls.load(Ordering::SeqCst),
            1,
            "the full flow must fetch the download link exactly once"
        );
        assert_eq!(service.artifact.download_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_download_aborts_before_download_on_link_error() {
        let metadata = MockMetadata::new();
        let artifact = MockArtifact::failing_link();
        let service = AppDownloadService::new(metadata, artifact);

        let info = mock_app_info();
        let result = service.download_app(&info, "/tmp/downloads").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::DownloadError(msg) => {
                assert!(msg.contains("failed to fetch link"));
            }
            other => panic!("Expected DownloadError, got: {:?}", other),
        }
        // A failing link must abort BEFORE any download work is started.
        assert_eq!(service.artifact.link_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            service.artifact.download_calls.load(Ordering::SeqCst),
            0,
            "link failure must abort before download_to_temp is called"
        );
    }

    #[tokio::test]
    async fn test_download_fails_on_get_info_error() {
        let metadata = MockMetadata::failing();
        let artifact = MockArtifact::new();
        let service = AppDownloadService::new(metadata, artifact);

        let result = service.get_app_info(&pkg("com.test.app")).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::ApiError(msg) => {
                assert!(msg.contains("Mock: app not found"));
            }
            other => panic!("Expected ApiError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_download_fails_on_download_error() {
        let metadata = MockMetadata::new();
        let artifact = MockArtifact::failing_download();
        let service = AppDownloadService::new(metadata, artifact);

        let info = mock_app_info();
        let result = service.download_app(&info, "/tmp/downloads").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::DownloadError(msg) => {
                assert!(msg.contains("Mock: download failed"));
            }
            other => panic!("Expected DownloadError, got: {:?}", other),
        }
    }
}
