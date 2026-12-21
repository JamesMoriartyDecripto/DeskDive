#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::{env::consts::ARCH, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{Duration, timeout},
};

fn release(home: &Path, asset: &str, payload: &[u8]) -> (Vec<u8>, String) {
    fs::write(home.join("deskdive"), payload).unwrap();
    let tar = Command::new("tar")
        .current_dir(home)
        .env_clear()
        .args(["-czf", asset, "deskdive"])
        .output()
        .unwrap();
    assert!(tar.status.success(), "{tar:?}");
    let archive = fs::read(home.join(asset)).unwrap();
    let sums = Command::new("sha256sum")
        .env_clear()
        .current_dir(home)
        .arg(asset)
        .output()
        .or_else(|_| {
            Command::new("shasum")
                .env_clear()
                .current_dir(home)
                .args(["-a", "256", asset])
                .output()
        })
        .unwrap();
    assert!(sums.status.success(), "{sums:?}");
    (archive, String::from_utf8(sums.stdout).unwrap())
}

async fn install(home: &Path, asset: &str, payload: &[u8]) {
    let (archive, sums) = release(home, asset, payload);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/release/", listener.local_addr().unwrap());
    let installer = tokio::process::Command::new("/bin/sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("DESKDIVE_INSTALL_DIR", home.join("bin"))
        .env("DESKDIVE_BASE_URL", base)
        .env("DESKDIVE_NO_BUILD", "1")
        .kill_on_drop(true)
        .output();
    tokio::pin!(installer);
    for (file, body) in [(asset, archive), ("SHA256SUMS", sums.into_bytes())] {
        let mut socket = tokio::select! {
            result = &mut installer => panic!("installer exited before fetching {file}: {result:?}"),
            connection = listener.accept() => connection.unwrap().0,
        };
        let mut reader = BufReader::new(&mut socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(
            headers.starts_with(&format!("GET /release/{file} ")),
            "{headers}"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
    }
    drop(listener);
    let output = installer.await.unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("SHA256 verified: {asset}")));
    let bin = home.join("bin");
    let installed = bin.join("deskdive");
    assert_eq!(fs::read(&installed).unwrap(), payload);
    let mode = fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o755);
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
}

#[tokio::test]
async fn matching_checksum_installs_and_replaces_the_executable() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let platform = if cfg!(target_os = "linux") {
        "unknown-linux-gnu"
    } else {
        "apple-darwin"
    };
    let asset = format!("deskdive-{ARCH}-{platform}.tar.gz");
    let first = b"#!/bin/sh\necho first\n";
    let updated = b"#!/bin/sh\necho updated\n";
    let limit = Duration::from_secs(30);
    timeout(limit, install(home, &asset, first)).await.unwrap();

    // A hard link retains the first version only if the installer replaces the file.
    let original = home.join("original");
    fs::hard_link(home.join("bin/deskdive"), &original).unwrap();
    timeout(limit, install(home, &asset, updated))
        .await
        .unwrap();
    assert_eq!(fs::read(original).unwrap(), first);
}
