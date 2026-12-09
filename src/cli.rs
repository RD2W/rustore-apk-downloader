pub enum Action {
    Info(String),
    ApkVersion(String),
    JsonInfo(String),
    Download {
        package: String,
        path: Option<String>,
    },
}

pub enum ParsedAction {
    Run(Action),
    Help,
    Version,
}

pub struct ParsedArgs {
    pub config_path: Option<String>,
    pub action: ParsedAction,
}

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("--config requires a path argument")]
    MissingConfigValue,
    #[error("Invalid arguments")]
    InvalidArguments,
}

pub fn parse_args(args: &[String]) -> Result<ParsedArgs, CliError> {
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut config_path: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config" {
            if i + 1 >= args.len() {
                return Err(CliError::MissingConfigValue);
            }
            config_path = Some(args[i + 1].clone());
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }

    Ok(ParsedArgs {
        config_path,
        action: parse_action(&rest)?,
    })
}

fn parse_action(args: &[String]) -> Result<ParsedAction, CliError> {
    let action = match args {
        [_, flag] if ["-V", "--version"].contains(&flag.as_str()) => ParsedAction::Version,
        [_, flag] if ["-h", "--help"].contains(&flag.as_str()) => ParsedAction::Help,
        [_, flag, pkg] if ["-i", "--info"].contains(&flag.as_str()) => {
            ParsedAction::Run(Action::Info(pkg.clone()))
        }
        [_, flag, pkg] if ["-v"].contains(&flag.as_str()) => {
            ParsedAction::Run(Action::ApkVersion(pkg.clone()))
        }
        [_, flag, pkg] if ["-j", "--json-info"].contains(&flag.as_str()) => {
            ParsedAction::Run(Action::JsonInfo(pkg.clone()))
        }
        [_, _flag, pkg] if ["--version"].contains(&_flag.as_str()) => {
            ParsedAction::Run(Action::ApkVersion(pkg.clone()))
        }
        [_, pkg] if !pkg.starts_with('-') => ParsedAction::Run(Action::Download {
            package: pkg.clone(),
            path: None,
        }),
        [_, pkg, path] if !pkg.starts_with('-') && !path.starts_with('-') => {
            ParsedAction::Run(Action::Download {
                package: pkg.clone(),
                path: Some(path.clone()),
            })
        }
        _ => return Err(CliError::InvalidArguments),
    };
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_args_returns_help() {
        assert!(matches!(
            parse_args(&s(&["prog", "--help"])).unwrap().action,
            ParsedAction::Help
        ));
    }

    #[test]
    fn parse_args_returns_version() {
        assert!(matches!(
            parse_args(&s(&["prog", "-V"])).unwrap().action,
            ParsedAction::Version
        ));
    }

    #[test]
    fn parse_args_rejects_missing_config_value() {
        assert!(parse_args(&s(&["prog", "--config"])).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        assert!(parse_args(&s(&["prog", "--nope", "pkg"])).is_err());
    }

    #[test]
    fn parse_version_flag_with_package_maps_to_apk_version() {
        let parsed = parse_args(&s(&["prog", "--version", "pkg"])).unwrap();
        assert!(matches!(
            parsed.action,
            ParsedAction::Run(Action::ApkVersion(ref p)) if p == "pkg"
        ));
    }

    #[test]
    fn test_download_with_explicit_path() {
        let parsed = parse_args(&s(&["prog", "com.example.app", "/tmp/out"])).unwrap();
        assert!(parsed.config_path.is_none());
        assert!(matches!(
            parsed.action,
            ParsedAction::Run(Action::Download { ref package, ref path })
                if package == "com.example.app" && path.as_deref() == Some("/tmp/out")
        ));
    }

    #[test]
    fn test_download_without_path() {
        let parsed = parse_args(&s(&["prog", "com.example.app"])).unwrap();
        assert!(matches!(
            parsed.action,
            ParsedAction::Run(Action::Download { ref package, ref path })
                if package == "com.example.app" && path.is_none()
        ));
    }

    #[test]
    fn test_config_flag_is_extracted_before_action() {
        let parsed = parse_args(&s(&[
            "prog",
            "--config",
            "/etc/r.toml",
            "-i",
            "com.example.app",
        ]))
        .unwrap();
        assert_eq!(parsed.config_path.as_deref(), Some("/etc/r.toml"));
        assert!(matches!(
            parsed.action,
            ParsedAction::Run(Action::Info(ref p)) if p == "com.example.app"
        ));
    }

    #[test]
    fn test_config_flag_with_download_and_no_path() {
        let parsed = parse_args(&s(&["prog", "com.example.app", "--config", "cfg.toml"])).unwrap();
        assert_eq!(parsed.config_path.as_deref(), Some("cfg.toml"));
        assert!(matches!(
            parsed.action,
            ParsedAction::Run(Action::Download { ref path, .. }) if path.is_none()
        ));
    }
}
