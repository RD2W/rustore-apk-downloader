use std::io::{self, Write};

use crate::domain;
use crate::util;

pub fn print_program_version() {
    println!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
}

pub fn print_help(program_name: &str) {
    print_help_to(&mut io::stdout().lock(), program_name);
}

pub fn print_help_to_stderr(program_name: &str) {
    print_help_to(&mut io::stderr().lock(), program_name);
}

fn print_help_to(w: &mut dyn Write, program_name: &str) {
    let _ = writeln!(w, "RuStore APK Downloader");
    let _ = writeln!(w, "Author: RD2W");
    let _ = writeln!(w, "Version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(w);
    let _ = writeln!(w, "Usage:");
    let _ = writeln!(
        w,
        "  {} <package> [path]          Download an APK (path defaults to config)",
        program_name
    );
    let _ = writeln!(
        w,
        "  {} --info <package>          Show full app information",
        program_name
    );
    let _ = writeln!(
        w,
        "  {} --version <package>       Show app version only",
        program_name
    );
    let _ = writeln!(
        w,
        "  {} --json-info <package>     Show app info as JSON",
        program_name
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "Flags:");
    let _ = writeln!(w, "  -h, --help          Show this help message");
    let _ = writeln!(w, "  -V, --version       Show program version");
    let _ = writeln!(w, "  -i, --info          App info without downloading");
    let _ = writeln!(w, "  -v                  App version (short)");
    let _ = writeln!(w, "  -j, --json-info     App info as JSON");
    let _ = writeln!(w, "  --config <path>     Use a specific config.toml");
}

pub fn print_fetching_info(package: &str) {
    println!("Fetching app info for {}...", package);
}

pub fn print_downloading() {
    println!("Downloading...");
}

pub fn print_download_ok(path: &str) {
    println!("Apk downloaded: {}", path);
}

pub fn print_app_info(info: &domain::AppInfo) {
    println!("=== Application Information ===");
    println!("Name:      {}", util::sanitize_for_display(&info.app_name));
    println!("Package:   {}", info.package_name);
    println!(
        "Version:   {} (code: {})",
        util::sanitize_for_display(&info.version_name),
        info.version_code
    );
    println!(
        "Size:      {} ({:.2} MB)",
        info.file_size,
        info.file_size as f64 / 1_048_576.0
    );
    if let Some(ref rating) = info.rating {
        println!("Rating:    {}", rating);
    }
    if let Some(ref age) = info.age_restriction {
        println!("Age:       {}", util::sanitize_for_display(age));
    }
    println!("Min SDK:   {}", info.min_sdk_version);
    println!("Target SDK: {}", info.target_sdk_version);
    if info.max_sdk_version > 0 {
        println!("Max SDK:   {}", info.max_sdk_version);
    }
    if let Some(ref updated) = info.app_ver_updated_at {
        let updated = util::sanitize_for_display(updated);
        let date = updated.split('T').next().unwrap_or(&updated);
        println!("Updated:   {}", date);
    }
    if let Some(ref sig) = info.signature {
        println!("Signature: {}", util::sanitize_for_display(sig));
    }
    if info.integration_type != "rustore" {
        println!(
            "Source:    {}",
            util::sanitize_for_display(&info.integration_type)
        );
    }
    if let Some(ref whats_new) = info.whats_new {
        println!("———————————————");
        println!("What's new:");
        println!("{}", util::sanitize_for_display(whats_new));
    }
    println!("———————————————");
}
