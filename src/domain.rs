use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, Serialize)]
pub struct Rating {
    pub average: f64,
    pub votes: u64,
}

impl fmt::Display for Rating {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.2} ({} votes)", self.average, self.votes)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub app_id: i64,
    pub app_name: String,
    pub package_name: String,
    pub version_name: String,
    pub version_code: i64,
    pub short_description: String,
    pub file_size: u64,
    pub min_sdk_version: i64,
    pub max_sdk_version: i64,
    pub target_sdk_version: i64,
    pub icon_url: String,
    pub integration_type: String,
    pub rating: Option<Rating>,
    pub whats_new: Option<String>,
    pub age_restriction: Option<String>,
    pub app_ver_updated_at: Option<String>,
    pub signature: Option<String>,
}

impl fmt::Display for AppInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `app_name`, `version_name` and `short_description` originate from the
        // untrusted API response; sanitize the whole rendered string so no
        // ANSI/control byte can ever reach a terminal through Display (the
        // application layer formats `AppInfo` via `{}` when logging). `util`
        // has no dependency on `domain`, so this introduces no cycle.
        let rendered = format!(
            "{} ({}) v{} — {}",
            self.app_name, self.package_name, self.version_name, self.short_description
        );
        f.write_str(&crate::util::sanitize_for_display(&rendered))
    }
}

/// Error types for the domain layer.
///
/// This enum is deliberately narrowed to *domain rules only*: invariants the
/// domain can validate or decide for itself. The legacy transport/storage
/// categories (network, RuStore HTTP API, artifact download, validation,
/// file-system I/O) live in [`crate::application::RepositoryError`]; path
/// traversal and other validation failures surface consistently as
/// [`crate::application::RepositoryError::Validation`]. The business rule
/// "download unavailable (loaded from an external source)" is expressed at the
/// port boundary as [`crate::application::RepositoryError::Unavailable`].
#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("Invalid package name: {0}")]
    InvalidPackageName(String),
}

/// A validated Android application package name (e.g. `com.example.app`).
///
/// The grammar and danger-sequence checks previously living inline in
/// `validate_package_name` are encoded here so that a `PackageName` value
/// cannot be constructed from a malformed or path-traversing string. Runtime
/// path containment checks like [`crate::infrastructure::RuStoreDownloader`]'s
/// `ensure_within_base` remain in place as defense-in-depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageName(String);

impl PackageName {
    /// Validates `value` and returns a new `PackageName` if it matches the
    /// allowed Java-package grammar and contains no dangerous sequences.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        use std::sync::LazyLock;
        static PACKAGE_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)*$")
                .expect("static regex")
        });

        if value.is_empty() {
            return Err(DomainError::InvalidPackageName(
                "Package name must be a non-empty string".to_string(),
            ));
        }

        if !PACKAGE_REGEX.is_match(value) {
            return Err(DomainError::InvalidPackageName(format!(
                "Invalid package name format: {}",
                value
            )));
        }

        // Check for dangerous sequences
        if value.contains("..") || value.contains('/') || value.contains('\\') {
            return Err(DomainError::InvalidPackageName(format!(
                "Package name contains invalid characters: {}",
                value
            )));
        }

        Ok(Self(value.to_string()))
    }

    /// Returns the underlying validated package name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn mock_app_info() -> AppInfo {
        AppInfo {
            app_id: 123456,
            app_name: "Example App".to_string(),
            package_name: "com.example.app".to_string(),
            version_name: "1.2.3".to_string(),
            version_code: 123,
            short_description: "An example application".to_string(),
            file_size: 50_000_000,
            min_sdk_version: 21,
            max_sdk_version: 34,
            target_sdk_version: 33,
            icon_url: "https://example.com/icon.png".to_string(),
            integration_type: "rustore".to_string(),
            rating: Some(Rating {
                average: 4.5,
                votes: 1000,
            }),
            whats_new: Some("Bug fixes".to_string()),
            age_restriction: Some("0+".to_string()),
            app_ver_updated_at: None,
            signature: None,
        }
    }

    #[test]
    fn test_app_info_display() {
        let app_info = mock_app_info();

        let display = format!("{}", app_info);
        assert!(display.contains("Example App"));
        assert!(display.contains("com.example.app"));
        assert!(display.contains("1.2.3"));
    }

    #[test]
    fn app_info_display_strips_terminal_escape_bytes() {
        // `version_name` and `short_description` come from the untrusted API
        // response. Display(fmt) is what the application layer logs at `info`,
        // so a "\x1b" injected into either field must never surface as a raw
        // ESC byte through `to_string()`.
        let mut app_info = mock_app_info();
        app_info.version_name = "\x1b[31m1.0.0".to_string();
        app_info.short_description = "desc \x1b[32mgreen".to_string();

        let display = app_info.to_string();
        assert!(
            !display.contains('\u{1b}'),
            "Display must strip ESC control bytes, got: {:?}",
            display
        );
        // Ordinary printable content survives.
        assert!(display.contains("Example App"));
        assert!(display.contains("1.0.0"));
        // The ESC is gone but the rest of the ANSI sequence is harmless text.
        assert!(!display.contains("\x1b[31m"));
    }

    #[test]
    fn test_domain_error_messages() {
        assert_eq!(
            format!("{}", DomainError::InvalidPackageName("test".to_string())),
            "Invalid package name: test"
        );
    }

    #[test]
    fn test_app_info_clone() {
        let app_info = mock_app_info();
        let cloned = app_info.clone();
        assert_eq!(cloned.package_name, app_info.package_name);
        assert_eq!(cloned.version_name, app_info.version_name);
        assert_eq!(cloned.file_size, app_info.file_size);
    }

    #[test]
    fn test_app_info_debug() {
        let app_info = mock_app_info();
        let debug = format!("{:?}", app_info);
        assert!(debug.contains("AppInfo"));
        assert!(debug.contains("com.example.app"));
    }

    #[test]
    fn test_rating_display() {
        let rating = Rating {
            average: 4.26,
            votes: 40474,
        };
        let display = format!("{}", rating);
        assert!(display.contains("4.26"));
        assert!(display.contains("40474"));
    }

    // ===== PackageName tests =====

    #[test]
    fn package_name_parse_accepts_valid() {
        assert_eq!(
            PackageName::parse("com.example.app").unwrap().as_str(),
            "com.example.app"
        );
    }

    #[test]
    fn package_name_parse_rejects_traversal() {
        assert!(matches!(
            PackageName::parse("../evil"),
            Err(DomainError::InvalidPackageName(_))
        ));
    }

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
                PackageName::parse(name).is_ok(),
                "Expected '{}' to be valid",
                name
            );
        }
    }

    #[test]
    fn test_empty_package_name() {
        let result = PackageName::parse("");
        assert!(result.is_err());
        match result.unwrap_err() {
            DomainError::InvalidPackageName(msg) => {
                assert!(msg.contains("non-empty"));
            }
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
                PackageName::parse(name).is_err(),
                "Expected '{}' to be invalid",
                name
            );
        }
    }

    #[test]
    fn test_package_name_with_path_traversal() {
        let result = PackageName::parse("com.example../app");
        assert!(matches!(result, Err(DomainError::InvalidPackageName(_))));
    }

    #[test]
    fn validate_package_name_rejects_unicode() {
        // The allowed grammar is ASCII-only ([a-zA-Z_0-9.], no leading digit).
        // A Cyrillic package segment must be rejected.
        let result = PackageName::parse("com.пример.app");
        assert!(matches!(result, Err(DomainError::InvalidPackageName(_))));
    }

    proptest! {
        #[test]
        fn validate_package_name_ok_implies_no_traversal(s in ".*") {
            if let Ok(p) = PackageName::parse(&s) {
                let s = p.as_str();
                prop_assert!(!s.contains(".."));
                prop_assert!(!s.contains('/'));
                prop_assert!(!s.contains('\\'));
            }
        }
    }
}
