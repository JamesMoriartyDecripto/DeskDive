#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::{
    env::{consts::ARCH, join_paths},
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Output,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{Duration, timeout},
};

async fn install(home: &Path, target: &str) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/release/", listener.local_addr().unwrap());
    let installer = tokio::process::Command::new("/bin/sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env(
            "PATH",
            join_paths([home, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("DESKDIVE_VERSION", "v0.4.2")
        .env("DESKDIVE_INSTALL_DIR", home.join("bin"))
        .env("DESKDIVE_BASE_URL", base)
        .env("DESKDIVE_NO_BUILD", "1")
        .kill_on_drop(true)
        .output();
    tokio::pin!(installer);
    let mut socket = tokio::select! {
        result = &mut installer => panic!("installer exited before fetching the archive: {result:?}"),
        connection = listener.accept() => connection.unwrap().0,
    };
    let mut reader = BufReader::new(&mut socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
    }
    assert!(
        headers.starts_with(&format!("GET /release/deskdive-{target}.tar.gz ")),
        "{headers}"
    );
    socket
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    drop(socket);
    tokio::select! {
        result = installer => result.unwrap(),
        _ = listener.accept() => panic!("unexpected download after archive 404"),
    }
}

#[tokio::test]
async fn no_build_on_archive_404_preserves_the_executable_without_running_cargo() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let bin = home.join("bin");
    let installed = bin.join("deskdive");
    fs::create_dir(&bin).unwrap();
    fs::write(&installed, b"#!/bin/sh\necho original\n").unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o751)).unwrap();

    // Cargo must be discoverable so an absent tool cannot mask a broken no-build check.
    let cargo = home.join("cargo");
    fs::write(&cargo, "#!/bin/sh\n: > \"$HOME/cargo-called\"\nexit 42\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();

    let platform = if cfg!(target_os = "linux") {
        "unknown-linux-gnu"
    } else {
        "apple-darwin"
    };
    let target = format!("{ARCH}-{platform}");
    let output = timeout(Duration::from_secs(30), install(home, &target))
        .await
        .unwrap();
    assert!(!home.join("cargo-called").exists(), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "No prebuilt archive available for {target} at v0.4.2."
        )),
        "{output:?}"
    );
    assert!(!stderr.contains("Building DeskDive with Cargo"));
    assert_eq!(fs::read(&installed).unwrap(), b"#!/bin/sh\necho original\n");
    let mode = fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o751);
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
}
