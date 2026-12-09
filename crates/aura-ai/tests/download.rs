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

/// Serve each of `responses` to one request, in order, returning the address
/// to connect to and a handle that yields every request head once the
/// exchanges end, so a test can see what a resumed request asked for.
fn serve_many(responses: Vec<Vec<u8>>) -> (SocketAddr, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the listener address");
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for response in &responses {
            let (mut stream, _) = listener.accept().expect("accept the next request");
            requests.push(read_request(&mut stream));
            let _ = stream.write_all(response);
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
        requests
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
    // Every attempt — the first request and the three resumes — gets the same
    // ten bytes of a hundred, so the bounded retry still ends truncated.
    let short = response(&["Content-Length: 100", "Connection: close"], b"0123456789");
    let (address, server) = serve_many(vec![short.clone(), short.clone(), short.clone(), short]);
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
fn an_interrupted_body_resumes_with_a_range_request() {
    // A body cut off halfway installs whole: the second request continues
    // from the byte where the first stopped instead of starting over.
    let (address, server) = serve_many(vec![
        response(&["Content-Length: 20", "Connection: close"], b"0123456789"),
        response_with_status(
            "206 Partial Content",
            &[
                "Content-Range: bytes 10-19/20",
                "Content-Length: 10",
                "Connection: close",
            ],
            b"abcdefghij",
        ),
    ]);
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
        .expect("a resumed body installs");

    let requests = server.join().expect("the server thread ends");
    assert_eq!(requests.len(), 2, "one short answer and one resume");
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("range: bytes=10-"),
        "the resume asks from byte ten: {:?}",
        requests[1]
    );
    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"0123456789abcdefghij",
        "the two halves join into the whole body"
    );
    assert_eq!(
        seen.last().expect("at least one report").downloaded,
        20,
        "progress counts the whole file across the resume"
    );
}

#[test]
fn a_server_that_ignores_the_range_restarts_cleanly() {
    // A server that answers a resume with the whole body again must not leave
    // the first, partial copy in front of the fresh one.
    let (address, server) = serve_many(vec![
        response(&["Content-Length: 20", "Connection: close"], b"0123456789"),
        response(
            &["Content-Length: 20", "Connection: close"],
            b"0123456789abcdefghij",
        ),
    ]);
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect("a whole body in answer to a resume installs");

    server.join().expect("the server thread ends");
    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"0123456789abcdefghij",
        "the body appears exactly once, with no duplicated prefix"
    );
}

#[test]
fn a_range_the_server_refuses_restarts_the_download_from_zero() {
    // A `416` spends the resume attempt: the sink resets and the next request
    // inside the same download asks for the whole file again, with no range.
    let (address, server) = serve_many(vec![
        response(&["Content-Length: 20", "Connection: close"], b"0123456789"),
        response_with_status(
            "416 Range Not Satisfiable",
            &[
                "Content-Range: bytes */20",
                "Content-Length: 0",
                "Connection: close",
            ],
            b"",
        ),
        response(
            &["Content-Length: 20", "Connection: close"],
            b"0123456789abcdefghij",
        ),
    ]);
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect("a refused range restarts and then installs");

    let requests = server.join().expect("the server thread ends");
    assert_eq!(requests.len(), 3, "the 416 spends one of the attempts");
    assert!(
        !requests[2].to_ascii_lowercase().contains("\r\nrange:"),
        "the restart asks for the whole file, with no range: {:?}",
        requests[2]
    );
    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"0123456789abcdefghij",
        "the restarted body installs whole, with no held prefix"
    );
}

#[test]
fn a_partial_content_from_the_wrong_offset_restarts_from_zero() {
    // A `206` slice that starts neither where this download stopped nor at
    // zero cannot be appended to, and copying it as the whole body would
    // install a fragment. The download resets instead and fetches the whole
    // file on the next attempt, inside the same call.
    let (address, server) = serve_many(vec![
        response(&["Content-Length: 20", "Connection: close"], b"0123456789"),
        response_with_status(
            "206 Partial Content",
            &[
                "Content-Range: bytes 5-19/20",
                "Content-Length: 15",
                "Connection: close",
            ],
            b"56789abcdefghij",
        ),
        response(
            &["Content-Length: 20", "Connection: close"],
            b"0123456789abcdefghij",
        ),
    ]);
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    Downloader::new()
        .download(&spec, &cancel, |_| {})
        .expect("a slice from the wrong offset restarts and then installs");

    let requests = server.join().expect("the server thread ends");
    assert_eq!(requests.len(), 3, "the mismatched slice spends one attempt");
    assert!(
        !requests[2].to_ascii_lowercase().contains("\r\nrange:"),
        "the restart asks for the whole file, with no range: {:?}",
        requests[2]
    );
    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"0123456789abcdefghij",
        "the whole body installs, not the fifteen-byte slice"
    );
}

#[test]
fn a_slow_body_is_not_cut_off_by_a_total_timeout() {
    // A body that keeps arriving, however slowly, finishes even when the
    // whole transfer takes longer than the read timeout: the budget is on
    // silence between chunks, not on the transfer.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the listener address");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept the one request");
        let _request = read_request(&mut stream);
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n");
        // Four chunks with 150 ms between them: 450 ms in all, longer than the
        // 400 ms budget, while each gap is well inside it, so a loaded machine
        // cannot fail this test for the wrong reason.
        for (index, chunk) in [b"abc", b"def", b"ghi", b"jkl"].into_iter().enumerate() {
            if index > 0 {
                thread::sleep(Duration::from_millis(150));
            }
            let _ = stream.write_all(chunk);
            let _ = stream.flush();
        }
        let _ = stream.shutdown(Shutdown::Write);
    });
    let dir = tempfile::tempdir().expect("a temporary directory");
    let destination = destination(&dir);
    let spec = DownloadSpec {
        url: format!("http://{address}/model.bin"),
        destination: destination.clone(),
        sha256: None,
        max_bytes: None,
    };
    let cancel = AtomicBool::new(false);

    Downloader::new()
        .with_timeout(Duration::from_millis(400))
        .download(&spec, &cancel, |_| {})
        .expect("a slow but progressing body installs");

    server.join().expect("the server thread ends");
    assert_eq!(
        fs::read(&destination).expect("the installed file is readable"),
        b"abcdefghijkl",
        "every slow chunk arrived"
    );
}

#[test]
fn a_stalled_body_times_out_instead_of_hanging() {
    // A server that goes silent mid-body is reported as stalled, not left
    // hanging forever and not mistaken for a body that simply ended early.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the listener address");
    let server = thread::spawn(move || {
        // One stalled answer per attempt: the first request and its resumes.
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().expect("accept the next request");
            let _request = read_request(&mut stream);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx");
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(500));
            let _ = stream.shutdown(Shutdown::Write);
        }
    });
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
        .with_timeout(Duration::from_millis(100))
        .download(&spec, &cancel, |_| {})
        .expect_err("a silent server stalls the download");
    server.join().expect("the server thread ends");

    assert!(
        matches!(error, DownloadError::Timeout { .. }),
        "a stall is a timeout, got {error:?}"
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
