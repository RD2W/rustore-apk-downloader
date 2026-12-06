use crate::domain::DomainError;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::fs::File;
    use std::io::Write;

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
