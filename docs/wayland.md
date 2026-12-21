# Linux Wayland and X11 Guide

On Linux, DeskDive detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `deskdive doctor --json` to inspect the active backend and fix commands.

## Wayland is now built into official Linux releases

Starting with `v0.4.0`, both Linux release archives (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, `GLIBC 2.39` baseline on Ubuntu 24.04) are compiled with `--features wayland`. If building from source, pass the feature flag explicitly:

```sh
cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive
```

## Session selection

In rare ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `deskdive mcp`), DeskDive follows the declared session automatically.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix (`v0.4.2`)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback; fractional mixed-DPI origin snapping preserves adjoining edges such as `4608`) | `wlr-layer-shell` Pill/Popover, 8 locales, `StatusNotifierWatcher` tray | Capture-only; native input actuation and trusted `Confirm` / ACP approval cards remain unavailable |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same capture-only boundary on native Wayland |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested; opened lazily only when capture is requested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` reports portal `AvailableDeviceTypes` passively without opening a chooser |
| **Hyprland (wlroots)** | `grim` with `hyprctl` output geometry and focused-window metadata (observation only) | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## Opt-in ScreenCast restore token and evdev monitoring

- `[control] wayland_restore_token = true` (default `false`) stores only the ScreenCast selection token in private user storage so repeated captures can skip re-selecting the screen. Turning it off performs zero token file I/O. Restoring a selection grants zero input or approval authority.
- `[control] wayland_monitor = true` (default `false`) enables opt-in read-only evdev monitoring for physical interruption detection and deduplication. Without verified hardware input monitoring on a live native compositor, Wayland stays strictly capture-only.

## KDE Plasma registration

Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

Native Wayland currently remains capture-only: pointer/keyboard actuation is not enabled and `Confirm` / ACP approval cards return `Unavailable` (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation. Always pass `--session wayland` explicitly when testing native Wayland behavior, because automatic detection can select X11 when both are reachable.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.
