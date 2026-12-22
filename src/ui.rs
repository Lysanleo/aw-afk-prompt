use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Local, Timelike, Utc};
use cpui::{
    App, AppControl, Appearance, Color, CursorIcon, Font, Key, Keymap, Options, Rect, Sizing,
    Style, Ui, Waker, Window,
};

use crate::aw::{AwClient, SplitPayload};
use crate::config::Config;
use crate::detect::{DetectedGap, ScanResult, scan_unfilled_gaps};
use crate::seen::{SeenStore, intervals_overlap_ratio, write_snooze_minutes};

cpui::actions! {
    enum Cmd {
        Submit = "submit",
        ToggleSplit = "toggle-split",
        MarkUnknown = "mark-unknown",
        Ignore = "ignore",
        Snooze = "snooze",
        NextItem = "next-item",
        PrevItem = "prev-item",
        HistoryPrev = "history-prev",
        HistoryNext = "history-next",
        Preset1 = "preset-1",
        Preset2 = "preset-2",
        Preset3 = "preset-3",
        Preset4 = "preset-4",
        Preset5 = "preset-5",
        Preset6 = "preset-6",
        Preset7 = "preset-7",
        Preset8 = "preset-8",
        Preset9 = "preset-9",
        SegMinus5 = "seg-minus-5",
        SegPlus5 = "seg-plus-5",
        SegMinus15 = "seg-minus-15",
        SegPlus15 = "seg-plus-15",
    }
}

const SEGMENT_COLORS: [u32; 5] = [0x3b82f6, 0x10b981, 0xf59e0b, 0xec4899, 0x8b5cf6];
const MAX_SEGMENTS: usize = 5;
const AFK_AUTO_CLOSE_GRACE_SECS: u64 = 30;
const MERGE_OVERLAP_THRESHOLD: f64 = 0.95;

enum SyncCmd {
    RefreshNow,
}

struct SyncWorker {
    cmd_tx: mpsc::Sender<SyncCmd>,
    res_rx: mpsc::Receiver<ScanResult>,
}

#[derive(Clone)]
struct QueueEntry {
    id: usize,
    gap: DetectedGap,
    total_minutes: u32,
    message: String,
    split_mode: bool,
    /// Sorted split boundary offsets in minutes from `gap.start`, strictly within `1..total_minutes`.
    splits: Vec<u32>,
    /// Length is `splits.len() + 1` while `split_mode` is active.
    segment_descriptions: Vec<String>,
}

impl QueueEntry {
    fn new(id: usize, gap: DetectedGap) -> Self {
        let total_minutes = ((gap.duration_secs / 60.0).round() as u32).max(1);
        Self {
            id,
            gap,
            total_minutes,
            message: String::new(),
            split_mode: false,
            splits: Vec::new(),
            segment_descriptions: Vec::new(),
        }
    }

    fn time_range_str(&self) -> String {
        let start_local: DateTime<Local> = self.gap.start.with_timezone(&Local);
        let end_local: DateTime<Local> = self.gap.end().with_timezone(&Local);
        let today = Local::now().date_naive();
        if start_local.date_naive() == today && end_local.date_naive() == today {
            format!(
                "{} - {}",
                start_local.format("%H:%M"),
                end_local.format("%H:%M")
            )
        } else {
            format!(
                "{} - {}",
                start_local.format("%m-%d %H:%M"),
                end_local.format("%H:%M")
            )
        }
    }

    fn age_hint(&self) -> String {
        let mins = (Utc::now() - self.gap.end()).num_minutes();
        if mins <= 2 {
            "刚刚结束".into()
        } else if mins < 60 {
            format!("{mins} 分钟前")
        } else {
            let h = mins / 60;
            let m = mins % 60;
            if m == 0 {
                format!("{h} 小时前")
            } else {
                format!("{h} 小时 {m} 分钟前")
            }
        }
    }

    fn enter_split(&mut self) -> bool {
        if self.split_mode {
            return true;
        }
        if self.total_minutes < 2 {
            return false;
        }
        self.split_mode = true;
        if self.segment_descriptions.is_empty() {
            let mid = (self.total_minutes / 2).clamp(1, self.total_minutes - 1);
            self.splits = vec![mid];
            self.segment_descriptions = vec![self.message.clone(), String::new()];
        }
        true
    }

    fn exit_split(&mut self) {
        if !self.split_mode {
            return;
        }
        if self.message.trim().is_empty()
            && let Some(first) = self.segment_descriptions.first()
        {
            self.message = first.clone();
        }
        self.split_mode = false;
    }

    fn bounds(&self) -> Vec<u32> {
        let mut b = Vec::with_capacity(self.splits.len() + 2);
        b.push(0);
        b.extend_from_slice(&self.splits);
        b.push(self.total_minutes);
        b
    }

    fn segment_durations(&self) -> Vec<u32> {
        let b = self.bounds();
        b.windows(2).map(|w| w[1].saturating_sub(w[0])).collect()
    }

    fn move_boundary(&mut self, k: usize, new_offset: i64) {
        if k >= self.splits.len() {
            return;
        }
        let min_val = if k == 0 { 0 } else { self.splits[k - 1] } + 1;
        let max_val = if k + 1 == self.splits.len() {
            self.total_minutes
        } else {
            self.splits[k + 1]
        }
        .saturating_sub(1);
        if min_val > max_val {
            return;
        }
        self.splits[k] = new_offset.clamp(min_val as i64, max_val as i64) as u32;
    }

    fn set_segment_duration(&mut self, idx: usize, new_dur: i64) {
        let seg_count = self.splits.len() + 1;
        if idx >= seg_count || self.splits.is_empty() {
            return;
        }
        let dur = new_dur.max(1);
        if idx < seg_count - 1 {
            let seg_start = if idx == 0 { 0 } else { self.splits[idx - 1] } as i64;
            self.move_boundary(idx, seg_start + dur);
        } else {
            self.move_boundary(idx - 1, self.total_minutes as i64 - dur);
        }
    }

    fn adjust_segment_by_delta(&mut self, idx: usize, delta: i64) {
        let durs = self.segment_durations();
        if let Some(&cur) = durs.get(idx) {
            self.set_segment_duration(idx, cur as i64 + delta);
        }
    }

    fn split_at_offset(&mut self, offset: u32) -> Option<usize> {
        if self.segment_descriptions.len() >= MAX_SEGMENTS {
            return None;
        }
        let b = self.bounds();
        let seg_idx = b.windows(2).position(|w| offset > w[0] && offset < w[1])?;
        let min_off = b[seg_idx] + 1;
        let max_off = b[seg_idx + 1].saturating_sub(1);
        if min_off > max_off {
            return None;
        }
        let cut = offset.clamp(min_off, max_off);
        self.splits.insert(seg_idx, cut);
        self.segment_descriptions.insert(seg_idx + 1, String::new());
        Some(seg_idx + 1)
    }

    fn add_segment(&mut self) -> Option<usize> {
        if self.segment_descriptions.len() >= MAX_SEGMENTS {
            return None;
        }
        let durs = self.segment_durations();
        let (best_idx, &best_dur) = durs.iter().enumerate().max_by_key(|&(_, d)| d)?;
        if best_dur < 2 {
            return None;
        }
        let b = self.bounds();
        let mid = b[best_idx] + best_dur / 2;
        self.split_at_offset(mid)
    }

    fn remove_segment(&mut self, idx: usize) {
        if self.segment_descriptions.len() <= 2 {
            self.exit_split();
            return;
        }
        if idx >= self.segment_descriptions.len() {
            return;
        }
        if idx == 0 {
            self.splits.remove(0);
        } else {
            self.splits.remove(idx - 1);
        }
        self.segment_descriptions.remove(idx);
    }

    fn build_split_payloads(&self) -> Vec<SplitPayload> {
        let durs = self.segment_durations();
        let mut payloads = Vec::with_capacity(durs.len());
        let mut cursor = self.gap.start;
        let orig_end = self.gap.end();
        let last_idx = durs.len().saturating_sub(1);

        for (i, &mins) in durs.iter().enumerate() {
            let dur_secs = if i == last_idx {
                ((orig_end - cursor).num_milliseconds() as f64 / 1000.0).max(1.0)
            } else {
                (mins as f64) * 60.0
            };
            let msg = self
                .segment_descriptions
                .get(i)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            payloads.push(SplitPayload {
                start: cursor,
                duration_secs: dur_secs,
                message: msg,
            });
            cursor += Duration::milliseconds((dur_secs * 1000.0) as i64);
        }
        payloads
    }

    fn segment_ranges(&self) -> Vec<String> {
        let start_local = self.gap.start.with_timezone(&Local);
        self.bounds()
            .windows(2)
            .map(|w| {
                let s = start_local + Duration::minutes(w[0] as i64);
                let e = start_local + Duration::minutes(w[1] as i64);
                format!("{} - {}", s.format("%H:%M"), e.format("%H:%M"))
            })
            .collect()
    }

    fn boundary_clock_str(&self, offset_mins: u32) -> String {
        let t = self.gap.start.with_timezone(&Local) + Duration::minutes(offset_mins as i64);
        t.format("%H:%M").to_string()
    }

    fn snap_offset(&self, raw_off: i64, snap_mins: u32) -> i64 {
        if snap_mins <= 1 {
            return raw_off;
        }
        let start_local = self.gap.start.with_timezone(&Local);
        let start_clock_mins = (start_local.hour() * 60 + start_local.minute()) as i64;
        let abs_clock = start_clock_mins + raw_off;
        let step = snap_mins as i64;
        let snapped_clock = ((abs_clock + step / 2) / step) * step;
        snapped_clock - start_clock_mins
    }
}

fn fmt_duration(minutes: u32) -> String {
    if minutes >= 60 {
        let h = minutes / 60;
        let m = minutes % 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    } else {
        format!("{minutes}m")
    }
}

struct UiLockGuard {
    path: PathBuf,
}

impl UiLockGuard {
    fn acquire(path: PathBuf) -> Option<Self> {
        if let Ok(content) = fs::read_to_string(&path)
            && let Ok(pid) = content.trim().parse::<u32>()
            && PathBuf::from(format!("/proc/{pid}")).exists()
        {
            return None;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, std::process::id().to_string());
        Some(Self { path })
    }
}

impl Drop for UiLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct PromptUiApp {
    config: Config,
    client: AwClient,
    seen_store: SeenStore,
    prompt_bucket: String,
    queue: Vec<QueueEntry>,
    next_entry_id: usize,
    selected: usize,
    focused_segment: usize,
    dragging_handle: Option<usize>,
    snap_minutes: u32,
    history: Vec<String>,
    history_cursor: Option<usize>,
    scroll_to_selected: bool,
    scroll_to_segment: Option<usize>,
    status: String,
    dark_mode: bool,
    dry_run: bool,
    snoozed: bool,
    auto_closing: bool,
    observed_active: bool,
    last_window_focused: bool,
    last_interaction: Instant,
    afk_auto_close_grace: StdDuration,
    sync_worker: Option<SyncWorker>,
    _lock: Option<UiLockGuard>,
}

impl PromptUiApp {
    fn init(config: Config, dry_run: bool, lock: Option<UiLockGuard>) -> Result<Self, String> {
        let client = AwClient::new(&config.server_url);
        let seen_store = SeenStore::load(config.resolved_seen_path());
        let scan = scan_unfilled_gaps(&client, &config, &seen_store, true)?;
        let observed_active = !scan.currently_afk;
        let queue: Vec<QueueEntry> = scan
            .gaps
            .into_iter()
            .enumerate()
            .map(|(i, g)| QueueEntry::new(i + 1, g))
            .collect();
        let next_entry_id = queue.len() + 1;
        let selected = queue.len().saturating_sub(1);
        let dark_mode = config.appearance != "light";
        let status = if dry_run {
            format!(
                "Dry-run 模式：共 {} 条待填时段（不会写入 aw-server）",
                queue.len()
            )
        } else if queue.is_empty() {
            "当前没有未填写的 AFK 时段".into()
        } else {
            format!("共 {} 条待填时段 · ↑/↓ 翻历史 · Ctrl+S 拆分", queue.len())
        };

        Ok(Self {
            config,
            client,
            seen_store,
            prompt_bucket: scan.buckets.prompt_bucket,
            queue,
            next_entry_id,
            selected,
            focused_segment: 0,
            dragging_handle: None,
            snap_minutes: 1,
            history: scan.history_messages,
            history_cursor: None,
            scroll_to_selected: true,
            scroll_to_segment: None,
            status,
            dark_mode,
            dry_run,
            snoozed: false,
            auto_closing: false,
            observed_active,
            last_window_focused: true,
            last_interaction: Instant::now(),
            afk_auto_close_grace: StdDuration::from_secs(AFK_AUTO_CLOSE_GRACE_SECS),
            sync_worker: None,
            _lock: lock,
        })
    }

    fn has_unsaved_edits(&self) -> bool {
        self.dragging_handle.is_some()
            || self.queue.iter().any(|e| {
                !e.message.trim().is_empty()
                    || e.split_mode
                    || e.segment_descriptions.iter().any(|s| !s.trim().is_empty())
            })
    }

    fn start_sync_worker(&mut self, waker: Waker) {
        if self.dry_run || self.sync_worker.is_some() {
            return;
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<SyncCmd>();
        let (res_tx, res_rx) = mpsc::channel::<ScanResult>();
        let config = self.config.clone();
        let seen_path = config.resolved_seen_path();
        let interval = StdDuration::from_secs(config.poll_interval_seconds.max(3));

        std::thread::spawn(move || {
            let client = AwClient::new(&config.server_url);
            while let Ok(SyncCmd::RefreshNow) | Err(mpsc::RecvTimeoutError::Timeout) =
                cmd_rx.recv_timeout(interval)
            {
                while cmd_rx.try_recv().is_ok() {}
                let seen = SeenStore::load(seen_path.clone());
                if let Ok(scan) = scan_unfilled_gaps(&client, &config, &seen, true) {
                    if res_tx.send(scan).is_err() {
                        break;
                    }
                    waker.wake();
                }
            }
        });

        self.sync_worker = Some(SyncWorker { cmd_tx, res_rx });
    }

    fn request_background_refresh(&self) {
        if let Some(worker) = &self.sync_worker {
            let _ = worker.cmd_tx.send(SyncCmd::RefreshNow);
        }
    }

    fn note_user_interaction(&mut self, ui: &Ui<'_>) {
        let inp = ui.input();
        if inp.pressed
            || inp.secondary
            || inp.scroll != 0.0
            || inp.scroll_x != 0.0
            || !inp.keys.is_empty()
            || !inp.shortcuts.is_empty()
            || !inp.text.is_empty()
        {
            self.last_interaction = Instant::now();
        }
    }

    fn merge_scan_result(&mut self, scan: ScanResult) -> (usize, usize) {
        let local_seen = self.seen_store.intervals();
        let prev_selected_id = self.queue.get(self.selected).map(|e| e.id);
        let prev_len = self.queue.len();
        let mut old_entries: Vec<Option<QueueEntry>> = self.queue.drain(..).map(Some).collect();
        let mut new_queue = Vec::with_capacity(scan.gaps.len());
        let mut added = 0usize;

        for gap in scan.gaps {
            let gap_end = gap.end();
            // Never resurrect a gap already resolved locally in this session while a
            // background scan was in flight.
            if !self.dry_run
                && local_seen.iter().any(|&(s, e)| {
                    intervals_overlap_ratio(s, e, gap.start, gap_end) > MERGE_OVERLAP_THRESHOLD
                })
            {
                continue;
            }

            let matched = old_entries.iter_mut().find_map(|slot| {
                let existing = slot.as_ref()?;
                let overlap = intervals_overlap_ratio(
                    existing.gap.start,
                    existing.gap.end(),
                    gap.start,
                    gap_end,
                );
                if overlap > MERGE_OVERLAP_THRESHOLD {
                    slot.take()
                } else {
                    None
                }
            });

            if let Some(mut entry) = matched {
                let untouched = entry.message.trim().is_empty()
                    && !entry.split_mode
                    && entry
                        .segment_descriptions
                        .iter()
                        .all(|s| s.trim().is_empty());
                if untouched {
                    entry.total_minutes = ((gap.duration_secs / 60.0).round() as u32).max(1);
                    entry.gap = gap;
                }
                new_queue.push(entry);
            } else {
                let id = self.next_entry_id;
                self.next_entry_id += 1;
                new_queue.push(QueueEntry::new(id, gap));
                added += 1;
            }
        }

        let kept = new_queue.len() - added;
        let removed = prev_len.saturating_sub(kept);
        self.queue = new_queue;

        if let Some(sel_id) = prev_selected_id
            && let Some(pos) = self.queue.iter().position(|e| e.id == sel_id)
        {
            self.selected = pos;
        } else {
            self.selected = self.queue.len().saturating_sub(1);
            self.focused_segment = 0;
            self.dragging_handle = None;
            self.history_cursor = None;
            self.scroll_to_selected = true;
            self.scroll_to_segment = None;
        }

        if self.history_cursor.is_none() {
            for msg in scan.history_messages {
                if !self.history.iter().any(|h| h == &msg) {
                    self.history.push(msg);
                }
            }
        }

        (added, removed)
    }

    /// Drains any completed background scans. Returns `true` if the UI should auto-close
    /// (without snoozing) because the user went AFK with no unsaved edits.
    fn apply_background_sync(&mut self) -> bool {
        let mut latest: Option<ScanResult> = None;
        if let Some(worker) = &self.sync_worker {
            while let Ok(scan) = worker.res_rx.try_recv() {
                latest = Some(scan);
            }
        }

        let Some(scan) = latest else {
            return false;
        };

        if !scan.currently_afk {
            self.observed_active = true;
        } else if self.observed_active
            && !self.has_unsaved_edits()
            && self.last_interaction.elapsed() >= self.afk_auto_close_grace
        {
            self.auto_closing = true;
            return true;
        }

        let (added, removed) = self.merge_scan_result(scan);
        if added > 0 {
            self.status = format!(
                "已同步：共 {} 条待填时段（新增 {} 条）",
                self.queue.len(),
                added
            );
        } else if removed > 0 {
            self.status = format!("已同步：共 {} 条待填时段", self.queue.len());
        }
        false
    }

    fn finish_or_quit(&mut self, ui: &mut Ui<'_>) {
        if !self.queue.is_empty() {
            return;
        }
        if !self.dry_run {
            let seen = SeenStore::load(self.config.resolved_seen_path());
            if let Ok(scan) = scan_unfilled_gaps(&self.client, &self.config, &seen, true) {
                let (added, _) = self.merge_scan_result(scan);
                if !self.queue.is_empty() {
                    self.selected = self.queue.len().saturating_sub(1);
                    self.scroll_to_selected = true;
                    self.status =
                        format!("发现 {} 条待填时段（新增 {} 条）", self.queue.len(), added);
                    return;
                }
            }
        }
        ui.quit();
    }

    fn reload_queue(&mut self) {
        if !self.dry_run {
            self.seen_store = SeenStore::load(self.config.resolved_seen_path());
        }
        match scan_unfilled_gaps(&self.client, &self.config, &self.seen_store, true) {
            Ok(scan) => {
                self.observed_active |= !scan.currently_afk;
                self.merge_scan_result(scan);
                self.status = format!("已刷新：共 {} 条待填时段", self.queue.len());
            }
            Err(e) => {
                self.status = format!("刷新失败：{e}");
            }
        }
    }

    fn apply_preset(&mut self, idx: usize) {
        let Some(preset) = self.config.presets.get(idx).cloned() else {
            return;
        };
        if let Some(entry) = self.queue.get_mut(self.selected) {
            if entry.split_mode {
                let target = self
                    .focused_segment
                    .min(entry.segment_descriptions.len().saturating_sub(1));
                if let Some(desc) = entry.segment_descriptions.get_mut(target) {
                    *desc = preset.clone();
                    self.status = format!("已将第 {} 段设为：{preset}", target + 1);
                }
            } else {
                entry.message = preset.clone();
                self.status = format!("已填入预设：{preset}");
            }
            self.history_cursor = None;
        }
    }

    fn cycle_history(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let Some(entry) = self.queue.get_mut(self.selected) else {
            return;
        };
        if entry.split_mode {
            return;
        }
        let next = match (self.history_cursor, older) {
            (None, true) => Some(0),
            (None, false) => None,
            (Some(i), true) => Some((i + 1).min(self.history.len() - 1)),
            (Some(0), false) => None,
            (Some(i), false) => Some(i - 1),
        };
        self.history_cursor = next;
        match next {
            Some(i) => entry.message = self.history[i].clone(),
            None => entry.message.clear(),
        }
    }

    fn submit_current(&mut self, ui: &mut Ui<'_>) {
        let Some(entry) = self.queue.get(self.selected).cloned() else {
            return;
        };

        if entry.split_mode {
            if entry
                .segment_descriptions
                .iter()
                .any(|s| s.trim().is_empty())
            {
                self.status = "拆分模式下每段都需要填写描述".into();
                return;
            }
            let payloads = entry.build_split_payloads();
            if self.dry_run {
                println!("[DRY-RUN SPLIT] {} -> {payloads:?}", entry.time_range_str());
            } else {
                if let Err(e) = self.client.ensure_prompt_bucket() {
                    self.status = format!("建桶失败：{e}");
                    return;
                }
                if let Err(e) =
                    self.client
                        .post_split_events(&self.prompt_bucket, entry.gap.start, &payloads)
                {
                    self.status = format!("写入失败：{e}");
                    return;
                }
                self.seen_store
                    .add(entry.gap.start, entry.gap.duration_secs);
            }
            for p in &payloads {
                if !p.message.is_empty() && !self.history.iter().any(|h| h == &p.message) {
                    self.history.insert(0, p.message.clone());
                }
            }
            self.status = format!(
                "已提交拆分（{} 段）：{}",
                payloads.len(),
                entry.time_range_str()
            );
        } else {
            let msg = entry.message.trim().to_string();
            if msg.is_empty() {
                self.status = "请输入活动描述，或按 Ctrl+U 标为 UNKNOWN".into();
                return;
            }
            if self.dry_run {
                println!("[DRY-RUN SUBMIT] {} -> {msg}", entry.time_range_str());
            } else {
                if let Err(e) = self.client.ensure_prompt_bucket() {
                    self.status = format!("建桶失败：{e}");
                    return;
                }
                if let Err(e) = self.client.post_single_event(
                    &self.prompt_bucket,
                    entry.gap.start,
                    entry.gap.duration_secs,
                    &msg,
                ) {
                    self.status = format!("写入失败：{e}");
                    return;
                }
                self.seen_store
                    .add(entry.gap.start, entry.gap.duration_secs);
            }
            if msg != "UNKNOWN" && !self.history.iter().any(|h| h == &msg) {
                self.history.insert(0, msg.clone());
            }
            self.status = format!("已提交：{msg}（{}）", entry.time_range_str());
        }

        self.remove_selected();
        self.finish_or_quit(ui);
    }

    fn mark_unknown(&mut self, ui: &mut Ui<'_>) {
        let Some(entry) = self.queue.get(self.selected).cloned() else {
            return;
        };
        if self.dry_run {
            println!("[DRY-RUN UNKNOWN] {}", entry.time_range_str());
        } else {
            if let Err(e) = self.client.ensure_prompt_bucket() {
                self.status = format!("建桶失败：{e}");
                return;
            }
            if let Err(e) = self.client.post_single_event(
                &self.prompt_bucket,
                entry.gap.start,
                entry.gap.duration_secs,
                "UNKNOWN",
            ) {
                self.status = format!("写入失败：{e}");
                return;
            }
            self.seen_store
                .add(entry.gap.start, entry.gap.duration_secs);
        }
        self.status = format!("已标为 UNKNOWN：{}", entry.time_range_str());
        self.remove_selected();
        self.finish_or_quit(ui);
    }

    fn ignore_current(&mut self, ui: &mut Ui<'_>) {
        let Some(entry) = self.queue.get(self.selected).cloned() else {
            return;
        };
        if self.dry_run {
            println!("[DRY-RUN IGNORE] {}", entry.time_range_str());
        } else {
            self.seen_store
                .add(entry.gap.start, entry.gap.duration_secs);
        }
        self.status = format!("已本地忽略：{}", entry.time_range_str());
        self.remove_selected();
        self.finish_or_quit(ui);
    }

    fn mark_all_unknown(&mut self, ui: &mut Ui<'_>) {
        if !self.dry_run
            && let Err(e) = self.client.ensure_prompt_bucket()
        {
            self.status = format!("建桶失败：{e}");
            return;
        }
        let entries = std::mem::take(&mut self.queue);
        let mut failed = Vec::new();
        for entry in entries {
            if self.dry_run {
                println!("[DRY-RUN BATCH UNKNOWN] {}", entry.time_range_str());
                continue;
            }
            if let Err(e) = self.client.post_single_event(
                &self.prompt_bucket,
                entry.gap.start,
                entry.gap.duration_secs,
                "UNKNOWN",
            ) {
                self.status = format!("批量写入失败：{e}");
                failed.push(entry);
            } else {
                self.seen_store
                    .add(entry.gap.start, entry.gap.duration_secs);
            }
        }
        self.queue = failed;
        self.selected = 0;
        self.finish_or_quit(ui);
    }

    fn snooze(&mut self, minutes: i64, ui: &mut Ui<'_>) {
        self.snoozed = true;
        if !self.dry_run {
            write_snooze_minutes(&self.config.resolved_snooze_path(), minutes);
        } else {
            println!("[DRY-RUN SNOOZE] {minutes}m");
        }
        ui.quit();
    }

    fn remove_selected(&mut self) {
        if self.selected < self.queue.len() {
            self.queue.remove(self.selected);
            if self.selected >= self.queue.len() && !self.queue.is_empty() {
                self.selected = self.queue.len() - 1;
            }
            self.scroll_to_selected = true;
        }
        self.history_cursor = None;
        self.focused_segment = 0;
        self.dragging_handle = None;
    }

    fn adjust_focused_segment(&mut self, delta: i64) {
        if let Some(entry) = self.queue.get_mut(self.selected)
            && entry.split_mode
        {
            let target = self
                .focused_segment
                .min(entry.segment_descriptions.len().saturating_sub(1));
            entry.adjust_segment_by_delta(target, delta);
            let durs = entry.segment_durations();
            if let Some(&dur) = durs.get(target) {
                self.status = format!(
                    "已调整第 {} 段：{}（总计 {}）",
                    target + 1,
                    fmt_duration(dur),
                    fmt_duration(entry.total_minutes)
                );
            }
        }
    }

    fn handle_actions(&mut self, ui: &mut Ui<'_>) {
        if ui.action(Cmd::Submit) {
            self.submit_current(ui);
        }
        if ui.action(Cmd::ToggleSplit)
            && let Some(entry) = self.queue.get_mut(self.selected)
        {
            if entry.split_mode {
                entry.exit_split();
                self.dragging_handle = None;
            } else if entry.enter_split() {
                self.focused_segment = 0;
                self.dragging_handle = None;
            } else {
                self.status = "当前时段不足 2 分钟，无法拆分".into();
            }
        }
        if ui.action(Cmd::MarkUnknown) {
            self.mark_unknown(ui);
        }
        if ui.action(Cmd::Ignore) {
            self.ignore_current(ui);
        }
        if ui.action(Cmd::Snooze) {
            if let Some(entry) = self.queue.get_mut(self.selected)
                && entry.split_mode
            {
                entry.exit_split();
                self.dragging_handle = None;
                return;
            }
            self.snooze(10, ui);
        }
        if ui.action(Cmd::NextItem) && !self.queue.is_empty() {
            self.selected = (self.selected + 1) % self.queue.len();
            self.history_cursor = None;
            self.focused_segment = 0;
            self.dragging_handle = None;
            self.scroll_to_selected = true;
        }
        if ui.action(Cmd::PrevItem) && !self.queue.is_empty() {
            self.selected = (self.selected + self.queue.len() - 1) % self.queue.len();
            self.history_cursor = None;
            self.focused_segment = 0;
            self.dragging_handle = None;
            self.scroll_to_selected = true;
        }
        if ui.action(Cmd::SegMinus5) {
            self.adjust_focused_segment(-5);
        }
        if ui.action(Cmd::SegPlus5) {
            self.adjust_focused_segment(5);
        }
        if ui.action(Cmd::SegMinus15) {
            self.adjust_focused_segment(-15);
        }
        if ui.action(Cmd::SegPlus15) {
            self.adjust_focused_segment(15);
        }
        if ui.action(Cmd::HistoryPrev) || ui.key_pressed(Key::Up) {
            self.cycle_history(true);
        }
        if ui.action(Cmd::HistoryNext) || ui.key_pressed(Key::Down) {
            self.cycle_history(false);
        }
        let preset_cmds = [
            Cmd::Preset1,
            Cmd::Preset2,
            Cmd::Preset3,
            Cmd::Preset4,
            Cmd::Preset5,
            Cmd::Preset6,
            Cmd::Preset7,
            Cmd::Preset8,
            Cmd::Preset9,
        ];
        for (idx, cmd) in preset_cmds.into_iter().enumerate() {
            if ui.action(cmd) {
                self.apply_preset(idx);
            }
        }
    }
}

impl App for PromptUiApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.dry_run {
            self.start_sync_worker(app.waker());
            if self.apply_background_sync() {
                app.quit();
                return;
            }
        }
        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if !self.queue.is_empty() && !self.snoozed && !self.auto_closing && !self.dry_run {
            self.snoozed = true;
            write_snooze_minutes(&self.config.resolved_snooze_path(), 10);
        }
        true
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.note_user_interaction(ui);
        if !self.dry_run {
            self.start_sync_worker(ui.waker());
            let focused = ui.window_focused();
            if focused && !self.last_window_focused {
                self.request_background_refresh();
            }
            self.last_window_focused = focused;
            if self.apply_background_sync() {
                ui.quit();
                return;
            }
        }
        self.handle_actions(ui);
        let theme = ui.theme();

        ui.container(Style::column().w_fill().h_fill().bg(theme.background))
            .children(|ui| {
                // Header
                ui.container(
                    Style::row()
                        .w_fill()
                        .px(16)
                        .py(12)
                        .gap(12)
                        .justify_between()
                        .bg(theme.surface)
                        .border(1, theme.border),
                )
                .children(|ui| {
                    ui.container(Style::row().gap(8)).children(|ui| {
                        ui.heading("AFK Checkin");
                        ui.badge(format!("待填 {}", self.queue.len()));
                        if self.dry_run {
                            ui.badge("DRY-RUN");
                        }
                    });
                    ui.container(Style::row().gap(8)).children(|ui| {
                        if ui.button("刷新").ghost().small().clicked() {
                            self.reload_queue();
                        }
                        let theme_label = if self.dark_mode { "浅色" } else { "暗色" };
                        if ui.button(theme_label).ghost().small().clicked() {
                            self.dark_mode = !self.dark_mode;
                            ui.set_appearance(if self.dark_mode {
                                Appearance::Dark
                            } else {
                                Appearance::Light
                            });
                        }
                        if !self.queue.is_empty()
                            && ui.button("全部 UNKNOWN").outline().small().clicked()
                        {
                            self.mark_all_unknown(ui);
                        }
                    });
                });

                // Body
                ui.container(Style::row().w_fill().h_fill().p(16).gap(16))
                    .children(|ui| {
                        // Left Queue Sidebar
                        ui.container(
                            Style::column()
                                .w(225)
                                .h_fill()
                                .p(10)
                                .gap(6)
                                .bg(theme.surface)
                                .rounded(10)
                                .border(1, theme.border),
                        )
                        .children(|ui| {
                            ui.text("待填时段")
                                .text_sm()
                                .text_color(theme.muted_foreground);
                            ui.separator();

                            if self.queue.is_empty() {
                                ui.text("全部已处理")
                                    .text_sm()
                                    .text_color(theme.muted_foreground);
                            } else {
                                let items: Vec<(usize, usize, String, String, String, bool)> = self
                                    .queue
                                    .iter()
                                    .enumerate()
                                    .map(|(i, e)| {
                                        (
                                            i,
                                            e.id,
                                            e.time_range_str(),
                                            fmt_duration(e.total_minutes),
                                            e.age_hint(),
                                            e.split_mode,
                                        )
                                    })
                                    .collect();
                                ui.scroll().w_fill().h_fill().gap(6).children(|ui| {
                                    for (i, id, range, dur, age, is_split) in items {
                                        let active = i == self.selected;
                                        ui.key(id, |ui| {
                                            let card_style = Style::column()
                                                .w_fill()
                                                .p(10)
                                                .gap(4)
                                                .rounded(8)
                                                .bg(if active {
                                                    theme.muted
                                                } else {
                                                    theme.surface
                                                })
                                                .border(
                                                    1,
                                                    if active {
                                                        theme.accent
                                                    } else {
                                                        theme.border
                                                    },
                                                );
                                            let ((), resp) = ui
                                                .container(card_style)
                                                .children_with_response(|ui| {
                                                    ui.container(
                                                        Style::row().w_fill().justify_between(),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(&range);
                                                        ui.badge(&dur);
                                                    });
                                                    ui.container(
                                                        Style::row().w_fill().justify_between(),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(&age)
                                                            .text_sm()
                                                            .text_color(theme.muted_foreground);
                                                        if is_split {
                                                            ui.text("Split")
                                                                .text_sm()
                                                                .text_color(theme.accent);
                                                        }
                                                    });
                                                });
                                            if active
                                                && std::mem::take(&mut self.scroll_to_selected)
                                            {
                                                ui.scroll_into_view(&resp);
                                            }
                                            if resp.clicked() {
                                                self.selected = i;
                                                self.focused_segment = 0;
                                                self.dragging_handle = None;
                                                self.history_cursor = None;
                                            }
                                        });
                                    }
                                });
                            }
                        });

                        // Right Editor Panel
                        ui.container(
                            Style::column()
                                .w_fill()
                                .h_fill()
                                .p(16)
                                .gap(12)
                                .bg(theme.surface)
                                .rounded(10)
                                .border(1, theme.border),
                        )
                        .children(|ui| {
                            if self.queue.is_empty() {
                                ui.heading("没有待填的 AFK 时段");
                                ui.text("过去 24 小时内的离开时段都已记录完成。")
                                    .text_color(theme.muted_foreground);
                                ui.container(Style::row().gap(8)).children(|ui| {
                                    if ui.button("重新扫描").outline().clicked() {
                                        self.reload_queue();
                                    }
                                    if ui.button("关闭").primary().clicked() {
                                        ui.quit();
                                    }
                                });
                                return;
                            }

                            let (range_str, total_mins, age_hint, is_split, entry_id) = {
                                let e = &self.queue[self.selected];
                                (
                                    e.time_range_str(),
                                    e.total_minutes,
                                    e.age_hint(),
                                    e.split_mode,
                                    e.id,
                                )
                            };

                            let mut submitted_single = false;

                            ui.key(("editor-scroll", entry_id), |ui| {
                                ui.scroll()
                                    .w_fill()
                                    .h_fill()
                                    .gap(12)
                                    .scrollbar_gutter()
                                    .children(|ui| {
                                        ui.container(Style::row().w_fill().justify_between())
                                            .children(|ui| {
                                                ui.container(Style::column().gap(2)).children(
                                                    |ui| {
                                                        ui.heading(&range_str);
                                                        ui.text(format!(
                                                            "离开时长 {} · {}",
                                                            fmt_duration(total_mins),
                                                            age_hint
                                                        ))
                                                        .text_sm()
                                                        .text_color(theme.muted_foreground);
                                                    },
                                                );
                                                let split_label = if is_split {
                                                    "返回单段"
                                                } else {
                                                    "拆分时段"
                                                };
                                                ui.button(split_label)
                                                    .outline()
                                                    .small()
                                                    .action(Cmd::ToggleSplit);
                                            });

                                        // Presets row
                                        let presets = self.config.presets.clone();
                                        ui.container(Style::row().w_fill().gap(6).flex_wrap())
                                            .children(|ui| {
                                                for (idx, preset) in
                                                    presets.iter().take(9).enumerate()
                                                {
                                                    if ui
                                                        .button(format!("{} {}", idx + 1, preset))
                                                        .outline()
                                                        .small()
                                                        .clicked()
                                                    {
                                                        self.apply_preset(idx);
                                                    }
                                                }
                                            });

                                        ui.separator();

                                        if !is_split {
                                            ui.text("这段时间你在做什么？（回车提交，↑/↓ 翻查历史）")
                                                .text_sm()
                                                .text_color(theme.muted_foreground);
                                            let submitted =
                                                ui.key(("single-input", entry_id), |ui| {
                                                    let entry = &mut self.queue[self.selected];
                                                    ui.text_input(&mut entry.message)
                                                        .placeholder(
                                                            "输入活动内容，或按 Alt+1..5 选择预设...",
                                                        )
                                                        .autofocus()
                                                        .w_fill()
                                                        .submitted()
                                                });
                                            if submitted {
                                                submitted_single = true;
                                            }
                                        } else {
                                            // Timeline toolbar: drag hint + snap selector (default 1m)
                                            ui.container(Style::row().w_fill().justify_between())
                                                .children(|ui| {
                                                    ui.text("拖动手柄调边界 · 双击时间条切分")
                                                        .text_sm()
                                                        .text_color(theme.muted_foreground);
                                                    ui.container(Style::row().gap(4)).children(
                                                        |ui| {
                                                            ui.text("吸附:")
                                                                .text_sm()
                                                                .text_color(theme.muted_foreground);
                                                            for step in [1_u32, 5, 15] {
                                                                let label = format!("{step}m");
                                                                let active =
                                                                    self.snap_minutes == step;
                                                                let clicked = if active {
                                                                    ui.button(&label)
                                                                        .primary()
                                                                        .small()
                                                                        .clicked()
                                                                } else {
                                                                    ui.button(&label)
                                                                        .ghost()
                                                                        .small()
                                                                        .clicked()
                                                                };
                                                                if clicked {
                                                                    self.snap_minutes = step;
                                                                    self.status = format!(
                                                                        "拖动吸附设为 {step}m（按住 Shift 临时 1m 精细）"
                                                                    );
                                                                }
                                                            }
                                                        },
                                                    );
                                                });

                                            // Interactive draggable timeline canvas
                                            let (
                                                bar_durs,
                                                bar_splits,
                                                bar_bounds,
                                                bar_titles,
                                                tick_labels,
                                            ) = {
                                                let e = &self.queue[self.selected];
                                                let bounds = e.bounds();
                                                let ticks: Vec<(u32, String)> = bounds
                                                    .iter()
                                                    .map(|&off| (off, e.boundary_clock_str(off)))
                                                    .collect();
                                                (
                                                    e.segment_durations(),
                                                    e.splits.clone(),
                                                    bounds,
                                                    e.segment_descriptions.clone(),
                                                    ticks,
                                                )
                                            };
                                            let total = total_mins.max(1) as f32;
                                            let focused_seg = self
                                                .focused_segment
                                                .min(bar_durs.len().saturating_sub(1));
                                            let active_drag = self.dragging_handle;

                                            let paint_durs = bar_durs.clone();
                                            let paint_splits = bar_splits.clone();
                                            let paint_titles = bar_titles.clone();
                                            let paint_ticks = tick_labels.clone();

                                            let canvas_resp =
                                                ui.canvas(Sizing::FILL, 56).paint(move |p| {
                                                    let (w, _h) = p.size();
                                                    if w <= 1.0 {
                                                        return;
                                                    }
                                                    let bar_y = 4.0_f32;
                                                    let bar_h = 32.0_f32;
                                                    let font_sm = Font::ui(11.0);
                                                    let font_xs = Font::ui(10.0);
                                                    let white = Color::hex(0xffffff);
                                                    let muted_fg = p.theme().muted_foreground;
                                                    let fg = p.theme().foreground;

                                                    // Colored segments
                                                    let mut x = 0.0_f32;
                                                    for (i, &mins) in paint_durs.iter().enumerate() {
                                                        let seg_w =
                                                            (w * (mins as f32 / total)).max(2.0);
                                                        let color = Color::hex(
                                                            SEGMENT_COLORS
                                                                [i % SEGMENT_COLORS.len()],
                                                        );
                                                        p.rounded(
                                                            Rect::new(
                                                                x,
                                                                bar_y,
                                                                (seg_w - 1.5).max(2.0),
                                                                bar_h,
                                                            ),
                                                            5.0,
                                                            color,
                                                        );
                                                        if i == focused_seg {
                                                            p.rounded(
                                                                Rect::new(
                                                                    x + 1.0,
                                                                    bar_y + 1.0,
                                                                    (seg_w - 3.5).max(1.0),
                                                                    2.5,
                                                                ),
                                                                1.5,
                                                                white.alpha(0.85),
                                                            );
                                                        }
                                                        let dur_text = fmt_duration(mins);
                                                        let title = paint_titles
                                                            .get(i)
                                                            .map(String::as_str)
                                                            .unwrap_or("")
                                                            .trim();
                                                        let label = if !title.is_empty()
                                                            && seg_w >= 86.0
                                                        {
                                                            format!("{title} · {dur_text}")
                                                        } else {
                                                            dur_text
                                                        };
                                                        let tw = p.measure(font_sm, &label);
                                                        if tw + 10.0 <= seg_w {
                                                            let tx = x + (seg_w - tw) * 0.5;
                                                            let ty = bar_y + (bar_h - 14.0) * 0.5;
                                                            p.text(
                                                                font_sm,
                                                                (tx, ty),
                                                                &label,
                                                                white,
                                                            );
                                                        }
                                                        x += seg_w;
                                                    }

                                                    // Draggable boundary handles
                                                    for (k, &split_off) in
                                                        paint_splits.iter().enumerate()
                                                    {
                                                        let hx = w * (split_off as f32 / total);
                                                        let is_drag = active_drag == Some(k);
                                                        let grip_w = if is_drag { 8.0 } else { 6.0 };
                                                        let grip_h =
                                                            if is_drag { 38.0 } else { 34.0 };
                                                        let grip_y = bar_y + (bar_h - grip_h) * 0.5;
                                                        p.rounded(
                                                            Rect::new(
                                                                hx - grip_w * 0.5 - 1.0,
                                                                grip_y - 1.0,
                                                                grip_w + 2.0,
                                                                grip_h + 2.0,
                                                            ),
                                                            4.0,
                                                            Color::hex(0x0f172a),
                                                        );
                                                        let grip_col = if is_drag {
                                                            Color::hex(0x60a5fa)
                                                        } else {
                                                            Color::hex(0xf8fafc)
                                                        };
                                                        p.rounded(
                                                            Rect::new(
                                                                hx - grip_w * 0.5,
                                                                grip_y,
                                                                grip_w,
                                                                grip_h,
                                                            ),
                                                            3.0,
                                                            grip_col,
                                                        );
                                                    }

                                                    // Bottom time axis labels (avoid overlap)
                                                    let tick_y = bar_y + bar_h + 6.0;
                                                    let mut last_right = -100.0_f32;
                                                    let last_idx =
                                                        paint_ticks.len().saturating_sub(1);
                                                    for (idx, (off, label)) in
                                                        paint_ticks.iter().enumerate()
                                                    {
                                                        let tw = p.measure(font_xs, label);
                                                        let raw_x = w * (*off as f32 / total);
                                                        let tx = if idx == 0 {
                                                            0.0
                                                        } else if idx == last_idx {
                                                            (w - tw).max(0.0)
                                                        } else {
                                                            (raw_x - tw * 0.5)
                                                                .clamp(0.0, (w - tw).max(0.0))
                                                        };
                                                        if idx == last_idx && tx < last_right + 4.0
                                                        {
                                                            continue;
                                                        }
                                                        if idx > 0 && tx < last_right + 4.0 {
                                                            continue;
                                                        }
                                                        let col = if idx > 0 && idx < last_idx {
                                                            fg
                                                        } else {
                                                            muted_fg
                                                        };
                                                        p.text(font_xs, (tx, tick_y), label, col);
                                                        last_right = tx + tw;
                                                    }
                                                });
                                            ui.grab(&canvas_resp);

                                            // Handle canvas pointer interactions
                                            let rect = canvas_resp.rect();
                                            let ptr = ui.pointer();
                                            let hit_handle = |px: f32| -> Option<usize> {
                                                if rect.w <= 1.0 {
                                                    return None;
                                                }
                                                let rel_x = px - rect.x;
                                                bar_splits
                                                    .iter()
                                                    .enumerate()
                                                    .filter_map(|(k, &off)| {
                                                        let hx = rect.w * (off as f32 / total);
                                                        let dist = (rel_x - hx).abs();
                                                        (dist <= 11.0).then_some((k, dist))
                                                    })
                                                    .min_by(|a, b| a.1.total_cmp(&b.1))
                                                    .map(|(k, _)| k)
                                            };

                                            if self.dragging_handle.is_some()
                                                || (canvas_resp.hovered()
                                                    && ptr.is_some_and(|(px, _)| {
                                                        hit_handle(px).is_some()
                                                    }))
                                            {
                                                ui.set_cursor(CursorIcon::ResizeHorizontal);
                                            }

                                            if canvas_resp.pressed()
                                                && let Some((px, _)) = ptr
                                            {
                                                if self.dragging_handle.is_none()
                                                    && let Some(k) = hit_handle(px)
                                                {
                                                    self.dragging_handle = Some(k);
                                                    self.focused_segment = k;
                                                }
                                                if let Some(k) = self.dragging_handle
                                                    && rect.w > 1.0
                                                {
                                                    let ratio =
                                                        ((px - rect.x) / rect.w).clamp(0.0, 1.0);
                                                    let raw_off = (ratio * total).round() as i64;
                                                    let eff_snap = if ui.input().shift {
                                                        1
                                                    } else {
                                                        self.snap_minutes
                                                    };
                                                    let entry = &mut self.queue[self.selected];
                                                    let snapped =
                                                        entry.snap_offset(raw_off, eff_snap);
                                                    entry.move_boundary(k, snapped);
                                                    let durs = entry.segment_durations();
                                                    let split_off = entry.splits[k];
                                                    let clk = entry.boundary_clock_str(split_off);
                                                    self.status = format!(
                                                        "切分点 {}：{}（左 {} / 右 {}）",
                                                        k + 1,
                                                        clk,
                                                        fmt_duration(durs[k]),
                                                        fmt_duration(durs[k + 1])
                                                    );
                                                }
                                            }

                                            if canvas_resp.released() || !ui.input().down {
                                                self.dragging_handle = None;
                                            }

                                            if canvas_resp.double_clicked()
                                                && let Some((px, _)) = ptr
                                                && rect.w > 1.0
                                                && hit_handle(px).is_none()
                                            {
                                                let ratio =
                                                    ((px - rect.x) / rect.w).clamp(0.0, 1.0);
                                                let raw_off = (ratio * total).round() as i64;
                                                let eff_snap = if ui.input().shift {
                                                    1
                                                } else {
                                                    self.snap_minutes
                                                };
                                                let entry = &mut self.queue[self.selected];
                                                let snapped = entry
                                                    .snap_offset(raw_off, eff_snap)
                                                    .clamp(1, (total_mins.saturating_sub(1)) as i64)
                                                    as u32;
                                                if let Some(new_idx) = entry.split_at_offset(snapped)
                                                {
                                                    self.focused_segment = new_idx;
                                                    self.scroll_to_segment = Some(new_idx);
                                                    let clk = entry.boundary_clock_str(snapped);
                                                    self.status = format!("已在 {clk} 处切分");
                                                } else {
                                                    self.status = format!(
                                                        "最多支持 {MAX_SEGMENTS} 段，或该位置无法再分"
                                                    );
                                                }
                                            } else if canvas_resp.clicked()
                                                && self.dragging_handle.is_none()
                                                && let Some((px, _)) = ptr
                                                && rect.w > 1.0
                                                && hit_handle(px).is_none()
                                            {
                                                let ratio =
                                                    ((px - rect.x) / rect.w).clamp(0.0, 1.0);
                                                let off = (ratio * total).round() as u32;
                                                if let Some(seg_idx) = bar_bounds
                                                    .windows(2)
                                                    .position(|w| off >= w[0] && off <= w[1])
                                                {
                                                    self.focused_segment = seg_idx;
                                                }
                                            }

                                            // Segment editor rows with [h] [m] dual inputs + ±5/±15 steppers
                                            let ranges =
                                                self.queue[self.selected].segment_ranges();
                                            let durs =
                                                self.queue[self.selected].segment_durations();
                                            let seg_count = durs.len();
                                            let show_hours = total_mins >= 60;
                                            let mut set_dur: Option<(usize, i64)> = None;
                                            let mut delta_dur: Option<(usize, i64)> = None;
                                            let mut remove_idx: Option<usize> = None;

                                            for (i, seg_range) in
                                                ranges.iter().enumerate().take(seg_count)
                                            {
                                                let dur = durs[i];
                                                let is_focused = i == self.focused_segment;
                                                let seg_color = Color::hex(
                                                    SEGMENT_COLORS[i % SEGMENT_COLORS.len()],
                                                );
                                                let mut row_style = Style::row()
                                                    .w_fill()
                                                    .gap(6)
                                                    .p(4)
                                                    .rounded(6);
                                                if is_focused {
                                                    row_style = row_style
                                                        .bg(theme.muted)
                                                        .border(1, theme.border);
                                                }

                                                ui.key(("seg", entry_id, i), |ui| {
                                                    let ((), row_resp) = ui
                                                        .container(row_style)
                                                        .children_with_response(|ui| {
                                                            ui.canvas(8, 20).paint(move |p| {
                                                                p.rounded(
                                                                    Rect::new(0.0, 4.0, 6.0, 12.0),
                                                                    3.0,
                                                                    seg_color,
                                                                );
                                                            });
                                                            ui.badge(seg_range);

                                                            let desc_resp = {
                                                                let entry =
                                                                    &mut self.queue[self.selected];
                                                                ui.text_input(
                                                                    &mut entry.segment_descriptions
                                                                        [i],
                                                                )
                                                                .placeholder(format!(
                                                                    "第 {} 段活动",
                                                                    i + 1
                                                                ))
                                                                .w_fill()
                                                                .response()
                                                            };
                                                            if desc_resp.focused()
                                                                || desc_resp.clicked()
                                                            {
                                                                self.focused_segment = i;
                                                            }

                                                            if show_hours {
                                                                let mut h_val = (dur / 60) as i32;
                                                                let mut m_val = (dur % 60) as i32;
                                                                let max_h =
                                                                    (total_mins / 60) as i32;
                                                                let h_resp = ui
                                                                    .number_input(
                                                                        &mut h_val,
                                                                        0..=max_h,
                                                                    )
                                                                    .small()
                                                                    .response();
                                                                if h_resp.focused()
                                                                    || h_resp.changed()
                                                                {
                                                                    self.focused_segment = i;
                                                                }
                                                                ui.text("h")
                                                                    .text_sm()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    );
                                                                let m_resp = ui
                                                                    .number_input(
                                                                        &mut m_val,
                                                                        -1..=60,
                                                                    )
                                                                    .small()
                                                                    .response();
                                                                if m_resp.focused()
                                                                    || m_resp.changed()
                                                                {
                                                                    self.focused_segment = i;
                                                                }
                                                                ui.text("m")
                                                                    .text_sm()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    );
                                                                if h_resp.changed()
                                                                    || m_resp.changed()
                                                                {
                                                                    set_dur = Some((
                                                                        i,
                                                                        (h_val * 60 + m_val) as i64,
                                                                    ));
                                                                }
                                                            } else {
                                                                let mut m_val = dur as i32;
                                                                let m_resp = ui
                                                                    .number_input(
                                                                        &mut m_val,
                                                                        1..=total_mins as i32,
                                                                    )
                                                                    .small()
                                                                    .response();
                                                                if m_resp.focused()
                                                                    || m_resp.changed()
                                                                {
                                                                    self.focused_segment = i;
                                                                }
                                                                ui.text("m")
                                                                    .text_sm()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    );
                                                                if m_resp.changed() {
                                                                    set_dur =
                                                                        Some((i, m_val as i64));
                                                                }
                                                            }

                                                            for (delta, label) in [
                                                                (-15_i64, "-15"),
                                                                (-5, "-5"),
                                                                (5, "+5"),
                                                                (15, "+15"),
                                                            ] {
                                                                if ui
                                                                    .button(label)
                                                                    .ghost()
                                                                    .small()
                                                                    .clicked()
                                                                {
                                                                    self.focused_segment = i;
                                                                    delta_dur = Some((i, delta));
                                                                }
                                                            }

                                                            if ui
                                                                .button("×")
                                                                .ghost()
                                                                .small()
                                                                .clicked()
                                                            {
                                                                remove_idx = Some(i);
                                                            }
                                                        });
                                                    if self.scroll_to_segment == Some(i) {
                                                        self.scroll_to_segment = None;
                                                        ui.scroll_into_view(&row_resp);
                                                    }
                                                });
                                            }

                                            if let Some((idx, new_dur)) = set_dur {
                                                self.queue[self.selected]
                                                    .set_segment_duration(idx, new_dur);
                                            }
                                            if let Some((idx, delta)) = delta_dur {
                                                self.queue[self.selected]
                                                    .adjust_segment_by_delta(idx, delta);
                                            }
                                            if let Some(idx) = remove_idx {
                                                self.queue[self.selected].remove_segment(idx);
                                                let len = self.queue[self.selected]
                                                    .segment_descriptions
                                                    .len();
                                                if len > 0 {
                                                    self.focused_segment =
                                                        self.focused_segment.min(len - 1);
                                                } else {
                                                    self.focused_segment = 0;
                                                }
                                                self.dragging_handle = None;
                                            }

                                            ui.container(Style::row().w_fill().justify_between())
                                                .children(|ui| {
                                                    if ui
                                                        .button("+ 添加分段")
                                                        .outline()
                                                        .small()
                                                        .clicked()
                                                    {
                                                        if let Some(new_idx) =
                                                            self.queue[self.selected].add_segment()
                                                        {
                                                            self.focused_segment = new_idx;
                                                            self.scroll_to_segment = Some(new_idx);
                                                        } else {
                                                            self.status = format!(
                                                                "最多支持 {MAX_SEGMENTS} 段"
                                                            );
                                                        }
                                                    }
                                                    ui.text(
                                                        "Alt+←/→ 调 ±5m · Alt+Shift+←/→ 调 ±15m",
                                                    )
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground);
                                                });
                                        }
                                    });
                            });

                            if submitted_single {
                                self.submit_current(ui);
                                return;
                            }

                            ui.separator();

                            // Bottom actions
                            ui.container(Style::row().w_fill().justify_between())
                                .children(|ui| {
                                    ui.container(Style::row().gap(6)).children(|ui| {
                                        ui.button("提交").primary().action(Cmd::Submit);
                                        ui.button("Unknown").outline().action(Cmd::MarkUnknown);
                                        ui.button("忽略").ghost().action(Cmd::Ignore);
                                    });
                                    ui.container(Style::row().gap(4)).children(|ui| {
                                        ui.text("稍后:")
                                            .text_sm()
                                            .text_color(theme.muted_foreground);
                                        if ui.button("10m").ghost().small().clicked() {
                                            self.snooze(10, ui);
                                        }
                                        if ui.button("30m").ghost().small().clicked() {
                                            self.snooze(30, ui);
                                        }
                                        if ui.button("1h").ghost().small().clicked() {
                                            self.snooze(60, ui);
                                        }
                                    });
                                });

                            ui.container(Style::row().w_fill().justify_between())
                                .children(|ui| {
                                    ui.text(&self.status)
                                        .text_sm()
                                        .text_color(theme.muted_foreground);
                                    ui.container(Style::row().gap(4)).children(|ui| {
                                        ui.kbd("Ctrl+Enter");
                                        ui.kbd("Ctrl+S");
                                        ui.kbd("Ctrl+U");
                                        ui.kbd("Esc");
                                    });
                                });
                        });
                    });
            });
    }
}

fn build_keymap(overrides: Option<&str>) -> Keymap {
    let base = Keymap::new()
        .bind("ctrl-enter", Cmd::Submit)
        .bind("ctrl-s", Cmd::ToggleSplit)
        .bind("ctrl-u", Cmd::MarkUnknown)
        .bind("ctrl-d", Cmd::Ignore)
        .bind("escape", Cmd::Snooze)
        .bind("ctrl-down", Cmd::NextItem)
        .bind("ctrl-up", Cmd::PrevItem)
        .bind("ctrl-p", Cmd::HistoryPrev)
        .bind("ctrl-n", Cmd::HistoryNext)
        .bind("alt-1", Cmd::Preset1)
        .bind("alt-2", Cmd::Preset2)
        .bind("alt-3", Cmd::Preset3)
        .bind("alt-4", Cmd::Preset4)
        .bind("alt-5", Cmd::Preset5)
        .bind("alt-6", Cmd::Preset6)
        .bind("alt-7", Cmd::Preset7)
        .bind("alt-8", Cmd::Preset8)
        .bind("alt-9", Cmd::Preset9)
        .bind("alt-left", Cmd::SegMinus5)
        .bind("alt-right", Cmd::SegPlus5)
        .bind("alt-shift-left", Cmd::SegMinus15)
        .bind("alt-shift-right", Cmd::SegPlus15);

    if let Some(text) = overrides {
        let (km, problems) = base.with_overrides::<Cmd>(text);
        for p in problems {
            eprintln!("Warning: keymap override issue: {p:?}");
        }
        km
    } else {
        base
    }
}

pub fn run_ui(config: Config, dry_run: bool) -> Result<(), String> {
    let lock = UiLockGuard::acquire(config.resolved_ui_lock_path());
    if lock.is_none() {
        eprintln!("aw-afk-prompt UI is already running.");
        return Ok(());
    }

    let appearance = match config.appearance.as_str() {
        "light" => Appearance::Light,
        "system" => Appearance::System,
        _ => Appearance::Dark,
    };
    let keymap = build_keymap(config.keymap_overrides.as_deref());
    let app = PromptUiApp::init(config, dry_run, lock)?;

    let options = Options::new("AFK Checkin")
        .app_id("aw-afk-prompt")
        .size(920, 520)
        .min_size(760, 440)
        .appearance(appearance)
        .keymap(keymap);

    cpui::run(options, app).map_err(|e| format!("cpui error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(total_mins: u32) -> QueueEntry {
        let start = DateTime::parse_from_rfc3339("2026-12-21T03:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        QueueEntry::new(
            1,
            DetectedGap {
                start,
                duration_secs: f64::from(total_mins) * 60.0,
            },
        )
    }

    #[test]
    fn move_boundary_only_affects_adjacent_segments() {
        let mut entry = sample_entry(220); // 3h 40m
        assert!(entry.enter_split());
        // splits = [110] -> [110, 110]
        assert_eq!(entry.segment_durations(), vec![110, 110]);
        entry.split_at_offset(160);
        assert_eq!(entry.segment_durations(), vec![110, 50, 60]);

        // Adjusting segment 0 from 110m -> 90m only changes segment 1 (50 -> 70), leaving segment 2 untouched
        entry.set_segment_duration(0, 90);
        assert_eq!(entry.segment_durations(), vec![90, 70, 60]);

        // Adjusting last segment (segment 2) from 60m -> 80m moves its left boundary, changing segment 1 (70 -> 50)
        entry.set_segment_duration(2, 80);
        assert_eq!(entry.segment_durations(), vec![90, 50, 80]);
        assert_eq!(entry.segment_durations().iter().sum::<u32>(), 220);
    }

    #[test]
    fn hour_minute_rollover_and_clamping() {
        let mut entry = sample_entry(150);
        assert!(entry.enter_split());
        // Set segment 0 to 1h 59m (119m), then roll minutes +1 -> 120m (2h 0m)
        entry.set_segment_duration(0, 119);
        assert_eq!(entry.segment_durations(), vec![119, 31]);
        entry.set_segment_duration(0, 60 + 60);
        assert_eq!(entry.segment_durations(), vec![120, 30]);

        // Roll down from 1h 0m (60m) by -1 -> 59m
        entry.set_segment_duration(0, 60 - 1);
        assert_eq!(entry.segment_durations(), vec![59, 91]);

        // Exceeding total clamps cleanly leaving at least 1m for neighbor
        entry.set_segment_duration(0, 999);
        assert_eq!(entry.segment_durations(), vec![149, 1]);
    }

    #[test]
    fn add_and_remove_segments_preserve_total() {
        let mut entry = sample_entry(120);
        assert!(entry.enter_split());
        assert_eq!(entry.add_segment(), Some(2));
        assert_eq!(entry.segment_durations().len(), 3);
        assert_eq!(entry.segment_durations().iter().sum::<u32>(), 120);

        entry.remove_segment(1);
        assert_eq!(entry.segment_durations().len(), 2);
        assert_eq!(entry.segment_durations().iter().sum::<u32>(), 120);

        // Removing when 2 segments remain exits split mode
        entry.remove_segment(0);
        assert!(!entry.split_mode);
    }

    #[test]
    fn right_panel_scrolls_when_split_content_overflows() {
        let mut entry = sample_entry(300);
        assert!(entry.enter_split());
        for _ in 0..3 {
            assert!(entry.add_segment().is_some());
        }
        assert_eq!(entry.segment_durations().len(), MAX_SEGMENTS);

        let config = Config {
            presets: (1..=9).map(|i| format!("预设活动{i}")).collect(),
            ..Default::default()
        };
        let seen_path = std::env::temp_dir().join(format!(
            "aw-afk-prompt-scroll-test-{}.json",
            std::process::id()
        ));
        let mut app = PromptUiApp {
            config: config.clone(),
            client: AwClient::new(&config.server_url),
            seen_store: SeenStore::load(seen_path),
            prompt_bucket: "aw-watcher-afk-prompt_test".into(),
            queue: vec![entry],
            next_entry_id: 2,
            selected: 0,
            focused_segment: 0,
            dragging_handle: None,
            snap_minutes: 1,
            history: Vec::new(),
            history_cursor: None,
            scroll_to_selected: false,
            scroll_to_segment: None,
            status: String::new(),
            dark_mode: true,
            dry_run: true,
            snoozed: false,
            auto_closing: false,
            observed_active: true,
            last_window_focused: true,
            last_interaction: Instant::now(),
            afk_auto_close_grace: StdDuration::from_secs(AFK_AUTO_CLOSE_GRACE_SECS),
            sync_worker: None,
            _lock: None,
        };

        for (w, h) in [(920.0_f32, 520.0_f32), (760.0_f32, 440.0_f32)] {
            let mut target = cpui::Offscreen::new(w, h, 1.0).expect("offscreen");
            let mut ctx = cpui::Context::new({
                let mut t = cpui::Theme::dark();
                t.motion = 0.0;
                t
            });
            ctx.frame(&mut target, &mut app);

            // Settle hover at a point inside the right editor panel.
            let right_pt = (w - 180.0, h * 0.5);
            ctx.input.pointer = Some(right_pt);
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            let before = target.snapshot().pixels.clone();

            // Scroll downward inside the right editor panel.
            ctx.input.pointer = Some(right_pt);
            ctx.input.scroll = 160.0;
            let out_down = ctx.frame(&mut target, &mut app);
            let after_down = target.snapshot().pixels.clone();

            assert!(
                out_down.damaged > 0.0 && before != after_down,
                "right panel at {w}x{h} did not scroll down when split content overflowed"
            );

            // Scroll back upward to top and confirm it returns to the initial frame.
            ctx.input.pointer = Some(right_pt);
            ctx.input.scroll = -160.0;
            let out_up = ctx.frame(&mut target, &mut app);
            let after_up = target.snapshot().pixels.clone();

            assert!(
                out_up.damaged > 0.0 && after_up == before,
                "right panel at {w}x{h} did not scroll back up cleanly"
            );
        }
    }

    struct MockAwServer {
        base_url: String,
        afk_events: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        prompt_events: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl MockAwServer {
        fn start(initial_afk: Vec<serde_json::Value>) -> Self {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            use std::sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            };

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock aw");
            listener.set_nonblocking(true).expect("nonblocking");
            let addr = listener.local_addr().expect("local addr");
            let afk_events = Arc::new(Mutex::new(initial_afk));
            let prompt_events: Arc<Mutex<Vec<serde_json::Value>>> =
                Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));

            let afk_c = Arc::clone(&afk_events);
            let prompt_c = Arc::clone(&prompt_events);
            let stop_c = Arc::clone(&shutdown);
            let hostname = gethostname::gethostname().to_string_lossy().into_owned();
            let prompt_bucket = format!("aw-watcher-afk-prompt_{hostname}");

            std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                            let mut buf = vec![0u8; 16384];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                continue;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let mut parts = first_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET");
                            let target = parts.next().unwrap_or("/");
                            let path = target.split('?').next().unwrap_or(target);

                            let body = if path == "/api/0/buckets/" {
                                serde_json::json!({
                                    "aw-watcher-afk_mock": { "id": "aw-watcher-afk_mock" },
                                    prompt_bucket.clone(): { "id": prompt_bucket.clone() },
                                })
                                .to_string()
                            } else if path == "/api/0/buckets/aw-watcher-afk_mock/events" {
                                serde_json::to_string(&*afk_c.lock().unwrap()).unwrap()
                            } else if path == format!("/api/0/buckets/{prompt_bucket}/events") {
                                if method == "POST" {
                                    if let Some((_, payload)) = req.split_once("\r\n\r\n")
                                        && let Ok(mut posted) =
                                            serde_json::from_str::<Vec<serde_json::Value>>(payload)
                                    {
                                        prompt_c.lock().unwrap().append(&mut posted);
                                    }
                                    "[]".to_string()
                                } else {
                                    serde_json::to_string(&*prompt_c.lock().unwrap()).unwrap()
                                }
                            } else {
                                "[]".to_string()
                            };

                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                afk_events,
                prompt_events,
                shutdown,
            }
        }
    }

    impl Drop for MockAwServer {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn mock_status_json(ts: DateTime<Utc>, dur: f64, status: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": ts.to_rfc3339(),
            "duration": dur,
            "data": { "status": status }
        })
    }

    #[test]
    fn stale_open_ui_refreshes_on_focus_and_preserves_unsaved_draft() {
        let now = Utc::now();
        // T1: 1 unfilled gap (9h10m ago .. 9h02m ago), followed by brief not-afk return.
        let t_base = now - Duration::hours(10);
        let initial_events = vec![
            mock_status_json(t_base, 300.0, "not-afk"),
            mock_status_json(t_base + Duration::minutes(5), 480.0, "afk"), // 8m gap #1
            mock_status_json(t_base + Duration::minutes(13), 10.0, "not-afk"),
        ];
        let server = MockAwServer::start(initial_events);

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seen_path = std::env::temp_dir().join(format!("aw-afk-prompt-seen-focus-{uniq}.json"));
        let snooze_path = std::env::temp_dir().join(format!("aw-afk-prompt-snooze-focus-{uniq}"));

        let config = Config {
            server_url: server.base_url.clone(),
            enable_lid_events: false,
            seen_events_path: Some(seen_path.clone()),
            snooze_file_path: Some(snooze_path.clone()),
            ..Default::default()
        };

        let mut app = PromptUiApp::init(config, false, None).expect("init app");
        assert_eq!(app.queue.len(), 1, "starts with 1 gap from last night");
        app.queue[0].message = "未提交草稿".into();

        // Overnight: two more AFK gaps occur and user returns at `now - 1m`.
        {
            let mut evs = server.afk_events.lock().unwrap();
            evs.push(mock_status_json(
                t_base + Duration::minutes(14),
                360.0,
                "afk",
            )); // 6m gap #2
            evs.push(mock_status_json(
                t_base + Duration::minutes(20),
                5.0,
                "not-afk",
            ));
            evs.push(mock_status_json(
                t_base + Duration::minutes(21),
                (Duration::hours(9) + Duration::minutes(30)).num_seconds() as f64,
                "afk",
            )); // overnight gap #3
            evs.push(mock_status_json(
                now - Duration::minutes(1),
                60.0,
                "not-afk",
            ));
        }

        // Next morning: window loses/regains focus -> should refresh and show all 3 gaps!
        let mut target = cpui::Offscreen::new(920.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new({
            let mut t = cpui::Theme::dark();
            t.motion = 0.0;
            t
        });
        ctx.set_keymap(build_keymap(None));
        ctx.set_window_focused(false);
        ctx.frame(&mut target, &mut app);
        ctx.set_window_focused(true);
        ctx.frame(&mut target, &mut app);

        let deadline = Instant::now() + StdDuration::from_millis(500);
        while app.queue.len() < 3 && Instant::now() < deadline {
            std::thread::sleep(StdDuration::from_millis(20));
            ctx.frame(&mut target, &mut app);
        }

        assert_eq!(
            app.queue.len(),
            3,
            "next-day focus should refresh stale UI queue to show all 3 pending gaps"
        );
        assert_eq!(
            app.queue[app.selected].message, "未提交草稿",
            "refreshing queue must preserve unsaved draft and selection"
        );

        let _ = std::fs::remove_file(&seen_path);
        let _ = std::fs::remove_file(&snooze_path);
    }

    #[test]
    fn resolving_last_item_loads_newly_arrived_gaps_instead_of_quitting() {
        let now = Utc::now();
        let t_base = now - Duration::hours(10);
        let initial_events = vec![
            mock_status_json(t_base, 300.0, "not-afk"),
            mock_status_json(t_base + Duration::minutes(5), 480.0, "afk"), // gap #1
            mock_status_json(t_base + Duration::minutes(13), 10.0, "not-afk"),
        ];
        let server = MockAwServer::start(initial_events);

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seen_path = std::env::temp_dir().join(format!("aw-afk-prompt-seen-submit-{uniq}.json"));
        let snooze_path = std::env::temp_dir().join(format!("aw-afk-prompt-snooze-submit-{uniq}"));

        let config = Config {
            server_url: server.base_url.clone(),
            enable_lid_events: false,
            poll_interval_seconds: 60,
            seen_events_path: Some(seen_path.clone()),
            snooze_file_path: Some(snooze_path.clone()),
            ..Default::default()
        };

        let mut app = PromptUiApp::init(config, false, None).expect("init app");
        assert_eq!(app.queue.len(), 1);
        app.queue[0].message = "休息".into();

        // Two more gaps appear on server before user submits gap #1.
        {
            let mut evs = server.afk_events.lock().unwrap();
            evs.push(mock_status_json(
                t_base + Duration::minutes(14),
                360.0,
                "afk",
            )); // gap #2
            evs.push(mock_status_json(
                t_base + Duration::minutes(20),
                5.0,
                "not-afk",
            ));
            evs.push(mock_status_json(
                t_base + Duration::minutes(21),
                (Duration::hours(9) + Duration::minutes(30)).num_seconds() as f64,
                "afk",
            )); // gap #3
            evs.push(mock_status_json(
                now - Duration::minutes(1),
                60.0,
                "not-afk",
            ));
        }

        let mut target = cpui::Offscreen::new(920.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new({
            let mut t = cpui::Theme::dark();
            t.motion = 0.0;
            t
        });
        ctx.set_keymap(build_keymap(None));
        ctx.frame(&mut target, &mut app);

        // Submit gap #1 via Ctrl+Enter.
        ctx.input
            .push_shortcut(cpui::Shortcut::parse("ctrl-enter").unwrap());
        let out = ctx.frame(&mut target, &mut app);

        assert!(
            !out.quit,
            "UI must stay open when additional unfilled gaps exist on server"
        );
        assert_eq!(app.queue.len(), 2, "remaining 2 gaps should be loaded");
        assert_eq!(
            server.prompt_events.lock().unwrap().len(),
            1,
            "first gap should have been posted to aw-server"
        );

        let _ = std::fs::remove_file(&seen_path);
        let _ = std::fs::remove_file(&snooze_path);
    }

    #[test]
    fn unanswered_ui_auto_closes_when_afk_without_snoozing_unless_edited() {
        let now = Utc::now();
        let initial_events = vec![
            mock_status_json(now - Duration::minutes(20), 300.0, "not-afk"),
            mock_status_json(now - Duration::minutes(15), 480.0, "afk"),
            mock_status_json(now - Duration::minutes(1), 60.0, "not-afk"),
        ];
        let server = MockAwServer::start(initial_events);

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seen_path = std::env::temp_dir().join(format!("aw-afk-prompt-seen-afk-{uniq}.json"));
        let snooze_path = std::env::temp_dir().join(format!("aw-afk-prompt-snooze-afk-{uniq}"));

        let config = Config {
            server_url: server.base_url.clone(),
            enable_lid_events: false,
            poll_interval_seconds: 60,
            seen_events_path: Some(seen_path.clone()),
            snooze_file_path: Some(snooze_path.clone()),
            ..Default::default()
        };

        // Case A: unsaved draft prevents auto-close when user goes AFK.
        let mut app_edited = PromptUiApp::init(config.clone(), false, None).expect("init edited");
        app_edited.afk_auto_close_grace = StdDuration::ZERO;
        app_edited.queue[0].message = "草稿".into();

        // Server transitions to AFK.
        {
            let mut evs = server.afk_events.lock().unwrap();
            evs.push(mock_status_json(now, 180.0, "afk"));
        }

        let mut target = cpui::Offscreen::new(920.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new({
            let mut t = cpui::Theme::dark();
            t.motion = 0.0;
            t
        });
        ctx.set_window_focused(false);
        ctx.frame(&mut target, &mut app_edited);
        ctx.set_window_focused(true);
        let mut out_edited = ctx.frame(&mut target, &mut app_edited);
        let deadline = Instant::now() + StdDuration::from_millis(250);
        while !out_edited.quit && Instant::now() < deadline {
            std::thread::sleep(StdDuration::from_millis(20));
            out_edited = ctx.frame(&mut target, &mut app_edited);
        }
        assert!(
            !out_edited.quit,
            "UI with unsaved edits must not auto-close on AFK"
        );

        // Case B: untouched unanswered UI auto-closes on AFK without writing snooze file.
        let mut app_idle = PromptUiApp::init(config, false, None).expect("init idle");
        app_idle.observed_active = true;
        app_idle.afk_auto_close_grace = StdDuration::ZERO;

        let mut ctx2 = cpui::Context::new({
            let mut t = cpui::Theme::dark();
            t.motion = 0.0;
            t
        });
        ctx2.set_window_focused(false);
        ctx2.frame(&mut target, &mut app_idle);
        ctx2.set_window_focused(true);
        let mut out_idle = ctx2.frame(&mut target, &mut app_idle);
        let deadline = Instant::now() + StdDuration::from_millis(500);
        while !out_idle.quit && Instant::now() < deadline {
            std::thread::sleep(StdDuration::from_millis(20));
            out_idle = ctx2.frame(&mut target, &mut app_idle);
        }
        assert!(
            out_idle.quit,
            "untouched UI should auto-close when user becomes AFK"
        );
        assert!(
            !snooze_path.exists(),
            "AFK auto-close must not write a snooze file"
        );

        let _ = std::fs::remove_file(&seen_path);
        let _ = std::fs::remove_file(&snooze_path);
    }
}
