mod aw;
mod config;
mod daemon;
mod detect;
mod seen;
mod ui;

use chrono::{DateTime, Local};

use crate::aw::AwClient;
use crate::config::Config;
use crate::detect::scan_unfilled_gaps;
use crate::seen::SeenStore;

fn print_help() {
    println!(
        "aw-afk-prompt {}\n\
         \n\
         USAGE:\n\
           aw-afk-prompt [COMMAND]\n\
         \n\
         COMMANDS:\n\
           ui [--dry-run]   Open the AFK prompt window (default)\n\
           daemon           Run background polling daemon (no GUI memory overhead)\n\
           scan             Read-only scan of local ActivityWatch buckets and unfilled gaps\n\
           --help, -h       Show this help\n\
           --version, -V    Show version",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_scan(config: &Config) -> Result<(), String> {
    let client = AwClient::new(&config.server_url);
    let seen = SeenStore::load(config.resolved_seen_path());
    let scan = scan_unfilled_gaps(&client, config, &seen, true)?;

    println!("Prompt bucket : {}", scan.buckets.prompt_bucket);
    println!("AFK bucket    : {}", scan.buckets.afk_bucket);
    println!(
        "Window bucket : {}",
        scan.buckets.window_bucket.as_deref().unwrap_or("(none)")
    );
    println!(
        "Lid bucket    : {}",
        scan.buckets.lid_bucket.as_deref().unwrap_or("(none)")
    );
    println!("Currently AFK : {}", scan.currently_afk);
    println!("History count : {}", scan.history_messages.len());
    println!("Unfilled gaps : {}", scan.gaps.len());
    for (i, gap) in scan.gaps.iter().enumerate() {
        let s: DateTime<Local> = gap.start.with_timezone(&Local);
        let e: DateTime<Local> = gap.end().with_timezone(&Local);
        println!(
            "  {}. {} - {} ({:.1}m)",
            i + 1,
            s.format("%Y-%m-%d %H:%M"),
            e.format("%H:%M"),
            gap.duration_secs / 60.0
        );
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = Config::load();

    let result = match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            print_help();
            Ok(())
        }
        Some("-V" | "--version") => {
            println!("aw-afk-prompt {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("daemon") => daemon::run_daemon(config),
        Some("scan") => run_scan(&config),
        Some("ui") => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            ui::run_ui(config, dry_run)
        }
        None => ui::run_ui(config, false),
        Some(other) => Err(format!("Unknown argument: {other}. Try --help.")),
    };

    if let Err(e) = result {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
