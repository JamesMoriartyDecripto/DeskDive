use std::{path::Path, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{AlertDescription, Error, ServerConfig, pki_types::PrivatePkcs8KeyDer},
};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

use super::{
    Transport,
    test_support::{check_child, isolated_test, request_head},
};

const CA: &[u8] = include_bytes!("../../../../tests/fixtures/tls/ca.pem.fixture");
const TEST_HOST: &str = "localhost";
const CHILD: &str = "DESKDIVE_CA_TRUST_CHILD";

#[tokio::test]
async fn ssl_cert_file() {
    let case = std::env::var_os(CHILD);
    if case.as_deref().is_some_and(|case| case == "trusted") {
        check_both(TEST_HOST, None).await;
        check_both("127.0.0.1", Some(AlertDescription::BadCertificate)).await;
    } else if case.is_some() {
        check_both(TEST_HOST, Some(AlertDescription::UnknownCA)).await;
    } else {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.pem");
        let malformed = dir.path().join("malformed.pem");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(
            &malformed,
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        for path in [dir.path().join("missing.pem"), empty, malformed] {
            run_child("ssl_cert_file", "unusable", Some(&path)).await;
        }

        // Key this requirement to the release version so dropping both TLS flags is detectable.
        let major = env!("CARGO_PKG_VERSION_MAJOR").parse::<u64>().unwrap();
        let minor = env!("CARGO_PKG_VERSION_MINOR").parse::<u64>().unwrap();
        if (major, minor) >= (0, 4) {
            let bundle = dir.path().join("trusted.pem");
            std::fs::write(&bundle, CA).unwrap();
            run_child("ssl_cert_file", "trusted", Some(&bundle)).await;
        }
    }
}

#[tokio::test]
#[ignore = "install tests/fixtures/tls/ca.pem.fixture as a system root in a disposable environment"]
async fn system_ca_store() {
    if std::env::var_os(CHILD).is_some() {
        assert!(std::env::var_os("SSL_CERT_FILE").is_none());
        assert!(std::env::var_os("SSL_CERT_DIR").is_none());
        check_both(TEST_HOST, None).await;
    } else {
        run_child("system_ca_store", "native", None).await;
    }
}

async fn run_child(test: &str, case: &str, ca_file: Option<&Path>) {
    // One HTTPS and one WSS exchange per certificate check, including
    // a hostname mismatch when the certificate itself is trusted.
    let tunnels = if case == "trusted" { 4 } else { 2 };
    let key = if case == "trusted" {
        "HTTPS_PROXY"
    } else {
        "https_proxy"
    };
    for (exclude, count) in [("localhost,127.0.0.1", 0), ("other.invalid", tunnels)] {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut command = isolated_test(module_path!(), test);
        command
            .env(CHILD, case)
            .env(key, format!("http://{}", proxy.local_addr().unwrap()))
            .env("NO_PROXY", exclude)
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        if let Some(path) = ca_file {
            command.env("SSL_CERT_FILE", path);
        }
        let server = async {
            for _ in 0..count {
                relay_connect(&proxy).await;
            }
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(check_child(&mut command), server)
        })
        .await
        .unwrap();
    }
}

async fn relay_connect(proxy: &TcpListener) {
    let (mut socket, _) = proxy.accept().await.unwrap();
    let head = request_head(&mut socket).await;
    let target = head
        .strip_prefix("CONNECT ")
        .unwrap()
        .split_once(" HTTP/1.1\r\n")
        .unwrap()
        .0;
    let (host, port) = target.rsplit_once(':').unwrap();
    assert!(matches!(host, "localhost" | "127.0.0.1"));
    assert!(!head.to_ascii_lowercase().contains("x-project"));
    let mut origin = TcpStream::connect(("127.0.0.1", port.parse().unwrap()))
        .await
        .unwrap();
    socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    let _ = copy_bidirectional(&mut socket, &mut origin).await;
}

async fn check_both(host: &str, expected_alert: Option<AlertDescription>) {
    let cert = include_bytes!("../../../../tests/fixtures/tls/localhost.der").as_slice();
    let key = PrivatePkcs8KeyDer::from(
        include_bytes!("../../../../tests/fixtures/tls/localhost-test-key.der").as_slice(),
    );
    #[allow(deprecated, reason = "The v0.4.0 transport uses ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], key.into())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    for scheme in ["https", "wss"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "{scheme}://{host}:{}",
            listener.local_addr().unwrap().port()
        );
        let mut transport = Transport::new(&url, None, "authorization").unwrap();
        transport.public_http_headers = toml::from_str("x-project = 'http-only'").unwrap();
        let client = async {
            if scheme == "wss" {
                transport.connect("").await.is_ok()
            } else {
                transport
                    .post("")
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == 204)
            }
        };
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let result = acceptor.accept(socket).await;
            if let Some(expected) = expected_alert {
                let Err(error) = result else {
                    panic!("{url}: TLS accepted a certificate that should be rejected");
                };
                assert!(
                    matches!(
                        error.get_ref().and_then(|error| error.downcast_ref::<Error>()),
                        Some(Error::AlertReceived(alert)) if *alert == expected
                    ),
                    "{url}: expected {expected:?}, got {error}",
                );
                return;
            }
            let mut socket = result.unwrap_or_else(|error| panic!("{url}: {error}"));
            assert_eq!(socket.get_ref().1.server_name(), Some(TEST_HOST));
            if scheme == "wss" {
                tokio_tungstenite::accept_hdr_async(socket, |req: &Request, res: Response| {
                    assert!(!req.headers().contains_key("x-project"));
                    Ok(res)
                })
                .await
                .unwrap();
            } else {
                let head = request_head(&mut socket).await.to_ascii_lowercase();
                assert!(head.starts_with("post "));
                assert!(head.contains("\r\nx-project: http-only\r\n"));
                socket
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
            }
        };
        let (success, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap_or_else(|_| panic!("{url}: loopback exchange timed out"));
        assert_eq!(success, expected_alert.is_none(), "{url}");
    }
}
