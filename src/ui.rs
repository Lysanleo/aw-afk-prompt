use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Local, Utc};
use cpui::{App, Appearance, Color, Key, Keymap, Options, Rect, Style, Ui, Window};

use crate::aw::{AwClient, SplitPayload};
use crate::config::Config;
use crate::detect::{DetectedGap, scan_unfilled_gaps};
use crate::seen::{SeenStore, write_snooze_minutes};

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
    }
}

const SEGMENT_COLORS: [u32; 5] = [0x3b82f6, 0x10b981, 0xf59e0b, 0xec4899, 0x8b5cf6];

#[derive(Clone)]
struct SplitSegment {
    description: String,
    minutes: u32,
}

#[derive(Clone)]
struct QueueEntry {
    id: usize,
    gap: DetectedGap,
    total_minutes: u32,
    message: String,
    split_mode: bool,
    segments: Vec<SplitSegment>,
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
            segments: Vec::new(),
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

    fn enter_split(&mut self) {
        if self.split_mode {
            return;
        }
        self.split_mode = true;
        if self.segments.is_empty() {
            let first = (self.total_minutes / 2).max(1);
            let second = self.total_minutes.saturating_sub(first).max(1);
            self.segments = vec![
                SplitSegment {
                    description: self.message.clone(),
                    minutes: first,
                },
                SplitSegment {
                    description: String::new(),
                    minutes: second,
                },
            ];
        }
    }

    fn exit_split(&mut self) {
        if !self.split_mode {
            return;
        }
        if self.message.trim().is_empty()
            && let Some(first) = self.segments.first()
        {
            self.message = first.description.clone();
        }
        self.split_mode = false;
    }

    fn add_segment(&mut self) {
        if self.segments.len() >= 5 {
            return;
        }
        if let Some(last) = self.segments.last_mut()
            && last.minutes >= 2
        {
            let half = last.minutes / 2;
            last.minutes -= half;
            self.segments.push(SplitSegment {
                description: String::new(),
                minutes: half.max(1),
            });
        }
    }

    fn remove_segment(&mut self, idx: usize) {
        if self.segments.len() <= 2 {
            self.exit_split();
            return;
        }
        let removed = self.segments.remove(idx);
        let target = idx.min(self.segments.len() - 1);
        self.segments[target].minutes += removed.minutes;
    }

    fn rebalance_tail(&mut self, edited_idx: usize) {
        if self.segments.len() < 2 {
            return;
        }
        let last_idx = self.segments.len() - 1;
        if edited_idx == last_idx {
            let other_sum: u32 = self.segments[..last_idx].iter().map(|s| s.minutes).sum();
            let max_last = self.total_minutes.saturating_sub(other_sum).max(1);
            self.segments[last_idx].minutes = self.segments[last_idx].minutes.clamp(1, max_last);
            return;
        }
        let prefix_sum: u32 = self.segments[..last_idx].iter().map(|s| s.minutes).sum();
        let max_prefix = self.total_minutes.saturating_sub(1);
        if prefix_sum > max_prefix {
            let excess = prefix_sum - max_prefix;
            self.segments[edited_idx].minutes = self.segments[edited_idx]
                .minutes
                .saturating_sub(excess)
                .max(1);
        }
        let new_prefix: u32 = self.segments[..last_idx].iter().map(|s| s.minutes).sum();
        self.segments[last_idx].minutes = self.total_minutes.saturating_sub(new_prefix).max(1);
    }

    fn build_split_payloads(&self) -> Vec<SplitPayload> {
        let mut payloads = Vec::with_capacity(self.segments.len());
        let mut cursor = self.gap.start;
        let orig_end = self.gap.end();
        let last_idx = self.segments.len().saturating_sub(1);

        for (i, seg) in self.segments.iter().enumerate() {
            let dur_secs = if i == last_idx {
                ((orig_end - cursor).num_milliseconds() as f64 / 1000.0).max(1.0)
            } else {
                (seg.minutes as f64) * 60.0
            };
            payloads.push(SplitPayload {
                start: cursor,
                duration_secs: dur_secs,
                message: seg.description.trim().to_string(),
            });
            cursor += Duration::milliseconds((dur_secs * 1000.0) as i64);
        }
        payloads
    }

    fn segment_ranges(&self) -> Vec<String> {
        let mut cursor = self.gap.start.with_timezone(&Local);
        self.segments
            .iter()
            .map(|seg| {
                let start = cursor;
                let end = cursor + Duration::minutes(seg.minutes as i64);
                cursor = end;
                format!("{} - {}", start.format("%H:%M"), end.format("%H:%M"))
            })
            .collect()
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
    selected: usize,
    history: Vec<String>,
    history_cursor: Option<usize>,
    scroll_to_selected: bool,
    status: String,
    dark_mode: bool,
    dry_run: bool,
    snoozed: bool,
    _lock: Option<UiLockGuard>,
}

impl PromptUiApp {
    fn init(config: Config, dry_run: bool, lock: Option<UiLockGuard>) -> Result<Self, String> {
        let client = AwClient::new(&config.server_url);
        let seen_store = SeenStore::load(config.resolved_seen_path());
        let scan = scan_unfilled_gaps(&client, &config, &seen_store, true)?;
        let queue: Vec<QueueEntry> = scan
            .gaps
            .into_iter()
            .enumerate()
            .map(|(i, g)| QueueEntry::new(i + 1, g))
            .collect();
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
            selected,
            history: scan.history_messages,
            history_cursor: None,
            scroll_to_selected: true,
            status,
            dark_mode,
            dry_run,
            snoozed: false,
            _lock: lock,
        })
    }

    fn reload_queue(&mut self) {
        match scan_unfilled_gaps(&self.client, &self.config, &self.seen_store, true) {
            Ok(scan) => {
                self.queue = scan
                    .gaps
                    .into_iter()
                    .enumerate()
                    .map(|(i, g)| QueueEntry::new(i + 1, g))
                    .collect();
                self.selected = self.queue.len().saturating_sub(1);
                self.history = scan.history_messages;
                self.history_cursor = None;
                self.scroll_to_selected = true;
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
                if let Some(seg) = entry
                    .segments
                    .iter_mut()
                    .find(|s| s.description.trim().is_empty())
                {
                    seg.description = preset.clone();
                } else if let Some(last) = entry.segments.last_mut() {
                    last.description = preset.clone();
                }
            } else {
                entry.message = preset.clone();
            }
            self.history_cursor = None;
            self.status = format!("已填入预设：{preset}");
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
                .segments
                .iter()
                .any(|s| s.description.trim().is_empty())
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
        if self.queue.is_empty() {
            ui.quit();
        }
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
        if self.queue.is_empty() {
            ui.quit();
        }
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
        if self.queue.is_empty() {
            ui.quit();
        }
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
        if self.queue.is_empty() {
            ui.quit();
        }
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
            } else {
                entry.enter_split();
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
                return;
            }
            self.snooze(10, ui);
        }
        if ui.action(Cmd::NextItem) && !self.queue.is_empty() {
            self.selected = (self.selected + 1) % self.queue.len();
            self.history_cursor = None;
            self.scroll_to_selected = true;
        }
        if ui.action(Cmd::PrevItem) && !self.queue.is_empty() {
            self.selected = (self.selected + self.queue.len() - 1) % self.queue.len();
            self.history_cursor = None;
            self.scroll_to_selected = true;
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
    fn close_requested(&mut self, _window: Window) -> bool {
        if !self.queue.is_empty() && !self.snoozed && !self.dry_run {
            self.snoozed = true;
            write_snooze_minutes(&self.config.resolved_snooze_path(), 10);
        }
        true
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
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

                            ui.container(Style::row().w_fill().justify_between())
                                .children(|ui| {
                                    ui.container(Style::column().gap(2)).children(|ui| {
                                        ui.heading(&range_str);
                                        ui.text(format!(
                                            "离开时长 {} · {}",
                                            fmt_duration(total_mins),
                                            age_hint
                                        ))
                                        .text_sm()
                                        .text_color(theme.muted_foreground);
                                    });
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
                            ui.container(Style::row().w_fill().gap(6)).children(|ui| {
                                for (idx, preset) in presets.iter().take(9).enumerate() {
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
                                let submitted = ui.key(("single-input", entry_id), |ui| {
                                    let entry = &mut self.queue[self.selected];
                                    ui.text_input(&mut entry.message)
                                        .placeholder("输入活动内容，或按 Alt+1..5 选择预设...")
                                        .autofocus()
                                        .w_fill()
                                        .submitted()
                                });
                                if submitted {
                                    self.submit_current(ui);
                                    return;
                                }
                            } else {
                                let bar_segments: Vec<u32> = self.queue[self.selected]
                                    .segments
                                    .iter()
                                    .map(|s| s.minutes)
                                    .collect();
                                let total = total_mins.max(1) as f32;
                                ui.canvas(470, 18).paint(move |p| {
                                    let (w, h) = p.size();
                                    let mut x = 0.0_f32;
                                    for (i, &mins) in bar_segments.iter().enumerate() {
                                        let seg_w = (w * (mins as f32 / total)).max(4.0);
                                        let color =
                                            Color::hex(SEGMENT_COLORS[i % SEGMENT_COLORS.len()]);
                                        p.rounded(
                                            Rect::new(x, 0.0, (seg_w - 2.0).max(2.0), h),
                                            4.0,
                                            color,
                                        );
                                        x += seg_w;
                                    }
                                });

                                let ranges = self.queue[self.selected].segment_ranges();
                                let seg_count = self.queue[self.selected].segments.len();
                                let mut edited_idx: Option<usize> = None;
                                let mut remove_idx: Option<usize> = None;

                                for (i, seg_range) in ranges.iter().enumerate().take(seg_count) {
                                    ui.key(("seg", entry_id, i), |ui| {
                                        ui.container(Style::row().w_fill().gap(8)).children(|ui| {
                                            ui.badge(seg_range);
                                            let entry = &mut self.queue[self.selected];
                                            ui.text_input(&mut entry.segments[i].description)
                                                .placeholder(format!("第 {} 段活动", i + 1))
                                                .w_fill();
                                            let changed = ui
                                                .number_input(
                                                    &mut entry.segments[i].minutes,
                                                    1..=total_mins.max(1),
                                                )
                                                .small()
                                                .changed();
                                            if changed {
                                                edited_idx = Some(i);
                                            }
                                            ui.text("m")
                                                .text_sm()
                                                .text_color(theme.muted_foreground);
                                            if ui.button("×").ghost().small().clicked() {
                                                remove_idx = Some(i);
                                            }
                                        });
                                    });
                                }

                                if let Some(idx) = edited_idx {
                                    self.queue[self.selected].rebalance_tail(idx);
                                }
                                if let Some(idx) = remove_idx {
                                    self.queue[self.selected].remove_segment(idx);
                                }

                                if ui.button("+ 添加分段").outline().small().clicked() {
                                    self.queue[self.selected].add_segment();
                                }
                            }

                            ui.spacer();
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
        .bind("alt-9", Cmd::Preset9);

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
        .size(800, 490)
        .min_size(660, 420)
        .appearance(appearance)
        .keymap(keymap);

    cpui::run(options, app).map_err(|e| format!("cpui error: {e}"))
}
