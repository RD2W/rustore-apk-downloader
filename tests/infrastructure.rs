//! Integration tests for `infrastructure::RuStoreDownloader` driven through the
//! public API (via `Config.api.base_url`) against the shared fake HTTP server
//! in `tests/common`. Also holds the self-tests of that server harness.

mod common;

use common::{
    Config, HEADER_RUSTORE_VER_CODE, RepositoryError, artifact, download_link_json,
    empty_download_link_json, make_container_zip, make_container_zip_bytes, make_service,
    overall_info_json, overall_info_json_with_null_aggregator, pkg, spawn_capture_server,
    spawn_counting_download_flow_server, spawn_download_flow_server, spawn_test_server,
    test_app_info, uniq_temp_dir, zip_entry_names,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod harness_tests {
    use super::*;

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
            artifact::is_valid_apk_file(apk_path.to_str().unwrap())
                .expect("fixture should be inspectable"),
            "fixture zip with manifest + classes.dex must validate as an APK"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

mod http_behaviour_tests {
    use super::*;

    #[tokio::test]
    async fn test_get_app_info_sends_rustore_ver_code_header() {
        let (base_url, captured) = spawn_capture_server().await;

        let mut config = Config::default();
        config.api.base_url = base_url;
        config.api.rustore_ver_code = "1000".to_string();
        let service = make_service(&config);

        let _ = service.get_app_info(&pkg("ru.example.app")).await;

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

        let mut config = Config::default();
        config.api.base_url = base_url;
        config.api.rustore_ver_code = "9999".to_string();
        let service = make_service(&config);

        let _ = service.get_app_info(&pkg("ru.example.app")).await;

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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        assert_eq!(
            info.integration_type, "aosp",
            "integration_type must fall back to displayedSource when the aggregator fields are null"
        );
    }

    #[tokio::test]
    async fn get_app_info_makes_no_download_link_request() {
        // get_app_info is a pure metadata read: it must never hit the
        // download-link endpoint, even when the app is downloadable.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let (base_url, post_count) = spawn_counting_download_flow_server(apk).await;

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        assert_eq!(info.package_name, "ru.example.app");

        assert_eq!(
            post_count.load(Ordering::SeqCst),
            0,
            "get_app_info must not request a download link"
        );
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let result = service.get_app_info(&pkg("ru.example.app")).await;
        match result {
            Err(RepositoryError::Api { message, .. }) => {
                assert!(message.contains("404"), "unexpected message: {}", message);
            }
            other => panic!("expected Api, got: {:?}", other),
        }
    }
}

mod download_flow_tests {
    use super::*;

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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-multi-url");
        let download_dir = parent.join("download");

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        let result = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(result.is_err(), "expected a multiple-URL error, got Ok");
        match result.unwrap_err() {
            RepositoryError::Download { message, .. } => {
                assert_eq!(
                    message,
                    "download link returned multiple URLs; expected exactly one"
                );
            }
            other => panic!("expected Download, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn download_fetches_download_link_once() {
        // The download link is fetched lazily, exactly once, during the
        // download itself — not as a side effect of get_app_info.
        let apk = make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex"]);
        let (base_url, post_count) = spawn_counting_download_flow_server(apk).await;

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-dl-link-once");
        let download_dir = parent.join("download");

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        let result = service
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-traversal");
        let download_dir = parent.join("download");

        // The overallInfo advertises version_name "../../evil". It must not be
        // validated as a package name, but the sanitizer in the download path
        // must scrub it so no file lands outside the download directory.
        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        let result = service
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-tmpdir");
        let download_dir = parent.join("download");

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();
        let result = service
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-overwrite");
        let download_dir = parent.join("download");

        let info = service.get_app_info(&pkg("ru.example.app")).await.unwrap();

        // Pre-create the final file with stale content before re-downloading.
        let final_name = rustore_apk_downloader::filenames::render_file_name(
            &config.download.file_name_template,
            &info,
        );
        let final_path = download_dir.join(&final_name);
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::write(&final_path, b"old").unwrap();

        let result = service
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
            artifact::is_valid_apk_file(final_path.to_str().unwrap()).unwrap(),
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-size-mismatch");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = service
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

    #[tokio::test]
    async fn apk_with_nested_apk_is_not_extracted() {
        // A valid APK (AndroidManifest.xml + classes.dex) that additionally
        // embeds assets/payload.apk must be finalized as-is: the nested
        // payload must NOT be extracted to disk.
        let apk =
            make_container_zip_bytes(&["AndroidManifest.xml", "classes.dex", "assets/payload.apk"]);
        let base_url = spawn_download_flow_server(None, apk).await;

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-nested-apk");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = service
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
        assert!(
            zip_entry_names(&final_path)
                .iter()
                .any(|n| n == "assets/payload.apk"),
            "finalized APK must still contain the nested payload"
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-two-apks");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        let result = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        assert!(result.is_err(), "two-APK container must be rejected");
        match result.unwrap_err() {
            RepositoryError::Validation(msg) => {
                assert!(msg.contains("multiple APK"), "unexpected message: {}", msg);
            }
            other => panic!("expected Validation, got: {:?}", other),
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-preserve");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");

        // 1) valid APK (direct) → finalizes an .apk in the download dir.
        let first = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(first.is_ok(), "first download should succeed: {:?}", first);
        let first_path = first.unwrap();
        let original_bytes = std::fs::read(&first_path).unwrap();

        // 2) broken container → extraction fails; the existing .apk must remain
        // byte-for-byte unchanged.
        let second = service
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-non200-body");
        let download_dir = parent.join("download");

        let info = test_app_info("ru.example.app", "1.0.0");
        let result = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        match result {
            Err(RepositoryError::Download { message, .. }) => {
                assert!(
                    message.contains("definitely not an apk"),
                    "error must include the response body, got: {}",
                    message
                );
            }
            other => panic!("expected Download, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-401");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let result = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;

        match result {
            Err(RepositoryError::Download { message, .. }) => {
                assert!(
                    message.contains("Unauthorized"),
                    "unexpected message: {}",
                    message
                );
            }
            other => panic!("expected Download, got: {:?}", other),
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-size-zero");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let result = service
            .download_app(&info, download_dir.to_str().unwrap())
            .await;
        assert!(
            result.is_ok(),
            "unknown-size download must succeed: {:?}",
            result
        );
        let final_path = result.unwrap();
        assert!(
            artifact::is_valid_apk_file(&final_path).unwrap(),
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

        let mut config = Config::default();
        config.api.base_url = base_url;
        config.network.read_timeout_secs = 1;
        let service = make_service(&config);

        let parent = uniq_temp_dir("rustore-read-timeout");
        let download_dir = parent.join("download");
        let info = test_app_info("ru.example.app", "1.0.0");

        let within = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            service.download_app(&info, download_dir.to_str().unwrap()),
        )
        .await;

        let result = within.expect("stalled body must abort via read timeout, not hang");
        assert!(
            result.is_err(),
            "stalled body must fail the download: {:?}",
            result
        );
        match result {
            Err(RepositoryError::Download { message, .. }) => {
                assert!(
                    message.starts_with("Error reading download stream"),
                    "unexpected error message: {}",
                    message
                );
            }
            other => panic!("expected Download, got: {:?}", other),
        }

        std::fs::remove_dir_all(&parent).unwrap();
    }
}
