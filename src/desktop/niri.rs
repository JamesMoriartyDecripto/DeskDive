//! Read-only niri IPC integration for focused-window metadata.
//!
//! niri exposes its state over the Unix socket in `NIRI_SOCKET` as newline
//! delimited JSON. Requests here are read-only: `FocusedWindow` never changes
//! desktop state or injects input.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use super::WindowInfo;

const TIMEOUT: Duration = Duration::from_millis(250);
const MAX_REPLY_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
struct NiriWindow {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
}

/// The compositor socket when this process runs under niri.
fn socket_path() -> Option<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Focused window from the running niri instance, or None when there is no
/// niri socket, no focused window, or the IPC request fails. Metadata must
/// never make an otherwise valid capture fail.
pub(crate) fn focused_window() -> Option<WindowInfo> {
    let path = socket_path()?;
    match query_focused(&path) {
        Ok(window) => window,
        Err(error) => {
            tracing::debug!("niri focused-window metadata unavailable: {error}");
            None
        }
    }
}

fn query_focused(path: &Path) -> Result<Option<WindowInfo>, String> {
    let mut stream = UnixStream::connect(path).map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|error| error.to_string())?;
    stream
        .write_all(b"\"FocusedWindow\"\n")
        .map_err(|error| error.to_string())?;
    let mut line = String::new();
    BufReader::new(stream)
        .take(MAX_REPLY_BYTES)
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    let reply: serde_json::Value = serde_json::from_str(line.trim_end())
        .map_err(|error| format!("invalid niri reply: {error}"))?;
    let Some(payload) = reply.get("Ok") else {
        let detail = reply
            .get("Err")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unexpected reply");
        return Err(format!("niri IPC error: {detail}"));
    };
    let Some(window) = payload.get("FocusedWindow") else {
        return Err("niri reply has no FocusedWindow".into());
    };
    if window.is_null() {
        return Ok(None);
    }
    let window: NiriWindow = serde_json::from_value(window.clone())
        .map_err(|error| format!("invalid niri window: {error}"))?;
    Ok(Some(WindowInfo {
        id: window.id.to_string(),
        title: window.title.unwrap_or_default(),
        app: window.app_id,
        editable: None, // niri IPC does not report whether the focused control edits text.
        bounds: None,
    }))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        sync::mpsc,
        thread,
    };

    use super::*;

    fn serve(reply: &'static str) -> (tempfile::TempDir, PathBuf, mpsc::Receiver<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let _ = sender.send(line);
            stream.write_all(reply.as_bytes()).unwrap();
        });
        (dir, path, receiver)
    }

    #[test]
    fn focused_window_metadata_is_read_from_niri_ipc() {
        let (_dir, path, request) = serve(
            "{\"Ok\":{\"FocusedWindow\":{\"id\":122,\"title\":\"OpenCode Dev\",\"app_id\":\"ai.opencode.desktop.dev\",\"workspace_id\":4,\"is_focused\":true}}}\n",
        );
        let window = query_focused(&path).unwrap().unwrap();
        assert_eq!(request.recv().unwrap(), "\"FocusedWindow\"\n");
        assert_eq!(window.id, "122");
        assert_eq!(window.title, "OpenCode Dev");
        assert_eq!(window.app.as_deref(), Some("ai.opencode.desktop.dev"));
        assert_eq!(window.editable, None);
        assert_eq!(window.bounds, None);
    }

    #[test]
    fn no_focused_window_is_not_an_error() {
        let (_dir, path, _request) = serve("{\"Ok\":{\"FocusedWindow\":null}}\n");
        assert!(query_focused(&path).unwrap().is_none());
    }

    #[test]
    fn errors_and_missing_windows_do_not_masquerade_as_metadata() {
        let (_dir, path, _request) = serve("{\"Err\":\"Failed to read a reply from niri\"}\n");
        assert!(query_focused(&path).is_err());

        let (_dir, path, _request) = serve("not json\n");
        assert!(query_focused(&path).is_err());

        let (_dir, path, _request) = serve("{\"Ok\":{}}\n");
        assert!(query_focused(&path).is_err());

        let dir = tempfile::tempdir().unwrap();
        assert!(query_focused(&dir.path().join("missing.sock")).is_err());
    }
}
