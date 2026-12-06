//! File-name safety primitives: sanitizing untrusted components, rendering the
//! output APK file name from a template, and cleaning Windows paths for display.

/// Windows-reserved device names that cannot be used as file-base names.
/// Matched case-insensitively against the stem (part before the first dot).
pub(crate) const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub(crate) fn placeholder_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\{([^{}]*)}").expect("static regex"))
}

/// A file name component that has been sanitized so it cannot contain path
/// separators, `..`, control characters, or Windows-invalid characters.
///
/// Constructed only via [`SafeFileName::new`], which applies
/// [`sanitize_component`]. This makes the sanitization explicit at the call
/// site while the runtime containment checks (e.g. `ensure_within_base`) remain
/// in place as defense-in-depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SafeFileName(String);

impl SafeFileName {
    /// Sanitizes an untrusted name component into a safe file-name suffix.
    pub(crate) fn new(untrusted: &str) -> Self {
        Self(sanitize_component(untrusted))
    }

    /// Returns the sanitized component as a string slice.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Renders the output APK file name from a template and app info.
/// Substituted values are sanitized so the result cannot escape the
/// download directory or contain characters invalid on Windows.
pub fn render_file_name(template: &str, app: &crate::domain::AppInfo) -> String {
    let rendered = placeholder_regex()
        .replace_all(template, |caps: &regex::Captures<'_>| match &caps[1] {
            "package" => SafeFileName::new(&app.package_name).as_str().to_string(),
            "version" => SafeFileName::new(&app.version_name).as_str().to_string(),
            "version_code" => app.version_code.to_string(),
            "app_name" => SafeFileName::new(&app.app_name).as_str().to_string(),
            _ => caps[0].to_string(),
        })
        .into_owned();

    if rendered.to_lowercase().ends_with(".apk") {
        rendered
    } else {
        format!("{}.apk", rendered)
    }
}

pub(crate) fn sanitize_component(value: &str) -> String {
    let mut result: String = value
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '"' | '*' | '?' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    while result.contains("..") {
        result = result.replace("..", "_");
    }

    // Windows forbids file names that end in a dot or space; collapse any
    // trailing run of them into a single underscore.
    if result.ends_with('.') || result.ends_with(' ') {
        let trimmed_len = result.trim_end_matches(['.', ' ']).len();
        result.truncate(trimmed_len);
        result.push('_');
    }

    // Windows treats certain names (e.g. CON, NUL, COM1) as device files; if
    // the stem (part before the first dot) is one of them, prefix an
    // underscore so the name becomes a harmless regular file.
    let stem_upper = result.split('.').next().unwrap_or("").to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem_upper.as_str()) {
        result.insert(0, '_');
    }

    result
}

/// Cleans up a Windows path by removing the \\?\ prefix if present
/// This is used to return user-friendly paths on Windows
pub(crate) fn clean_windows_path(path: &str) -> String {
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

    fn mock_app() -> crate::domain::AppInfo {
        crate::domain::AppInfo {
            app_id: 42,
            app_name: "My App: The/Best?".to_string(),
            package_name: "com.example.app".to_string(),
            version_name: "1.2.3".to_string(),
            version_code: 42,
            short_description: String::new(),
            file_size: 0,
            min_sdk_version: 0,
            max_sdk_version: 0,
            target_sdk_version: 0,
            icon_url: String::new(),
            integration_type: "rustore".to_string(),
            rating: None,
            whats_new: None,
            age_restriction: None,
            app_ver_updated_at: None,
            signature: None,
        }
    }

    // ===== render_file_name tests =====

    #[test]
    fn test_render_file_name_substitutes_all_placeholders() {
        let name = render_file_name("{package}_{version}_{version_code}.apk", &mock_app());
        assert_eq!(name, "com.example.app_1.2.3_42.apk");
    }

    #[test]
    fn test_render_file_name_appends_apk_extension() {
        let name = render_file_name("{package}", &mock_app());
        assert_eq!(name, "com.example.app.apk");
    }

    #[test]
    fn render_file_name_does_not_resubstitute_placeholders() {
        let mut app = mock_app();
        app.version_name = "{app_name}".to_string();
        app.app_name = "RealName".to_string();
        assert_eq!(render_file_name("{version}.apk", &app), "{app_name}.apk");
    }

    #[test]
    fn test_render_file_name_sanitizes_dangerous_characters() {
        let name = render_file_name("{app_name}.apk", &mock_app());
        assert!(!name.contains('/'), "slash must be sanitized: {}", name);
        assert!(!name.contains(':'), "colon must be sanitized: {}", name);
        assert!(
            !name.contains('?'),
            "question mark must be sanitized: {}",
            name
        );
    }

    #[test]
    fn test_render_file_name_neutralizes_path_traversal() {
        let mut app = mock_app();
        app.version_name = "../../etc/passwd".to_string();
        let name = render_file_name("{package}-{version}.apk", &app);
        assert!(!name.contains(".."), "dot-dot must be removed: {}", name);
        assert!(!name.contains('/'), "slash must be removed: {}", name);
    }

    proptest! {
        #[test]
        fn render_file_name_stays_safe_and_apk_suffixed(
            package in ".*",
            version in ".*",
            app_name in ".*",
            version_code in any::<i64>(),
        ) {
            let app = crate::domain::AppInfo {
                app_id: 0,
                app_name,
                package_name: package,
                version_name: version,
                version_code,
                short_description: String::new(),
                file_size: 0,
                min_sdk_version: 0,
                max_sdk_version: 0,
                target_sdk_version: 0,
                icon_url: String::new(),
                integration_type: String::new(),
                rating: None,
                whats_new: None,
                age_restriction: None,
                app_ver_updated_at: None,
                signature: None,
            };
            let out = render_file_name("{package}-{version}-{app_name}.apk", &app);
            prop_assert!(!out.contains(['/', '\\']));
            prop_assert!(!out.contains(".."));
            prop_assert!(out.to_lowercase().ends_with(".apk"));
        }
    }

    // ===== sanitize_component tests =====

    #[test]
    fn test_sanitize_component_replaces_trailing_dot_and_space() {
        assert_eq!(sanitize_component("com.example."), "com.example_");
        assert_eq!(sanitize_component("app "), "app_");
        assert_eq!(sanitize_component("app.  "), "app_");
    }

    #[test]
    fn sanitize_component_prefixes_windows_reserved_names() {
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("con"), "_con");
        assert_eq!(sanitize_component("com1.txt"), "_com1.txt");
        assert_eq!(sanitize_component("console"), "console"); // not reserved
    }

    proptest! {
        #[test]
        fn sanitize_component_never_emits_forbidden_chars(s in ".*") {
            let out = sanitize_component(&s);
            prop_assert!(!out.contains(['/', '\\', ':', '"', '*', '?', '<', '>', '|']));
            prop_assert!(!out.contains(".."));
            prop_assert!(!out.ends_with('.') && !out.ends_with(' '));
            prop_assert!(!out.chars().any(|c| c.is_control()));
        }
    }

    // ===== safe_file_name tests =====

    #[test]
    fn safe_file_name_has_no_separators() {
        let s = SafeFileName::new("../../CON: evil");
        assert!(
            !s.as_str().contains('/') && !s.as_str().contains('\\') && !s.as_str().contains("..")
        );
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
}
