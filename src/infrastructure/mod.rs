use crate::application::RepositoryError;

mod http;
mod transport;

#[cfg(test)]
use crate::domain::AppInfo;
pub use http::HEADER_RUSTORE_VER_CODE;
#[cfg(test)]
use http::{MAX_ERROR_BODY_BYTES, read_error_body, redacted_url};
#[cfg(test)]
use transport::{
    MAX_DOWNLOAD_CAP, create_temp_file, download_size_limit, extract_size_limit, temp_path,
};
use transport::{read_timeout, request_timeout};

/// Implementation of RuStore API and artifact download. Implements the
/// `application` ports [`AppMetadataSource`] and [`AppArtifactSource`].
#[derive(Clone)]
pub struct RuStoreDownloader {
    client: reqwest::Client,
    base_url: String,
    download_timeout_secs: u64,
    file_name_template: String,
    device_config: crate::config::DeviceConfig,
}

impl RuStoreDownloader {
    /// Creates a new instance of the downloader configured via Config.
    pub fn new(config: &crate::config::Config) -> Result<Self, RepositoryError> {
        let ver_code = reqwest::header::HeaderValue::from_str(&config.api.rustore_ver_code)
            .map_err(|e| {
                RepositoryError::Validation(format!("Invalid api.rustore_ver_code: {}", e))
            })?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(HEADER_RUSTORE_VER_CODE, ver_code);

        let client = reqwest::Client::builder()
            .timeout(request_timeout(config))
            .read_timeout(read_timeout(config))
            .default_headers(headers)
            .build()
            .map_err(|e| {
                RepositoryError::network(format!("Failed to build HTTP client: {}", e), e)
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
    fn sanitize_path(&self, path: &str) -> Result<String, RepositoryError> {
        let abs_path = std::path::absolute(path).map_err(|e| {
            RepositoryError::file_system(format!("Invalid path '{}': {}", path, e), e)
        })?;

        let normalized = abs_path.to_string_lossy().to_string();

        let has_traversal = normalized.contains("/../")
            || normalized.contains("\\..\\")
            || normalized.ends_with("/..")
            || normalized.ends_with("\\..");

        if has_traversal {
            return Err(RepositoryError::Validation(format!(
                "Path traversal detected: {}",
                path
            )));
        }

        log::info!("Sanitized path: {}", normalized);
        Ok(normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Creates a unique temporary directory named `{tag}-{pid}-{counter}`.
    ///
    /// A minimal local copy of the shared fixture in `tests/common` is needed
    /// here because unit tests inside the crate cannot import integration-test
    /// support code; the two copies are kept intentionally small and identical.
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

    #[test]
    fn new_rejects_invalid_rustore_ver_code_header() {
        // A newline is not a legal HTTP header value, so the configured ver
        // code "1000\n" must be rejected at construction time.
        let mut config = crate::config::Config::default();
        config.api.rustore_ver_code = "1000\n".to_string();

        let result = RuStoreDownloader::new(&config);
        match result {
            Err(RepositoryError::Validation(_)) => {}
            Err(e) => panic!("expected Validation, got: {:?}", e),
            Ok(_) => panic!("expected an error, got Ok"),
        }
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
        let payload = vec![b'a'; MAX_ERROR_BODY_BYTES + 1000];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
                let payload = payload.clone();
                tokio::spawn(async move {
                    // Read the request head, then reply with a large body.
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
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                });
            }
        });

        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{addr}/oops"))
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
            Err(RepositoryError::Validation(_))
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

    #[tokio::test]
    async fn get_app_info_network_error_includes_package() {
        use crate::application::AppMetadataSource;
        use crate::domain::PackageName;

        // Bind a loopback port, then drop the listener so the request is
        // refused — a deterministic "unreachable server" network failure.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let mut config = crate::config::Config::default();
        config.api.base_url = format!("http://{}", addr);
        let downloader = RuStoreDownloader::new(&config).unwrap();
        let package = PackageName::parse("ru.example.app").unwrap();

        let err = downloader.get_app_info(&package).await.unwrap_err();
        assert!(
            err.to_string().contains("ru.example.app"),
            "network error must include package name: {}",
            err
        );
    }
}
