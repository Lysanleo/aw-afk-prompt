# aw-afk-prompt

[English](README.md) | [中文](README_ZH.md)

基于 Rust + [CPUI](https://crates.io/crates/cpui) 的轻量 [ActivityWatch](https://activitywatch.net/) AFK 记录工具，采用单二进制多模式：

- `aw-afk-prompt daemon`：纯后台轮询进程（不加载 GUI/Wayland 上下文），确认用户回归后按需拉起 UI；若 [Niri](https://github.com/YaLTeR/niri) 当前焦点窗口全屏则降级为桌面通知（`notify-send`），不打断全屏应用。
- `aw-afk-prompt ui [--dry-run]`：按需拉起 CPUI 窗口（`app-id = "aw-afk-prompt"`），关闭即释放全部 GUI 内存；可绑定窗口管理器快捷键随时手动唤起补录。
- `aw-afk-prompt scan`：只读扫描本机 bucket 与当前未填 AFK 时段。

## 数据与配置兼容

- **写入目标**：`aw-watcher-afk-prompt_<hostname>`（`event_type = "afktask"`），与原版历史数据和 Split 事件格式完全兼容。
- **去重状态**：默认复用 `~/.config/aw-watcher-afk-prompt/seen_events.json`。
- **配置文件**：`~/.config/aw-afk-prompt/config.toml`（可选，缺失时使用默认值；可用 `AW_AFK_PROMPT_CONFIG` 覆盖路径）。

```toml
server_url = "http://127.0.0.1:5600"
length_minutes = 5.0
backfill_hours = 24.0
poll_interval_seconds = 3
presence_timeout_seconds = 300.0
min_active_seconds = 0.0
enable_lid_events = true
appearance = "dark" # dark | light | system
presets = ["吃饭", "休息", "外出", "运动", "开会"]
```

## 依赖环境

- Linux（Wayland / XKB / Fontconfig；可选 `notify-send` 用于全屏免打扰通知）
- [ActivityWatch](https://activitywatch.net/)（`aw-server-rust` 或 `aw-server`）及本地 AFK 探针（`awatcher` 或 `aw-watcher-afk`）

## 安装

### Nix Flake

```bash
nix run github:Lysanleo/aw-afk-prompt -- scan
```

或作为 flake input 引入：

```nix
{
  inputs.aw-afk-prompt.url = "github:Lysanleo/aw-afk-prompt";
}
```

### Cargo

```bash
cargo install --git https://github.com/Lysanleo/aw-afk-prompt.git
```

### 预编译二进制

可在 [GitHub Releases](https://github.com/Lysanleo/aw-afk-prompt/releases) 下载对应平台的压缩包。

## 使用方法

```bash
# 只读扫描本机 bucket 与未填 AFK 时段
aw-afk-prompt scan

# 手动打开记录面板（--dry-run 仅预览不写入）
aw-afk-prompt ui --dry-run

# 启动后台轮询守护进程
aw-afk-prompt daemon
```

### 默认快捷键

| 快捷键 | 动作 |
| :--- | :--- |
| `Enter` / `Ctrl+Enter` | 提交当前时段（单段 / 拆分） |
| `Ctrl+S` | 切换单段 / Split 时间轴拆分（支持拖动手柄或双击时间条切分） |
| `Alt+←` / `Alt+→` | 微调当前选中分段 ±5m（`Alt+Shift+←/→` 为 ±15m） |
| `Alt+1` ～ `Alt+9` | 填入对应预设标签 |
| `↑` / `↓` 或 `Ctrl+P` / `Ctrl+N` | 翻查历史记录 |
| `Ctrl+Up` / `Ctrl+Down` | 切换待填队列项 |
| `Ctrl+U` | 标记为 `UNKNOWN` |
| `Ctrl+D` | 本地忽略（不写入 bucket） |
| `Esc` | Split 模式下退回单段；单段模式下 Snooze 10 分钟并退出 |

### Home Manager 示例

```nix
let
  awAfkPrompt = inputs.aw-afk-prompt.packages.${pkgs.stdenv.hostPlatform.system}.default;
in
{
  home.packages = [ awAfkPrompt ];

  services.activitywatch.watchers.afk-prompt = {
    package = awAfkPrompt;
    executable = "aw-afk-prompt";
    extraOptions = [ "daemon" ];
  };
}
```

### Niri 窗口规则示例

```kdl
window-rule {
    match app-id="^aw-afk-prompt$"
    open-floating true
    open-focused true
}
```

## 开发

本仓库使用 [devenv](https://devenv.sh/) + `direnv`：

```bash
direnv allow
# 或手动进入：
devenv shell

# 运行格式化、clippy 与单元测试
devenv test
```

也可使用标准 Nix 或 Cargo 运行检查：

```bash
nix flake check
cargo test --locked
```

## 协议

MIT — 见 [LICENSE](LICENSE)。
