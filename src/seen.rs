use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

const MAX_AGE_DAYS: i64 = 7;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SeenEntry {
    timestamp: String,
    duration: f64,
}

#[derive(Debug, Clone)]
pub struct SeenStore {
    path: PathBuf,
    entries: BTreeMap<String, SeenEntry>,
}

impl SeenStore {
    pub fn load(path: PathBuf) -> Self {
        let mut entries = BTreeMap::new();
        if let Ok(content) = fs::read_to_string(&path)
            && let Ok(raw) = serde_json::from_str::<BTreeMap<String, SeenEntry>>(&content)
        {
            let cutoff = Utc::now() - Duration::days(MAX_AGE_DAYS);
            for (k, v) in raw {
                if let Ok(ts) = DateTime::parse_from_rfc3339(&v.timestamp)
                    && ts.with_timezone(&Utc) > cutoff
                {
                    entries.insert(k, v);
                }
            }
        }
        Self { path, entries }
    }

    pub fn add(&mut self, start: DateTime<Utc>, duration_secs: f64) {
        let ts_str = start.to_rfc3339();
        self.entries.insert(
            ts_str.clone(),
            SeenEntry {
                timestamp: ts_str,
                duration: duration_secs,
            },
        );
        self.save();
    }

    pub fn intervals(&self) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        self.entries
            .values()
            .filter_map(|v| {
                let start = DateTime::parse_from_rfc3339(&v.timestamp)
                    .ok()?
                    .with_timezone(&Utc);
                let dur = Duration::milliseconds((v.duration * 1000.0) as i64);
                Some((start, start + dur))
            })
            .collect()
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(&self.entries)
            && fs::write(&tmp, json).is_ok()
        {
            let _ = fs::rename(&tmp, &self.path);
        }
    }
}

pub fn intervals_overlap_ratio(
    a_start: DateTime<Utc>,
    a_end: DateTime<Utc>,
    b_start: DateTime<Utc>,
    b_end: DateTime<Utc>,
) -> f64 {
    let overlap_start = a_start.max(b_start);
    let overlap_end = a_end.min(b_end);
    let overlap_secs = (overlap_end - overlap_start).num_milliseconds() as f64 / 1000.0;
    if overlap_secs <= 0.0 {
        return 0.0;
    }
    let a_dur = (a_end - a_start).num_milliseconds() as f64 / 1000.0;
    let b_dur = (b_end - b_start).num_milliseconds() as f64 / 1000.0;
    let min_dur = a_dur.min(b_dur);
    if min_dur <= 0.0 {
        return 0.0;
    }
    overlap_secs / min_dur
}

pub fn read_snooze_until(path: &Path) -> Option<DateTime<Utc>> {
    let content = fs::read_to_string(path).ok()?;
    let secs: i64 = content.trim().parse().ok()?;
    DateTime::from_timestamp(secs, 0)
}

pub fn write_snooze_minutes(path: &Path, minutes: i64) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let until = Utc::now() + Duration::minutes(minutes);
    let _ = fs::write(path, until.timestamp().to_string());
}

pub fn is_snoozed(path: &Path) -> bool {
    match read_snooze_until(path) {
        Some(until) => Utc::now() < until,
        None => false,
    }
}
