//! Tests for the explicit model downloader.
//!
//! Every test serves its own response from a listener on `127.0.0.1:0` (plain
//! HTTP) or `localhost:0` (TLS with a throwaway `rcgen` certificate), so the
//! suite never touches the external network and never depends on a remote
//! server being up. Each test also pins the promise the downloader makes: a
//! failure or a cancel leaves neither the destination nor the `.part` file
//! behind.

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use aura_ai::download::{DownloadError, DownloadSpec, Downloader, Progress, sha256_hex};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

/// Serve `response` to exactly one plain-HTTP request, returning the address to
/// connect to and a handle that yields the request text once the exchange ends.
fn serve(response: Vec<u8>) -> (SocketAddr, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the listener address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept the one request");
        let request = read_request(&mut stream);
        // A failed write means the client hung up first, which is expected for
        // the 404 and cancellation tests; the exchange is still over.
        let _ = stream.write_all(&response);
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Write);
        request
    });
    (address, handle)
}

/// Serve `response` to exactly one TLS request from a certificate valid for
/// `localhost`, so the downloader's real certificate verification runs.
fn serve_tls(
    cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
    response: Vec<u8>,
) -> (SocketAddr, JoinHandle<String>) {
    install_crypto_provider();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert_der],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )
        .expect("a server config with the test certificate");
    let listener = TcpListener::bind("localhost:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the listener address");
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept the one TLS connection");
        let connection =
            rustls::ServerConnection::new(Arc::new(config)).expect("a server connection");
        let mut stream = rustls::StreamOwned::new(connection, stream);
        let request = read_request(&mut stream);
        let _ = stream.write_all(&response);
        let _ = stream.flush();
        stream.conn.send_close_notify();
        let _ = stream.flush();
        request
    });
    (address, handle)
}

/// Install the `ring` provider for every `rustls` user in this test binary.
///
/// `download::Downloader` passes its provider explicitly, but the test's own
/// TLS server needs the process-wide default.
fn install_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = ring_provider().install_default();
    });
}

/// The `ring` provider, the only one this build can compile (see the module's
/// note in `aura_ai::download::crypto_provider`).
#[expect(
    deprecated,
    reason = "ring is the only provider this build can compile without NASM"
)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// A verifying agent — the same shape as `Downloader::new` — that additionally
/// trusts `server_cert` as a root instead of the Mozilla bundle.
fn agent_trusting(server_cert: &[u8]) -> ureq::Agent {
    install_crypto_provider();
    let roots = RootCerts::new_with_certs(&[Certificate::from_der(server_cert).to_owned()]);
    let tls = TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(ring_provider()))
        .root_certs(roots)
        .build();
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .tls_config(tls)
        .build()
        .new_agent()
}

/// Read the request head, stopping at the blank line (or EOF).
fn read_request(stream: &mut impl Read) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// Build an `HTTP/1.1 200 OK` response with the given headers and body.
fn response(headers: &[&str], body: &[u8]) -> Vec<u8> {
    response_with_status("200 OK", headers, body)
}

/// Build a response with an arbitrary status line.
fn response_with_status(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut bytes = format!("HTTP/1.1 {status}\r\n").into_bytes();
    for header in headers {
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(b"\r\n");
    bytes.extend_from_slice(body);
    bytes
}

/// The destination every test installs into: a nested directory that does not
/// exist yet, so the downloader has to create it.
fn destination(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("models").join("model.bin")
}

/// The part path the downloader is expected to use, derived independently here.
fn part_of(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .expect("the test destination has a file name")
        .to_os_string();
    name.push(".part");
    destination.with_file_name(name)
}

/// Assert a failed download left nothing behind.
fn assert_nothing_installed(destination: &Path) {
    assert!(
        !destination.exists(),
        "no destination may be created from a failed download"
    );
    assert!(
        !part_of(destination).exists(),
        "the .part file must be removed after a failed download"
    );
}

/// Turn a `sha256_hex` digest back into the bytes `DownloadSpec::sha256` takes.
fn digest_bytes(text: &str) -> [u8; 32] {
    assert_eq!(text.len(), 64, "a SHA-256 hex string is 64 characters");
    let mut digest = [0_u8; 32];
    for (index, slot) in digest.iter_mut().enumerate() {
        let pair = &text[index * 2..index * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).expect("the digest is hex");
    }
    digest
}

#[test]
fn a_complete_body_is_installed_and_reported() {
    let body = b"hello world";
    let (address, server) = serve(response(&["Content-Length: 11", "Connection: close"], body));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/models/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);
    let mut seen: Vec<Progress> = Vec::new();

    Downloader::new()
        .download(&spec, &cancel, |progress| seen.push(progress))
        .expect("a complete body installs");

    let request = server.join().expect("the server thread ends");
    assert!(
        request.starts_with("GET /models/model.bin HTTP/1.1\r\n"),
        "request line: {request:?}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains(&format!("host: {address}\r\n")),
        "host header: {request:?}"
    );

    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        body,
        "the destination holds the body"
    );
    assert!(
        !part_of(&destination).exists(),
        "the part file is gone once installed"
    );

    let total = body.len() as u64;
    assert!(!seen.is_empty(), "progress is reported at least once");
    for progress in &seen {
        assert!(progress.downloaded > 0, "progress only after a write");
        assert!(
            progress.downloaded <= total,
            "progress never passes the body length"
        );
        assert_eq!(
            progress.total,
            Some(total),
            "the announced length is reported"
        );
    }
    assert_eq!(
        seen.last().expect("at least one report").downloaded,
        total,
        "the final report covers the whole body"
    );
}

#[test]
fn a_non_200_status_is_an_error_and_writes_nothing() {
    let (address, server) = serve(response_with_status(
        "404 Not Found",
        &["Content-Length: 9", "Connection: close"],
        b"not found",
    ));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/models/missing.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("a 404 fails the download");
    server.join().expect("the server thread ends");

    assert_eq!(error, DownloadError::HttpStatus(404));
    assert_nothing_installed(&destination);
}

#[test]
fn a_short_body_is_truncated_and_writes_nothing() {
    let (address, server) = serve(response(
        &["Content-Length: 100", "Connection: close"],
        b"0123456789",
    ));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("ten of a hundred bytes is a failure");
    server.join().expect("the server thread ends");

    assert_eq!(
        error,
        DownloadError::Truncated {
            expected: 100,
            got: 10
        }
    );
    assert_nothing_installed(&destination);
}

#[test]
fn a_body_over_the_size_bound_is_refused() {
    let body = b"0123456789abcdefghij";
    let (address, server) = serve(response(&["Content-Length: 20", "Connection: close"], body));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: Some(8),
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("twenty bytes exceeds an eight byte bound");
    server.join().expect("the server thread ends");

    assert_eq!(error, DownloadError::TooLarge { limit: 8 });
    assert_nothing_installed(&destination);
}

#[test]
fn a_checksum_mismatch_discards_the_body() {
    let body = b"hello world";
    let (address, server) = serve(response(&["Content-Length: 11"], body));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        // A digest that is certainly not the body's.
        sha256: Some([0_u8; 32]),
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("a wrong checksum fails the download");
    server.join().expect("the server thread ends");

    assert_eq!(error, DownloadError::ChecksumMismatch);
    assert_nothing_installed(&destination);
}

#[test]
fn cancelling_from_the_progress_callback_stops_the_transfer() {
    // 200 KiB, larger than one 64 KiB chunk, so a cancel cannot hide inside a
    // single write.
    let body = vec![b'x'; 200 * 1024];
    let announced = format!("Content-Length: {}", body.len());
    let (address, server) = serve(response(&[&announced], &body));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| cancel.store(true, Ordering::Relaxed))
        .expect_err("a cancel stops the download");
    server.join().expect("the server thread ends");

    assert_eq!(error, DownloadError::Cancelled);
    assert_nothing_installed(&destination);
}

#[test]
fn https_download_succeeds_through_rustls() {
    let body = b"hello world";
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("generate a self-signed certificate for localhost");
    let agent = agent_trusting(certificate.cert.der().as_ref());
    let (address, server) = serve_tls(
        certificate.cert.der().clone(),
        certificate.signing_key.serialize_der(),
        response(&["Content-Length: 11", "Connection: close"], body),
    );
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("https://localhost:{}/model.bin", address.port()),
        destination: destination.clone(),
        sha256: Some(digest_bytes(&sha256_hex(body))),
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);
    let mut seen: Vec<Progress> = Vec::new();

    Downloader::with_agent(agent)
        .download(&spec, &cancel, |progress| seen.push(progress))
        .expect("the model downloads over TLS");
    server.join().expect("the server thread ends");

    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        body,
        "the destination holds the body fetched over TLS"
    );
    assert!(
        !part_of(&destination).exists(),
        "the part file is gone once installed"
    );
    assert!(!seen.is_empty(), "progress is reported at least once");
    assert_eq!(
        seen.last().expect("at least one report").downloaded,
        11,
        "every byte was reported"
    );
}

#[test]
fn a_chunked_body_is_reassembled() {
    let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\nX-Checksum: none\r\n\r\n";
    let (address, server) = serve(response(
        &["Transfer-Encoding: chunked", "Connection: close"],
        body,
    ));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);
    let mut seen: Vec<Progress> = Vec::new();

    Downloader::new()
        .download(&spec, &cancel, |progress| seen.push(progress))
        .expect("a chunked body installs");
    server.join().expect("the server thread ends");

    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"hello world",
        "the chunks are joined into the body"
    );
    assert!(!part_of(&destination).exists(), "no part file remains");
    assert_eq!(
        seen.last().expect("at least one report").downloaded,
        11,
        "chunk boundaries do not affect the byte count"
    );
    for progress in &seen {
        assert_eq!(
            progress.total, None,
            "a chunked body has no announced length"
        );
    }
}

#[test]
fn an_existing_destination_is_replaced_only_after_verification() {
    let body = b"hello world";
    let (address, server) = serve(response(&["Content-Length: 11"], body));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    fs::create_dir_all(destination.parent().expect("the destination has a parent"))
        .expect("create the model directory");
    fs::write(&destination, b"a stale model").expect("write the stale model");
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: Some(digest_bytes(&sha256_hex(body))),
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect("a verified body replaces the old file");
    server.join().expect("the server thread ends");

    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        body,
        "the destination holds the new body, not the stale one"
    );
    assert!(!part_of(&destination).exists(), "no part file remains");
}

#[test]
fn remote_plain_http_is_rejected() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: "http://example.com/model.bin".to_string(),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("plain http off this machine is refused");

    assert_eq!(
        error,
        DownloadError::InsecureUrl("http://example.com/model.bin".to_string())
    );
    assert_nothing_installed(&destination);
}

#[test]
fn a_non_http_scheme_is_rejected() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: "ftp://example.com/model.bin".to_string(),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    let error = Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect_err("only http and https are supported");

    assert_eq!(error, DownloadError::UnsupportedScheme("ftp".to_string()));
    assert_nothing_installed(&destination);
}
