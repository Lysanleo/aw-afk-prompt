use chrono::{DateTime, Duration, Utc};

use crate::aw::{AwClient, AwEvent, BucketIds};
use crate::config::Config;
use crate::seen::{SeenStore, intervals_overlap_ratio};

const OVERLAP_THRESHOLD: f64 = 0.95;
const RETURN_EVIDENCE_DELAY_SECS: i64 = 1;
const OUTLIVED_MARGIN_SECS: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct DetectedGap {
    pub start: DateTime<Utc>,
    pub duration_secs: f64,
}

impl DetectedGap {
    pub fn end(&self) -> DateTime<Utc> {
        self.start + Duration::milliseconds((self.duration_secs * 1000.0) as i64)
    }
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub buckets: BucketIds,
    pub currently_afk: bool,
    pub gaps: Vec<DetectedGap>,
    pub history_messages: Vec<String>,
}

/// Lid events may only add AFK evidence, never presence.
pub fn filter_lid_events_for_presence(lid_events: Vec<AwEvent>) -> Vec<AwEvent> {
    lid_events.into_iter().filter(|e| e.is_afk()).collect()
}

pub fn is_currently_afk(
    sorted_events: &[AwEvent],
    window_events: &[AwEvent],
    now: DateTime<Utc>,
    presence_timeout_secs: f64,
) -> bool {
    let returned_ts = confirmed_return_timestamp(sorted_events, window_events);
    let effective: Vec<&AwEvent> = sorted_events
        .iter()
        .filter(|e| e.is_afk() || e.duration > 0.0 || Some(e.timestamp) == returned_ts)
        .collect();
    let Some(mut most_recent) = effective.last().copied() else {
        return false;
    };
    if most_recent.is_afk() {
        let afk_end = most_recent.end();
        let margin = afk_end + Duration::seconds(OUTLIVED_MARGIN_SECS);
        let later = effective
            .iter()
            .copied()
            .filter(|e| !e.is_afk() && e.end() > margin)
            .max_by_key(|e| e.end());
        match later {
            Some(e) => most_recent = e,
            None => return true,
        }
    }
    let stale_secs = (now - most_recent.end()).num_milliseconds() as f64 / 1000.0;
    stale_secs >= presence_timeout_secs
}

fn confirmed_return_timestamp(
    events: &[AwEvent],
    window_events: &[AwEvent],
) -> Option<DateTime<Utc>> {
    let newest = events.iter().max_by_key(|e| e.timestamp)?;
    if newest.is_afk() || newest.duration > 0.0 {
        return None;
    }
    let threshold = newest.timestamp + Duration::seconds(RETURN_EVIDENCE_DELAY_SECS);
    if window_events.iter().any(|w| w.timestamp >= threshold) {
        return Some(newest.timestamp);
    }
    // Direct afk -> not-afk transition (e.g. awatcher on keyboard/mouse activity
    // without switching windows) is a real return, unlike lid/suspend resume blips.
    let prev = events
        .iter()
        .filter(|e| e.timestamp < newest.timestamp)
        .max_by_key(|e| e.timestamp);
    if matches!(prev.and_then(|e| e.status()), Some("afk")) {
        return Some(newest.timestamp);
    }
    None
}

/// Merge overlapping or adjacent (start, end) intervals, sorted ascending.
pub fn squash_intervals(
    mut intervals: Vec<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    intervals.sort_by_key(|&(start, _)| start);
    let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        if end < start {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        merged.push((start, end));
    }
    merged
}

pub fn adjust_gap_start_for_window_activity(
    gap: &DetectedGap,
    afk_events: &[AwEvent],
    window_events: &[AwEvent],
) -> DetectedGap {
    let gap_start = gap.start;
    let gap_end = gap.end();

    let Some(afk_start) = afk_events
        .iter()
        .filter(|e| e.is_afk() && e.timestamp > gap_start && e.timestamp < gap_end)
        .map(|e| e.timestamp)
        .min()
    else {
        return gap.clone();
    };

    let has_window_activity = window_events
        .iter()
        .any(|w| w.duration > 0.0 && w.timestamp < afk_start && w.end() > gap_start);
    if !has_window_activity {
        return gap.clone();
    }

    let new_duration = (gap_end - afk_start).num_milliseconds() as f64 / 1000.0;
    if new_duration <= 0.0 {
        return gap.clone();
    }

    DetectedGap {
        start: afk_start,
        duration_secs: new_duration,
    }
}

fn has_seen_overlap(gap: &DetectedGap, seen_intervals: &[(DateTime<Utc>, DateTime<Utc>)]) -> bool {
    let gap_end = gap.end();
    seen_intervals
        .iter()
        .any(|&(s, e)| intervals_overlap_ratio(s, e, gap.start, gap_end) > OVERLAP_THRESHOLD)
}

fn unanswered_parts(
    gap: &DetectedGap,
    seen_intervals: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Vec<DetectedGap> {
    let mut sorted_seen = seen_intervals.to_vec();
    sorted_seen.sort_by_key(|&(s, _)| s);

    let mut parts = Vec::new();
    let mut cursor = gap.start;
    let gap_end = gap.end();

    for (start, end) in sorted_seen {
        if end <= cursor || start >= gap_end {
            continue;
        }
        if start > cursor {
            let dur = (start - cursor).num_milliseconds() as f64 / 1000.0;
            parts.push(DetectedGap {
                start: cursor,
                duration_secs: dur,
            });
        }
        if end > cursor {
            cursor = end;
        }
    }
    if cursor < gap_end {
        let dur = (gap_end - cursor).num_milliseconds() as f64 / 1000.0;
        parts.push(DetectedGap {
            start: cursor,
            duration_secs: dur,
        });
    }
    parts
}

pub fn compute_unseen_gaps(
    all_events: &[AwEvent],
    window_events: &[AwEvent],
    seen_intervals: &[(DateTime<Utc>, DateTime<Utc>)],
    duration_thresh_secs: f64,
    min_not_afk_secs: f64,
) -> Vec<DetectedGap> {
    let returned_ts = confirmed_return_timestamp(all_events, window_events);
    let filtered_events: Vec<&AwEvent> = all_events
        .iter()
        .filter(|e| e.duration > 0.0 || Some(e.timestamp) == returned_ts)
        .collect();

    let newest_is_not_afk = filtered_events
        .iter()
        .max_by_key(|e| e.timestamp)
        .is_some_and(|e| !e.is_afk());

    let mut non_afk_intervals = squash_intervals(
        filtered_events
            .iter()
            .filter(|e| !e.is_afk())
            .map(|e| (e.timestamp, e.end()))
            .collect(),
    );

    if min_not_afk_secs > 0.0 && !non_afk_intervals.is_empty() {
        let last_idx = if newest_is_not_afk {
            Some(non_afk_intervals.len() - 1)
        } else {
            None
        };
        non_afk_intervals = non_afk_intervals
            .into_iter()
            .enumerate()
            .filter(|&(i, (s, e))| {
                let dur = (e - s).num_milliseconds() as f64 / 1000.0;
                dur >= min_not_afk_secs || Some(i) == last_idx
            })
            .map(|(_, pair)| pair)
            .collect();
    }

    let mut raw_gaps = Vec::new();
    for pair in non_afk_intervals.windows(2) {
        let first_end = pair[0].1;
        let second_start = pair[1].0;
        if first_end < second_start {
            let dur = (second_start - first_end).num_milliseconds() as f64 / 1000.0;
            raw_gaps.push(DetectedGap {
                start: first_end,
                duration_secs: dur,
            });
        }
    }

    let mut unseen = Vec::new();
    for gap in raw_gaps {
        if !has_seen_overlap(&gap, seen_intervals) {
            let raw_dur = gap.duration_secs;
            let adjusted = if window_events.is_empty() {
                gap
            } else {
                adjust_gap_start_for_window_activity(&gap, all_events, window_events)
            };
            if raw_dur > duration_thresh_secs {
                unseen.push(adjusted);
            }
            continue;
        }

        let adjusted_seen = if window_events.is_empty() {
            gap
        } else {
            adjust_gap_start_for_window_activity(&gap, all_events, window_events)
        };
        for rest in unanswered_parts(&adjusted_seen, seen_intervals) {
            if rest.duration_secs > duration_thresh_secs {
                unseen.push(rest);
            }
        }
    }

    unseen.sort_by_key(|g| g.start);
    unseen
}

pub fn scan_unfilled_gaps(
    client: &AwClient,
    config: &Config,
    seen_store: &SeenStore,
    include_while_afk: bool,
) -> Result<ScanResult, String> {
    let buckets = client.resolve_buckets(config.enable_lid_events)?;
    let now = Utc::now();
    let backfill_start = now - Duration::seconds((config.backfill_hours * 3600.0) as i64);

    let mut all_events = client.get_events(&buckets.afk_bucket, 2000, Some(backfill_start))?;
    if let Some(lid_bucket) = &buckets.lid_bucket
        && let Ok(lid_events) = client.get_events(lid_bucket, 2000, Some(backfill_start))
    {
        all_events.extend(filter_lid_events_for_presence(lid_events));
    }
    all_events.sort_by_key(|e| e.timestamp);

    let needs_window_for_return = all_events
        .last()
        .is_some_and(|e| !e.is_afk() && e.duration <= 0.0);
    let mut cached_window_events = if needs_window_for_return {
        Some(match &buckets.window_bucket {
            Some(wb) => client
                .get_events(wb, 2000, Some(backfill_start))
                .unwrap_or_default(),
            None => Vec::new(),
        })
    } else {
        None
    };

    let currently_afk = is_currently_afk(
        &all_events,
        cached_window_events.as_deref().unwrap_or(&[]),
        now,
        config.presence_timeout_seconds,
    );

    let recent_prompt_events = client
        .get_events(&buckets.prompt_bucket, 200, None)
        .unwrap_or_default();

    let mut seen_intervals = seen_store.intervals();
    for ev in &recent_prompt_events {
        seen_intervals.push((ev.timestamp, ev.end()));
    }

    let mut history_messages = Vec::new();
    for ev in &recent_prompt_events {
        if let Some(msg) = ev.message() {
            let trimmed = msg.trim();
            if !trimmed.is_empty()
                && trimmed != "UNKNOWN"
                && !history_messages.iter().any(|m| m == trimmed)
            {
                history_messages.push(trimmed.to_string());
            }
        }
    }

    if currently_afk && !include_while_afk {
        return Ok(ScanResult {
            buckets,
            currently_afk,
            gaps: Vec::new(),
            history_messages,
        });
    }

    let window_events = match cached_window_events.take() {
        Some(events) => events,
        None => match &buckets.window_bucket {
            Some(wb) => client
                .get_events(wb, 2000, Some(backfill_start))
                .unwrap_or_default(),
            None => Vec::new(),
        },
    };

    let gaps = compute_unseen_gaps(
        &all_events,
        &window_events,
        &seen_intervals,
        config.length_minutes * 60.0,
        config.min_active_seconds,
    );

    Ok(ScanResult {
        buckets,
        currently_afk,
        gaps,
        history_messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aw::{find_afk_bucket, find_lid_bucket, find_window_bucket};
    use serde_json::json;

    fn ts(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-17T{h:02}:{m:02}:{s:02}Z"))
            .unwrap()
            .with_timezone(&Utc)
    }

    fn status_ev(h: u32, m: u32, s: u32, dur: f64, status: &str) -> AwEvent {
        AwEvent {
            id: None,
            timestamp: ts(h, m, s),
            duration: dur,
            data: json!({ "status": status }),
        }
    }

    fn win_ev(h: u32, m: u32, s: u32, dur: f64) -> AwEvent {
        AwEvent {
            id: None,
            timestamp: ts(h, m, s),
            duration: dur,
            data: json!({ "app": "firefox", "title": "docs" }),
        }
    }

    #[test]
    fn excludes_synced_buckets() {
        let buckets = vec![
            "aw-watcher-afk_laptop".into(),
            "aw-watcher-afk_desktop-synced-from-desktop".into(),
            "aw-watcher-window_laptop".into(),
            "aw-watcher-window_desktop-synced-from-desktop".into(),
            "aw-watcher-lid_laptop".into(),
            "aw-watcher-lid_desktop-synced-from-desktop".into(),
            "aw-watcher-afk-prompt_laptop".into(),
        ];
        assert_eq!(find_afk_bucket(&buckets).unwrap(), "aw-watcher-afk_laptop");
        assert_eq!(
            find_window_bucket(&buckets).as_deref(),
            Some("aw-watcher-window_laptop")
        );
        assert_eq!(
            find_lid_bucket(&buckets).unwrap().as_deref(),
            Some("aw-watcher-lid_laptop")
        );
    }

    #[test]
    fn lid_open_does_not_mask_afk_gap() {
        let afk = vec![
            status_ev(10, 0, 0, 600.0, "not-afk"),
            status_ev(10, 10, 0, 1200.0, "afk"),
            status_ev(10, 30, 0, 300.0, "not-afk"),
        ];
        let lid = vec![status_ev(9, 50, 0, 3600.0, "not-afk")];
        let mut merged = afk;
        merged.extend(filter_lid_events_for_presence(lid));
        merged.sort_by_key(|e| e.timestamp);

        let gaps = compute_unseen_gaps(&merged, &[], &[], 300.0, 0.0);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, ts(10, 10, 0));
        assert!((gaps[0].duration_secs - 1200.0).abs() < 0.01);
    }

    #[test]
    fn window_activity_advances_gap_start_past_idle_countdown() {
        let events = vec![
            status_ev(10, 0, 0, 480.0, "not-afk"), // ends 10:08
            status_ev(10, 10, 0, 1200.0, "afk"),   // afk starts 10:10
            status_ev(10, 30, 0, 300.0, "not-afk"),
        ];
        let windows = vec![win_ev(10, 8, 30, 60.0)];
        let gaps = compute_unseen_gaps(&events, &windows, &[], 300.0, 0.0);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, ts(10, 10, 0));
        assert!((gaps[0].duration_secs - 1200.0).abs() < 0.01);
    }

    #[test]
    fn overlap_dedup_and_unanswered_rest() {
        let events = vec![
            status_ev(10, 0, 0, 300.0, "not-afk"), // ends 10:05
            status_ev(11, 5, 0, 300.0, "not-afk"), // 60m gap: 10:05 - 11:05
        ];
        // First 30m already answered (10:05 - 10:35)
        let seen = vec![(ts(10, 5, 0), ts(10, 35, 0))];
        let gaps = compute_unseen_gaps(&events, &[], &seen, 300.0, 0.0);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, ts(10, 35, 0));
        assert!((gaps[0].duration_secs - 1800.0).abs() < 0.01);
    }

    #[test]
    fn stale_not_afk_counts_as_currently_afk() {
        let events = vec![status_ev(10, 0, 0, 60.0, "not-afk")]; // ends 10:01
        assert!(!is_currently_afk(&events, &[], ts(10, 3, 0), 300.0));
        assert!(is_currently_afk(&events, &[], ts(10, 7, 0), 300.0));
    }

    #[test]
    fn zero_duration_return_after_afk_is_detected_without_window_switch() {
        let events = vec![
            status_ev(10, 0, 0, 300.0, "not-afk"), // ends 10:05
            status_ev(10, 5, 0, 420.0, "afk"),     // 7m afk -> 10:12
            status_ev(10, 12, 0, 0.0, "not-afk"),  // just returned, no window switch yet
        ];
        let gaps = compute_unseen_gaps(&events, &[], &[], 300.0, 0.0);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, ts(10, 5, 0));
        assert!((gaps[0].duration_secs - 420.0).abs() < 0.01);
    }

    #[test]
    fn suspend_resume_zero_duration_return_does_not_emit_partial_gap_list() {
        let d = |iso: &str| {
            DateTime::parse_from_rfc3339(iso)
                .unwrap()
                .with_timezone(&Utc)
        };
        let ev = |iso: &str, dur: f64, status: &str| AwEvent {
            id: None,
            timestamp: d(iso),
            duration: dur,
            data: json!({ "status": status }),
        };
        let events = vec![
            ev("2026-12-22T14:24:18Z", 8.1, "not-afk"),
            ev("2026-12-22T14:24:26Z", 320.1, "afk"),
            ev("2026-12-22T14:29:46Z", 0.1, "not-afk"),
            ev("2026-12-22T14:29:46Z", 24270.9, "afk"),
            ev("2026-12-22T21:14:17Z", 0.0, "not-afk"),
            ev("2026-12-22T21:14:31Z", 7613.5, "system-afk"),
            // Just resumed from suspend: awatcher posted initial 0.0s not-afk heartbeat,
            // no window switch event yet.
            ev("2026-12-22T23:19:24Z", 0.0, "not-afk"),
        ];
        let now = d("2026-12-22T23:21:25Z");
        let currently_afk = is_currently_afk(&events, &[], now, 300.0);
        let gaps = compute_unseen_gaps(&events, &[], &[], 300.0, 0.0);

        // Before return is confirmed (0.0s not-afk after system-afk, no window event yet),
        // is_currently_afk must stay true instead of launching with a partial gap list.
        assert!(
            currently_afk || gaps.len() == 2,
            "daemon would launch with partial gaps (currently_afk={currently_afk}, gaps={gaps:?})"
        );
        assert!(currently_afk);

        // Once a window event confirms return, both the older gap and the overnight gap appear.
        let windows = vec![AwEvent {
            id: None,
            timestamp: d("2026-12-22T23:21:25Z"),
            duration: 1.0,
            data: json!({ "app": "firefox", "title": "docs" }),
        }];
        assert!(!is_currently_afk(&events, &windows, now, 300.0));
        let gaps_with_win = compute_unseen_gaps(&events, &windows, &[], 300.0, 0.0);
        assert_eq!(gaps_with_win.len(), 2);

        // Alternatively, once the next heartbeat extends duration > 0.0, both gaps appear.
        let mut extended = events;
        extended.last_mut().unwrap().duration = 4.0;
        assert!(!is_currently_afk(&extended, &[], now, 300.0));
        let gaps_extended = compute_unseen_gaps(&extended, &[], &[], 300.0, 0.0);
        assert_eq!(gaps_extended.len(), 2);
    }
}
