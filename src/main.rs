use anyhow::Result;

mod application;
mod artifact;
mod cli;
mod config;
mod display;
mod domain;
mod filenames;
mod infrastructure;
mod util;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let parsed = cli::parse_args(&args);

    let config = config::Config::load(parsed.config_path.as_deref())?;

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(&config.log.level))
        .init();

    let action = parsed.action;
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
            println!("Fetching app info for {}...", pkg);
            let info = app_service.get_app_info(&package).await?;
            println!();
            display::print_app_info(&info);
        }
        cli::Action::ApkVersion(_) => {
            let info = app_service.get_app_info(&package).await?;
            println!("{} ({})", info.version_name, info.version_code);
        }
        cli::Action::JsonInfo(_) => {
            let info = app_service.get_app_info(&package).await?;
            println!("{}", serde_json::to_string_pretty(&info).unwrap());
        }
        cli::Action::Download { path, .. } => {
            let path = path.unwrap_or_else(|| config.download.default_path.clone());
            println!("Fetching app info for {}...", pkg);
            let info = app_service.get_app_info(&package).await?;
            println!();
            display::print_app_info(&info);
            println!();
            println!("Downloading...");
            let path = app_service.download_app(&info, &path).await?;
            println!("Apk downloaded: {}", path);
        }
    }

    Ok(())
}
