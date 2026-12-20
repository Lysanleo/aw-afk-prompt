use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration as StdDuration;

use crate::aw::AwClient;
use crate::config::Config;
use crate::detect::scan_unfilled_gaps;
use crate::seen::{SeenStore, is_snoozed};

fn is_ui_running(lock_path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        return false;
    };
    PathBuf::from(format!("/proc/{pid}")).exists()
}

fn is_niri_fullscreen() -> bool {
    let Ok(output) = Command::new("niri")
        .args(["msg", "-j", "focused-window"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return false;
    };
    val.get("is_fullscreen")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn send_fullscreen_notification(count: usize) {
    let summary = "ActivityWatch AFK 待记录";
    let body = format!("你有 {count} 条离开时段未填写（当前全屏已免打扰，可稍后用快捷键打开）");
    let _ = Command::new("notify-send")
        .args(["-a", "aw-afk-prompt", "-u", "low", summary, &body])
        .status();
}

pub fn run_daemon(config: Config) -> Result<(), String> {
    let client = AwClient::new(&config.server_url);
    let poll = StdDuration::from_secs(config.poll_interval_seconds.max(2));
    let snooze_path = config.resolved_snooze_path();
    let seen_path = config.resolved_seen_path();
    let lock_path = config.resolved_ui_lock_path();

    let mut last_notified_signature: Option<(usize, i64)> = None;

    eprintln!(
        "aw-afk-prompt daemon started (server={}, length={}m, backfill={}h, poll={}s)",
        config.server_url,
        config.length_minutes,
        config.backfill_hours,
        config.poll_interval_seconds
    );

    loop {
        if !is_snoozed(&snooze_path) && !is_ui_running(&lock_path) {
            let seen_store = SeenStore::load(seen_path.clone());
            match scan_unfilled_gaps(&client, &config, &seen_store, false) {
                Ok(scan) => {
                    if !scan.gaps.is_empty() {
                        let newest_ts = scan
                            .gaps
                            .last()
                            .map(|g| g.start.timestamp())
                            .unwrap_or_default();
                        let sig = (scan.gaps.len(), newest_ts);

                        if is_niri_fullscreen() {
                            if last_notified_signature != Some(sig) {
                                send_fullscreen_notification(scan.gaps.len());
                                last_notified_signature = Some(sig);
                            }
                        } else {
                            last_notified_signature = None;
                            match std::env::current_exe() {
                                Ok(exe) => {
                                    eprintln!(
                                        "Detected {} unfilled AFK period(s); launching UI",
                                        scan.gaps.len()
                                    );
                                    let _ = Command::new(exe).arg("ui").status();
                                }
                                Err(e) => {
                                    eprintln!("Failed to locate current executable: {e}");
                                }
                            }
                        }
                    } else {
                        last_notified_signature = None;
                    }
                }
                Err(e) => {
                    eprintln!("Scan error: {e}");
                }
            }
        }
        thread::sleep(poll);
    }
}
