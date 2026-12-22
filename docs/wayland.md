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
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback; fractional mixed-DPI origin snapping preserves adjoining edges such as `4608`) | `wlr-layer-shell` Pill/Popover, 8 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance; native input is opt-in (see below) |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **niri** | `grim` (`zwlr-screencopy`), per output | `wlr-layer-shell` Pill/Popover, selected automatically | Opt-in virtual pointer/keyboard input with evdev physical monitoring; `xwayland-satellite` tiles the X11 HUD, so DeskDive uses the layer-shell HUD |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested; opened lazily only when capture is requested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` reports portal `AvailableDeviceTypes` passively without opening a chooser |
| **Hyprland (wlroots)** | `grim` with `hyprctl` output geometry and focused-window metadata | `wlr-layer-shell` | Opt-in virtual pointer/keyboard input (`DESKDIVE_WAYLAND_INPUT=1`) with evdev physical monitoring; tested on real hardware with mixed 1.0/1.25 scales |

## Opt-in ScreenCast restore token and evdev monitoring

- `[control] wayland_restore_token = true` (default `false`) stores only the ScreenCast selection token in private user storage so repeated captures can skip re-selecting the screen. Turning it off performs zero token file I/O. Restoring a selection grants zero input or approval authority.
- `[control] wayland_monitor = true` (default `false`) enables opt-in read-only evdev monitoring for physical interruption detection and deduplication. Native input actuation is a separate opt-in (`DESKDIVE_WAYLAND_INPUT=1`) and stays fail-closed without verified hardware input monitoring.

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

Native Wayland currently remains capture-only: pointer/keyboard actuation is not enabled and `Confirm` / ACP approval cards return `Unavailable` (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation. Always pass `--session wayland` explicitly when testing native Wayland behavior, because automatic detection can select X11 when both are reachable.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.
