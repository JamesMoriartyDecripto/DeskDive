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

## Compositor matrix (`v0.4.0`)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback) | `wlr-layer-shell` Pill/Popover, 6 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **niri** | `grim` (`zwlr-screencopy`), per output | `wlr-layer-shell` Pill/Popover, selected automatically | Opt-in virtual pointer/keyboard input with evdev physical monitoring; `xwayland-satellite` tiles the X11 HUD, so DeskDive uses the layer-shell HUD |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## niri

niri runs XWayland through `xwayland-satellite`, which does not implement X11
override-redirect windows. The X11 HUD would be tiled as ordinary windows, and
X11 root capture is blank. With `--features wayland`, DeskDive therefore uses
native Wayland on niri automatically: `grim` per-output capture, the
`wlr-layer-shell` HUD, and read-only focused-window metadata from
`NIRI_SOCKET`. `--session x11` still drives XWayland windows explicitly and
also uses the native layer-shell HUD instead of the unusable X11 HUD.

## Native Wayland input (niri and wlroots, opt-in)

Set `DESKDIVE_WAYLAND_INPUT=1` to enable pointer and keyboard injection
through `zwlr_virtual_pointer_manager_v1` and
`zwp_virtual_keyboard_manager_v1`. Physical mouse or keyboard activity pauses
automation immediately: DeskDive reads `/dev/input/event*` read-only, which
requires read access for the user (for example membership in the `input`
group).

The virtual keyboard uploads a small generated XKB keymap, so text handles
Unicode directly and key chords keep standard US Shift symbols. If the
compositor lacks either protocol, or no input device can be opened, input and
monitoring stay unavailable and desktop actions remain fail-closed. Local
`Confirm` cards for risky actions are still unavailable on the layer-shell
HUD, so those actions continue to fail closed until trusted Wayland
confirmation lands.

## KDE Plasma registration

Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

Because current Wayland pointer backends do not expose physical input origin, `Confirm` and ACP permission cards return `Unavailable` on native Wayland (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.
