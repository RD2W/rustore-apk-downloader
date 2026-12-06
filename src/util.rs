use crate::domain::DomainError;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use tokio::io::AsyncReadExt;
use zip::ZipArchive;

/// Calculates SHA-256 hash of a file
pub async fn calculate_file_hash(file_path: &str) -> Result<String, DomainError> {
    let mut file = tokio::fs::File::open(file_path).await.map_err(|e| {
        DomainError::FileSystemError(format!("Cannot open file for hashing: {}", e))
    })?;

    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];

    loop {
        let bytes_read = file.read(&mut buffer).await.map_err(|e| {
            DomainError::FileSystemError(format!("Error reading file for hashing: {}", e))
        })?;

        if bytes_read == 0 {
            break;
        }

        hasher.update(&buffer[..bytes_read]);
    }

    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect())
}

/// Returns true if an untrusted ZIP entry name is dangerous.
///
/// A name is dangerous if it could escape its containing directory when
/// written to disk: it contains a parent-dir component (`..`), or is an
/// absolute path (leading `/` or `\\`). Both separator forms (`../` and
/// `..\\`) are covered so traversal is rejected consistently on every
/// platform.
pub(crate) fn is_dangerous_entry_name(name: &str) -> bool {
    name.contains("..")
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains("../")
        || name.contains("..\\")
}

/// Validates ZIP archive entries for path traversal safety.
pub fn validate_zip_file(zip_path: &str) -> Result<(), DomainError> {
    let file = std::fs::File::open(zip_path)
        .map_err(|e| DomainError::FileSystemError(format!("Cannot open ZIP file: {}", e)))?;

    let mut archive = ZipArchive::new(file)
        .map_err(|e| DomainError::ValidationError(format!("Invalid ZIP file: {}", e)))?;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| DomainError::ValidationError(format!("Error reading ZIP entry: {}", e)))?;

        // zip 9.x: `name()` returns a Result because file names are not
        // guaranteed to be valid UTF-8, so decoding can fail.
        let file_name = entry.name().map_err(|e| {
            DomainError::ValidationError(format!("Error reading ZIP entry name: {}", e))
        })?;

        if is_dangerous_entry_name(&file_name) {
            return Err(DomainError::ValidationError(format!(
                "ZIP archive contains dangerous file path: {}",
                file_name
            )));
        }
    }

    Ok(())
}

/// Checks if a file is a valid APK file (by content, not extension).
pub fn is_valid_apk_file(file_path: &str) -> Result<bool, DomainError> {
    let path = Path::new(file_path);
    if !path.exists() {
        return Ok(false);
    }

    if !std::fs::metadata(file_path)
        .map_err(|e| DomainError::FileSystemError(format!("Cannot access file metadata: {}", e)))?
        .is_file()
    {
        return Ok(false);
    }

    let file = std::fs::File::open(file_path).map_err(|e| {
        DomainError::FileSystemError(format!("Cannot open file for validation: {}", e))
    })?;

    let archive = match ZipArchive::new(file) {
        Ok(archive) => archive,
        Err(_) => return Ok(false),
    };

    let file_list: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .map(|name| name.into_owned())
        .collect();
    let has_manifest = file_list.iter().any(|name| name == "AndroidManifest.xml");
    let has_classes_dex = file_list.iter().any(|name| name == "classes.dex");

    Ok(has_manifest && has_classes_dex)
}

/// Helper function to check if a file is a ZIP file by magic number
pub fn is_zip_file(file_path: &str) -> Result<bool, DomainError> {
    let mut file = std::fs::File::open(file_path).map_err(|e| {
        DomainError::FileSystemError(format!("Cannot open file for ZIP check: {}", e))
    })?;

    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|_| DomainError::FileSystemError("Cannot read file header".to_string()))?;

    // ZIP files start with PK signature
    Ok(magic[0] == 0x50 && magic[1] == 0x4B)
}

/// Validation utilities for package names
pub fn validate_package_name(package_name: &str) -> Result<(), DomainError> {
    use std::sync::LazyLock;
    static PACKAGE_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)*$").unwrap()
    });

    if package_name.is_empty() {
        return Err(DomainError::InvalidPackageName(
            "Package name must be a non-empty string".to_string(),
        ));
    }

    if !PACKAGE_REGEX.is_match(package_name) {
        return Err(DomainError::InvalidPackageName(format!(
            "Invalid package name format: {}",
            package_name
        )));
    }

    // Check for dangerous sequences
    if package_name.contains("..") || package_name.contains("/") || package_name.contains("\\") {
        return Err(DomainError::InvalidPackageName(format!(
            "Package name contains invalid characters: {}",
            package_name
        )));
    }

    Ok(())
}

/// Removes terminal control characters (e.g. ANSI escape sequences) from an
/// untrusted string before it is printed to the terminal. Keeps `\n` and `\t`.
pub(crate) fn sanitize_for_display(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

/// Cleans up a Windows path by removing the \\?\ prefix if present
/// This is used to return user-friendly paths on Windows
pub fn clean_windows_path(path: &str) -> String {
    if path.starts_with(r"\\?\") {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::fs::File;
    use std::io::Write;

    /// Writes a ZIP archive at `path` containing one entry per name in `entries`.
    fn make_zip(path: &Path, entries: &[&str]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for name in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"fixture").unwrap();
        }
        writer.finish().unwrap();
    }

    // ===== validate_package_name tests =====

    #[test]
    fn test_valid_package_names() {
        let valid_names = vec![
            "com.example.app",
            "org.my_company.my_application",
            "com.test.v1.app",
            "com.a.b.c.d",
            "com.example123.app456",
        ];

        for name in valid_names {
            assert!(
                validate_package_name(name).is_ok(),
                "Expected '{}' to be valid",
                name
            );
        }
    }

    #[test]
    fn test_empty_package_name() {
        let result = validate_package_name("");
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::InvalidPackageName(msg) => {
                assert!(msg.contains("non-empty"));
            }
            other => panic!("Expected InvalidPackageName, got: {:?}", other),
        }
    }

    #[test]
    fn test_invalid_package_names() {
        let invalid_names = vec![
            "123.com.example",
            "com..example",
            "com/example/app",
            "com\\example\\app",
            "com.example.app..test",
            ".com.example",
            "com.example.",
        ];

        for name in invalid_names {
            assert!(
                validate_package_name(name).is_err(),
                "Expected '{}' to be invalid",
                name
            );
        }
    }

    #[test]
    fn test_package_name_with_path_traversal() {
        let result = validate_package_name("com.example../app");
        assert!(matches!(result, Err(DomainError::InvalidPackageName(_))));
    }

    #[test]
    fn validate_package_name_rejects_unicode() {
        // The allowed grammar is ASCII-only ([a-zA-Z_0-9.], no leading digit).
        // A Cyrillic package segment must be rejected.
        let result = validate_package_name("com.пример.app");
        match result {
            Err(DomainError::InvalidPackageName(_)) => {}
            other => panic!("expected InvalidPackageName, got: {:?}", other),
        }
    }

    proptest! {
        #[test]
        fn validate_package_name_ok_implies_no_traversal(s in ".*") {
            if let Ok(()) = validate_package_name(&s) {
                prop_assert!(!s.contains(".."));
                prop_assert!(!s.contains('/'));
                prop_assert!(!s.contains('\\'));
            }
        }
    }

    // ===== clean_windows_path tests =====

    #[test]
    fn test_clean_windows_path_without_prefix() {
        let path = "C:\\Users\\test\\Downloads";
        assert_eq!(clean_windows_path(path), path.to_string());
    }

    #[test]
    fn test_clean_windows_path_with_prefix() {
        let path = r"\\?\C:\Users\test\Downloads";
        let expected = "C:\\Users\\test\\Downloads";
        assert_eq!(clean_windows_path(path), expected);
    }

    // ===== is_zip_file tests =====

    #[test]
    fn test_is_zip_file_accepts_pk_magic() {
        // Create a minimal ZIP file
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_zip_check.zip");
        {
            let mut file = File::create(&zip_path).unwrap();
            // ZIP magic number: PK (0x50 0x4B)
            file.write_all(&[0x50, 0x4B, 0x03, 0x04]).unwrap();
        }

        let result = is_zip_file(zip_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(result.unwrap());

        // Cleanup
        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn test_is_zip_file_with_non_zip() {
        let dir = std::env::temp_dir();
        let txt_path = dir.join("test_not_zip.txt");
        {
            let mut file = File::create(&txt_path).unwrap();
            file.write_all(b"This is not a zip file").unwrap();
        }

        let result = is_zip_file(txt_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(!result.unwrap());

        // Cleanup
        std::fs::remove_file(&txt_path).ok();
    }

    #[test]
    fn test_is_zip_file_with_nonexistent_file() {
        let result = is_zip_file("/nonexistent/file.zip");
        assert!(result.is_err());
    }

    #[test]
    fn is_zip_file_rejects_short_file() {
        // The magic-number check reads 4 bytes; a shorter file cannot satisfy
        // the read and must surface as a FileSystemError rather than a false
        // "not a zip" Ok(false).
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_short_file.bin");
        {
            let mut file = File::create(&zip_path).unwrap();
            file.write_all(&[0x50, 0x4B]).unwrap();
        }

        let result = is_zip_file(zip_path.to_str().unwrap());
        match result {
            Err(DomainError::FileSystemError(_)) => {}
            other => panic!("expected FileSystemError, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
    }

    // ===== calculate_file_hash tests =====

    #[tokio::test]
    async fn test_calculate_file_hash_known_value() {
        // SHA-256 of "hello" = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        let dir = std::env::temp_dir();
        let file_path = dir.join("test_hash.txt");
        {
            let mut file = File::create(&file_path).unwrap();
            file.write_all(b"hello").unwrap();
        }

        let result = calculate_file_hash(file_path.to_str().unwrap()).await;
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );

        // Cleanup
        std::fs::remove_file(&file_path).ok();
    }

    #[tokio::test]
    async fn test_calculate_file_hash_nonexistent_file() {
        let result = calculate_file_hash("/nonexistent/file.txt").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::FileSystemError(_) => {}
            other => panic!("Expected FileSystemError, got: {:?}", other),
        }
    }

    // ===== is_valid_apk_file tests =====

    #[test]
    fn is_valid_apk_file_accepts_manifest_and_dex() {
        let dir = std::env::temp_dir();
        let apk_path = dir.join("test_valid_apk.apk");
        make_zip(&apk_path, &["AndroidManifest.xml", "classes.dex"]);

        let result = is_valid_apk_file(apk_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(result.unwrap());

        std::fs::remove_file(&apk_path).ok();
    }

    #[test]
    fn is_valid_apk_file_rejects_missing_manifest() {
        let dir = std::env::temp_dir();
        let apk_path = dir.join("test_dex_only.apk");
        make_zip(&apk_path, &["classes.dex"]);

        let result = is_valid_apk_file(apk_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(!result.unwrap());

        std::fs::remove_file(&apk_path).ok();
    }

    #[test]
    fn is_valid_apk_file_rejects_missing_classes_dex() {
        let path = std::env::temp_dir().join("test_manifest_only.apk");
        make_zip(&path, &["AndroidManifest.xml"]);
        assert!(!is_valid_apk_file(path.to_str().unwrap()).unwrap());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn is_valid_apk_file_rejects_non_zip_content() {
        let dir = std::env::temp_dir();
        let txt_path = dir.join("test_not_apk.txt");
        {
            let mut file = File::create(&txt_path).unwrap();
            file.write_all(b"This is not a zip file").unwrap();
        }

        let result = is_valid_apk_file(txt_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(!result.unwrap());

        std::fs::remove_file(&txt_path).ok();
    }

    #[test]
    fn is_valid_apk_file_nonexistent_path_is_false() {
        let result = is_valid_apk_file("/nonexistent/file.apk");
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[test]
    fn is_valid_apk_file_rejects_directory() {
        let dir = std::env::temp_dir();
        let dir_path = dir.join("test_apk_dir");
        std::fs::create_dir_all(&dir_path).unwrap();

        let result = is_valid_apk_file(dir_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(!result.unwrap());

        std::fs::remove_dir_all(&dir_path).ok();
    }

    #[test]
    fn is_valid_apk_file_rejects_wrong_case_manifest() {
        // The manifest match is exact case ("AndroidManifest.xml"), so an entry
        // with a wrong-cased name must not count as an APK.
        let dir = std::env::temp_dir();
        let apk_path = dir.join("test_wrong_case_manifest.apk");
        make_zip(&apk_path, &["androidmanifest.xml", "classes.dex"]);

        let result = is_valid_apk_file(apk_path.to_str().unwrap());
        assert!(result.is_ok());
        assert!(!result.unwrap());

        std::fs::remove_file(&apk_path).ok();
    }

    // ===== validate_zip_file tests =====

    #[test]
    fn validate_zip_file_accepts_plain_entries() {
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_valid_zip.zip");
        make_zip(&zip_path, &["plain.txt", "sub/dir/file.bin"]);

        let result = validate_zip_file(zip_path.to_str().unwrap());
        assert!(result.is_ok());

        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn validate_zip_file_rejects_parent_dir_entry() {
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_evil_zip.zip");
        make_zip(&zip_path, &["../evil"]);

        let result = validate_zip_file(zip_path.to_str().unwrap());
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::ValidationError(msg) => {
                assert!(msg.contains("../evil"), "unexpected message: {}", msg);
            }
            other => panic!("Expected ValidationError, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn validate_zip_file_rejects_backslash_parent_dir() {
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_evil_zip_backslash.zip");
        make_zip(&zip_path, &["..\\evil"]);

        let result = validate_zip_file(zip_path.to_str().unwrap());
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::ValidationError(msg) => {
                assert!(msg.contains("..\\evil"), "unexpected message: {}", msg);
            }
            other => panic!("Expected ValidationError, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn validate_zip_file_rejects_leading_backslash() {
        let dir = std::env::temp_dir();
        let zip_path = dir.join("test_evil_zip_leading_backslash.zip");
        make_zip(&zip_path, &["\\evil.bin"]);

        let result = validate_zip_file(zip_path.to_str().unwrap());
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::ValidationError(msg) => {
                assert!(msg.contains("\\evil.bin"), "unexpected message: {}", msg);
            }
            other => panic!("Expected ValidationError, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn test_validate_zip_file_nonexistent() {
        let result = validate_zip_file("/nonexistent/file.zip");
        assert!(result.is_err());
    }

    // ===== sanitize_for_display tests =====

    #[test]
    fn sanitize_for_display_strips_control_chars() {
        assert_eq!(sanitize_for_display("a\x1b[31mred\x07b"), "a[31mredb");
        assert_eq!(
            sanitize_for_display("line1\nline2\ttab"),
            "line1\nline2\ttab"
        );
        assert_eq!(sanitize_for_display("ok"), "ok");
    }
}
