use anyhow::Result;

use rustore_apk_downloader::{application, cli, config, display, domain, infrastructure};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let program = args.first().map(String::as_str).unwrap_or("rustore");

    let parsed = match cli::parse_args(&args) {
        Ok(parsed) => parsed,
        Err(_) => {
            display::print_help_to_stderr(program);
            std::process::exit(2);
        }
    };

    match parsed.action {
        cli::ParsedAction::Help => {
            display::print_help(program);
            std::process::exit(0);
        }
        cli::ParsedAction::Version => {
            display::print_program_version();
            std::process::exit(0);
        }
        cli::ParsedAction::Run(action) => run(action, parsed.config_path.as_deref()).await,
    }
}

async fn run(action: cli::Action, config_path: Option<&str>) -> Result<()> {
    let config = config::Config::load(config_path)?;

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(&config.log.level))
        .init();

    let pkg = match &action {
        cli::Action::Info(pkg) | cli::Action::ApkVersion(pkg) | cli::Action::JsonInfo(pkg) => {
            pkg.clone()
        }
        cli::Action::Download { package, .. } => package.clone(),
    };

    let package = domain::PackageName::parse(&pkg)?;

    let downloader = infrastructure::RuStoreDownloader::new(&config)?;
    let app_service = application::AppDownloadService::new(downloader.clone(), downloader);

    match action {
        cli::Action::Info(_) => {
            display::print_fetching_info(&pkg);
            let info = app_service.get_app_info(&package).await?;
            println!();
            display::print_app_info(&info);
        }
        cli::Action::ApkVersion(_) => {
            let info = app_service.get_app_info(&package).await?;
            println!(
                "{} ({})",
                rustore_apk_downloader::util::sanitize_for_display(&info.version_name),
                info.version_code
            );
        }
        cli::Action::JsonInfo(_) => {
            let info = app_service.get_app_info(&package).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&info).expect("AppInfo serialization cannot fail")
            );
        }
        cli::Action::Download { path, .. } => {
            let path = path.unwrap_or_else(|| config.download.default_path.clone());
            display::print_fetching_info(&pkg);
            let info = app_service.get_app_info(&package).await?;
            println!();
            display::print_app_info(&info);
            println!();
            display::print_downloading();
            let path = app_service.download_app(&info, &path).await?;
            display::print_download_ok(&path);
        }
    }

    Ok(())
}
