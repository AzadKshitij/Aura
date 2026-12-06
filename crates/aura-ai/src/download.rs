//! Fetching and installing an external denoise model, on request only.
//!
//! Aura installs nothing and opens no socket at startup. When the person using
//! the app explicitly asks for an external model, [`Downloader::download`]
//! fetches it with a maintained HTTP client (`ureq` over `rustls` with the
//! `ring` cryptography provider), streams the body to a `.part` file beside its
//! destination, checks the size bound and optionally the SHA-256, and only then
//! moves the file into place.
//!
//! # What the caller can rely on
//!
//! * **The destination never names a partial file.** The body is written to
//!   `<destination file name>.part` (so `model.bin` becomes `model.bin.part`)
//!   and renamed into place only after the body has been flushed, synced and
//!   verified. Any failure or cancellation removes the part file and leaves
//!   neither the destination nor the part behind.
//! * **No network happens except here.** Nothing else in this crate or in the
//!   app opens a socket; a download is always a direct consequence of someone
//!   calling [`Downloader::download`].
//! * **Cancellation is prompt.** The caller owns an [`AtomicBool`]; it is read
//!   before every chunk is written and again after the progress callback, so a
//!   cancel is noticed within one chunk (64 KiB) rather than at the end.
//! * **The transfer is encrypted unless it stays on this machine.** `https://`
//!   is the only address allowed for anything on the network, because a model
//!   fetched in the clear can be replaced in transit. Plain `http://` is
//!   accepted only for loopback hosts — `127.0.0.1`, `localhost`, `[::1]` — so
//!   local development and the test suite work without a certificate; any
//!   other `http://` address is refused with [`DownloadError::InsecureUrl`]
//!   before a socket is opened. The same rule holds for redirects: a `https`
//!   request carries `https_only`, so ureq refuses to follow a redirect that
//!   would drop back to plain HTTP.
//!
//! # Certificates
//!
//! [`Downloader::new`] verifies servers against the Mozilla root store bundled
//! through `webpki-roots` in `rustls`, using the `ring` provider (no C
//! toolchain or NASM is needed to build it). Verification is never disabled.
//! [`Downloader::with_agent`] exists so a caller — in practice a test — can
//! supply an agent that trusts one extra certificate instead of the world.
//!
//! # Size bound and truncation
//!
//! When the response carries `Content-Length`, [`DownloadSpec::max_bytes`] is
//! checked before a single body byte is read, and the body is expected to be
//! exactly that long: a shorter body is [`DownloadError::Truncated`] rather
//! than a smaller-but-finished file. A chunked or length-less response is
//! bounded incrementally, chunk by chunk, and [`DownloadError::TooLarge`] stops
//! the transfer as soon as the bound is crossed.

use std::cmp;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ureq::tls::TlsConfig;

/// How long a whole download may take before it fails.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How much body is read, written and reported per step.
const CHUNK_BYTES: usize = 64 * 1024;

/// One model to fetch and where it should end up.
///
/// `destination` is the final path, including the file name; the transfer
/// happens in `<destination file name>.part` next to it. `sha256` is the
/// expected digest of the whole body, when the caller knows it. `max_bytes` is
/// an upper bound on the body, when the caller has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSpec {
    /// `https://` URL to fetch, or an `http://` URL on a loopback host.
    pub url: String,
    /// Final path of the installed file.
    pub destination: PathBuf,
    /// Expected SHA-256 of the body, or `None` to skip verification.
    pub sha256: Option<[u8; 32]>,
    /// Largest body accepted, or `None` for no bound.
    pub max_bytes: Option<u64>,
}

/// Progress of one transfer, reported after every chunk is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Bytes written to the part file so far; always at least one.
    pub downloaded: u64,
    /// Body size announced by the server, when it announced one.
    pub total: Option<u64>,
}

/// Why a model download did not finish.
///
/// Every variant leaves no destination and no `.part` file behind, so a caller
/// can report the failure and offer a retry without cleaning anything up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    /// The URL does not parse as `scheme://host/path`.
    InvalidUrl(String),
    /// The URL names a scheme other than `http` or `https`.
    UnsupportedScheme(String),
    /// The URL would fetch a model in the clear from a host that is not this
    /// machine; `https` is required there.
    InsecureUrl(String),
    /// The server could not be reached.
    Connect(String),
    /// The encrypted connection was refused or its certificate did not verify.
    Tls(String),
    /// The server answered with something other than 200.
    HttpStatus(u16),
    /// Reading, writing or parsing the transfer failed.
    Io(String),
    /// The body exceeds the size the caller allowed.
    TooLarge {
        /// The limit that would be exceeded, in bytes.
        limit: u64,
    },
    /// The body ended before the announced `Content-Length`.
    Truncated {
        /// Length the server announced.
        expected: u64,
        /// Length that actually arrived.
        got: u64,
    },
    /// The body does not hash to the expected SHA-256.
    ChecksumMismatch,
    /// The caller's [`AtomicBool`] was set before the transfer finished.
    Cancelled,
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(detail) => write!(
                f,
                "the model download address is not valid: {detail}. Use a full \
                 `https://host/path` address."
            ),
            Self::UnsupportedScheme(scheme) => write!(
                f,
                "this build cannot fetch `{scheme}://` addresses: only `https://` (and plain \
                 `http://` on this machine) is supported. Use an `https://` address for the model."
            ),
            Self::InsecureUrl(url) => write!(
                f,
                "`{url}` would download the model over plain `http://` from another machine, \
                 where it could be replaced in transit. Plain `http://` is allowed only for \
                 loopback addresses (127.0.0.1, localhost, [::1]); use an `https://` address."
            ),
            Self::Connect(detail) => write!(
                f,
                "the model server could not be reached: {detail}. Check the address and the \
                 network connection."
            ),
            Self::Tls(detail) => write!(
                f,
                "the encrypted connection to the model server failed: {detail}. The server's \
                 certificate could not be verified; check the address and this computer's clock."
            ),
            Self::HttpStatus(code) => write!(
                f,
                "the model server answered with HTTP {code}. The model may have moved; check its \
                 address."
            ),
            Self::Io(detail) => write!(
                f,
                "the model download failed while reading or writing: {detail}."
            ),
            Self::TooLarge { limit } => write!(
                f,
                "the model is larger than the {limit} bytes allowed. Raise the limit or choose a \
                 smaller model."
            ),
            Self::Truncated { expected, got } => write!(
                f,
                "the model download ended early: the server announced {expected} bytes and sent \
                 {got}. Try again, or download the model from another mirror."
            ),
            Self::ChecksumMismatch => write!(
                f,
                "the downloaded model does not match its checksum, so it was discarded. The file \
                 on the server may be damaged or replaced; do not use it."
            ),
            Self::Cancelled => write!(f, "the model download was cancelled before it finished."),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Performs one download at a time; cheap to build and to reuse.
///
/// The state is a `ureq` agent (connection pool, TLS roots, timeouts) and the
/// timeout used to rebuild it. `&Downloader` is all a download needs, so one
/// value can be shared between threads; a single instance serialises nothing.
pub struct Downloader {
    agent: ureq::Agent,
    timeout: Duration,
}

impl Downloader {
    /// A downloader that verifies certificates against the bundled roots with
    /// [`DEFAULT_TIMEOUT`].
    pub fn new() -> Self {
        Self {
            agent: build_agent(DEFAULT_TIMEOUT),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Replace the timeout and rebuild the agent around it.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.agent = build_agent(timeout);
        self
    }

    /// Use a caller-built agent — for a test that trusts its own certificate,
    /// for instance — instead of the default one.
    ///
    /// The agent's own configuration, including its trust roots and timeout,
    /// is used as given; the URL policy still applies. Building the agent is
    /// the caller's responsibility (`Downloader::new` shows what a verifying
    /// agent needs).
    pub fn with_agent(agent: ureq::Agent) -> Self {
        Self {
            agent,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Fetch `spec` into `spec.destination`, calling `on_progress` per chunk and
    /// stopping as soon as `cancel` is set.
    ///
    /// On success the destination exists, holds the complete verified body, and
    /// no `.part` file remains. On any error — including a cancel, a checksum
    /// mismatch or a short body — neither the destination nor the part exists
    /// (an already-installed destination is replaced only after verification,
    /// so a failed update keeps nothing it cannot vouch for).
    pub fn download<F: FnMut(Progress)>(
        &self,
        spec: &DownloadSpec,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<(), DownloadError> {
        let target = Target::parse(&spec.url)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }

        let part = part_path(&spec.destination)?;
        create_parent_dirs(&spec.destination)?;

        let result = self.transfer(&target, spec, &part, cancel, &mut on_progress);
        if result.is_err() {
            // Best effort: a failed transfer must not leave a part file behind.
            let _ = fs::remove_file(&part);
        }
        result
    }

    /// The transfer proper, from request to installed file.
    fn transfer<F: FnMut(Progress)>(
        &self,
        target: &Target,
        spec: &DownloadSpec,
        part: &Path,
        cancel: &AtomicBool,
        on_progress: &mut F,
    ) -> Result<(), DownloadError> {
        // `https_only` also applies to every redirect hop, so a `https` URL
        // cannot be silently downgraded to plain `http` after the check above.
        let response = self
            .agent
            .get(target.url.as_str())
            .config()
            .https_only(!target.loopback_http)
            .build()
            .call()
            .map_err(map_error)?;

        let status = response.status().as_u16();
        if status != 200 {
            return Err(DownloadError::HttpStatus(status));
        }

        let announced = response.body().content_length();
        if let (Some(limit), Some(length)) = (spec.max_bytes, announced)
            && length > limit
        {
            return Err(DownloadError::TooLarge { limit });
        }

        let mut reader = response.into_body().into_reader();
        let file = File::create(part).map_err(io_error)?;
        let mut sink = Sink {
            file,
            hasher: Sha256::new(),
            downloaded: 0,
            total: announced,
            max_bytes: spec.max_bytes,
            cancel,
            on_progress,
        };
        copy_body(&mut reader, &mut sink, announced)?;

        sink.file.flush().map_err(io_error)?;
        sink.file.sync_all().map_err(io_error)?;
        let digest = sink.hasher.finish();

        if let Some(expected) = spec.sha256
            && digest != expected
        {
            return Err(DownloadError::ChecksumMismatch);
        }

        // Windows refuses to rename over an existing file, so the old copy goes
        // first — and only now, after the new body is complete and verified.
        match fs::remove_file(&spec.destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        fs::rename(part, &spec.destination).map_err(io_error)?;
        Ok(())
    }
}

impl Default for Downloader {
    fn default() -> Self {
        Self::new()
    }
}

/// A verifying agent: bundled Mozilla roots, the `ring` provider, statuses left
/// for the caller to inspect.
fn build_agent(timeout: Duration) -> ureq::Agent {
    let tls = TlsConfig::builder()
        // `rustls-no-provider` means nothing installs a provider for us, so it
        // is passed explicitly here.
        .unversioned_rustls_crypto_provider(crypto_provider())
        .build();
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        // A 404 is a download failure with its own message, not a `ureq` error.
        .http_status_as_error(false)
        .tls_config(tls)
        .build()
        .new_agent()
}

/// The `ring` cryptography provider.
///
/// `ring` is the only provider this build can compile: the alternative,
/// `aws-lc-rs`, needs NASM on Windows. rustls deprecates `ring`'s default
/// provider because it has no post-quantum key exchange yet; that trade is
/// accepted here rather than requiring a C/assembly toolchain on every build
/// machine.
#[expect(
    deprecated,
    reason = "ring is the only provider this build can compile without NASM"
)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A URL already checked against the download policy.
struct Target {
    url: String,
    /// `http://` to a loopback host: the only plain-HTTP case allowed.
    loopback_http: bool,
}

impl Target {
    /// Check `url` without touching the network.
    fn parse(url: &str) -> Result<Self, DownloadError> {
        if url.chars().any(char::is_whitespace) {
            return Err(DownloadError::InvalidUrl(format!(
                "`{url}` contains whitespace"
            )));
        }
        let (scheme, rest) = url.split_once("://").ok_or_else(|| {
            DownloadError::InvalidUrl(format!("`{url}` has no scheme; expected `https://`"))
        })?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(DownloadError::UnsupportedScheme(scheme));
        }

        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(DownloadError::InvalidUrl(format!("`{url}` has no host")));
        }
        if path.is_empty() {
            return Err(DownloadError::InvalidUrl(format!("`{url}` has no path")));
        }

        let loopback_http = scheme == "http" && is_loopback(host_of(authority));
        if scheme == "http" && !loopback_http {
            return Err(DownloadError::InsecureUrl(url.to_string()));
        }
        Ok(Self {
            url: url.to_string(),
            loopback_http,
        })
    }
}

/// The host part of an authority, without user info, brackets or port.
fn host_of(authority: &str) -> &str {
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => host,
        None => authority,
    };
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split_once(']').map_or(authority, |(host, _)| host);
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

/// Whether `host` names this machine.
fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// Translate a `ureq` failure into the download's own error type.
fn map_error(error: ureq::Error) -> DownloadError {
    match error {
        // Reachable only if a caller's agent turned statuses into errors.
        ureq::Error::StatusCode(code) => DownloadError::HttpStatus(code),
        ureq::Error::Tls(detail) => DownloadError::Tls(detail.to_string()),
        ureq::Error::Rustls(detail) => DownloadError::Tls(detail.to_string()),
        ureq::Error::RequireHttpsOnly(url) => DownloadError::InsecureUrl(url),
        ureq::Error::BadUri(detail) => DownloadError::InvalidUrl(detail),
        ureq::Error::HostNotFound => DownloadError::Connect("the host name did not resolve".into()),
        ureq::Error::Timeout(_) => {
            DownloadError::Connect("the server did not answer within the time allowed".into())
        }
        ureq::Error::ConnectionFailed => {
            DownloadError::Connect("the connection was refused".into())
        }
        ureq::Error::Io(detail) => DownloadError::Connect(detail.to_string()),
        other => DownloadError::Connect(other.to_string()),
    }
}

/// The writable side of one transfer: part file, running hash and counters.
struct Sink<'a, F: FnMut(Progress)> {
    file: File,
    hasher: Sha256,
    downloaded: u64,
    total: Option<u64>,
    max_bytes: Option<u64>,
    cancel: &'a AtomicBool,
    on_progress: &'a mut F,
}

impl<F: FnMut(Progress)> Sink<'_, F> {
    /// Write one body chunk and report it.
    ///
    /// The cancel flag is read before the write and again after the callback, so
    /// a caller that cancels from inside `on_progress` is noticed immediately
    /// rather than at the next chunk.
    fn push(&mut self, data: &[u8]) -> Result<(), DownloadError> {
        if let Some(limit) = self.max_bytes
            && self.downloaded.saturating_add(data.len() as u64) > limit
        {
            return Err(DownloadError::TooLarge { limit });
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }

        self.file.write_all(data).map_err(io_error)?;
        self.hasher.update(data);
        self.downloaded += data.len() as u64;
        (self.on_progress)(Progress {
            downloaded: self.downloaded,
            total: self.total,
        });

        if self.cancel.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }
        Ok(())
    }
}

/// Copy the response body into the part file, chunk by chunk.
///
/// A body shorter than its announced `Content-Length` is
/// [`DownloadError::Truncated`], whether the client notices it at end of stream
/// or as a read error from the broken connection.
fn copy_body<R: Read, F: FnMut(Progress)>(
    reader: &mut R,
    sink: &mut Sink<'_, F>,
    announced: Option<u64>,
) -> Result<(), DownloadError> {
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                return Err(match announced {
                    Some(expected) if sink.downloaded < expected => DownloadError::Truncated {
                        expected,
                        got: sink.downloaded,
                    },
                    _ => io_error(error),
                });
            }
        };
        sink.push(&buffer[..read])?;
    }
    match announced {
        Some(expected) if sink.downloaded < expected => Err(DownloadError::Truncated {
            expected,
            got: sink.downloaded,
        }),
        _ => Ok(()),
    }
}

/// The part path: the destination's file name with `.part` appended.
fn part_path(destination: &Path) -> Result<PathBuf, DownloadError> {
    let name = destination.file_name().ok_or_else(|| {
        DownloadError::Io(format!(
            "`{}` has no file name to install the model under",
            destination.display()
        ))
    })?;
    let mut part_name = name.to_os_string();
    part_name.push(".part");
    Ok(destination.with_file_name(part_name))
}

/// Create the destination's parent directory, if it has one to create.
fn create_parent_dirs(destination: &Path) -> Result<(), DownloadError> {
    let Some(parent) = destination.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(io_error)
}

/// Fold an [`std::io::Error`] into the download's own error type.
fn io_error(error: std::io::Error) -> DownloadError {
    DownloadError::Io(error.to_string())
}

/// SHA-256 of `bytes`, as a lowercase hex string.
///
/// This is the digest [`DownloadSpec::sha256`] compares against, so a caller can
/// check a file it already trusts and store the result.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut sha = Sha256::new();
    sha.update(bytes);
    to_hex(&sha.finish())
}

/// Render a digest as lowercase hex, the same shape [`sha256_hex`] returns.
pub(crate) fn to_hex(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            text.push_str(&format!("{byte:02x}"));
            text
        })
}

/// A minimal, dependency-free SHA-256 (FIPS 180-4).
#[derive(Debug, Clone)]
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Sha256 {
    /// The initial hash state.
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buffer: [0; 64],
            buffered: 0,
            length: 0,
        }
    }

    /// Feed `data` into the hash.
    fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        let mut data = data;

        if self.buffered > 0 {
            let want = cmp::min(64 - self.buffered, data.len());
            self.buffer[self.buffered..self.buffered + want].copy_from_slice(&data[..want]);
            self.buffered += want;
            data = &data[want..];
            if self.buffered == 64 {
                let block = self.buffer;
                compress(&mut self.state, &block);
                self.buffered = 0;
            }
        }

        let (blocks, rest) = data.as_chunks::<64>();
        for block in blocks {
            compress(&mut self.state, block);
        }

        if !rest.is_empty() {
            self.buffer[..rest.len()].copy_from_slice(rest);
            self.buffered = rest.len();
        }
    }

    /// Pad and finish, returning the 32-byte digest.
    fn finish(mut self) -> [u8; 32] {
        let bit_length = self.length.wrapping_mul(8);
        let mut padding = Vec::with_capacity(72);
        padding.push(0x80_u8);
        let remainder = (self.length.wrapping_add(1)) % 64;
        let zeros = if remainder <= 56 {
            56 - remainder
        } else {
            64 + 56 - remainder
        };
        padding.extend_from_slice(&vec![0_u8; zeros as usize]);
        padding.extend_from_slice(&bit_length.to_be_bytes());
        // `update` would count the padding as data; append it raw instead.
        let mut data = padding;
        let mut buffered = self.buffered;
        while !data.is_empty() {
            let want = cmp::min(64 - buffered, data.len());
            self.buffer[buffered..buffered + want].copy_from_slice(&data[..want]);
            buffered += want;
            data.drain(..want);
            if buffered == 64 {
                let block = self.buffer;
                compress(&mut self.state, &block);
                buffered = 0;
            }
        }

        let mut digest = [0_u8; 32];
        for (slot, word) in digest
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.state.iter())
        {
            *slot = word.to_be_bytes();
        }
        digest
    }
}

/// The SHA-256 round constants.
const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// The SHA-256 compression function over one 64-byte block.
fn compress(state: &mut [u32; 8], block: &[u8]) {
    let mut w = [0_u32; 64];
    for (index, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[index] = u32::from_be_bytes(*chunk);
    }
    for index in 16..64 {
        let s0 =
            w[index - 15].rotate_right(7) ^ w[index - 15].rotate_right(18) ^ (w[index - 15] >> 3);
        let s1 =
            w[index - 2].rotate_right(17) ^ w[index - 2].rotate_right(19) ^ (w[index - 2] >> 10);
        w[index] = w[index - 16]
            .wrapping_add(s0)
            .wrapping_add(w[index - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for index in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[index])
            .wrapping_add(w[index]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
mod tests {
    use super::sha256_hex;

    #[test]
    fn sha256_matches_the_known_answer_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "empty input"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "the one-block vector"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            "the two-block vector, which exercises padding past 56 bytes"
        );
    }

    #[test]
    fn sha256_handles_inputs_longer_than_one_block() {
        // 1_000_000 * 'a' has a published digest; this is the standard
        // "million a" vector, built here in one allocation.
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
            "the million-'a' vector"
        );
    }

    #[test]
    fn sha256_matches_regardless_of_chunking() {
        // Feeding the same bytes in different slice sizes must give one digest.
        let data = b"the quick brown fox jumps over the lazy dog";
        let whole = sha256_hex(data);
        let mut split = super::Sha256::new();
        for part in data.chunks(7) {
            split.update(part);
        }
        let chunked = super::to_hex(&split.finish());
        assert_eq!(
            whole, chunked,
            "chunked feeding matches the one-shot digest"
        );
    }
}
