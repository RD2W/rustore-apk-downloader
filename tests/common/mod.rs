//! Shared integration-test support.
//!
//! A hand-rolled tokio fake HTTP server plus APK/ZIP fixtures used by the
//! integration tests that exercise the `RuStoreDownloader` through its public
//! API via `Config.api.base_url`. Keeping it here lets any integration-test
//! file spawn the same harness instead of trapping it inside
//! `src/infrastructure/mod.rs`.

// Re-export the public items integration tests drive so the harness and the
// tests share a single import surface.
pub use rustore_apk_downloader::application::{AppDownloadService, RepositoryError};
pub use rustore_apk_downloader::artifact;
pub use rustore_apk_downloader::config::Config;
pub use rustore_apk_downloader::domain::{AppInfo, PackageName};
pub use rustore_apk_downloader::infrastructure::{HEADER_RUSTORE_VER_CODE, RuStoreDownloader};

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zip::ZipArchive;

/// Parses a package name for tests that exercise the validated port type.
pub fn pkg(name: &str) -> PackageName {
    PackageName::parse(name).unwrap()
}

/// Wraps a configured downloader into the application service used by
/// `main` (metadata + artifact ports), so tests prove the application
/// drives the sequence end to end.
pub fn make_service(config: &Config) -> AppDownloadService<RuStoreDownloader, RuStoreDownloader> {
    let downloader = RuStoreDownloader::new(config).unwrap();
    AppDownloadService::new(downloader.clone(), downloader)
}

/// Spawns a fake HTTP server bound to a random loopback port.
///
/// For every accepted connection the raw request head (request line +
/// headers) is passed to `handler`, which returns an optional
/// `(status, body)`; `None` yields a 404. Each connection is served in its
/// own task, so the server keeps accepting until the runtime shuts down.
/// Returns the server's base URL (`http://127.0.0.1:PORT`).
pub async fn spawn_test_server<F>(handler: F) -> String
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
pub async fn spawn_capture_server() -> (String, Arc<Mutex<Option<String>>>) {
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
async fn serve_connection<F>(mut socket: tokio::net::TcpStream, handler: &F) -> std::io::Result<()>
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
pub fn uniq_temp_dir(tag: &str) -> PathBuf {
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
pub fn make_valid_apk_entry<W>(writer: &mut zip::ZipWriter<W>, name: &str)
where
    W: std::io::Write + std::io::Seek,
{
    writer
        .start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"fixture").unwrap();
}

/// Creates a ZIP archive at `path` containing one entry per name in `entries`.
pub fn make_container_zip<P: AsRef<std::path::Path>>(path: P, entries: &[&str]) {
    let file = std::fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    for name in entries {
        make_valid_apk_entry(&mut writer, name);
    }
    writer.finish().unwrap();
}

/// Builds an `overallInfo` JSON response body advertising the given
/// package/version names (as an untrusted server might).
pub fn overall_info_json(package_name: &str, version_name: &str) -> Vec<u8> {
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
pub fn overall_info_json_with_null_aggregator(package_name: &str, version_name: &str) -> Vec<u8> {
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
                "appCoins": null,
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
pub fn empty_download_link_json() -> Vec<u8> {
    serde_json::json!({ "downloadUrls": [] })
        .to_string()
        .into_bytes()
}

/// Builds a `download-link` JSON response body pointing at `url` and
/// advertising `size` bytes.
pub fn download_link_json(url: &str, size: u64) -> Vec<u8> {
    serde_json::json!({
        "downloadUrls": [{ "url": url, "size": size }]
    })
    .to_string()
    .into_bytes()
}

/// Builds an in-memory ZIP (valid APK fixture) containing `entries`.
pub fn make_container_zip_bytes(entries: &[&str]) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    for name in entries {
        make_valid_apk_entry(&mut writer, name);
    }
    let cursor = writer.finish().unwrap();
    cursor.into_inner()
}

/// Builds a minimal `AppInfo` fixture advertising the given package/version.
pub fn test_app_info(package: &str, version: &str) -> AppInfo {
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

/// Spawns a fake server implementing the full download flow: optional
/// `overallInfo` response, a `download-link` pointing at `{base}/file`
/// advertising `artifact.len()` bytes, and `GET /file` serving `artifact`.
/// Returns the server's base URL.
pub async fn spawn_download_flow_server(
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
pub async fn spawn_counting_download_flow_server(apk: Vec<u8>) -> (String, Arc<AtomicUsize>) {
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

/// Reads the entry names out of a ZIP file at `path`.
pub fn zip_entry_names<P: AsRef<std::path::Path>>(path: P) -> Vec<String> {
    let file = std::fs::File::open(path).unwrap();
    let archive = ZipArchive::new(file).unwrap();
    archive
        .file_names()
        .filter_map(Result::ok)
        .map(|name| name.into_owned())
        .collect()
}
