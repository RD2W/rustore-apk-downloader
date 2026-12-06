use serde::Deserialize;

/// Base URL of the RuStore backend API.
pub(crate) const RUSTORE_BASE_URL: &str = "https://backapi.rustore.ru";

/// RuStore client version code sent with API requests.
pub(crate) const RUSTORE_VER_CODE: &str = "1000";

/// Errors produced while loading or validating config.toml.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Config file not found: {0}")]
    NotFound(String),

    #[error("Cannot read config file '{0}': {1}")]
    ReadError(String, String),

    #[error("Invalid config file '{0}': {1}")]
    ParseError(String, String),

    #[error("Invalid config value in '{0}': {1}")]
    ValidationError(String, String),
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub api: ApiConfig,
    pub network: NetworkConfig,
    pub download: DownloadConfig,
    pub device: DeviceConfig,
    pub log: LogConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub base_url: String,
    pub rustore_ver_code: String,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            base_url: RUSTORE_BASE_URL.to_string(),
            rustore_ver_code: RUSTORE_VER_CODE.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    pub request_timeout_secs: u64,
    pub download_timeout_secs: u64,
    pub read_timeout_secs: u64,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: 30,
            download_timeout_secs: 300,
            read_timeout_secs: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadConfig {
    pub default_path: String,
    pub file_name_template: String,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            default_path: "./downloads".to_string(),
            file_name_template: "{package}-{version}.apk".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    /// List of ABIs to request from the showcase API (arm64-v8a, armeabi-v7a, x86_64, x86).
    pub supported_abis: Vec<String>,
    /// List of locale codes (e.g. "ru", "en").
    pub supported_locales: Vec<String>,
    /// Screen density in DPI (120, 160, 240, 320, 480, 640).
    pub screen_density: i64,
    /// Android SDK version (21+).
    pub sdk_version: i64,
    /// Request a unified APK without split bundles.
    pub without_splits: bool,
    /// Mobile services ecosystem: GMS (Google), HMS (Huawei). Empty = none.
    pub mobile_services: Vec<String>,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            supported_abis: vec!["arm64-v8a".to_string()],
            supported_locales: vec!["ru".to_string()],
            screen_density: 480,
            sdk_version: 33,
            without_splits: true,
            mobile_services: vec!["GMS".to_string()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    pub level: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "error".to_string(),
        }
    }
}

const ALLOWED_PLACEHOLDERS: [&str; 4] = ["package", "version", "version_code", "app_name"];

/// Windows-reserved device names that cannot be used as file-base names.
/// Matched case-insensitively against the stem (part before the first dot).
const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

impl Config {
    /// Loads config with lookup order:
    /// 1. explicit --config path (must exist)
    /// 2. config.toml next to the binary
    /// 3. config.toml in the current working directory
    /// 4. built-in defaults
    pub fn load(explicit_path: Option<&str>) -> Result<Config, ConfigError> {
        if let Some(path) = explicit_path {
            if !std::path::Path::new(path).is_file() {
                return Err(ConfigError::NotFound(path.to_string()));
            }
            return Self::from_file(path);
        }

        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let candidate = dir.join("config.toml");
            if candidate.is_file() {
                return Self::from_file(&candidate.to_string_lossy());
            }
        }

        if std::path::Path::new("config.toml").is_file() {
            return Self::from_file("config.toml");
        }

        Ok(Config::default())
    }

    /// Reads, parses and validates a specific config file.
    pub fn from_file(path: &str) -> Result<Config, ConfigError> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::ReadError(path.to_string(), e.to_string()))?;

        let config: Config = toml::from_str(&content)
            .map_err(|e| ConfigError::ParseError(path.to_string(), e.to_string()))?;

        config.validate(path)?;
        eprintln!("Loaded config from {}", path);
        Ok(config)
    }

    fn validate(&self, path: &str) -> Result<(), ConfigError> {
        validate_template(&self.download.file_name_template).map_err(|e| match e {
            ConfigError::ValidationError(_, msg) => {
                ConfigError::ValidationError(path.to_string(), msg)
            }
            other => other,
        })?;

        self.log.level.parse::<log::LevelFilter>().map_err(|_| {
            ConfigError::ValidationError(
                path.to_string(),
                format!(
                    "invalid log.level '{}'; allowed: off, error, warn, info, debug, trace",
                    self.log.level
                ),
            )
        })?;

        if self.network.request_timeout_secs == 0 {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "network.request_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.network.download_timeout_secs == 0 {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "network.download_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.network.read_timeout_secs == 0 {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "network.read_timeout_secs must be greater than 0".to_string(),
            ));
        }

        let is_localhost = self.api.base_url.starts_with("http://127.0.0.1")
            || self.api.base_url.starts_with("http://localhost")
            || self.api.base_url.starts_with("http://[::1]");
        if !is_localhost && !self.api.base_url.starts_with("https://") {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "api.base_url must use HTTPS scheme; plain HTTP is allowed only for localhost test servers"
                    .to_string(),
            ));
        }

        if self.api.rustore_ver_code.trim().is_empty() {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "api.rustore_ver_code must not be empty".to_string(),
            ));
        }

        const VALID_ABIS: [&str; 4] = ["arm64-v8a", "armeabi-v7a", "x86_64", "x86"];
        for abi in &self.device.supported_abis {
            if !VALID_ABIS.contains(&abi.as_str()) {
                return Err(ConfigError::ValidationError(
                    path.to_string(),
                    format!(
                        "invalid device.supported_abis entry '{}'; allowed: {:?}",
                        abi, VALID_ABIS
                    ),
                ));
            }
        }
        if self.device.supported_abis.is_empty() {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "device.supported_abis must not be empty".to_string(),
            ));
        }
        if self.device.supported_locales.is_empty() {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                "device.supported_locales must not be empty".to_string(),
            ));
        }
        if self.device.sdk_version < 21 {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                format!(
                    "invalid device.sdk_version {}; must be 21 or higher",
                    self.device.sdk_version
                ),
            ));
        }
        const VALID_SCREEN_DENSITIES: [i64; 6] = [120, 160, 240, 320, 480, 640];
        if !VALID_SCREEN_DENSITIES.contains(&self.device.screen_density) {
            return Err(ConfigError::ValidationError(
                path.to_string(),
                format!(
                    "invalid device.screen_density {}; allowed: {:?}",
                    self.device.screen_density, VALID_SCREEN_DENSITIES
                ),
            ));
        }
        const VALID_MOBILE_SERVICES: [&str; 2] = ["GMS", "HMS"];
        for ms in &self.device.mobile_services {
            if !VALID_MOBILE_SERVICES.contains(&ms.as_str()) {
                return Err(ConfigError::ValidationError(
                    path.to_string(),
                    format!(
                        "invalid device.mobile_services entry '{}'; allowed: {:?}",
                        ms, VALID_MOBILE_SERVICES
                    ),
                ));
            }
        }

        Ok(())
    }
}

fn placeholder_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\{([^{}]*)}").expect("static regex"))
}

/// Checks that a file name template contains only known placeholders and is a
/// plain file name: no path separators, no parent-directory traversal, no
/// absolute path, and no Windows-reserved base name.
pub fn validate_template(template: &str) -> Result<(), ConfigError> {
    let re = placeholder_regex();
    for cap in re.captures_iter(template) {
        let name = &cap[1];
        if !ALLOWED_PLACEHOLDERS.contains(&name) {
            return Err(ConfigError::ValidationError(
                "download.file_name_template".to_string(),
                format!(
                    "unknown placeholder '{{{}}}'; allowed: {{package}}, {{version}}, {{version_code}}, {{app_name}}",
                    name
                ),
            ));
        }
    }

    if template.trim().is_empty() {
        return Err(ConfigError::ValidationError(
            "download.file_name_template".to_string(),
            "file name template must not be empty".to_string(),
        ));
    }

    if template.contains('/') || template.contains('\\') {
        return Err(ConfigError::ValidationError(
            "download.file_name_template".to_string(),
            "file name template must be a plain file name without path separators".to_string(),
        ));
    }

    if template.contains("..") {
        return Err(ConfigError::ValidationError(
            "download.file_name_template".to_string(),
            "parent directory sequence not allowed".to_string(),
        ));
    }

    if std::path::Path::new(template).components().any(|c| {
        matches!(
            c,
            std::path::Component::RootDir | std::path::Component::Prefix(_)
        )
    }) {
        return Err(ConfigError::ValidationError(
            "download.file_name_template".to_string(),
            "file name template must not be an absolute path".to_string(),
        ));
    }

    let stem_upper = template
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem_upper.as_str()) {
        return Err(ConfigError::ValidationError(
            "download.file_name_template".to_string(),
            "file name template uses a Windows-reserved name".to_string(),
        ));
    }

    Ok(())
}

/// Renders the output APK file name from a template and app info.
/// Substituted values are sanitized so the result cannot escape the
/// download directory or contain characters invalid on Windows.
pub fn render_file_name(template: &str, app: &crate::domain::AppInfo) -> String {
    let rendered = placeholder_regex()
        .replace_all(template, |caps: &regex::Captures<'_>| match &caps[1] {
            "package" => sanitize_component(&app.package_name),
            "version" => sanitize_component(&app.version_name),
            "version_code" => app.version_code.to_string(),
            "app_name" => sanitize_component(&app.app_name),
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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn write_temp_config(name: &str, content: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn test_load_explicit_path_missing_is_error() {
        let err = Config::load(Some("/nonexistent/rustore-test-config.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound(_)));
    }

    #[test]
    fn test_load_explicit_path_parses_file() {
        let path = write_temp_config(
            "rustore-test-load-ok.toml",
            "[api]\nrustore_ver_code = \"2000\"\n",
        );
        let c = Config::load(Some(path.to_str().unwrap())).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(c.api.rustore_ver_code, "2000");
    }

    #[test]
    fn test_load_broken_file_is_parse_error() {
        let path = write_temp_config("rustore-test-load-broken.toml", "[api\n");
        let result = Config::load(Some(path.to_str().unwrap()));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(result.unwrap_err(), ConfigError::ParseError(_, _)));
    }

    #[test]
    fn test_load_invalid_template_is_validation_error() {
        let path = write_temp_config(
            "rustore-test-load-badtpl.toml",
            "[download]\nfile_name_template = \"{bad}.apk\"\n",
        );
        let result = Config::load(Some(path.to_str().unwrap()));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            result.unwrap_err(),
            ConfigError::ValidationError(_, _)
        ));
    }

    #[test]
    fn test_load_invalid_log_level_is_validation_error() {
        let path = write_temp_config("rustore-test-load-badlog.toml", "[log]\nlevel = \"loud\"\n");
        let result = Config::load(Some(path.to_str().unwrap()));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            result.unwrap_err(),
            ConfigError::ValidationError(_, _)
        ));
    }

    #[test]
    fn test_default_config_matches_current_behavior() {
        let c = Config::default();
        assert_eq!(c.api.base_url, "https://backapi.rustore.ru");
        assert_eq!(c.api.rustore_ver_code, "1000");
        assert_eq!(c.network.request_timeout_secs, 30);
        assert_eq!(c.network.download_timeout_secs, 300);
        assert_eq!(c.network.read_timeout_secs, 60);
        assert_eq!(c.download.default_path, "./downloads");
        assert_eq!(c.download.file_name_template, "{package}-{version}.apk");
        assert_eq!(c.device.supported_abis, vec!["arm64-v8a"]);
        assert_eq!(c.device.supported_locales, vec!["ru"]);
        assert_eq!(c.device.screen_density, 480);
        assert_eq!(c.device.sdk_version, 33);
        assert!(c.device.without_splits);
        assert_eq!(c.device.mobile_services, vec!["GMS"]);
        assert_eq!(c.log.level, "error");
    }

    #[test]
    fn test_parse_full_config() {
        let text = r#"
[api]
base_url = "https://example.com"
rustore_ver_code = "1001"

[network]
request_timeout_secs = 10
download_timeout_secs = 60
read_timeout_secs = 45

[download]
default_path = "/tmp/apks"
file_name_template = "{package}.apk"

[log]
level = "debug"
"#;
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.api.base_url, "https://example.com");
        assert_eq!(c.api.rustore_ver_code, "1001");
        assert_eq!(c.network.request_timeout_secs, 10);
        assert_eq!(c.network.download_timeout_secs, 60);
        assert_eq!(c.network.read_timeout_secs, 45);
        assert_eq!(c.download.default_path, "/tmp/apks");
        assert_eq!(c.download.file_name_template, "{package}.apk");
        assert_eq!(c.log.level, "debug");
    }

    #[test]
    fn test_parse_partial_config_uses_defaults_for_rest() {
        let text = r#"
[api]
rustore_ver_code = "1001"
"#;
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.api.rustore_ver_code, "1001");
        assert_eq!(c.api.base_url, "https://backapi.rustore.ru");
        assert_eq!(c.network.request_timeout_secs, 30);
        assert_eq!(c.log.level, "error");
    }

    #[test]
    fn test_parse_empty_config_is_all_defaults() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn test_parse_broken_toml_fails() {
        assert!(toml::from_str::<Config>("[api\nbase_url=").is_err());
    }

    #[test]
    fn test_device_config_validation_rejects_invalid_abi() {
        let text = r#"
[device]
supported_abis = ["mips"]
"#;
        let c: Config = toml::from_str(text).unwrap();
        let err = c.validate("test.toml").unwrap_err();
        assert!(
            err.to_string().contains("mips"),
            "must mention bad ABI: {}",
            err
        );
    }

    #[test]
    fn test_device_config_validation_rejects_empty_abis() {
        let text = r#"
[device]
supported_abis = []
"#;
        let c: Config = toml::from_str(text).unwrap();
        let err = c.validate("test.toml").unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{}", err);
    }

    #[test]
    fn test_device_config_validation_rejects_bad_sdk() {
        let text = r#"
[device]
sdk_version = 1
"#;
        let c: Config = toml::from_str(text).unwrap();
        let err = c.validate("test.toml").unwrap_err();
        assert!(err.to_string().contains("1"), "must mention sdk: {}", err);
    }

    #[test]
    fn test_device_config_validation_rejects_bad_mobile_service() {
        let text = r#"
[device]
mobile_services = ["GMS", "NOKIA"]
"#;
        let c: Config = toml::from_str(text).unwrap();
        let err = c.validate("test.toml").unwrap_err();
        assert!(
            err.to_string().contains("NOKIA"),
            "must mention bad service: {}",
            err
        );
    }

    #[test]
    fn test_unknown_key_is_rejected() {
        assert!(toml::from_str::<Config>("[api]\nbase_uri = \"typo\"").is_err());
    }

    #[test]
    fn validate_rejects_zero_request_and_download_timeouts() {
        let req = write_temp_config(
            "rustore-test-zero-req-timeout.toml",
            "[network]\nrequest_timeout_secs = 0\n",
        );
        let err = Config::load(Some(req.to_str().unwrap())).unwrap_err();
        std::fs::remove_file(&req).unwrap();
        assert!(
            err.to_string().contains("request_timeout_secs"),
            "must mention request_timeout_secs: {}",
            err
        );

        let dl = write_temp_config(
            "rustore-test-zero-dl-timeout.toml",
            "[network]\ndownload_timeout_secs = 0\n",
        );
        let err = Config::load(Some(dl.to_str().unwrap())).unwrap_err();
        std::fs::remove_file(&dl).unwrap();
        assert!(
            err.to_string().contains("download_timeout_secs"),
            "must mention download_timeout_secs: {}",
            err
        );
    }

    #[test]
    fn validate_rejects_plain_http_base_url() {
        let bad = write_temp_config(
            "rustore-test-bad-baseurl.toml",
            "[api]\nbase_url = \"http://example.com\"\n",
        );
        let err = Config::load(Some(bad.to_str().unwrap())).unwrap_err();
        std::fs::remove_file(&bad).unwrap();
        assert!(
            err.to_string().contains("base_url"),
            "must mention base_url: {}",
            err
        );
        assert!(
            err.to_string().contains("HTTPS"),
            "must mention HTTPS: {}",
            err
        );

        let ok = write_temp_config(
            "rustore-test-good-baseurl.toml",
            "[api]\nbase_url = \"https://example.com\"\n",
        );
        assert!(Config::load(Some(ok.to_str().unwrap())).is_ok());
        std::fs::remove_file(&ok).unwrap();

        // Plain http on localhost (test/mock servers) must be accepted.
        let local = write_temp_config(
            "rustore-test-local-baseurl.toml",
            "[api]\nbase_url = \"http://127.0.0.1:8080\"\n",
        );
        assert!(Config::load(Some(local.to_str().unwrap())).is_ok());
        std::fs::remove_file(&local).unwrap();
    }

    #[test]
    fn validate_rejects_invalid_screen_density() {
        let bad = write_temp_config(
            "rustore-test-bad-density.toml",
            "[device]\nscreen_density = 123\n",
        );
        let err = Config::load(Some(bad.to_str().unwrap())).unwrap_err();
        std::fs::remove_file(&bad).unwrap();
        assert!(
            err.to_string().contains("screen_density"),
            "must mention screen_density: {}",
            err
        );

        let ok = write_temp_config(
            "rustore-test-good-density.toml",
            "[device]\nscreen_density = 480\n",
        );
        assert!(Config::load(Some(ok.to_str().unwrap())).is_ok());
        std::fs::remove_file(&ok).unwrap();
    }

    #[test]
    fn validate_rejects_empty_rustore_ver_code() {
        let path = write_temp_config(
            "rustore-test-empty-vercode.toml",
            "[api]\nrustore_ver_code = \"  \"\n",
        );
        let err = Config::load(Some(path.to_str().unwrap())).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(
            err.to_string().contains("rustore_ver_code"),
            "must mention rustore_ver_code: {}",
            err
        );
    }

    #[test]
    fn test_network_read_timeout_validation_rejects_zero() {
        let text = r#"
[network]
read_timeout_secs = 0
"#;
        let c: Config = toml::from_str(text).unwrap();
        let err = c.validate("test.toml").unwrap_err();
        assert!(
            err.to_string().contains("read_timeout_secs"),
            "must mention read_timeout_secs: {}",
            err
        );
    }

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

    #[test]
    fn test_validate_template_accepts_known_placeholders() {
        assert!(validate_template("{package}-{version}-{version_code}-{app_name}.apk").is_ok());
        assert!(validate_template("no_placeholders.apk").is_ok());
    }

    #[test]
    fn test_validate_template_rejects_unknown_placeholder() {
        let err = validate_template("{package}-{foo}.apk").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("{foo}"),
            "message must name the bad placeholder: {}",
            msg
        );
        assert!(
            msg.contains("{package}"),
            "message must list allowed placeholders: {}",
            msg
        );
    }

    #[test]
    fn rejects_template_with_parent_dir() {
        assert!(matches!(
            validate_template("../{package}.apk"),
            Err(ConfigError::ValidationError(_, _))
        ));
    }

    #[test]
    fn rejects_template_with_absolute_path() {
        assert!(matches!(
            validate_template("/tmp/{package}.apk"),
            Err(ConfigError::ValidationError(_, _))
        ));
    }

    #[test]
    fn rejects_template_with_separator() {
        assert!(matches!(
            validate_template("sub/{package}.apk"),
            Err(ConfigError::ValidationError(_, _))
        ));
        assert!(matches!(
            validate_template("sub\\{package}.apk"),
            Err(ConfigError::ValidationError(_, _))
        ));
    }

    #[test]
    fn rejects_template_with_windows_reserved() {
        assert!(matches!(
            validate_template("CON.apk"),
            Err(ConfigError::ValidationError(_, _))
        ));
        assert!(matches!(
            validate_template("NUL"),
            Err(ConfigError::ValidationError(_, _))
        ));
    }

    #[test]
    fn rejects_blank_template() {
        assert!(matches!(
            validate_template(""),
            Err(ConfigError::ValidationError(_, _))
        ));
        assert!(matches!(
            validate_template("   "),
            Err(ConfigError::ValidationError(_, _))
        ));
    }

    #[test]
    fn accepts_plain_placeholders() {
        assert!(validate_template("{package}-{version}.apk").is_ok());
    }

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
}
