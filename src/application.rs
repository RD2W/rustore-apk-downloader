use crate::domain::{AppInfo, AppRepository, DomainError};

pub struct AppDownloadService<R: AppRepository> {
    repo: R,
}

impl<R: AppRepository> AppDownloadService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    pub async fn get_app_info(&self, package_name: &str) -> Result<AppInfo, DomainError> {
        log::info!("Fetching app info for: {}", package_name);
        let info = self.repo.get_app_info(package_name).await?;
        log::info!("Retrieved app info: {}", info);
        Ok(info)
    }

    pub async fn download_app(
        &self,
        app_info: &AppInfo,
        download_path: &str,
    ) -> Result<String, DomainError> {
        log::info!("Downloading {} to {}", app_info.package_name, download_path);
        let path = self.repo.download_app(app_info, download_path).await?;
        log::info!("Downloaded app to: {}", path);
        Ok(path)
    }
}

/// Mock repository for testing
#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AppInfo, DomainError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockRepository {
        get_info_calls: AtomicUsize,
        download_calls: AtomicUsize,
        should_fail_get_info: bool,
        should_fail_download: bool,
    }

    impl MockRepository {
        fn new() -> Self {
            Self {
                get_info_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_get_info: false,
                should_fail_download: false,
            }
        }

        fn failing_get_info() -> Self {
            Self {
                get_info_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_get_info: true,
                should_fail_download: false,
            }
        }

        fn failing_download() -> Self {
            Self {
                get_info_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                should_fail_get_info: false,
                should_fail_download: true,
            }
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
    }

    impl AppRepository for MockRepository {
        async fn get_app_info(&self, _package_name: &str) -> Result<AppInfo, DomainError> {
            self.get_info_calls.fetch_add(1, Ordering::SeqCst);
            if self.should_fail_get_info {
                return Err(DomainError::ApiError("Mock: app not found".to_string()));
            }
            Ok(Self::mock_app_info())
        }

        async fn download_app(
            &self,
            _app_info: &AppInfo,
            _download_path: &str,
        ) -> Result<String, DomainError> {
            self.download_calls.fetch_add(1, Ordering::SeqCst);
            if self.should_fail_download {
                return Err(DomainError::DownloadError(
                    "Mock: download failed".to_string(),
                ));
            }
            Ok("/mock/path/app-1.0.0.apk".to_string())
        }
    }

    #[tokio::test]
    async fn test_successful_download() {
        let mock_repo = MockRepository::new();
        let service = AppDownloadService::new(mock_repo);

        let info = service.get_app_info("com.test.app").await.unwrap();
        assert_eq!(info.package_name, "com.test.app");

        let path = service.download_app(&info, "/tmp/downloads").await.unwrap();
        assert_eq!(path, "/mock/path/app-1.0.0.apk");
        assert_eq!(service.repo.get_info_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.repo.download_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_download_fails_on_get_info_error() {
        let mock_repo = MockRepository::failing_get_info();
        let service = AppDownloadService::new(mock_repo);

        let result = service.get_app_info("com.test.app").await;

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
        let failing_service = AppDownloadService::new(MockRepository::failing_download());

        let info = failing_service.get_app_info("com.test.app").await.unwrap();
        let result = failing_service.download_app(&info, "/tmp/downloads").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::DownloadError(msg) => {
                assert!(msg.contains("Mock: download failed"));
            }
            other => panic!("Expected DownloadError, got: {:?}", other),
        }
    }
}
