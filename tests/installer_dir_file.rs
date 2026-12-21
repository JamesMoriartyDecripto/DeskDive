#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use tokio::{
    net::TcpListener,
    time::{Duration, timeout},
};

#[tokio::test]
async fn regular_file_as_install_dir_is_preserved_before_any_download() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let blocked = home.join("blocked bin");
    fs::write(&blocked, b"keep this file").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/release/", listener.local_addr().unwrap());
    let installer = tokio::process::Command::new("/bin/sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("DESKDIVE_INSTALL_DIR", &blocked)
        .env("DESKDIVE_BASE_URL", base)
        .env("DESKDIVE_NO_BUILD", "1")
        .kill_on_drop(true)
        .output();
    let output = tokio::select! {
        result = timeout(Duration::from_secs(30), installer) => result.unwrap().unwrap(),
        _ = listener.accept() => panic!("installer attempted a download with a blocked directory"),
    };

    assert!(
        matches!(output.status.code(), Some(code) if code != 0),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("blocked bin"),
        "{output:?}"
    );
    assert!(blocked.is_file());
    assert_eq!(fs::read(&blocked).unwrap(), b"keep this file");
}
