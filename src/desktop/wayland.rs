//! Optional, capture-only Wayland path. Compositors differ in how they expose
//! screenshots: wlroots compositors work with `grim`, while KDE Plasma's KWin
//! serves native screenshots over `org.kde.KWin.ScreenShot2`. GNOME uses a
//! session-scoped ScreenCast portal stream, also available as a KDE fallback.
//! Input injection is opt-in (DESKDIVE_WAYLAND_INPUT=1) and requires the
//! wlroots virtual pointer/keyboard protocols plus read access to
//! /dev/input/event* for physical takeover monitoring.

mod evdev;
mod input;

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::{Fd, OwnedVariant, Variant};

use super::kwin::{self, LogicalOutput};
use super::*;

mod hyprland;
mod physical;

#[derive(Clone, Debug, PartialEq)]
struct WaylandMonitor {
    info: MonitorInfo,
    /// Logical output rectangle from xdg-output, in the compositor's global
    /// logical layout. Used to map a uniform Spectacle fallback capture onto
    /// the native per-output pixel grid.
    logical: Rect,
}

#[derive(Clone)]
pub struct WaylandDesktop {
    tool: CaptureTool,
    monitor: bool,
    restore_token: bool,
    driver: Arc<tokio::sync::OnceCell<CaptureDriver>>,
}

#[derive(Clone)]
struct CaptureDriver {
    core: Arc<DesktopCore>,
    capture: Arc<Mutex<CaptureSession>>,
    input: Option<Arc<Mutex<input::WaylandInput>>>,
    capabilities: Capabilities,
}

enum CaptureSession {
    Single { tool: CaptureTool, bounds: Rect },
    Plasma(Box<Plasma>),
    Hyprland(Vec<WaylandMonitor>),
    Portal(portal::Session),
}

struct Plasma {
    watcher: kwin::OutputWatcher,
    outputs: Vec<LogicalOutput>,
    monitors: Vec<WaylandMonitor>,
    source: OutputCapture,
}

enum OutputCapture {
    Grim,
    KWin(KWinWorker),
    Spectacle,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(WaylandDesktop::new()?))
}

/// Which capture mechanism this desktop session uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTool {
    Grim,
    KWin,
    Spectacle,
    Portal,
}

impl CaptureTool {
    /// KWin does not implement wlr-screencopy, so KDE sessions call KWin's
    /// ScreenShot2 D-Bus interface directly, then the portal or Spectacle.
    /// GNOME uses the portal. wlroots compositors use grim.
    pub fn detect() -> Self {
        Self::detect_from(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var("DESKTOP_SESSION").ok().as_deref(),
            std::env::var("KDE_FULL_SESSION").ok().as_deref(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
            std::env::var("SWAYSOCK").ok().as_deref(),
        )
    }

    fn detect_from(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
        hyprland: Option<&str>,
        sway: Option<&str>,
    ) -> Self {
        let active = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
        if active(hyprland) || active(sway) {
            return Self::Grim;
        }
        Self::from_session(current_desktop, desktop_session, kde_full_session)
    }

    fn from_session(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
    ) -> Self {
        let mentions_kde = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part == "kde" || part.contains("plasma")
            })
        };
        let mentions_gnome = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part.contains("gnome") || part == "ubuntu"
            })
        };
        // XDG_CURRENT_DESKTOP describes the compositor this client is actually
        // running in. DESKTOP_SESSION and KDE_FULL_SESSION can leak in from a
        // parent Plasma session when a nested compositor starts, so they are
        // only consulted when XDG_CURRENT_DESKTOP is absent.
        if let Some(current) = current_desktop
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return if mentions_kde(current) {
                Self::KWin
            } else if mentions_gnome(current) {
                Self::Portal
            } else {
                Self::Grim
            };
        }
        if desktop_session.is_some_and(mentions_gnome) {
            return Self::Portal;
        }
        if desktop_session.is_some_and(mentions_kde)
            || kde_full_session.is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            Self::KWin
        } else {
            Self::Grim
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Grim => "grim",
            Self::KWin => "KWin ScreenShot2",
            Self::Portal => "ScreenCast portal (PipeWire)",
            Self::Spectacle => "spectacle",
        }
    }

    /// External binary needed by this mechanism, if any.
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::Grim => Some("grim"),
            Self::KWin => None,
            Self::Portal => Some("gst-launch-1.0"),
            Self::Spectacle => Some("spectacle"),
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::Grim => {
                "screen capture on Wayland needs `grim`. Install it with your package manager \
                 (pacman -S grim, apt install grim, dnf install grim)"
            }
            Self::KWin => "KWin ScreenShot2 is not available",
            Self::Portal => {
                "Wayland ScreenCast needs the desktop portal, PipeWire and GStreamer (gst-launch-1.0, pipewiresrc, videorate, videoconvert and pngenc)"
            }
            Self::Spectacle => {
                "screen capture on KDE Wayland needs `spectacle`. Install it with your package manager \
                 (pacman -S spectacle, apt install spectacle, dnf install spectacle)"
            }
        }
    }

    fn timeout(self) -> Duration {
        match self {
            // A healthy grim capture takes well under a second. Anything this
            // slow means a wedged compositor, and waiting longer would hang
            // `doctor` and the session.
            Self::Grim => Duration::from_secs(10),
            Self::KWin => KWIN_TIMEOUT,
            Self::Portal => Duration::from_secs(60),
            // Spectacle starts a Qt process and PNG-encodes the whole desktop,
            // which takes a few seconds on a large multi-monitor setup.
            Self::Spectacle => Duration::from_secs(30),
        }
    }
}

const KWIN_SERVICE: &str = "org.kde.KWin";
const KWIN_PATH: &str = "/org/kde/KWin/ScreenShot2";
const KWIN_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
const KWIN_NO_AUTHORIZED: &str = "org.kde.KWin.ScreenShot2.Error.NoAuthorized";
const KWIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `command` to completion, but never longer than `timeout`. On timeout
/// the child is killed and reaped, so nothing is left running or defunct.
pub(super) fn output_within(
    command: &mut std::process::Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    // Drain both pipes on their own threads. A PNG is megabytes, and a full
    // pipe would block the child forever.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn launch_error(tool: CaptureTool, error: std::io::Error) -> DesktopError {
    match error.kind() {
        std::io::ErrorKind::NotFound => DesktopError::Unavailable(tool.install_hint().into()),
        std::io::ErrorKind::TimedOut => DesktopError::Unavailable(format!(
            "{} did not answer within {}s. The compositor may be unresponsive",
            tool.name(),
            tool.timeout().as_secs()
        )),
        _ => DesktopError::Unavailable(format!("{}: {error}", tool.name())),
    }
}

fn exit_error(tool: CaptureTool, status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        DesktopError::Unavailable(format!("{} exited with {status}", tool.name()))
    } else {
        DesktopError::Unavailable(detail.to_owned())
    }
}

fn decode_png(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map(|img| img.into_rgba8())
        .map_err(|e| DesktopError::Backend(e.to_string()))
}

fn grim_frame() -> Result<RgbaImage, DesktopError> {
    grim_command(&["-t", "png", "-"])
}

fn grim_output_frame(output: &MonitorInfo) -> Result<RgbaImage, DesktopError> {
    // grim's default greatest-output scale has a 1x floor.
    let scale = output.scale_factor.to_string();
    grim_command(&["-o", &output.id, "-s", &scale, "-t", "png", "-"])
}

fn grim_command(args: &[&str]) -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Grim;
    let output = output_within(
        std::process::Command::new("grim").args(args),
        tool.timeout(),
    )
    .map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(grim_exit_error(&output.status, &output.stderr));
    }
    decode_png(&output.stdout)
}

fn grim_exit_error(status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.contains("wlr-screencopy") {
        DesktopError::Unavailable(format!(
            "this compositor does not support wlr-screencopy, which grim requires; \
             use a wlroots compositor, KDE Plasma or GNOME with ScreenCast: {detail}"
        ))
    } else {
        exit_error(CaptureTool::Grim, status, stderr.as_bytes())
    }
}

/// A temporary directory created with mode 0700, so the screenshot inside is
/// never readable by other users and is removed after decoding or on error.
struct TempShot {
    dir: PathBuf,
    config: PathBuf,
    path: PathBuf,
}

impl TempShot {
    fn new() -> Result<Self, DesktopError> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("deskdive-shot-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| {
                DesktopError::Unavailable(format!(
                    "cannot create a screenshot directory in {}: {e}",
                    base.display()
                ))
            })?;
        let config = dir.join("config");
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&config) {
            let _ = std::fs::remove_dir(&dir);
            return Err(DesktopError::Unavailable(format!(
                "cannot create a spectacle config directory in {}: {e}",
                dir.display()
            )));
        }
        let path = dir.join("screen.png");
        Ok(Self { dir, config, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn config_path(&self) -> &Path {
        &self.config
    }
}

impl Drop for TempShot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spectacle_command(shot: &TempShot) -> std::process::Command {
    let mut command = std::process::Command::new("spectacle");
    command
        .args([
            "--background",
            "--nonotify",
            "--fullscreen",
            "--new-instance",
            "--output",
        ])
        .arg(shot.path())
        .env("XDG_CONFIG_HOME", shot.config_path());
    command
}

fn spectacle_frame() -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Spectacle;
    let shot = TempShot::new()?;
    let mut command = spectacle_command(&shot);
    let output = output_within(&mut command, tool.timeout()).map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(exit_error(tool, &output.status, &output.stderr));
    }
    let bytes = std::fs::read(shot.path()).map_err(|e| {
        DesktopError::Unavailable(format!("spectacle did not write a screenshot: {e}"))
    })?;
    decode_png(&bytes)
}

#[derive(Clone, Copy, Debug)]
struct KWinMeta {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    scale: f64,
}

#[derive(Clone, Copy, Debug)]
struct KWinLayout {
    height: usize,
    stride: usize,
    row: usize,
    length: usize,
}

impl KWinMeta {
    fn from_results(results: &HashMap<String, OwnedVariant>) -> Result<Self, DesktopError> {
        if let Some(kind) = results.get("type") {
            let kind: &str = kind.try_into().map_err(|_| {
                DesktopError::Backend("KWin ScreenShot2 reply has an invalid type".into())
            })?;
            if kind != "raw" {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 returned unsupported image type {kind}"
                )));
            }
        }
        let get = |key: &str| -> Result<u32, DesktopError> {
            let value = results.get(key).ok_or_else(|| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply is missing {key}"))
            })?;
            u32::try_from(value).map_err(|_| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply has an invalid {key}"))
            })
        };
        let scale = results.get("scale").ok_or_else(|| {
            DesktopError::Backend("KWin ScreenShot2 reply is missing scale".into())
        })?;
        let scale = f64::try_from(scale).map_err(|_| {
            DesktopError::Backend("KWin ScreenShot2 reply has an invalid scale".into())
        })?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid scale {scale}"
            )));
        }
        let meta = Self {
            format: get("format")?,
            width: get("width")?,
            height: get("height")?,
            stride: get("stride")?,
            scale,
        };
        meta.layout()?;
        Ok(meta)
    }

    fn layout(&self) -> Result<KWinLayout, DesktopError> {
        let width =
            usize::try_from(self.width).map_err(|_| DesktopError::Backend("width".into()))?;
        let height =
            usize::try_from(self.height).map_err(|_| DesktopError::Backend("height".into()))?;
        let stride =
            usize::try_from(self.stride).map_err(|_| DesktopError::Backend("stride".into()))?;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let row = width
            .checked_mul(4)
            .ok_or_else(|| DesktopError::Backend("width overflow".into()))?;
        if stride < row {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let length = stride
            .checked_mul(height)
            .ok_or_else(|| DesktopError::Backend("KWin ScreenShot2 frame size overflow".into()))?;
        Ok(KWinLayout {
            height,
            stride,
            row,
            length,
        })
    }
}

fn kwin_not_authorized(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == KWIN_NO_AUTHORIZED)
}

/// D-Bus error names that mean the compositor service or bus is unavailable.
/// KWin's own errors (InvalidScreen, InvalidArgument, Cancelled) are protocol
/// failures for a live compositor and must not downgrade the capture backend.
fn kwin_dbus_unavailable_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut"
            | "org.freedesktop.DBus.Error.Disconnected"
            | "org.freedesktop.DBus.Error.NoServer"
            | "org.freedesktop.DBus.Error.IOError"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.AccessDenied"
    )
}

fn kwin_dbus_unavailable(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::FDO(error) => matches!(
            error.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::NoReply(_)
                | zbus::fdo::Error::Timeout(_)
                | zbus::fdo::Error::TimedOut(_)
                | zbus::fdo::Error::Disconnected(_)
                | zbus::fdo::Error::NoServer(_)
                | zbus::fdo::Error::IOError(_)
                | zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::AccessDenied(_)
        ),
        zbus::Error::MethodError(name, _, _) => kwin_dbus_unavailable_name(name.as_str()),
        zbus::Error::InputOutput(_) => true,
        _ => false,
    }
}

fn kwin_call_error(error: zbus::Error) -> KWinCallError {
    if kwin_not_authorized(&error) {
        return KWinCallError::NotAuthorized(error);
    }
    let message = format!("KWin ScreenShot2 failed: {}", kwin_dbus_error(&error));
    if kwin_dbus_unavailable(&error) {
        KWinCallError::Failed(DesktopError::Unavailable(message))
    } else {
        KWinCallError::Failed(DesktopError::Backend(message))
    }
}

fn kwin_dbus_error(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, message, _) => match message {
            Some(message) if !message.is_empty() => format!("{name}: {message}"),
            _ => name.to_string(),
        },
        other => other.to_string(),
    }
}

fn kwin_timeout() -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not answer within {}s. The compositor may be unresponsive",
        KWIN_TIMEOUT.as_secs()
    ))
}

fn kwin_unauthorized_error(error: &zbus::Error) -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not authorize DeskDive ({}); run \
         `deskdive register` to install ~/.local/share/applications/deskdive.desktop \
         with X-KDE-DBUS-Restricted-Interfaces={KWIN_INTERFACE}",
        kwin_dbus_error(error)
    ))
}

#[derive(Debug)]
enum KWinCallError {
    NotAuthorized(zbus::Error),
    Failed(DesktopError),
}

async fn kwin_call_once(
    connection: &zbus::Connection,
    screen: &str,
) -> Result<(UnixStream, KWinMeta), KWinCallError> {
    let (read_stream, write_stream) = UnixStream::pair().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "cannot create KWin screenshot socket: {e}"
        )))
    })?;
    // Capture each monitor at its own native pixel resolution, with its real
    // scale reported back so capture, overlay and pointer dispatch can share
    // one explicit pixel contract.
    let options = HashMap::from([
        ("include-cursor", Variant::from(false)),
        ("native-resolution", Variant::from(true)),
    ]);
    let body = (screen, options, Fd::from(write_stream.as_fd()));
    let reply = connection
        .call_method(
            Some(KWIN_SERVICE),
            KWIN_PATH,
            Some(KWIN_INTERFACE),
            "CaptureScreen",
            &body,
        )
        .await
        .map_err(kwin_call_error)?;
    drop(write_stream);
    let results: HashMap<String, OwnedVariant> = reply.body().deserialize().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "KWin ScreenShot2 returned an invalid reply: {e}"
        )))
    })?;
    let meta = KWinMeta::from_results(&results).map_err(KWinCallError::Failed)?;
    Ok((read_stream, meta))
}

fn capture_runtime() -> Result<tokio::runtime::Runtime, DesktopError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DesktopError::Backend(format!("cannot start Wayland capture runtime: {e}")))
}

/// One native-resolution monitor capture plus the compositor's reported scale.
struct KWinCapture {
    image: RgbaImage,
    scale: f64,
}

type KWinFrames = Result<HashMap<String, KWinCapture>, DesktopError>;

struct KWinRequest {
    screens: Vec<String>,
    deadline: Instant,
    reply: mpsc::SyncSender<KWinFrames>,
}

/// Plasma serializes observations. Keep one runtime and bus for the session,
/// with one pending request at most if a previous caller timed out.
struct KWinWorker {
    requests: Option<tokio::sync::mpsc::Sender<KWinRequest>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl KWinWorker {
    fn start(bus: zbus::connection::Builder<'static>) -> Result<Self, DesktopError> {
        let (requests, mut queue) = tokio::sync::mpsc::channel::<KWinRequest>(1);
        let thread = std::thread::Builder::new()
            .name("kwin-screenshot".into())
            .spawn(move || {
                let result =
                    capture_runtime().and_then(|rt| rt.block_on(Self::run(bus, &mut queue)));
                // Preserve the initial bus error for the monitor probe, which
                // decides whether to try the portal.
                if let Err(error) = result
                    && let Some(request) = queue.blocking_recv()
                {
                    let _ = request.reply.send(Err(error));
                }
            })
            .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture thread: {e}")))?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    async fn run(
        bus: zbus::connection::Builder<'static>,
        queue: &mut tokio::sync::mpsc::Receiver<KWinRequest>,
    ) -> Result<(), DesktopError> {
        let connection = tokio::time::timeout(KWIN_TIMEOUT, bus.build())
            .await
            .map_err(|_| kwin_timeout())?
            .map_err(|error| {
                DesktopError::Unavailable(format!(
                    "KWin ScreenShot2 cannot connect to the session bus: {error}"
                ))
            })?;
        while let Some(request) = queue.recv().await {
            let frames = kwin_capture_screens(&connection, request.screens, request.deadline).await;
            let _ = request.reply.send(frames);
        }
        Ok(())
    }

    fn capture(&self, screens: Vec<String>) -> KWinFrames {
        let deadline = Instant::now() + KWIN_TIMEOUT;
        let (reply, result) = mpsc::sync_channel(1);
        let stopped =
            || DesktopError::Backend("KWin ScreenShot2 worker stopped unexpectedly".into());
        self.requests
            .as_ref()
            .unwrap()
            .try_send(KWinRequest {
                screens,
                deadline,
                reply,
            })
            .map_err(|err| match err {
                tokio::sync::mpsc::error::TrySendError::Full(_) => kwin_timeout(),
                tokio::sync::mpsc::error::TrySendError::Closed(_) => stopped(),
            })?;
        result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => kwin_timeout(),
                mpsc::RecvTimeoutError::Disconnected => stopped(),
            })?
    }
}

impl Drop for KWinWorker {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One deadline covers all native-resolution monitors in the frame.
async fn kwin_capture_screens(
    connection: &zbus::Connection,
    screens: Vec<String>,
    deadline: Instant,
) -> KWinFrames {
    let mut output = HashMap::with_capacity(screens.len());
    for screen in screens {
        if Instant::now() >= deadline {
            return Err(kwin_timeout());
        }
        let call =
            tokio::time::timeout_at(deadline.into(), kwin_call_once(connection, &screen)).await;
        let (stream, meta) = match call {
            Ok(Ok(reply)) => reply,
            Ok(Err(KWinCallError::NotAuthorized(error))) => {
                return Err(kwin_unauthorized_error(&error));
            }
            Ok(Err(KWinCallError::Failed(error))) => return Err(error),
            Err(_) => return Err(kwin_timeout()),
        };
        let data = read_kwin_stream(stream, &meta, deadline)?;
        let image = decode_kwin_frame(meta, data)?;
        output.insert(
            screen,
            KWinCapture {
                image,
                scale: meta.scale,
            },
        );
    }
    Ok(output)
}

fn read_kwin_stream(
    mut stream: UnixStream,
    meta: &KWinMeta,
    deadline: Instant,
) -> Result<Vec<u8>, DesktopError> {
    let layout = meta.layout()?;
    if layout.length > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 image is too large ({} bytes)",
            layout.length
        )));
    }
    let mut data = vec![0u8; layout.length];
    let mut filled = 0;
    while filled < layout.length {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(kwin_timeout());
        }
        stream.set_read_timeout(Some(remaining)).map_err(|e| {
            DesktopError::Backend(format!("cannot set KWin screenshot read timeout: {e}"))
        })?;
        match stream.read(&mut data[filled..]) {
            Ok(0) => {
                return Err(DesktopError::Backend(
                    "KWin ScreenShot2 sent a truncated frame".into(),
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(kwin_timeout());
            }
            Err(error) => {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 frame read failed: {error}"
                )));
            }
        }
    }
    Ok(data)
}

fn unpremultiply(pixel: &mut [u8]) {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        pixel[..3].fill(0);
    } else if alpha != 255 {
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

fn decode_kwin_frame(meta: KWinMeta, mut data: Vec<u8>) -> Result<RgbaImage, DesktopError> {
    let layout = meta.layout()?;
    if data.len() != layout.length {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 frame size does not match {}x{} stride {}",
            meta.width, meta.height, meta.stride
        )));
    }
    if layout.stride != layout.row {
        let mut packed = Vec::with_capacity(layout.row.saturating_mul(layout.height));
        for y in 0..layout.height {
            let start = y * layout.stride;
            packed.extend_from_slice(&data[start..start + layout.row]);
        }
        data = packed;
    }
    match meta.format {
        // QImage::Format_RGB32: B,G,R,0xff
        4 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        // QImage::Format_ARGB32: B,G,R,A
        5 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        // QImage::Format_ARGB32_Premultiplied: B,G,R,A (premultiplied)
        6 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                unpremultiply(pixel);
            }
        }
        // QImage::Format_RGBX8888: R,G,B,X
        16 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        // QImage::Format_RGBA8888: R,G,B,A
        17 => {}
        // QImage::Format_RGBA8888_Premultiplied: R,G,B,A (premultiplied)
        18 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                unpremultiply(pixel);
            }
        }
        format => {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned unsupported QImage format {format}"
            )));
        }
    }
    RgbaImage::from_raw(meta.width, meta.height, data).ok_or_else(|| {
        DesktopError::Backend(format!(
            "KWin ScreenShot2 returned a {}x{} frame with the wrong byte length",
            meta.width, meta.height
        ))
    })
}

fn extent(frame: &RgbaImage) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: frame.width(),
        height: frame.height(),
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let end = |start: i32, len: u32| i64::from(start) + i64::from(len);
    i64::from(a.x) < end(b.x, b.width)
        && i64::from(b.x) < end(a.x, a.width)
        && i64::from(a.y) < end(b.y, b.height)
        && i64::from(b.y) < end(a.y, a.height)
}

fn sum_rects<'a>(rects: impl Iterator<Item = &'a Rect>, what: &str) -> Result<Rect, DesktopError> {
    let mut iter = rects;
    let first = iter
        .next()
        .ok_or_else(|| DesktopError::Unavailable(format!("no {what}")))?;
    if first.width == 0 || first.height == 0 {
        return Err(DesktopError::Backend(format!("empty {what} rectangle")));
    }
    let mut left = i64::from(first.x);
    let mut top = i64::from(first.y);
    let mut right = left + i64::from(first.width);
    let mut bottom = top + i64::from(first.height);
    for rect in iter {
        if rect.width == 0 || rect.height == 0 {
            return Err(DesktopError::Backend(format!("empty {what} rectangle")));
        }
        left = left.min(i64::from(rect.x));
        top = top.min(i64::from(rect.y));
        right = right.max(i64::from(rect.x) + i64::from(rect.width));
        bottom = bottom.max(i64::from(rect.y) + i64::from(rect.height));
    }
    let width = u32::try_from(right - left)
        .map_err(|_| DesktopError::Backend(format!("{what} width overflow")))?;
    let height = u32::try_from(bottom - top)
        .map_err(|_| DesktopError::Backend(format!("{what} height overflow")))?;
    let x = i32::try_from(left).map_err(|_| DesktopError::Backend(format!("{what} x overflow")))?;
    let y = i32::try_from(top).map_err(|_| DesktopError::Backend(format!("{what} y overflow")))?;
    Ok(Rect {
        x,
        y,
        width,
        height,
    })
}

fn monitor_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(monitors.iter().map(|m| &m.info.bounds), "monitor bounds")
}

fn logical_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(
        monitors.iter().map(|m| &m.logical),
        "logical monitor bounds",
    )
}

/// Project signed compositor coordinates onto the common pixel grid. Work
/// outwards from zero so a rounded logical extent cannot move the origin.
fn output_origins(outputs: &[LogicalOutput], peak: f64, vertical: bool) -> Vec<f64> {
    let axis = |i: usize| {
        let o = &outputs[i];
        let Rect {
            x,
            y,
            width,
            height,
        } = o.logical;
        let (start, len, native, cross, span) = if vertical {
            (y, height, o.native.1, x, width)
        } else {
            (x, width, o.native.0, y, height)
        };
        let start = i64::from(start);
        let cross = i64::from(cross);
        (
            start..start + i64::from(len),
            cross..cross + i64::from(span),
            f64::from(native),
        )
    };
    let mut order: Vec<_> = (0..outputs.len()).collect();
    order.sort_by_key(|&i| {
        let start = axis(i).0.start;
        (start >= 0, start.abs())
    });
    let mut origins = vec![0.; outputs.len()];
    for (index, &i) in order.iter().enumerate() {
        let (range, cross, native) = axis(i);
        let backwards = range.start < 0;
        let sign = if backwards { -1. } else { 1. };
        let mut origin = (range.start as f64 * peak).round();
        if backwards && range.end == 0 && outputs[i].scale == peak {
            origin = -native;
        }
        let mut seam: Option<f64> = None;
        let mut limit = f64::NEG_INFINITY;
        for &j in &order[..index] {
            let (other, across, pixels) = axis(j);
            if cross.start >= across.end || across.start >= cross.end {
                continue;
            }
            let (gap, extent, scale) = if backwards {
                (other.start - range.end, native, outputs[i].scale)
            } else {
                (range.start - other.end, pixels, outputs[j].scale)
            };
            if gap < 0 {
                continue;
            }
            // Only a touching output that fills its grid cell anchors a seam.
            // Lower-DPI displays keep their unused space, and even a one-unit
            // compositor gap must leave at least one unaddressable pixel.
            let edge = sign * origins[j] + extent;
            if gap == 0 && scale == peak {
                seam = Some(seam.map_or(edge, |s| s.max(edge)));
            }
            limit = limit.max(edge + f64::from(gap > 0));
        }
        origins[i] = sign * seam.unwrap_or(sign * origin).max(limit);
    }
    origins
}

fn place_monitors(mut facts: Vec<LogicalOutput>) -> Result<Vec<WaylandMonitor>, DesktopError> {
    if facts.is_empty() {
        return Err(DesktopError::Unavailable("no Wayland monitors".into()));
    }
    let mut peak = 0.0_f64;
    for fact in &facts {
        if !fact.scale.is_finite() || fact.scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid scale {}",
                fact.name, fact.scale
            )));
        }
        if fact.logical.width == 0 || fact.logical.height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has an empty logical rectangle",
                fact.name
            )));
        }
        peak = peak.max(fact.scale);
    }
    facts.sort_by(|a, b| {
        (a.logical.x, a.logical.y, &a.name).cmp(&(b.logical.x, b.logical.y, &b.name))
    });
    let xs = output_origins(&facts, peak, false);
    let ys = output_origins(&facts, peak, true);
    let mut monitors = Vec::with_capacity(facts.len());
    for (index, fact) in facts.into_iter().enumerate() {
        let (width, height) = fact.native;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid native size {width}x{height}",
                fact.name
            )));
        }
        let (x, y) = (xs[index], ys[index]);
        if !x.is_finite()
            || !y.is_finite()
            || x < f64::from(i32::MIN)
            || x > f64::from(i32::MAX)
            || y < f64::from(i32::MIN)
            || y > f64::from(i32::MAX)
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} position is outside the desktop",
                fact.name
            )));
        }
        let bounds = Rect {
            x: x as i32,
            y: y as i32,
            width,
            height,
        };
        if bounds.x.checked_add_unsigned(width - 1).is_none()
            || bounds.y.checked_add_unsigned(height - 1).is_none()
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} bounds overflow",
                fact.name
            )));
        }
        monitors.push(WaylandMonitor {
            info: MonitorInfo {
                id: fact.name,
                bounds,
                scale_factor: fact.scale,
                primary: index == 0,
                work_area: None,
            },
            logical: fact.logical,
        });
    }
    Ok(monitors)
}

/// Use the same physical coordinate space for layer-shell and desktop capture.
pub(crate) fn overlay_monitors(
    outputs: &[LogicalOutput],
) -> Result<Vec<MonitorInfo>, DesktopError> {
    Ok(fallback_monitors_from_outputs(outputs)?
        .into_iter()
        .map(|m| m.info)
        .collect())
}

fn fallback_monitors_from_outputs(
    outputs: &[LogicalOutput],
) -> Result<Vec<WaylandMonitor>, DesktopError> {
    place_monitors(outputs.to_vec())
}

fn init_kwin_monitors(
    worker: &KWinWorker,
    outputs: &[LogicalOutput],
) -> Result<Vec<WaylandMonitor>, DesktopError> {
    let by_name = worker.capture(outputs.iter().map(|output| output.name.clone()).collect())?;
    let mut facts = Vec::with_capacity(outputs.len());
    for output in outputs {
        let captured = by_name.get(&output.name).ok_or_else(|| {
            DesktopError::Backend(format!(
                "KWin ScreenShot2 did not return screen {}",
                output.name
            ))
        })?;
        facts.push(LogicalOutput {
            name: output.name.clone(),
            logical: output.logical,
            native: captured.image.dimensions(),
            scale: captured.scale,
        });
    }
    let monitors = place_monitors(facts)?;
    Ok(monitors)
}

fn copy_monitor(canvas: &mut RgbaImage, bounds: Rect, source: &RgbaImage, monitor: Rect) {
    let left = i64::from(bounds.x).max(i64::from(monitor.x));
    let top = i64::from(bounds.y).max(i64::from(monitor.y));
    let right = (i64::from(bounds.x) + i64::from(bounds.width))
        .min(i64::from(monitor.x) + i64::from(monitor.width));
    let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
        .min(i64::from(monitor.y) + i64::from(monitor.height));
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as usize;
    let height = (bottom - top) as usize;
    let src_x = (left - i64::from(monitor.x)) as u32;
    let src_y = (top - i64::from(monitor.y)) as u32;
    let dst_x = (left - i64::from(bounds.x)) as u32;
    let dst_y = (top - i64::from(bounds.y)) as u32;
    let row_bytes = width * 4;
    let src_width = source.width() as usize;
    let dst_width = canvas.width() as usize;
    let source_bytes = source.as_raw();
    let target = canvas.as_mut();
    for row in 0..height {
        let src_start = ((src_y as usize + row) * src_width + src_x as usize) * 4;
        let dst_start = ((dst_y as usize + row) * dst_width + dst_x as usize) * 4;
        target[dst_start..dst_start + row_bytes]
            .copy_from_slice(&source_bytes[src_start..src_start + row_bytes]);
    }
}

fn blank_canvas(bounds: Rect) -> Result<RgbaImage, DesktopError> {
    if bounds.width == 0 || bounds.height == 0 {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let pixels = (bounds.width as usize)
        .checked_mul(bounds.height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| DesktopError::Backend("capture canvas is too large".into()))?;
    if pixels > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "capture canvas is too large ({} bytes)",
            pixels
        )));
    }
    Ok(RgbaImage::from_pixel(
        bounds.width,
        bounds.height,
        image::Rgba([0, 0, 0, 255]),
    ))
}

fn capture_targets(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<Vec<&WaylandMonitor>, DesktopError> {
    if bounds.width == 0
        || bounds.height == 0
        || bounds.x.checked_add_unsigned(bounds.width - 1).is_none()
        || bounds.y.checked_add_unsigned(bounds.height - 1).is_none()
    {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let hit: Vec<&WaylandMonitor> = monitors
        .iter()
        .filter(|monitor| overlaps(monitor.info.bounds, bounds))
        .collect();
    if hit.is_empty() {
        return Err(DesktopError::Backend(
            "capture bounds are outside every monitor".into(),
        ));
    }
    Ok(hit)
}

fn capture_kwin_region(
    worker: &KWinWorker,
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    let captures = worker.capture(hit.iter().map(|monitor| monitor.info.id.clone()).collect())?;
    for monitor in hit {
        let captured = captures.get(&monitor.info.id).ok_or_else(|| {
            DesktopError::Backend(format!(
                "KWin ScreenShot2 did not return screen {}",
                monitor.info.id
            ))
        })?;
        if captured.image.dimensions() != (monitor.info.bounds.width, monitor.info.bounds.height) {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} returned {}x{}, expected {}x{}",
                monitor.info.id,
                captured.image.width(),
                captured.image.height(),
                monitor.info.bounds.width,
                monitor.info.bounds.height
            )));
        }
        if (captured.scale - monitor.info.scale_factor).abs() > 0.02 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} changed scale from {} to {}",
                monitor.info.id, monitor.info.scale_factor, captured.scale
            )));
        }
        copy_monitor(&mut canvas, bounds, &captured.image, monitor.info.bounds);
    }
    Ok(canvas)
}

fn capture_grim_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    capture_grim_with(monitors, bounds, &mut grim_output_frame, &mut grim_frame)
}

fn capture_grim_with(
    monitors: &[WaylandMonitor],
    bounds: Rect,
    per_output: &mut impl FnMut(&MonitorInfo) -> Result<RgbaImage, DesktopError>,
    full_desktop: &mut impl FnMut() -> Result<RgbaImage, DesktopError>,
) -> Result<RgbaImage, DesktopError> {
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    let mut mapped_all = true;
    for monitor in &hit {
        let Ok(shot) = per_output(&monitor.info) else {
            mapped_all = false;
            break;
        };
        if shot.dimensions() != (monitor.info.bounds.width, monitor.info.bounds.height) {
            mapped_all = false;
            break;
        }
        copy_monitor(&mut canvas, bounds, &shot, monitor.info.bounds);
    }
    if mapped_all {
        return Ok(canvas);
    }
    logical_union(monitors)?;
    let frame = full_desktop()?;
    map_spectacle_frame(&frame, monitors, bounds)
}

fn capture_spectacle_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    // Reject invalid regions and empty monitor hits before paying for a
    // multi-second Spectacle subprocess.
    capture_targets(monitors, bounds)?;
    logical_union(monitors)?;
    let frame = spectacle_frame()?;
    map_spectacle_frame(&frame, monitors, bounds)
}

fn map_spectacle_frame(
    frame: &RgbaImage,
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let workspace = logical_union(monitors)?;
    let scale_x = f64::from(frame.width()) / f64::from(workspace.width);
    let scale_y = f64::from(frame.height()) / f64::from(workspace.height);
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || (scale_x - scale_y).abs() > 0.02
    {
        return Err(DesktopError::Backend(format!(
            "spectacle returned {}x{} for logical desktop {}x{}; cannot map it onto the native monitor grid",
            frame.width(),
            frame.height(),
            workspace.width,
            workspace.height
        )));
    }
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    for monitor in hit {
        let crop = workspace
            .project_region(monitor.logical, extent(frame))
            .ok_or_else(|| DesktopError::Backend("unmappable monitor crop".into()))?;
        let left = i64::from(bounds.x).max(i64::from(monitor.info.bounds.x));
        let top = i64::from(bounds.y).max(i64::from(monitor.info.bounds.y));
        let right = (i64::from(bounds.x) + i64::from(bounds.width))
            .min(i64::from(monitor.info.bounds.x) + i64::from(monitor.info.bounds.width));
        let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
            .min(i64::from(monitor.info.bounds.y) + i64::from(monitor.info.bounds.height));
        let frame_stride = frame.width() as usize;
        let canvas_stride = canvas.width() as usize;
        let source = frame.as_raw();
        let target = canvas.as_mut();
        let source_xs: Vec<usize> = (left..right)
            .map(|dx| {
                let monitor_x = (dx - i64::from(monitor.info.bounds.x)) as u64;
                crop.x as usize
                    + (monitor_x * u64::from(crop.width) / u64::from(monitor.info.bounds.width))
                        as usize
            })
            .collect();
        let dst_x0 = (left - i64::from(bounds.x)) as usize;
        for dy in top..bottom {
            let monitor_y = (dy - i64::from(monitor.info.bounds.y)) as u64;
            let source_y = crop.y as usize
                + (monitor_y * u64::from(crop.height) / u64::from(monitor.info.bounds.height))
                    as usize;
            let source_row = source_y * frame_stride * 4;
            let dst_row = ((dy - i64::from(bounds.y)) as usize * canvas_stride + dst_x0) * 4;
            for (offset, source_x) in source_xs.iter().enumerate() {
                let src = source_row + source_x * 4;
                let dst = dst_row + offset * 4;
                target[dst..dst + 4].copy_from_slice(&source[src..src + 4]);
            }
        }
    }
    Ok(canvas)
}

fn unavailable() -> DesktopError {
    DesktopError::Unavailable(
        "Wayland input is disabled or unavailable (set DESKDIVE_WAYLAND_INPUT=1 with virtual pointer/keyboard protocols and /dev/input access)".into(),
    )
}

fn kwin_error_is_unavailable(error: &DesktopError) -> bool {
    matches!(error, DesktopError::Unavailable(_))
}

impl Plasma {
    fn refresh(&mut self) -> Result<(), DesktopError> {
        let outputs = self.watcher.snapshot()?;
        if self.outputs != outputs {
            // ScreenShot2 reports the exact scale. Recalibrate only on a
            // topology change, never once per observation on a stable layout.
            let monitors = match &self.source {
                OutputCapture::KWin(worker) => init_kwin_monitors(worker, &outputs)?,
                _ => fallback_monitors_from_outputs(&outputs)?,
            };
            self.monitors = monitors;
            self.outputs = outputs;
        }
        Ok(())
    }

    fn capture(&mut self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let result = match &self.source {
            OutputCapture::Spectacle => return capture_spectacle_region(&self.monitors, bounds),
            OutputCapture::Grim => capture_grim_region(&self.monitors, bounds),
            OutputCapture::KWin(worker) => capture_kwin_region(worker, &self.monitors, bounds),
        };
        match result {
            Ok(image) => Ok(image),
            Err(primary)
                if matches!(self.source, OutputCapture::KWin(_))
                    && kwin_error_is_unavailable(&primary) =>
            {
                let image = capture_spectacle_region(&self.monitors, bounds).map_err(|e| {
                    DesktopError::Unavailable(format!(
                        "{primary}; spectacle fallback also failed: {e}"
                    ))
                })?;
                tracing::warn!(
                    "KWin ScreenShot2 capture failed ({primary}); falling back to spectacle"
                );
                self.source = OutputCapture::Spectacle;
                Ok(image)
            }
            Err(error) => {
                // Native geometry may change before wl_output catches up.
                // Reject this frame and probe again on the next observation.
                self.outputs.clear();
                Err(error)
            }
        }
    }
}

/// A failed connection is distinct from a compositor without layer-shell.
pub fn has_layer_shell() -> Option<bool> {
    crate::overlay::wayland::has_layer_shell()
}

impl WaylandDesktop {
    /// Only warn in diagnostics. A genuinely black screen is a valid frame.
    pub fn blank_capture_diagnostic(frame: &RgbaImage) -> Option<&'static str> {
        frame.pixels().all(|p| p[0] | p[1] | p[2] == 0).then_some(
            "Check the selected monitor and retry with visible content. For ScreenCast, approve monitor sharing in the desktop portal."
        )
    }

    pub fn new() -> Result<Self, DesktopError> {
        Self::with_settings(&Default::default())
    }

    pub fn with_settings(settings: &crate::config::ControlSettings) -> Result<Self, DesktopError> {
        let tool = CaptureTool::detect();
        let driver = if matches!(tool, CaptureTool::KWin | CaptureTool::Portal) {
            Arc::default()
        } else {
            let driver = CaptureDriver::open(tool, settings.wayland_restore_token)?;
            Arc::new(tokio::sync::OnceCell::new_with(Some(driver)))
        };
        Ok(Self {
            monitor: settings.wayland_monitor,
            restore_token: settings.wayland_restore_token,
            tool,
            driver,
        })
    }

    /// The opened driver, when it can inject input (`DESKDIVE_WAYLAND_INPUT=1`).
    /// Without it the backend stays capture-only, as before the opt-in.
    fn input_driver(&self) -> Option<&CaptureDriver> {
        self.driver.get().filter(|driver| driver.input.is_some())
    }

    // Driver::monitors is shared by observation and input validation. Open
    // only for an actual frame request, before resolving the selected source.
    async fn for_capture(&self, request: &CaptureRequest) -> Result<&CaptureDriver, DesktopError> {
        if let Some((w, h)) = request.max_size
            && (w == 0 || h == 0)
        {
            return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
        }
        let tool = self.tool;
        let restore_token = self.restore_token;
        self.driver
            .get_or_try_init(|| async move {
                tokio::task::spawn_blocking(move || CaptureDriver::open(tool, restore_token))
                    .await
                    .map_err(|e| DesktopError::Backend(e.to_string()))?
            })
            .await
    }
}

impl DesktopBackend for WaylandDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move { self.for_capture(&request).await?.observe(request).await })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            self.for_capture(&request)
                .await?
                .observe_passive(request)
                .await
        })
    }

    fn capture_backend(&self) -> Option<&'static str> {
        match self.driver.get() {
            Some(driver) => Driver::capture_backend(driver),
            None => Some(self.tool.name()),
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.input_driver().map_or_else(capture_only, Driver::caps)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        match self.input_driver() {
            Some(driver) => DesktopBackend::apply(driver, observation_id, primitive, token),
            None => Box::pin(async { Err(unavailable()) }),
        }
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: crate::control::ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        match self.input_driver() {
            Some(driver) => {
                DesktopBackend::apply_paced(driver, observation_id, primitive, pacing, token)
            }
            None => Box::pin(async { Err(unavailable()) }),
        }
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        // One physical monitor only: the input opt-in brings its own.
        if let Some(driver) = self.input_driver() {
            return DesktopBackend::events(driver);
        }
        if self.monitor {
            return physical::WAYLAND_MONITOR.sync_scope(self.monitor, physical::events);
        }
        Box::pin(futures::stream::pending())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        match self.input_driver() {
            Some(driver) => DesktopBackend::release_all_inputs(driver),
            None => Box::pin(async { Ok(()) }),
        }
    }
}

fn capture_only() -> Capabilities {
    Capabilities {
        capture: true,
        ..Capabilities::default()
    }
}

impl CaptureDriver {
    fn open(tool: CaptureTool, restore_token: bool) -> Result<Self, DesktopError> {
        let session = match tool {
            CaptureTool::KWin => Self::new_kwin(restore_token)?,
            CaptureTool::Portal => CaptureSession::Portal(portal::Session::open(restore_token)?),
            _ => Self::new_grim()?,
        };
        let opt_in = input::enabled();
        let input = if opt_in {
            match input::WaylandInput::connect() {
                Ok(input) => Some(Arc::new(Mutex::new(input))),
                Err(error) => {
                    tracing::warn!("Wayland input opt-in unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        let monitoring = opt_in && evdev::probe();
        if opt_in && !monitoring {
            tracing::warn!(
                "Wayland physical input monitor unavailable; desktop actions stay fail-closed"
            );
        }
        let capabilities = Capabilities {
            capture: true,
            capture_exclusion: false,
            input_injection: input.is_some(),
            physical_input_monitoring: monitoring,
            keyboard_confirmation: false,
            intervention: monitoring.then_some(InterventionCapability {
                source: InterventionSource::Evdev,
                relinquishment_bound: Duration::from_millis(100),
            }),
        };
        Ok(Self {
            core: Arc::default(),
            capture: Arc::new(Mutex::new(session)),
            input,
            capabilities,
        })
    }

    fn input_layout(&self) -> Result<Vec<(Rect, Rect)>, DesktopError> {
        let mut capture = self.capture.lock().unwrap();
        match &mut *capture {
            CaptureSession::Plasma(session) => {
                session.refresh()?;
                Ok(session
                    .monitors
                    .iter()
                    .map(|monitor| (monitor.info.bounds, monitor.logical))
                    .collect())
            }
            CaptureSession::Hyprland(monitors) => Ok(monitors
                .iter()
                .map(|monitor| (monitor.info.bounds, monitor.logical))
                .collect()),
            CaptureSession::Single { bounds, .. } => Ok(vec![(
                *bounds,
                Rect {
                    x: 0,
                    y: 0,
                    width: bounds.width,
                    height: bounds.height,
                },
            )]),
            CaptureSession::Portal(session) => {
                let monitor = session.monitor()?;
                Ok(vec![(
                    monitor.bounds,
                    Rect {
                        x: 0,
                        y: 0,
                        width: monitor.bounds.width,
                        height: monitor.bounds.height,
                    },
                )])
            }
        }
    }

    fn new_grim() -> Result<CaptureSession, DesktopError> {
        // Prefer the compositor's xdg-output sizes, shared with layer-shell.
        // hyprctl prints scale with limited precision.
        if let Ok(mut watcher) = kwin::OutputWatcher::connect()
            && let Ok(outputs) = watcher.snapshot()
            && let Ok(monitors) = fallback_monitors_from_outputs(&outputs)
        {
            return Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::Grim,
            })));
        }
        if hyprland::detected()
            && let Some(monitors) = hyprland::monitors()
        {
            return Ok(CaptureSession::Hyprland(monitors));
        }
        Ok(CaptureSession::Single {
            tool: CaptureTool::Grim,
            bounds: extent(&grim_frame()?),
        })
    }

    fn new_kwin(restore_token: bool) -> Result<CaptureSession, DesktopError> {
        let discovery = kwin::OutputWatcher::connect().and_then(|mut watcher| {
            let outputs = watcher.snapshot()?;
            Ok((watcher, outputs))
        });
        let (watcher, outputs) = match discovery {
            Ok(found) => found,
            Err(error) if kwin_error_is_unavailable(&error) => {
                return Self::kwin_fallback(restore_token, error, None);
            }
            Err(error) => return Err(error),
        };
        let worker = KWinWorker::start(zbus::connection::Builder::session())?;
        match init_kwin_monitors(&worker, &outputs) {
            Ok(monitors) => Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::KWin(worker),
            }))),
            Err(error) if kwin_error_is_unavailable(&error) => {
                drop(worker);
                Self::kwin_fallback(restore_token, error, Some((watcher, outputs)))
            }
            Err(error) => Err(error),
        }
    }

    fn kwin_fallback(
        restore_token: bool,
        primary: DesktopError,
        discovery: Option<(kwin::OutputWatcher, Vec<LogicalOutput>)>,
    ) -> Result<CaptureSession, DesktopError> {
        // Once the user is asked to choose a source, never silently capture
        // the whole desktop on denial, cancellation or a broken stream.
        match portal::Session::open(restore_token) {
            Ok(session) => return Ok(CaptureSession::Portal(session)),
            Err(DesktopError::Unavailable(reason)) => {
                tracing::warn!(
                    "KWin unavailable ({primary}), portal unavailable ({reason}); trying Spectacle"
                );
            }
            Err(error) => return Err(error),
        }
        let failed = |error| {
            DesktopError::Unavailable(format!(
                "{primary}; spectacle fallback also failed: {error}"
            ))
        };
        let tool = CaptureTool::Spectacle;
        if let Some((watcher, outputs)) = discovery {
            let monitors = fallback_monitors_from_outputs(&outputs)?;
            capture_spectacle_region(&monitors, monitor_union(&monitors)?).map_err(failed)?;
            Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::Spectacle,
            })))
        } else {
            Ok(CaptureSession::Single {
                tool,
                bounds: extent(&spectacle_frame().map_err(failed)?),
            })
        }
    }
}

impl Driver for CaptureDriver {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn capture_backend(&self) -> Option<&'static str> {
        let tool = match &*self.capture.lock().unwrap() {
            CaptureSession::Single { tool, .. } => *tool,
            CaptureSession::Hyprland(_) => CaptureTool::Grim,
            CaptureSession::Plasma(session) => match session.source {
                OutputCapture::Grim => CaptureTool::Grim,
                OutputCapture::KWin(_) => CaptureTool::KWin,
                OutputCapture::Spectacle => CaptureTool::Spectacle,
            },
            CaptureSession::Portal(_) => CaptureTool::Portal,
        };
        Some(tool.name())
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        match &mut *self.capture.lock().unwrap() {
            CaptureSession::Single { bounds, .. } => Ok(vec![MonitorInfo {
                id: "wayland".into(),
                bounds: *bounds,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }]),
            CaptureSession::Portal(session) => Ok(vec![session.monitor()?]),
            CaptureSession::Hyprland(monitors) => {
                *monitors = hyprland::monitors().ok_or_else(|| {
                    DesktopError::Unavailable("Hyprland output geometry unavailable".into())
                })?;
                Ok(monitors.iter().map(|m| m.info.clone()).collect())
            }
            CaptureSession::Plasma(session) => {
                session.refresh()?;
                Ok(session.monitors.iter().map(|m| m.info.clone()).collect())
            }
        }
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        match &mut *self.capture.lock().unwrap() {
            CaptureSession::Single {
                tool,
                bounds: current,
            } => {
                let image = if *tool == CaptureTool::Spectacle {
                    spectacle_frame()?
                } else {
                    grim_frame()?
                };
                *current = extent(&image);
                Ok(image)
            }
            CaptureSession::Portal(session) => session.frame(),
            CaptureSession::Hyprland(monitors) => capture_grim_region(monitors, bounds),
            CaptureSession::Plasma(session) => session.capture(bounds),
        }
    }

    fn focused_monitor(&self) -> Result<String, DesktopError> {
        hyprland::detected()
            .then(hyprland::focused_monitor)
            .flatten()
            .ok_or_else(|| DesktopError::Unavailable("focused Hyprland monitor unavailable".into()))
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        // Hyprland reads focus from hyprctl, niri from its IPC. Other
        // compositors keep the honest None.
        if !hyprland::detected() {
            return Ok(super::niri::focused_window());
        }
        let session = self.capture.lock().unwrap();
        let monitors = match &*session {
            CaptureSession::Hyprland(monitors) => monitors.as_slice(),
            CaptureSession::Plasma(session) if matches!(session.source, OutputCapture::Grim) => {
                &session.monitors
            }
            CaptureSession::Single {
                tool: CaptureTool::Grim,
                ..
            } => &[],
            _ => return Ok(None),
        };
        Ok(hyprland::active_window(monitors))
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        Ok(self
            .input
            .as_ref()
            .and_then(|input| input.lock().unwrap().pointer_state()))
    }
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let Some(input) = &self.input else {
            return Err(unavailable());
        };
        let monitors = self.input_layout()?;
        let (nx, ny) = input::normalized_layout_point(&monitors, x, y)?;
        input.lock().unwrap().move_absolute(nx, ny, (x, y))
    }
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        let Some(input) = &self.input else {
            return Err(unavailable());
        };
        input.lock().unwrap().button(button, pressed)
    }
    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let Some(input) = &self.input else {
            return Err(unavailable());
        };
        input.lock().unwrap().wheel(delta)
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let Some(input) = &self.input else {
            return Err(unavailable());
        };
        input.lock().unwrap().key(key, pressed)
    }
    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        let Some(input) = &self.input else {
            return Err(unavailable());
        };
        input::type_text(input, text).await
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        if self.capabilities.physical_input_monitoring {
            evdev::subscribe()
        } else {
            // No physical input monitoring is claimed, so there is nothing to report.
            // An error here would end the whole session, including observation.
            Box::pin(futures::stream::pending())
        }
    }
    fn caps(&self) -> Capabilities {
        self.capabilities
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use futures::{FutureExt, StreamExt};

    use super::*;

    /// Built directly, so no capture helper or compositor is needed.
    fn desktop() -> CaptureDriver {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        CaptureDriver {
            core: Arc::default(),
            capture: Arc::new(Mutex::new(CaptureSession::Single {
                tool: CaptureTool::Grim,
                bounds,
            })),
            input: None,
            capabilities: Capabilities {
                capture: true,
                ..Capabilities::default()
            },
        }
    }

    #[test]
    fn gnome_sessions_use_the_portal_unless_nested_in_wlroots() {
        for current in ["GNOME", "ubuntu:GNOME", "GNOME-Classic"] {
            assert_eq!(
                CaptureTool::from_session(Some(current), None, Some("true")),
                CaptureTool::Portal
            );
            assert_eq!(
                CaptureTool::detect_from(Some(current), None, None, Some("nested"), None),
                CaptureTool::Grim
            );
        }
        assert_eq!(
            CaptureTool::from_session(None, Some("gnome"), None),
            CaptureTool::Portal
        );
    }

    #[test]
    fn kde_sessions_use_kwin_and_wlroots_uses_grim() {
        use CaptureTool::{Grim, KWin};
        for (current, session, full) in [
            (Some("KDE"), None, None),
            (Some("KDE:GNOME"), None, None),
            (Some("KDE"), Some("gnome"), Some("false")),
            (Some("plasma"), None, None),
            (None, Some("plasma"), None),
            (
                None,
                Some("/usr/share/wayland-sessions/plasma.desktop"),
                None,
            ),
            (None, None, Some("true")),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                KWin,
                "{current:?}/{session:?}/{full:?}"
            );
        }
        for (current, session, full) in [
            (Some("Hyprland"), None, None),
            (Some("sway"), None, None),
            (Some("sway"), Some("plasma"), Some("true")),
            (None, None, None),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                Grim,
                "{current:?}/{session:?}/{full:?}"
            );
        }
    }

    #[test]
    fn a_spectacle_scratch_directory_is_private_and_removed_on_drop() {
        let shot = TempShot::new().unwrap();
        let dir = shot.dir.clone();
        let config = shot.config.clone();
        let path = shot.path().to_owned();
        assert!(dir.is_dir());
        assert!(config.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::write(&path, b"not really a png").unwrap();
        let command = spectacle_command(&shot);
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "XDG_CONFIG_HOME"
                    && value == Some(config.as_os_str()))
        );
        drop(shot);
        assert!(!path.exists());
        assert!(!config.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn grim_per_output_matches_overlay_monitor_coordinates() {
        let outputs = vec![
            LogicalOutput {
                name: "DP-1".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (1920, 1080),
                scale: 1.0,
            },
            LogicalOutput {
                name: "DP-2".into(),
                logical: Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (3840, 2160),
                scale: 2.0,
            },
        ];
        let monitors = fallback_monitors_from_outputs(&outputs).unwrap();
        let overlay = overlay_monitors(&outputs).unwrap();
        assert_eq!(
            monitors.iter().map(|m| m.info.clone()).collect::<Vec<_>>(),
            overlay
        );
        assert_eq!(
            overlay[0].bounds,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            overlay[1].bounds,
            Rect {
                x: 3840,
                y: 0,
                width: 3840,
                height: 2160
            }
        );
        let union = monitor_union(&monitors).unwrap();
        let shot = capture_grim_with(
            &monitors,
            union,
            &mut |output| {
                Ok(match output.id.as_str() {
                    "DP-1" => RgbaImage::from_pixel(1920, 1080, image::Rgba([10, 20, 30, 255])),
                    "DP-2" => RgbaImage::from_pixel(3840, 2160, image::Rgba([40, 50, 60, 255])),
                    _ => unreachable!(),
                })
            },
            &mut || unreachable!("per-output path should avoid full-desktop rescale"),
        )
        .unwrap();
        assert_eq!(shot.dimensions(), (7680, 2160));
        assert_eq!(shot.get_pixel(100, 100).0, [10, 20, 30, 255]);
        assert_eq!(shot.get_pixel(3840 + 100, 100).0, [40, 50, 60, 255]);
    }

    #[test]
    fn a_failing_grim_explains_when_the_compositor_lacks_wlr_screencopy() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .status()
            .unwrap();
        let error = grim_exit_error(
            &status,
            b"compositor doesn't support wlr-screencopy-unstable-v1\n",
        );
        let message = error.to_string();
        assert!(
            message.contains("wlr-screencopy") && message.contains("wlroots"),
            "{message}"
        );
    }

    fn kwin_results(pairs: &[(&str, Variant<'_>)]) -> HashMap<String, OwnedVariant> {
        pairs
            .iter()
            .map(|(key, value)| {
                (
                    (*key).to_owned(),
                    OwnedVariant::try_from(value.try_clone().unwrap()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn kwin_worker_reports_an_unavailable_bus_to_the_monitor_probe() {
        let worker =
            KWinWorker::start(zbus::connection::Builder::address("unix:path=/dev/null")).unwrap();
        assert!(matches!(
            worker.capture(vec!["DP-1".into()]),
            Err(DesktopError::Unavailable(e)) if e.contains("cannot connect to the session bus")
        ));
    }

    #[cfg(feature = "tray")] // zbus/service
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kwin_reuses_one_bus_connection_for_fresh_frames() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use zbus::connection::Builder;

        struct Screenshot(Arc<Mutex<Vec<String>>>);

        #[zbus::interface(name = "org.kde.KWin.ScreenShot2")]
        impl Screenshot {
            fn capture_screen(
                &self,
                screen: &str,
                options: HashMap<String, OwnedVariant>,
                fd: Fd<'_>,
                #[zbus(header)] header: zbus::message::Header<'_>,
            ) -> HashMap<String, OwnedVariant> {
                assert_eq!(screen, "DP-1");
                assert!(bool::try_from(&options["native-resolution"]).unwrap());
                assert!(!bool::try_from(&options["include-cursor"]).unwrap());
                let mut senders = self.0.lock().unwrap();
                senders.push(header.sender().unwrap().to_string());
                let n = senders.len() as u8;
                let mut socket = UnixStream::from(fd.as_fd().try_clone_to_owned().unwrap());
                socket.write_all(&[n, 20, 30, 255].repeat(4)).unwrap();
                kwin_results(&[
                    ("format", Variant::from(17u32)),
                    ("width", Variant::from(2u32)),
                    ("height", Variant::from(2u32)),
                    ("stride", Variant::from(8u32)),
                    ("scale", Variant::from(if n == 4 { 1.5 } else { 2.0 })),
                ])
            }
        }

        let mut daemon = match tokio::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            child => child.unwrap(),
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();
        let senders = Arc::new(Mutex::new(Vec::new()));
        let _service = Builder::address(address.trim())
            .serve_at(KWIN_PATH, Screenshot(senders.clone()))
            .name(KWIN_SERVICE)
            .build()
            .await
            .unwrap();
        let worker = KWinWorker::start(Builder::address(address.trim())).unwrap();
        let output = LogicalOutput {
            name: "DP-1".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            native: (2, 2),
            scale: 2.0,
        };
        let monitors = init_kwin_monitors(&worker, &[output]).unwrap();
        let bounds = monitors[0].info.bounds;
        for n in 2..=3 {
            let image = capture_kwin_region(&worker, &monitors, bounds).unwrap();
            assert_eq!(image.get_pixel(0, 0).0, [n, 20, 30, 255]);
        }
        assert!(matches!(
            capture_kwin_region(&worker, &monitors, bounds),
            Err(DesktopError::Backend(e)) if e.contains("changed scale")
        ));
        drop(worker);
        daemon.kill().await.unwrap();
        let senders = senders.lock().unwrap();
        assert_eq!(*senders, vec![senders[0].clone(); 4]);
    }

    #[test]
    fn kwin_meta_requires_a_valid_scale_and_reads_the_screen_reply() {
        let results = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1440u32)),
            ("height", Variant::from(2560u32)),
            ("stride", Variant::from(5760u32)),
            ("scale", Variant::from(1.2f64)),
        ]);
        let meta = KWinMeta::from_results(&results).unwrap();
        assert_eq!((meta.width, meta.height, meta.stride), (1440, 2560, 5760));
        assert!((meta.scale - 1.2).abs() < f64::EPSILON);

        let missing_scale = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1u32)),
            ("height", Variant::from(1u32)),
            ("stride", Variant::from(4u32)),
        ]);
        assert!(KWinMeta::from_results(&missing_scale).is_err());

        let bad_scale = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1u32)),
            ("height", Variant::from(1u32)),
            ("stride", Variant::from(4u32)),
            ("scale", Variant::from(0.0f64)),
        ]);
        assert!(KWinMeta::from_results(&bad_scale).is_err());

        let png = kwin_results(&[("type", Variant::from("png"))]);
        assert!(KWinMeta::from_results(&png).is_err());
    }

    #[test]
    fn the_kwin_stream_reader_handles_split_writes_truncation_and_timeout() {
        let meta = KWinMeta {
            format: 16,
            width: 2,
            height: 1,
            stride: 8,
            scale: 1.0,
        };
        let (read, mut write) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            write.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        });
        let data = read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap();
        writer.join().unwrap();
        assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let (read, mut write) = UnixStream::pair().unwrap();
        write.write_all(&[1, 2, 3]).unwrap();
        drop(write);
        let error =
            read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("truncated"), "{message}");

        let (read, _write) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let error =
            read_kwin_stream(read, &meta, Instant::now() + Duration::from_millis(150)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        let message = error.to_string();
        assert!(message.contains("did not answer"), "{message}");
    }

    #[test]
    fn kwin_raw_frames_convert_common_qimage_formats_and_stride() {
        let pixel = |format: u32, bytes: [u8; 4]| -> RgbaImage {
            let meta = KWinMeta {
                format,
                width: 2,
                height: 1,
                stride: 12,
                scale: 1.0,
            };
            // Two pixels per row, with four bytes of row padding.
            let data = vec![
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[0], bytes[1], bytes[2], bytes[3], 0,
                0, 0, 0,
            ];
            decode_kwin_frame(meta, data).unwrap()
        };
        // Format 4 (RGB32): B,G,R,X -> R,G,B,255.
        assert_eq!(pixel(4, [1, 2, 3, 0])[(0, 0)], image::Rgba([3, 2, 1, 255]));
        // Format 5 (ARGB32): B,G,R,A -> R,G,B,A.
        assert_eq!(pixel(5, [1, 2, 3, 4])[(0, 0)], image::Rgba([3, 2, 1, 4]));
        // Format 6 (ARGB32_Premultiplied): B,G,R,A -> unpremultiplied RGBA.
        assert_eq!(
            pixel(6, [128, 64, 32, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        // Format 16 (RGBX8888): R,G,B,X -> R,G,B,255.
        assert_eq!(pixel(16, [1, 2, 3, 0])[(0, 0)], image::Rgba([1, 2, 3, 255]));
        // Format 17 (RGBA8888): already RGBA.
        assert_eq!(pixel(17, [1, 2, 3, 4])[(0, 0)], image::Rgba([1, 2, 3, 4]));
        // Format 18 (RGBA8888_Premultiplied): unpremultiplied in place.
        assert_eq!(
            pixel(18, [32, 64, 128, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        let meta = KWinMeta {
            format: 99,
            width: 1,
            height: 1,
            stride: 4,
            scale: 1.0,
        };
        assert!(decode_kwin_frame(meta, vec![0; 4]).is_err());
    }

    #[test]
    fn kwin_raw_frames_skip_padding_rows_and_unpremultiply() {
        let meta = KWinMeta {
            format: 16,
            width: 2,
            height: 2,
            stride: 12,
            scale: 1.0,
        };
        let data = vec![
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, 70, 80, 90, 0, 11, 22, 33, 0, 88, 88, 88,
            88,
        ];
        let image = decode_kwin_frame(meta, data).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([10, 20, 30, 255]));
        assert_eq!(image[(1, 0)], image::Rgba([40, 50, 60, 255]));
        assert_eq!(image[(0, 1)], image::Rgba([70, 80, 90, 255]));
        assert_eq!(image[(1, 1)], image::Rgba([11, 22, 33, 255]));

        // RGBA8888_Premultiplied with alpha 0, partial alpha, and an
        // out-of-range premultiplied channel that must clamp to 255.
        let meta = KWinMeta {
            format: 18,
            width: 3,
            height: 1,
            stride: 12,
            scale: 1.0,
        };
        let image = decode_kwin_frame(meta, vec![0, 0, 0, 0, 128, 64, 32, 128, 200, 200, 200, 100])
            .unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([0, 0, 0, 0]));
        assert_eq!(image[(1, 0)], image::Rgba([255, 128, 64, 128]));
        assert_eq!(image[(2, 0)], image::Rgba([255, 255, 255, 100]));

        // ARGB32_Premultiplied: B,G,R,A bytes are swapped before un-premultiplying.
        let meta = KWinMeta {
            format: 6,
            width: 1,
            height: 1,
            stride: 4,
            scale: 1.0,
        };
        let image = decode_kwin_frame(meta, vec![128, 64, 32, 128]).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([64, 128, 255, 128]));
    }

    #[test]
    fn an_observation_only_session_reports_no_input_events_instead_of_failing() {
        // The control owner ends the session on any error from this stream.
        assert!(desktop().input_events().next().now_or_never().is_none());
    }

    #[test]
    fn a_command_that_never_answers_is_stopped_instead_of_waited_out() {
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        let started = Instant::now();
        let error = output_within(&mut command, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Children of this process that are dead but not yet waited for.
    fn zombie_children() -> usize {
        let me = std::process::id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
            .filter(|stat| {
                // Format: "pid (name) state ppid ...". The name may contain
                // spaces, so split after its closing parenthesis.
                let mut rest = stat.rsplit_once(')').unwrap().1.split_whitespace();
                let (state, ppid) = (rest.next(), rest.next());
                state == Some("Z") && ppid == Some(me.as_str())
            })
            .count()
    }

    #[test]
    fn a_timed_out_child_is_killed_and_reaped() {
        let mut command = std::process::Command::new("sleep");
        command.arg("61.375");
        let _ = output_within(&mut command, Duration::from_millis(200));
        // Other tests briefly leave zombies before they reap them. Only one
        // that never goes away is a leak.
        let deadline = Instant::now() + Duration::from_secs(3);
        while zombie_children() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(zombie_children(), 0, "the timed-out child must be reaped");
    }

    #[test]
    fn a_finished_command_returns_all_of_its_output() {
        // Larger than a pipe buffer (64 KiB), so undrained pipes would deadlock.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]);
        let output = output_within(&mut command, Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"oops\n");
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_missing_command_is_reported_as_not_found() {
        let mut command = std::process::Command::new("deskdive-no-such-tool");
        let error = output_within(&mut command, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn native_monitors_keep_their_pixels_and_never_overlap() {
        let logical = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let monitors = place_monitors(vec![
            LogicalOutput {
                name: "left".into(),
                logical: logical(0, 0, 3840, 1600),
                native: (3840, 1600),
                scale: 1.0,
            },
            LogicalOutput {
                name: "right".into(),
                logical: logical(3840, 0, 1200, 2133),
                native: (1440, 2560),
                scale: 1.2,
            },
            LogicalOutput {
                name: "bottom".into(),
                logical: logical(1434, 1600, 1600, 900),
                native: (1600, 900),
                scale: 1.0,
            },
        ])
        .unwrap();
        let find = |id: &str| monitors.iter().find(|m| m.info.id == id).unwrap();
        let left = find("left");
        let right = find("right");
        let bottom = find("bottom");
        assert_eq!(left.info.bounds, logical(0, 0, 3840, 1600));
        assert_eq!(right.info.bounds, logical(4608, 0, 1440, 2560));
        assert_eq!(bottom.info.bounds, logical(1721, 1920, 1600, 900));
        assert_eq!(right.info.scale_factor, 1.2);
        assert!(left.info.primary && !right.info.primary);
        for (i, a) in monitors.iter().enumerate() {
            for b in &monitors[i + 1..] {
                assert!(
                    !overlaps(a.info.bounds, b.info.bounds),
                    "{} overlaps {}",
                    a.info.id,
                    b.info.id
                );
            }
        }
        assert_eq!(monitor_union(&monitors).unwrap(), logical(0, 0, 6048, 2820));
        assert_eq!(logical_union(&monitors).unwrap(), logical(0, 0, 5040, 2500));
    }

    #[test]
    fn fractional_scaled_neighbours_do_not_overlap_by_a_pixel() {
        let monitors = place_monitors(vec![
            LogicalOutput {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 1371,
                    height: 771,
                },
                native: (1920, 1080),
                scale: 1.4,
            },
            LogicalOutput {
                name: "right".into(),
                logical: Rect {
                    x: 1371,
                    y: 0,
                    width: 1371,
                    height: 771,
                },
                native: (1920, 1080),
                scale: 1.4,
            },
        ])
        .unwrap();
        assert_eq!(monitors[0].info.bounds.width, 1920);
        assert!(monitors[1].info.bounds.x >= 1920, "{monitors:?}");
        assert!(!overlaps(monitors[0].info.bounds, monitors[1].info.bounds));
    }

    #[test]
    fn spectacle_capture_is_remapped_onto_the_native_monitor_grid() {
        let monitors = place_monitors(vec![
            LogicalOutput {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2,
                },
                native: (4, 2),
                scale: 1.0,
            },
            LogicalOutput {
                name: "right".into(),
                logical: Rect {
                    x: 4,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                native: (3, 3),
                scale: 1.5,
            },
        ])
        .unwrap();
        let mut spectacled = RgbaImage::from_pixel(12, 4, image::Rgba([200, 200, 200, 255]));
        for y in 0..4 {
            for x in 0..12 {
                let color = if x < 8 {
                    [10, 20, 30, 255]
                } else {
                    [40, 50, 60, 255]
                };
                spectacled.put_pixel(x, y, image::Rgba(color));
            }
        }
        let bounds = monitor_union(&monitors).unwrap();
        let mapped = map_spectacle_frame(&spectacled, &monitors, bounds).unwrap();
        assert_eq!(mapped.dimensions(), (9, 3));
        assert_eq!(mapped.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(mapped.get_pixel(3, 1), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(mapped.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(mapped.get_pixel(0, 2), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(mapped.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
        assert_eq!(mapped.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
    }

    #[test]
    fn fractional_desktop_crop_does_not_borrow_a_neighbours_pixel() {
        // A uniform 1.5x screenshot divides at 0, 2, 3 and 6. The middle
        // output has two native pixels but only one source pixel per row.
        let monitors = place_monitors(
            [(-1, 1, 2), (0, 1, 2), (1, 2, 3)]
                .into_iter()
                .map(|(x, width, pixels)| LogicalOutput {
                    name: format!("output-{x}"),
                    logical: Rect {
                        x,
                        y: 0,
                        width,
                        height: 2,
                    },
                    native: (pixels, 3),
                    scale: 1.5,
                })
                .collect(),
        )
        .unwrap();
        let shot = RgbaImage::from_fn(6, 3, |x, _| image::Rgba([x as u8, 0, 0, 255]));
        let middle = map_spectacle_frame(&shot, &monitors, monitors[1].info.bounds).unwrap();
        assert_eq!(middle.dimensions(), (2, 3));
        assert!(middle.pixels().all(|pixel| pixel[0] == 2));
    }

    #[test]
    fn composing_monitors_fills_gaps_black_and_places_each_native_image() {
        let monitors = place_monitors(vec![
            LogicalOutput {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2,
                },
                native: (4, 2),
                scale: 1.0,
            },
            LogicalOutput {
                name: "right".into(),
                logical: Rect {
                    x: 4,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                native: (3, 3),
                scale: 1.5,
            },
        ])
        .unwrap();
        let left = RgbaImage::from_pixel(4, 2, image::Rgba([10, 20, 30, 255]));
        let right = RgbaImage::from_pixel(3, 3, image::Rgba([40, 50, 60, 255]));
        assert_eq!(monitors[0].info.bounds.width, 4);
        assert_eq!(monitors[1].info.bounds.x, 6);
        let mut canvas = blank_canvas(Rect {
            x: 0,
            y: 0,
            width: 9,
            height: 3,
        })
        .unwrap();
        copy_monitor(
            &mut canvas,
            Rect {
                x: 0,
                y: 0,
                width: 9,
                height: 3,
            },
            &left,
            monitors[0].info.bounds,
        );
        copy_monitor(
            &mut canvas,
            Rect {
                x: 0,
                y: 0,
                width: 9,
                height: 3,
            },
            &right,
            monitors[1].info.bounds,
        );
        assert_eq!(canvas.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(canvas.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(canvas.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
        assert_eq!(canvas.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
    }

    #[test]
    fn spectacle_rejects_invalid_bounds_before_spawning_a_capture() {
        let monitors = vec![WaylandMonitor {
            info: MonitorInfo {
                id: "wayland".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            },
            logical: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
        }];
        let invalid = capture_spectacle_region(
            &monitors,
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 4,
            },
        )
        .unwrap_err();
        assert!(matches!(invalid, DesktopError::InvalidInput(_)));
        let outside = capture_spectacle_region(
            &monitors,
            Rect {
                x: 10,
                y: 10,
                width: 4,
                height: 4,
            },
        )
        .unwrap_err();
        assert!(matches!(outside, DesktopError::Backend(_)));
    }

    #[test]
    fn nested_compositor_markers_take_priority_over_inherited_kde_vars() {
        use CaptureTool::{Grim, KWin};
        assert_eq!(
            CaptureTool::detect_from(
                Some("KDE"),
                Some("plasma"),
                Some("true"),
                Some("hyprland-token"),
                None,
            ),
            Grim
        );
        assert_eq!(
            CaptureTool::detect_from(
                Some("KDE"),
                Some("plasma"),
                Some("true"),
                None,
                Some("/run/user/1000/sway.sock"),
            ),
            Grim
        );
        assert_eq!(
            CaptureTool::detect_from(Some("KDE"), None, None, None, Some(" ")),
            KWin
        );
    }

    #[test]
    fn kwin_dbus_errors_distinguish_availability_from_screen_errors() {
        use zbus::fdo::Error as Fdo;
        let unavailable = [
            Fdo::ServiceUnknown("no service".into()),
            Fdo::NameHasNoOwner("no owner".into()),
            Fdo::NoReply("no reply".into()),
            Fdo::Timeout("timeout".into()),
            Fdo::TimedOut("timed out".into()),
            Fdo::Disconnected("disconnected".into()),
            Fdo::NoServer("no server".into()),
            Fdo::IOError("io".into()),
            Fdo::UnknownObject("unknown object".into()),
            Fdo::UnknownInterface("unknown interface".into()),
            Fdo::UnknownMethod("unknown method".into()),
            Fdo::AccessDenied("access denied".into()),
        ];
        for error in unavailable {
            let outcome = kwin_call_error(zbus::Error::FDO(Box::new(error)));
            assert!(
                matches!(outcome, KWinCallError::Failed(DesktopError::Unavailable(_))),
                "{outcome:?}"
            );
        }
        for name in [
            "org.kde.KWin.ScreenShot2.Error.InvalidScreen",
            "org.kde.KWin.ScreenShot2.Error.InvalidArgument",
            "org.kde.KWin.ScreenShot2.Error.Cancelled",
            "org.kde.KWin.ScreenShot2.Error.NoAuthorized",
        ] {
            assert!(
                !kwin_dbus_unavailable_name(name),
                "{name} must not be classified as service unavailability"
            );
        }
        for name in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.AccessDenied",
        ] {
            assert!(kwin_dbus_unavailable_name(name), "{name}");
        }
        let io = kwin_call_error(zbus::Error::InputOutput(std::sync::Arc::new(
            std::io::Error::other("bus io"),
        )));
        assert!(
            matches!(io, KWinCallError::Failed(DesktopError::Unavailable(_))),
            "{io:?}"
        );
        let invalid_args = kwin_call_error(zbus::Error::FDO(Box::new(Fdo::InvalidArgs(
            "bad screen".into(),
        ))));
        assert!(
            matches!(
                invalid_args,
                KWinCallError::Failed(DesktopError::Backend(_))
            ),
            "{invalid_args:?}"
        );
        let protocol = kwin_call_error(zbus::Error::IncorrectType);
        assert!(
            matches!(protocol, KWinCallError::Failed(DesktopError::Backend(_))),
            "{protocol:?}"
        );
    }
    #[test]
    fn only_availability_failures_trigger_runtime_fallback() {
        assert!(kwin_error_is_unavailable(&DesktopError::Unavailable(
            "KWin unavailable".into()
        )));
        for error in [
            DesktopError::Backend("geometry changed".into()),
            DesktopError::InvalidInput("bounds".into()),
            DesktopError::StaleObservation(1),
            DesktopError::Cancelled,
        ] {
            assert!(!kwin_error_is_unavailable(&error), "{error:?}");
        }
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 1,
        };
        assert!(sum_rects(std::iter::once(&empty), "test").is_err());
    }

    #[test]
    fn only_capture_is_claimed() {
        let caps = desktop().caps();
        assert!(caps.capture);
        assert!(!caps.input_injection && !caps.physical_input_monitoring);
        assert!(!caps.capture_exclusion);
    }

    /// Manual typing probe against a real compositor; never runs in CI.
    /// Types DD_TYPE_TEXT into the focused window through the Driver. With
    /// DD_TYPE_TIMEOUT_MS the call is dropped after that long, as a takeover
    /// drops it, and the probe waits so any keys still sent after the drop land.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "types into the focused window of the live Wayland session"]
    async fn typing_probe() {
        let text = std::env::var("DD_TYPE_TEXT").unwrap_or_else(|_| "hello".into());
        // Input lives on the capture driver; WaylandDesktop only delegates to it.
        let desktop =
            tokio::task::spawn_blocking(|| CaptureDriver::open(CaptureTool::detect(), false))
                .await
                .unwrap()
                .unwrap();
        assert!(desktop.caps().input_injection, "set DESKDIVE_WAYLAND_INPUT=1");
        let started = Instant::now();
        match std::env::var("DD_TYPE_TIMEOUT_MS").ok().and_then(|ms| ms.parse().ok()) {
            Some(ms) => {
                let dropped =
                    tokio::time::timeout(Duration::from_millis(ms), desktop.type_text(&text))
                        .await
                        .is_err();
                println!("PROBE dropped={dropped} at {}ms", started.elapsed().as_millis());
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            None => {
                // Segments split on '§' run in one session, as an agent's actions do;
                // "key:a+b" presses a chord, anything else is typed.
                for segment in text.split('§') {
                    let result = match segment.strip_prefix("key:") {
                        Some(chord) => {
                            let keys: Vec<&str> = chord.split('+').collect();
                            let mut result = Ok(());
                            for key in &keys {
                                result = result.and(desktop.key(key, true));
                            }
                            for key in keys.iter().rev() {
                                result = result.and(desktop.key(key, false));
                            }
                            result
                        }
                        None => desktop.type_text(segment).await,
                    };
                    println!("PROBE {segment:?} -> {result:?} at {}ms", started.elapsed().as_millis());
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    }
}

/// Keep the requesting bus connection, portal session and PipeWire consumer
/// together. All desktop clones share this owner. Restoration is opt-in.
mod portal {
    mod token;

    use std::os::fd::OwnedFd;
    use std::process::Stdio;
    use std::sync::Condvar;

    use super::*;
    use futures::StreamExt;
    use tokio::io::{AsyncRead, AsyncReadExt};
    use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const ROOT: &str = "/org/freedesktop/portal/desktop";
    const CAST: &str = "org.freedesktop.portal.ScreenCast";
    const SESSION: &str = "org.freedesktop.portal.Session";
    const FRAME_WAIT: Duration = Duration::from_secs(5);
    const FRAME_LIMIT: usize = 128 * 1024 * 1024;
    type Properties = HashMap<String, OwnedVariant>;

    fn failed(error: impl std::fmt::Display) -> DesktopError {
        DesktopError::Backend(format!("Wayland ScreenCast: {error}"))
    }

    fn unavailable(error: impl std::fmt::Display) -> DesktopError {
        DesktopError::Unavailable(format!("Wayland ScreenCast: {error}"))
    }

    async fn signals(
        bus: &Connection,
        interface: &str,
        member: &str,
    ) -> zbus::Result<MessageStream> {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(SERVICE)
            .interface(interface)
            .member(member)
            .build()?;
        MessageStream::for_match_rule(rule, bus, None).await
    }

    // Subscribe before the method call so even a synchronous portal response
    // is queued. Match its actual request object and the method reply's sender.
    async fn request(
        bus: &Connection,
        responses: &mut MessageStream,
        method: &str,
        body: &(impl Serialize + zbus::DynamicType),
    ) -> Result<Properties, DesktopError> {
        let reply = bus
            .call_method(Some(SERVICE), ROOT, Some(CAST), method, body)
            .await
            .map_err(|e| {
                if method == "CreateSession" {
                    unavailable(e)
                } else {
                    // Do not surface a portal error body that may echo the token.
                    failed(format!("{method} failed"))
                }
            })?;
        let path: OwnedObjectPath = reply.body().deserialize().map_err(failed)?;
        while let Some(response) = responses.next().await {
            let response = response.map_err(failed)?;
            let header = response.header();
            if header.path() != Some(&path) || header.sender() != reply.header().sender() {
                continue;
            }
            let (code, properties): (u32, Properties) =
                response.body().deserialize().map_err(failed)?;
            return match code {
                0 => Ok(properties),
                1 => Err(DesktopError::Cancelled),
                _ => Err(failed(format!("{method} was denied (response {code})"))),
            };
        }
        Err(failed("portal disconnected"))
    }

    struct Source {
        target: String,
        id: String,
        position: Option<(i32, i32)>,
        size: Option<(i32, i32)>,
    }

    impl Source {
        fn from_reply(mut reply: Properties) -> Result<Self, DesktopError> {
            let streams = reply
                .remove("streams")
                .ok_or_else(|| failed("missing streams"))?;
            let mut streams: Vec<(u32, Properties)> = streams.try_into().map_err(failed)?;
            if streams.len() != 1 {
                return Err(failed("expected one shared monitor"));
            }
            let (node, mut props) = streams.pop().unwrap();
            if let Some(kind) = props.remove("source_type")
                && u32::try_from(kind).map_err(failed)? != 1
            {
                return Err(failed("expected a monitor source"));
            }
            let serial = props
                .remove("pipewire-serial")
                .map(u64::try_from)
                .transpose()
                .map_err(failed)?;
            let id = props
                .remove("id")
                .map(String::try_from)
                .transpose()
                .map_err(failed)?
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("portal-{node}"));
            let mut pair = |field| {
                props
                    .remove(field)
                    .map(<(i32, i32)>::try_from)
                    .transpose()
                    .map_err(failed)
            };
            Ok(Self {
                target: serial
                    .map(|s| format!("target-object={s}"))
                    .unwrap_or_else(|| format!("path={node}")),
                id,
                position: pair("position")?,
                size: pair("size")?,
            })
        }

        fn monitor(&self, width: u32, height: u32) -> Result<MonitorInfo, DesktopError> {
            // The portal reports logical coordinates. Without the surrounding
            // topology there is no physical offset to infer from this display's
            // scale alone, so use the shared monitor's own pixel space.
            let bounds = Rect {
                x: 0,
                y: 0,
                width,
                height,
            };
            let scale_factor = if let Some((w, h)) = self.size {
                Rect {
                    width: w.max(0) as u32,
                    height: h.max(0) as u32,
                    ..bounds
                }
                .output_scale((width, height))
                .ok_or_else(|| failed("inconsistent shared monitor geometry"))?
            } else {
                1.0
            };
            Ok(MonitorInfo {
                id: self.id.clone(),
                bounds,
                scale_factor,
                primary: true,
                work_area: None,
            })
        }

        fn track(&self) -> Option<(Box<kwin::OutputWatcher>, String)> {
            let position = self.position?;
            let mut watcher = kwin::OutputWatcher::connect().ok()?;
            let outputs = watcher.snapshot().ok()?;
            let mut matching = outputs.iter().filter(|o| {
                let rect = o.logical;
                (rect.x, rect.y) == position
                    && self
                        .size
                        .is_none_or(|size| size == (rect.width as i32, rect.height as i32))
            });
            let name = matching.next()?.name.clone();
            matching.next().is_none().then(|| (Box::new(watcher), name))
        }
    }

    fn tracked_monitor(
        mut outputs: Vec<LogicalOutput>,
        name: &str,
        width: u32,
        height: u32,
    ) -> Result<MonitorInfo, DesktopError> {
        let selected = outputs
            .iter_mut()
            .find(|o| o.name == name)
            .ok_or_else(|| failed("shared monitor was disconnected"))?;
        selected.native = (width, height);
        selected.scale = selected
            .logical
            .output_scale(selected.native)
            .ok_or_else(|| failed("inconsistent shared monitor geometry"))?;
        let mut info = fallback_monitors_from_outputs(&outputs)?
            .into_iter()
            .find(|o| o.info.id == name)
            .unwrap()
            .info;
        info.primary = true;
        Ok(info)
    }

    struct Grant {
        bus: Connection,
        path: OwnedObjectPath,
        closed: MessageStream,
        source: Source,
        remote: OwnedFd,
    }

    async fn authorize(store: &token::TokenStore<'_>) -> Result<Grant, DesktopError> {
        let bus = Connection::session().await.map_err(unavailable)?;
        let mut responses = signals(&bus, "org.freedesktop.portal.Request", "Response")
            .await
            .map_err(unavailable)?;
        let closed = signals(&bus, SESSION, "Closed")
            .await
            .map_err(unavailable)?;
        let token = || Variant::from(format!("deskdive_{}", uuid::Uuid::new_v4().simple()));
        let options = HashMap::from([("handle_token", token()), ("session_handle_token", token())]);
        let mut created = request(&bus, &mut responses, "CreateSession", &options).await?;
        // The portal returns a string here, but subsequent calls require 'o'.
        let value = created
            .remove("session_handle")
            .ok_or_else(|| failed("missing session handle"))?;
        let path =
            OwnedObjectPath::try_from(String::try_from(value).map_err(failed)?).map_err(failed)?;
        let mut options = HashMap::from([
            ("handle_token", token()),
            ("types", Variant::from(1u32)),
            ("multiple", Variant::from(false)),
        ]);
        // Selection tokens are single-use. Consume before sending, including
        // timeout/cancellation, then install only a validated Start replacement.
        if store.select_sources(&mut options).unwrap_or(false) {
            store
                .replace(None)
                .map_err(|_| failed("cannot retire ScreenCast selection"))?;
        }
        request(&bus, &mut responses, "SelectSources", &(&path, options)).await?;
        let options = HashMap::from([("handle_token", token())]);
        let mut result = request(&bus, &mut responses, "Start", &(&path, "", options)).await?;
        let replacement = result
            .remove("restore_token")
            .and_then(|value| String::try_from(value).ok());
        let source = Source::from_reply(result)?;
        if store.replace(replacement).is_err() {
            tracing::warn!("Could not persist ScreenCast selection");
        }
        let reply = bus
            .call_method(
                Some(SERVICE),
                ROOT,
                Some(CAST),
                "OpenPipeWireRemote",
                &(&path, Properties::new()),
            )
            .await
            .map_err(failed)?;
        let remote: zbus::OwnedFd = reply.body().deserialize().map_err(failed)?;
        Ok(Grant {
            bus,
            path,
            closed,
            source,
            remote: remote.into(),
        })
    }

    struct Frame {
        bytes: Vec<u8>,
        width: u32,
        height: u32,
        started_at: Instant,
    }

    // PNG is self-framing, including across renegotiated PipeWire sizes. Read
    // exact chunk lengths instead of scanning compressed pixels for a marker.
    async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Result<Frame, DesktopError> {
        let mut bytes = vec![0; 8];
        input.read_exact(&mut bytes).await.map_err(failed)?;
        let started_at = Instant::now();
        if bytes != b"\x89PNG\r\n\x1a\n" {
            return Err(failed("invalid PNG signature"));
        }
        let (mut width, mut height) = (0, 0);
        loop {
            let mut chunk = [0; 8];
            input.read_exact(&mut chunk).await.map_err(failed)?;
            let length = u32::from_be_bytes(chunk[..4].try_into().unwrap()) as usize;
            let end = bytes
                .len()
                .checked_add(length)
                .and_then(|n| n.checked_add(12))
                .filter(|n| *n <= FRAME_LIMIT)
                .ok_or_else(|| failed("oversized PNG frame"))?;
            let tag = &chunk[4..];
            if (bytes.len() == 8) != (tag == b"IHDR") || (tag == b"IHDR" && length != 13) {
                return Err(failed("invalid PNG header"));
            }
            bytes.extend_from_slice(&chunk);
            let start = bytes.len();
            bytes.resize(end, 0);
            input
                .read_exact(&mut bytes[start..])
                .await
                .map_err(failed)?;
            if tag == b"IHDR" {
                width = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
                height = u32::from_be_bytes(bytes[start + 4..start + 8].try_into().unwrap());
                if width == 0
                    || height == 0
                    || u64::from(width) * u64::from(height) > (FRAME_LIMIT / 4) as u64
                {
                    return Err(failed("invalid frame size"));
                }
            }
            if tag == b"IEND" {
                return Ok(Frame {
                    bytes,
                    width,
                    height,
                    started_at,
                });
            }
        }
    }

    struct Latest {
        frame: Mutex<Result<Arc<Frame>, String>>,
        changed: Condvar,
    }

    impl Latest {
        fn new() -> Self {
            Self {
                frame: Mutex::new(Err("screen sharing has not started".into())),
                changed: Condvar::new(),
            }
        }

        fn publish(&self, frame: Result<Frame, String>) {
            *self.frame.lock().unwrap() = frame.map(Arc::new);
            self.changed.notify_all();
        }

        #[cfg(test)]
        fn next(&self, timeout: Duration) -> Result<Arc<Frame>, DesktopError> {
            self.next_with(None, timeout)
        }

        fn next_after(
            &self,
            barrier: Instant,
            timeout: Duration,
        ) -> Result<Arc<Frame>, DesktopError> {
            self.next_with(Some(barrier), timeout)
        }

        fn next_with(
            &self,
            barrier: Option<Instant>,
            timeout: Duration,
        ) -> Result<Arc<Frame>, DesktopError> {
            let current = self.frame.lock().unwrap();
            let before = current.as_ref().map_err(failed)?.clone();
            let (frame, wait) = self
                .changed
                .wait_timeout_while(current, timeout, |frame| {
                    frame.as_ref().is_ok_and(|f| {
                        Arc::ptr_eq(f, &before) || barrier.is_some_and(|b| f.started_at < b)
                    })
                })
                .unwrap();
            if wait.timed_out() {
                return Err(failed("timed out waiting for a fresh frame"));
            }
            frame.as_ref().cloned().map_err(failed)
        }
    }

    async fn run(
        latest: &Latest,
        stop: &CancellationToken,
        ready: &mpsc::SyncSender<Result<Source, DesktopError>>,
        restore_token: bool,
    ) -> Result<(), DesktopError> {
        let dedicated_dir = if restore_token {
            crate::config::default_config_dir()
                .ok_or_else(|| failed("private token directory unavailable"))?
                .join("screencast")
        } else {
            PathBuf::new()
        };
        let store = token::TokenStore::new(restore_token, &dedicated_dir);
        let Grant {
            bus,
            path,
            mut closed,
            source,
            remote,
        } = tokio::time::timeout(CaptureTool::Portal.timeout(), authorize(&store))
            .await
            .map_err(|_| failed("timed out waiting for screen sharing permission"))??;
        // Command duplicates the CLOEXEC remote onto the child's stdin. This
        // avoids changing descriptor flags in the multithreaded parent.
        let mut child = tokio::process::Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                "fd=0",
                &source.target,
                "keepalive-time=250",
                "!",
                "videorate",
                "drop-only=true",
                "max-rate=8",
                "!",
                "videoconvert",
                "!",
                // PipeWire can send variable-rate buffers without durations.
                // A concrete output rate lets videorate compute their duration
                // instead of aborting on GNOME's 0/1 framerate.
                "video/x-raw,format=RGB,framerate=8/1",
                "!",
                "pngenc",
                "compression-level=1",
                "!",
                "fdsink",
                "fd=1",
                "sync=false",
            ])
            .stdin(Stdio::from(remote))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let mut input = child.stdout.take().unwrap();
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            _ = async {
                while let Some(Ok(message)) = closed.next().await {
                    if message.header().path() == Some(&path) { break; }
                }
            } => Err(failed("screen sharing ended")),
            result = async {
                let mut first = Some(source);
                loop {
                    let frame = tokio::time::timeout(FRAME_WAIT, read_frame(&mut input)).await
                        .map_err(|_| failed("PipeWire stream timed out"))??;
                    latest.publish(Ok(frame));
                    if let Some(source) = first.take() {
                        ready.send(Ok(source)).map_err(|_| DesktopError::Cancelled)?;
                    }
                }
            } => result,
        };
        latest.publish(Err(match &result {
            Err(error) => error.to_string(),
            Ok(()) => "screen sharing ended".into(),
        }));
        let _ = child.kill().await;
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            bus.call_method(Some(SERVICE), &path, Some(SESSION), "Close", &()),
        )
        .await;
        result
    }

    pub(super) struct Session {
        source: Source,
        tracked: Option<(Box<kwin::OutputWatcher>, String)>,
        latest: Arc<Latest>,
        stop: CancellationToken,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Session {
        pub(super) fn open(restore_token: bool) -> Result<Self, DesktopError> {
            // Detect missing runtime plugins before asking the user to share.
            let probe = output_within(
                std::process::Command::new("gst-inspect-1.0").arg("pipewiresrc"),
                FRAME_WAIT,
            );
            if !probe.is_ok_and(|result| {
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("keepalive-time")
            }) {
                return Err(unavailable(CaptureTool::Portal.install_hint()));
            }
            let latest = Arc::new(Latest::new());
            let shared = latest.clone();
            let stop = CancellationToken::new();
            let cancel = stop.clone();
            let (ready, started) = mpsc::sync_channel(1);
            let worker = std::thread::Builder::new()
                .name("deskdive-screencast".into())
                .spawn(move || {
                    let result = capture_runtime()
                        .and_then(|rt| rt.block_on(run(&shared, &cancel, &ready, restore_token)));
                    if let Err(error) = result {
                        let _ = ready.try_send(Err(error));
                    }
                })
                .map_err(failed)?;
            let source = started.recv().map_err(failed)??;
            Ok(Self {
                tracked: source.track(),
                source,
                latest,
                stop,
                worker: Some(worker),
            })
        }

        pub(super) fn monitor(&mut self) -> Result<MonitorInfo, DesktopError> {
            let (width, height) = {
                let latest = self.latest.frame.lock().unwrap();
                let frame = latest.as_ref().map_err(failed)?;
                (frame.width, frame.height)
            };
            if let Some((watcher, name)) = &mut self.tracked {
                tracked_monitor(watcher.snapshot()?, name, width, height)
            } else {
                self.source.monitor(width, height)
            }
        }

        pub(super) fn frame(&self) -> Result<RgbaImage, DesktopError> {
            let barrier = Instant::now();
            decode_png(&self.latest.next_after(barrier, FRAME_WAIT)?.bytes)
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.stop.cancel();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn image(value: u8) -> Vec<u8> {
            let image = RgbaImage::from_pixel(4, 2, image::Rgba([value, 0, 0, 255]));
            let mut buffer = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut buffer, image::ImageFormat::Png)
                .unwrap();
            buffer.into_inner()
        }

        #[tokio::test]
        async fn frame_boundaries_and_malformed_headers() {
            let first = image(3);
            let second = image(4);
            let bytes = [first.as_slice(), second.as_slice()].concat();
            let mut input = bytes.as_slice();
            assert_eq!(read_frame(&mut input).await.unwrap().bytes, first);
            assert_eq!(read_frame(&mut input).await.unwrap().bytes, second);
            assert!(read_frame(&mut input).await.is_err());
            for bad in [
                [&first[..33], b"\0\0\0\0IHDR\0\0\0\0"].concat(),
                [&first[..33], b"\xff\xff\xff\xffIDAT"].concat(),
                first[..first.len() - 1].to_vec(),
            ] {
                assert!(read_frame(&mut bad.as_slice()).await.is_err());
            }
        }

        #[tokio::test]
        async fn timeout_and_revocation_do_not_return_cached_pixels() {
            let latest = Latest::new();
            latest.publish(Ok(read_frame(&mut image(5).as_slice()).await.unwrap()));
            assert!(latest.next(Duration::from_millis(5)).is_err());
            latest.publish(Err("revoked".into()));
            assert!(
                latest
                    .next(Duration::ZERO)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("revoked")
            );
        }

        #[tokio::test]
        async fn pre_barrier_frame_is_skipped_until_post_barrier_frame_arrives() {
            let latest = Arc::new(Latest::new());
            let mut old = read_frame(&mut image(7).as_slice()).await.unwrap();
            let now = Instant::now();
            old.started_at = now - Duration::from_millis(50);
            latest.publish(Ok(old));
            let barrier = now;
            let pre_hide_in_flight = Frame {
                started_at: now - Duration::from_millis(10),
                ..read_frame(&mut image(8).as_slice()).await.unwrap()
            };
            let shared = latest.clone();
            let waiter = tokio::task::spawn_blocking(move || {
                shared.next_after(barrier, Duration::from_secs(2))
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            latest.publish(Ok(pre_hide_in_flight));
            tokio::time::sleep(Duration::from_millis(20)).await;
            let clean = Frame {
                started_at: barrier + Duration::from_millis(5),
                ..read_frame(&mut image(9).as_slice()).await.unwrap()
            };
            latest.publish(Ok(clean));
            let picked = waiter.await.unwrap().unwrap();
            let img = decode_png(&picked.bytes).unwrap();
            assert_eq!(img.get_pixel(0, 0).0, [9, 0, 0, 255]);
        }

        #[test]
        fn untracked_portal_source_uses_both_axes_for_fractional_scale() {
            let source = Source {
                id: "share".into(),
                target: "path=42".into(),
                position: None,
                size: Some((2133, 1200)),
            };
            let monitor = source.monitor(2560, 1440).unwrap();
            assert_eq!(monitor.scale_factor, 1.2);
            assert_eq!(monitor.virtual_origin(), (0, 0));
        }

        #[test]
        fn selected_portal_source_tracks_scale_without_scaling_its_own_offset() {
            let mut outputs = vec![
                LogicalOutput {
                    name: "left".into(),
                    logical: Rect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    native: (3840, 2160),
                    scale: 2.0,
                },
                LogicalOutput {
                    name: "right".into(),
                    logical: Rect {
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    native: (1920, 1080),
                    scale: 1.0,
                },
            ];
            let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
            assert_eq!(right.bounds.x, 3840);
            assert_eq!(right.scale_factor, 1.0);
            outputs[1].logical.width = 1280;
            outputs[1].logical.height = 720;
            let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
            assert_eq!(right.bounds.x, 3840);
            assert_eq!(right.scale_factor, 1.5);
            outputs.pop();
            assert!(tracked_monitor(outputs, "right", 1920, 1080).is_err());
        }

        // Exercise the actual D-Bus signatures and UNIX_FD handoff on a private
        // bus. A passthrough process substitutes for the PipeWire decoder.
        #[tokio::test]
        async fn portal_roundtrip() {
            use std::os::unix::fs::PermissionsExt;
            use std::sync::atomic::{AtomicBool, Ordering};
            use tokio::io::AsyncWriteExt;
            const CHILD: &str = "DESKDIVE_TEST_PRIVATE_PORTAL";
            if std::env::var_os(CHILD).is_none() {
                let dir = tempfile::tempdir().unwrap();
                for (name, script) in [
                    ("gst-inspect-1.0", "echo keepalive-time"),
                    (
                        "gst-launch-1.0",
                        r#"test "$3" = fd=0 && test "$4" = target-object=777 || exit 1
case "$*" in
    *video/x-raw,format=RGB,framerate=8/1*) exec /bin/cat ;;
    *) exit 1 ;;
esac"#,
                    ),
                ] {
                    let file = dir.path().join(name);
                    std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
                    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
                }
                // Isolate the mock from host service activation and local bus policies.
                let config = dir.path().join("session.conf");
                std::fs::write(
                    &config,
                    r#"<busconfig>
                    <type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
                    <policy context="default">
                        <allow send_destination="*"/><allow receive_sender="*"/>
                        <allow own="org.freedesktop.portal.Desktop"/>
                    </policy>
                </busconfig>"#,
                )
                .unwrap();
                for scenario in ["ephemeral", "restore", "reject"] {
                    let status = std::process::Command::new("dbus-run-session")
                        .arg(format!("--config-file={}", config.display()))
                        .arg("--")
                        .arg(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "desktop::wayland::portal::tests::portal_roundtrip",
                            "--test-threads=1",
                            "-q",
                        ])
                        .env(CHILD, scenario)
                        .env("HOME", dir.path().join(scenario))
                        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                        .env("XDG_CURRENT_DESKTOP", "GNOME")
                        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
                        .env_remove("SWAYSOCK")
                        .status();
                    if status
                        .as_ref()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    {
                        return;
                    }
                    assert!(status.unwrap().success());
                }
                return;
            }

            let scenario = std::env::var(CHILD).unwrap();
            let enabled = scenario != "ephemeral";
            let reject = scenario == "reject";
            let dir = crate::config::default_config_dir()
                .unwrap()
                .join("screencast");
            let store = token::TokenStore::new(enabled, &dir);
            if enabled {
                store.replace(Some("original".into())).unwrap();
            }
            let bus = Connection::session().await.unwrap();
            let mut messages = MessageStream::from(&bus);
            bus.request_name(SERVICE).await.unwrap();
            let (socket, pipe) = UnixStream::pair().unwrap();
            pipe.set_nonblocking(true).unwrap();
            let mut pipe = tokio::net::UnixStream::from_std(pipe).unwrap();
            let requested = AtomicBool::new(false);
            let client = tokio::task::spawn_blocking(move || {
                WaylandDesktop::with_settings(&crate::config::ControlSettings {
                    wayland_restore_token: enabled,
                    ..Default::default()
                })
            });
            let session = "/org/freedesktop/portal/desktop/session/test";
            let server = async {
                for method in [
                    "CreateSession",
                    "SelectSources",
                    "Start",
                    "OpenPipeWireRemote",
                    "Close",
                ] {
                    let request = loop {
                        let msg = messages.next().await.unwrap().unwrap();
                        if msg.header().message_type() == zbus::message::Type::MethodCall {
                            break msg;
                        }
                    };
                    let header = request.header();
                    assert_eq!(header.member().unwrap().as_str(), method);
                    let mut response = HashMap::new();
                    match method {
                        "CreateSession" => {
                            assert!(requested.load(Ordering::SeqCst), "premature screen chooser");
                            let options: Properties = request.body().deserialize().unwrap();
                            assert!(options.contains_key("session_handle_token"));
                            response.insert("session_handle", Variant::from(session));
                        }
                        "SelectSources" => {
                            let (path, options): (OwnedObjectPath, Properties) =
                                request.body().deserialize().unwrap();
                            assert_eq!(path.as_str(), session);
                            assert_eq!(u32::try_from(&options["types"]).unwrap(), 1);
                            assert!(!bool::try_from(&options["multiple"]).unwrap());
                            assert_eq!(options.contains_key("persist_mode"), enabled);
                            assert_eq!(options.contains_key("restore_token"), enabled);
                            if enabled {
                                assert_eq!(
                                    <&str>::try_from(&options["restore_token"]).unwrap(),
                                    "original"
                                );
                                assert_eq!(u32::try_from(&options["persist_mode"]).unwrap(), 2);
                            }
                        }
                        "Start" => {
                            let (_, _, _): (OwnedObjectPath, String, Properties) =
                                request.body().deserialize().unwrap();
                            let properties = HashMap::from([
                                ("pipewire-serial", Variant::from(777u64)),
                                ("size", Variant::from((2i32, 1i32))),
                                ("source_type", Variant::from(1u32)),
                            ]);
                            response.insert("streams", Variant::from(vec![(42u32, properties)]));
                            response.insert("restore_token", Variant::from("replacement"));
                        }
                        "OpenPipeWireRemote" => {
                            let (_, _): (OwnedObjectPath, Properties) =
                                request.body().deserialize().unwrap();
                            bus.reply(&header, &Fd::from(socket.as_fd())).await.unwrap();
                            continue;
                        }
                        "Close" => {
                            assert_eq!(header.path().unwrap().as_str(), session);
                            bus.reply(&header, &()).await.unwrap();
                            break;
                        }
                        _ => unreachable!(),
                    }
                    // Send the response before the method return, on purpose.
                    let path =
                        zbus::ObjectPath::try_from(format!("{ROOT}/request/{method}")).unwrap();
                    bus.emit_signal(
                        header.sender(),
                        &path,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(
                            if reject && method == "Start" {
                                2u32
                            } else {
                                0u32
                            },
                            response,
                        ),
                    )
                    .await
                    .unwrap();
                    bus.reply(&header, &path).await.unwrap();
                    if reject && method == "Start" {
                        break;
                    }
                }
            };
            let feed = async {
                for value in (1..=255).cycle() {
                    if pipe.write_all(&image(value)).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let observe = async {
                let desktop = client.await.unwrap().unwrap();
                assert_eq!(desktop.capture_backend(), Some(CaptureTool::Portal.name()));
                assert_eq!(desktop.capabilities(), capture_only());
                requested.store(true, Ordering::SeqCst);
                let first = desktop.observe(CaptureRequest::default()).await;
                if reject {
                    assert!(first.is_err());
                    assert!(store.load().unwrap().is_none());
                    return;
                }
                let first = first.unwrap();
                if enabled {
                    let mut options = HashMap::new();
                    assert!(store.select_sources(&mut options).unwrap());
                    assert!(options["restore_token"] == Variant::from("replacement"));
                } else {
                    assert!(!dir.exists());
                }
                let second = desktop
                    .clone()
                    .observe_passive(CaptureRequest::default())
                    .await
                    .unwrap();
                assert_eq!(first.monitors[0].scale_factor, 2.0);
                assert_eq!(second.observation_id, 0);
                assert_eq!(first.monitors, second.monitors);
                assert_ne!(first.frame, second.frame);
                tokio::task::spawn_blocking(move || drop(desktop))
                    .await
                    .unwrap();
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::select! {
                    _ = async {tokio::join!(server, observe);} => (),
                    _ = feed => panic!("consumer stopped"),
                }
            })
            .await
            .unwrap();
        }
    }
}
