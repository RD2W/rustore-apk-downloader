use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

/// Calculates SHA-256 hash of a file.
///
/// Returns a raw `std::io::Result` so the caller (the repository adapter)
/// decides how to classify the operation (e.g. `RepositoryError::FileSystem`);
/// this utility carries no domain or port error type of its own.
pub async fn calculate_file_hash(file_path: &str) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(file_path).await?;

    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];

    loop {
        let bytes_read = file.read(&mut buffer).await?;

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

/// Removes terminal control characters (e.g. ANSI escape sequences) from an
/// untrusted string before it is printed to the terminal. Keeps `\n` and `\t`.
///
/// `pub` (not `pub(crate)`) so the binary crate can sanitize raw values it
/// prints directly (e.g. `version_name` from the `ApkVersion` action), which
/// lives outside the library crate's `pub(crate)` visibility.
pub fn sanitize_for_display(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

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
            e if e.kind() == std::io::ErrorKind::NotFound => {}
            other => panic!("Expected a NotFound error, got: {:?}", other),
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
