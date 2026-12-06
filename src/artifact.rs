use crate::application::RepositoryError;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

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
pub(crate) fn validate_zip_file(zip_path: &str) -> Result<(), RepositoryError> {
    let file = std::fs::File::open(zip_path)
        .map_err(|e| RepositoryError::file_system(format!("Cannot open ZIP file: {}", e), e))?;

    let mut archive = ZipArchive::new(file)
        .map_err(|e| RepositoryError::Validation(format!("Invalid ZIP file: {}", e)))?;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| RepositoryError::Validation(format!("Error reading ZIP entry: {}", e)))?;

        // zip 9.x: `name()` returns a Result because file names are not
        // guaranteed to be valid UTF-8, so decoding can fail.
        let file_name = entry.name().map_err(|e| {
            RepositoryError::Validation(format!("Error reading ZIP entry name: {}", e))
        })?;

        if is_dangerous_entry_name(&file_name) {
            return Err(RepositoryError::Validation(format!(
                "ZIP archive contains dangerous file path: {}",
                file_name
            )));
        }
    }

    Ok(())
}

/// Checks if a file is a valid APK file (by content, not extension).
///
/// Returns `Ok(false)` for anything that is not a valid APK — including a
/// missing file, a non-file path, unparseable/non-ZIP content, and an archive
/// that lacks `AndroidManifest.xml` or `classes.dex`. An unreadable ZIP that
/// cannot be parsed is *not* an error here: it simply counts as "not a valid
/// APK". Callers that need a strict, failing result for corrupt archives
/// should use [`validate_zip_file`] instead, which surfaces parse failures as
/// an error.
pub fn is_valid_apk_file(file_path: &str) -> Result<bool, RepositoryError> {
    let path = Path::new(file_path);
    if !path.exists() {
        return Ok(false);
    }

    if !std::fs::metadata(file_path)
        .map_err(|e| {
            RepositoryError::file_system(format!("Cannot access file metadata: {}", e), e)
        })?
        .is_file()
    {
        return Ok(false);
    }

    let file = std::fs::File::open(file_path).map_err(|e| {
        RepositoryError::file_system(format!("Cannot open file for validation: {}", e), e)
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
pub(crate) fn is_zip_file(file_path: &str) -> Result<bool, RepositoryError> {
    let mut file = std::fs::File::open(file_path).map_err(|e| {
        RepositoryError::file_system(format!("Cannot open file for ZIP check: {}", e), e)
    })?;

    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|e| RepositoryError::file_system("Cannot read file header".to_string(), e))?;

    // ZIP files start with PK signature
    Ok(magic[0] == 0x50 && magic[1] == 0x4B)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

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
            Err(RepositoryError::FileSystem { .. }) => {}
            other => panic!("expected FileSystem, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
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
            RepositoryError::Validation(msg) => {
                assert!(msg.contains("../evil"), "unexpected message: {}", msg);
            }
            other => panic!("Expected Validation, got: {:?}", other),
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
            RepositoryError::Validation(msg) => {
                assert!(msg.contains("..\\evil"), "unexpected message: {}", msg);
            }
            other => panic!("Expected Validation, got: {:?}", other),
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
            RepositoryError::Validation(msg) => {
                assert!(msg.contains("\\evil.bin"), "unexpected message: {}", msg);
            }
            other => panic!("Expected Validation, got: {:?}", other),
        }

        std::fs::remove_file(&zip_path).ok();
    }

    #[test]
    fn test_validate_zip_file_nonexistent() {
        let result = validate_zip_file("/nonexistent/file.zip");
        assert!(result.is_err());
    }
}
