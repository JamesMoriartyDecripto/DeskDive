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

async fn install(home: &Path, asset: &str) {
    fs::write(home.join("deskdive"), "#!/bin/sh\necho unverified\n").unwrap();
    let tar = Command::new("tar")
        .current_dir(home)
        .env_clear()
        .args(["-czf", "-", "deskdive"])
        .output()
        .unwrap();
    assert!(tar.status.success(), "{tar:?}");
    let sums = format!("{}  {asset}\n", "0".repeat(64));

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
    for (file, body) in [(asset, tar.stdout), ("SHA256SUMS", sums.into_bytes())] {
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
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!("SHA256 mismatch for {asset}.")),
        "{output:?}"
    );
}

#[tokio::test]
async fn checksum_mismatch_never_installs_or_replaces_the_executable() {
    let home = tempfile::tempdir().unwrap();
    let platform = if cfg!(target_os = "linux") {
        "unknown-linux-gnu"
    } else {
        "apple-darwin"
    };
    let asset = format!("deskdive-{ARCH}-{platform}.tar.gz");
    let bin = home.path().join("bin");
    let installed = bin.join("deskdive");
    fs::create_dir(&bin).unwrap();

    timeout(Duration::from_secs(30), install(home.path(), &asset))
        .await
        .unwrap();
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 0);

    let previous = b"#!/bin/sh\necho original\n";
    fs::write(&installed, previous).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o751)).unwrap();
    timeout(Duration::from_secs(30), install(home.path(), &asset))
        .await
        .unwrap();
    assert_eq!(fs::read(&installed).unwrap(), previous);
    let mode = fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o751);
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
}
