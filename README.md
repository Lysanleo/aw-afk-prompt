# aw-afk-prompt

[English](README.md) | [中文](README_ZH.md)

A lightweight [ActivityWatch](https://activitywatch.net/) AFK activity prompt and background daemon written in Rust with [CPUI](https://crates.io/crates/cpui).

Single binary with three modes:

- `aw-afk-prompt daemon`: lightweight background polling process (no GUI/Wayland memory overhead) that launches the UI on demand after you return from AFK; falls back to a desktop notification (`notify-send`) when the focused [Niri](https://github.com/YaLTeR/niri) window is fullscreen.
- `aw-afk-prompt ui [--dry-run]`: on-demand CPUI prompt window (`app-id = "aw-afk-prompt"`) that exits and frees all GUI memory once closed; bind to a compositor hotkey to backfill anytime.
- `aw-afk-prompt scan`: read-only scan of local ActivityWatch buckets and unfilled AFK gaps.

## Data & Compatibility

- **Target bucket**: `aw-watcher-afk-prompt_<hostname>` (`event_type = "afktask"`), compatible with existing `aw-watcher-afk-prompt` history and split-event payloads.
- **Dedup state**: reuses `~/.config/aw-watcher-afk-prompt/seen_events.json` by default.
- **Config file**: `~/.config/aw-afk-prompt/config.toml` (optional; override path with `AW_AFK_PROMPT_CONFIG`).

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

## Requirements

- Linux (Wayland / XKB / Fontconfig; optional `notify-send` for fullscreen notifications)
- [ActivityWatch](https://activitywatch.net/) (`aw-server-rust` or `aw-server`) with an AFK watcher (`awatcher` or `aw-watcher-afk`)

## Installation

### Nix Flake

```bash
nix run github:Lysanleo/aw-afk-prompt -- scan
```

Or add it as a flake input:

```nix
{
  inputs.aw-afk-prompt.url = "github:Lysanleo/aw-afk-prompt";
}
```

### Cargo

```bash
cargo install --git https://github.com/Lysanleo/aw-afk-prompt.git
```

### Prebuilt Releases

Download archives from the [GitHub Releases](https://github.com/Lysanleo/aw-afk-prompt/releases) page.

## Usage

```bash
# Inspect local buckets and unfilled AFK gaps without modifying anything
aw-afk-prompt scan

# Open the prompt UI manually (use --dry-run to test without writing)
aw-afk-prompt ui --dry-run

# Run the background polling daemon
aw-afk-prompt daemon
```

### Default Keybindings

| Shortcut | Action |
| :--- | :--- |
| `Enter` / `Ctrl+Enter` | Submit current period (single / split) |
| `Ctrl+S` | Toggle single / split timeline mode (drag handles or double-click bar to cut) |
| `Alt+←` / `Alt+→` | Adjust focused split segment by ±5m (`Alt+Shift+←/→` for ±15m) |
| `Alt+1` – `Alt+9` | Fill preset label |
| `↑` / `↓` or `Ctrl+P` / `Ctrl+N` | Browse history messages |
| `Ctrl+Up` / `Ctrl+Down` | Switch pending queue item |
| `Ctrl+U` | Mark as `UNKNOWN` |
| `Ctrl+D` | Ignore locally (do not write to bucket) |
| `Esc` | Exit split mode; in single mode, snooze 10 minutes and close |

### Home Manager Example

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

### Niri Window Rule Example

```kdl
window-rule {
    match app-id="^aw-afk-prompt$"
    open-floating true
    open-focused true
}
```

## Development

This repository uses [devenv](https://devenv.sh/) + `direnv`:

```bash
direnv allow
# or enter manually:
devenv shell

# Run formatting, clippy, and unit tests
devenv test
```

You can also run checks with standard Nix or Cargo:

```bash
nix flake check
cargo test --locked
```

## License

MIT — see [LICENSE](LICENSE).
