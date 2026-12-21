#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::{
    env::consts::ARCH,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};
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

async fn install(home: &Path, asset: &str, archive: &[u8], sums: &str) -> Output {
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
    for (file, body) in [(asset, archive), ("SHA256SUMS", sums.as_bytes())] {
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
        socket.write_all(body).await.unwrap();
    }
    drop(listener);
    installer.await.unwrap()
}

#[tokio::test]
async fn sha256sums_requires_exactly_one_matching_entry() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let bin = home.join("bin");
    let installed = bin.join("deskdive");
    let previous = b"#!/bin/sh\necho original\n";
    let replacement = b"#!/bin/sh\necho updated\n";
    fs::create_dir(&bin).unwrap();
    fs::write(&installed, previous).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o751)).unwrap();

    let platform = if cfg!(target_os = "linux") {
        "unknown-linux-gnu"
    } else {
        "apple-darwin"
    };
    let asset = format!("deskdive-{ARCH}-{platform}.tar.gz");
    let (archive, checksum) = release(home, &asset, replacement);
    let limit = Duration::from_secs(30);
    let digest = checksum.split_whitespace().next().unwrap();
    let other = format!("{}  {asset}.sig\n", "0".repeat(64));
    // Two identical, correct hashes are still ambiguous.
    let duplicate = checksum.repeat(2);
    for manifest in [&other, &duplicate] {
        let output = timeout(limit, install(home, &asset, &archive, manifest))
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{manifest:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("Missing or invalid SHA256SUMS entry for {asset}.")),
            "{manifest:?}: {output:?}"
        );
        assert_eq!(fs::read(&installed).unwrap(), previous);
        let mode = fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o751);
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
    }

    // One matching binary-mode entry alongside a similarly named file.
    let valid = format!("{other}{} *./{asset}\r\n", digest.to_ascii_uppercase());
    let output = timeout(limit, install(home, &asset, &archive, &valid))
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(fs::read(&installed).unwrap(), replacement);
    let mode = fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o755);
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
}
