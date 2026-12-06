//! The external denoiser models Aura can download on request (D-20).
//!
//! The embedded RNNoise model is always present, so this catalog only covers the
//! optional external backends: `deep-filter.exe` and the LADSPA plugin. Each
//! entry pins the release URL, the exact size and the SHA-256, so
//! [`download`] can verify what it fetched before it is used. Nothing here runs
//! on its own: a download happens only when the person using the app asks for
//! one (D-17, D-20).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use crate::config::{self, BackendSelection};
use crate::download::{DownloadError, DownloadSpec, Downloader, Progress};

/// One optional model, with everything needed to fetch and verify it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelDownload {
    /// The backend this model enables once it is installed.
    pub selection: BackendSelection,
    /// File name the model is installed under, in [`config::tools_dir`].
    pub file_name: &'static str,
    /// `https://` address of the pinned release asset.
    pub url: &'static str,
    /// Expected SHA-256 of the whole file.
    pub sha256: [u8; 32],
    /// Exact size in bytes, used as the download bound.
    pub size_bytes: u64,
}

impl ModelDownload {
    /// The final path of the installed file.
    pub fn destination(&self) -> PathBuf {
        config::tools_dir().join(self.file_name)
    }

    /// Whether the file is already installed at [`destination`](Self::destination).
    pub fn installed(&self) -> bool {
        self.destination().is_file()
    }

    /// The download specification: the pinned URL, destination, checksum and size.
    pub fn spec(&self) -> DownloadSpec {
        DownloadSpec {
            url: self.url.to_string(),
            destination: self.destination(),
            sha256: Some(self.sha256),
            max_bytes: Some(self.size_bytes),
        }
    }
}

/// `deep-filter.exe`, the DeepFilterNet command-line tool.
pub const DEEP_FILTER_EXE: ModelDownload = ModelDownload {
    selection: BackendSelection::DeepFilterExe,
    file_name: config::DEEP_FILTER_EXE_NAME,
    url: "https://github.com/Rikorose/DeepFilterNet/releases/download/v0.5.6/deep-filter-0.5.6-x86_64-pc-windows-msvc.exe",
    sha256: hex32("75e11fa16445f560cb6b021521ddb89e89270d13b83089705d98776f58fd7915"),
    size_bytes: 26_912_256,
};

/// `deep_filter_ladspa.dll`, the DeepFilterNet LADSPA plugin.
pub const DEEP_FILTER_LADSPA: ModelDownload = ModelDownload {
    selection: BackendSelection::DeepFilterLadspa,
    file_name: config::DEEP_FILTER_LADSPA_DLL_NAME,
    url: "https://github.com/Rikorose/DeepFilterNet/releases/download/v0.5.6/deep_filter_ladspa-0.5.6-x86_64-pc-windows-msvc.dll",
    sha256: hex32("f97e34275eb884b6076a96d261683d2a43c6b2d97ddf9e346bc06f7c8057eb04"),
    size_bytes: 50_671_104,
};

/// Every optional model, in the order the Cleanup sheet lists them.
pub const ALL: &[ModelDownload] = &[DEEP_FILTER_EXE, DEEP_FILTER_LADSPA];

/// The model that enables `selection`, or `None` for the embedded model.
pub fn for_selection(selection: BackendSelection) -> Option<&'static ModelDownload> {
    ALL.iter().find(|model| model.selection == selection)
}

/// Fetch and verify `model`, reporting progress per chunk and stopping as soon
/// as `cancel` is set.
///
/// On success the file is in [`config::tools_dir`]; on any error, including a
/// cancel or a checksum mismatch, nothing is left behind (see
/// [`Downloader::download`]). This is the only place the app reaches the
/// network, and only because the person asked for the model (D-20).
pub fn download<F: FnMut(Progress)>(
    model: &ModelDownload,
    cancel: &AtomicBool,
    on_progress: F,
) -> Result<(), DownloadError> {
    Downloader::new().download(&model.spec(), cancel, on_progress)
}

/// Parse a 64-character SHA-256 hex string at compile time.
///
/// The `assert!`/`panic!` are evaluated during compilation, so a mistyped digest
/// is a build error rather than a failed download at runtime.
const fn hex32(hex: &str) -> [u8; 32] {
    let bytes = hex.as_bytes();
    assert!(bytes.len() == 64, "a SHA-256 digest is 64 hex characters");
    let mut digest = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        digest[i] = (nibble(bytes[i * 2]) << 4) | nibble(bytes[i * 2 + 1]);
        i += 1;
    }
    digest
}

/// The value of one lowercase or uppercase hex digit.
const fn nibble(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => panic!("not a hex digit"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::to_hex;

    #[test]
    fn the_pinned_digests_parse_and_render_back_to_their_hex() {
        // The hex helper must agree with the downloader's own formatter, or a
        // correct file would be rejected as a mismatch.
        assert_eq!(
            to_hex(&DEEP_FILTER_EXE.sha256),
            "75e11fa16445f560cb6b021521ddb89e89270d13b83089705d98776f58fd7915"
        );
        assert_eq!(
            to_hex(&DEEP_FILTER_LADSPA.sha256),
            "f97e34275eb884b6076a96d261683d2a43c6b2d97ddf9e346bc06f7c8057eb04"
        );
    }

    #[test]
    fn every_optional_model_is_in_the_catalog_and_named_for_the_tools_directory() {
        assert_eq!(ALL.len(), 2);
        for model in ALL {
            assert_eq!(
                for_selection(model.selection),
                Some(model),
                "each model maps back from its selection"
            );
            assert!(
                model.url.starts_with("https://"),
                "a model must be fetched encrypted"
            );
            assert!(
                model.destination().ends_with(model.file_name),
                "the file lands under the tools directory"
            );
            assert!(model.size_bytes > 0, "the size bound is real");
        }
        assert_eq!(
            for_selection(BackendSelection::Embedded),
            None,
            "the embedded model needs no download"
        );
    }

    #[test]
    fn the_spec_carries_the_pinned_checksum_and_bound() {
        let spec = DEEP_FILTER_EXE.spec();
        assert_eq!(spec.url, DEEP_FILTER_EXE.url);
        assert_eq!(spec.sha256, Some(DEEP_FILTER_EXE.sha256));
        assert_eq!(spec.max_bytes, Some(DEEP_FILTER_EXE.size_bytes));
        assert_eq!(spec.destination, DEEP_FILTER_EXE.destination());
    }
}
