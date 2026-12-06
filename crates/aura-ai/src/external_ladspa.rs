//! DeepFilterNet loaded as a LADSPA plugin by the helper host, adapted through
//! [`DenoiseTool`](crate::external::DenoiseTool) (D-19, D-20).
//!
//! A LADSPA plugin is native code, and loading native code needs `unsafe`, which
//! this crate forbids. So the FFI lives in a separate program,
//! `aura-ladspa-host` (crate `aura-ladspa-host`), and
//! [`DeepFilterLadspaTool`] drives it exactly as the `deep-filter.exe` adapter
//! drives that CLI: write the take to a scratch WAV, run the helper over it, read
//! the result back. A plugin that crashes or hangs kills only the helper process,
//! which arrives here as a [`DenoiseError`] so the registry can fall back to the
//! embedded model.
//!
//! Everything the seam promises — the caller's rate, the cleanup amount, the
//! length — is the adapter's work; the plugin only ever sees 48 kHz mono audio.
//!
//! The helper's command line is the contract between the two crates:
//!
//! ```text
//! aura-ladspa-host <DLL> <input.wav> <output.wav>
//! ```
//!
//! The helper picks the plugin's mono descriptor (`deep_filter_mono`) and asks
//! for its strongest reduction (`100 dB`); the adapter mixes in the user's amount
//! afterwards, so the plugin's own setting is never the user's setting.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aura_io::{Wav, WavFormat, read_wav, write_wav};

use crate::config::{
    DEEP_FILTER_LADSPA_DLL_ENV, LADSPA_HOST_EXE_ENV, deep_filter_ladspa_dll_path,
    ladspa_host_exe_path,
};
use crate::external::{DenoiseTool, ExternalBackend, run_with_timeout};
use crate::{DenoiseError, ModelInfo};

/// Rate a [`DenoiseTool`] sees and returns, in Hz.
const TOOL_SAMPLE_RATE: u32 = 48_000;

/// Limit on one run when the caller does not set one.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// DeepFilterNet as a LADSPA plugin, hosted by `aura-ladspa-host` (D-20).
///
/// Cheap to build and `Send + Sync`, so it can sit in a registry. Both paths are
/// resolved once, at construction: from [`new`](Self::new)'s arguments or from
/// [`config`](crate::config), and never re-read per take.
pub struct DeepFilterLadspaTool {
    plugin: PathBuf,
    host: PathBuf,
    timeout: Duration,
}

impl DeepFilterLadspaTool {
    /// A tool that loads `plugin` with `host`, giving each run
    /// [`DEFAULT_TIMEOUT`].
    pub fn new(plugin: impl Into<PathBuf>, host: impl Into<PathBuf>) -> Self {
        Self {
            plugin: plugin.into(),
            host: host.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// A tool at the configured locations: the plugin from
    /// [`DEEP_FILTER_LADSPA_DLL_ENV`](crate::config::DEEP_FILTER_LADSPA_DLL_ENV)
    /// or the documented install path, and the helper from
    /// [`LADSPA_HOST_EXE_ENV`](crate::config::LADSPA_HOST_EXE_ENV) or beside
    /// this executable.
    pub fn from_config() -> Self {
        Self::new(deep_filter_ladspa_dll_path(), ladspa_host_exe_path())
    }

    /// Stop a run after `timeout` and report [`DenoiseError::Timeout`].
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The plugin this tool loads.
    pub fn plugin(&self) -> &Path {
        &self.plugin
    }

    /// The helper program that loads it.
    pub fn host(&self) -> &Path {
        &self.host
    }
}

impl DenoiseTool for DeepFilterLadspaTool {
    fn info(&self) -> ModelInfo {
        ModelInfo {
            name: "DeepFilterNet3 (LADSPA)",
            version: "0.5.6",
            size_bytes: std::fs::metadata(&self.plugin)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            sample_rate: TOOL_SAMPLE_RATE,
        }
    }

    fn available(&self) -> Result<(), DenoiseError> {
        if !self.plugin.is_file() {
            return Err(DenoiseError::Unavailable(format!(
                "`{}` was not found; install the DeepFilterNet LADSPA plugin there, or set \
                 `{DEEP_FILTER_LADSPA_DLL_ENV}` to the plugin's path",
                self.plugin.display()
            )));
        }
        if !self.host.is_file() {
            return Err(DenoiseError::Unavailable(format!(
                "`{}` (the LADSPA helper) was not found; build `aura-ladspa-host` beside the app, \
                 or set `{LADSPA_HOST_EXE_ENV}` to it",
                self.host.display()
            )));
        }
        Ok(())
    }

    fn run(&self, input: &[f32]) -> Result<Vec<f32>, DenoiseError> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        self.available()?;

        let dir = tempfile::Builder::new()
            .prefix("aura-df-ladspa-")
            .tempdir()
            .map_err(|error| DenoiseError::Io(format!("no scratch directory: {error}")))?;
        let in_path = dir.path().join("input.wav");
        let out_path = dir.path().join("output.wav");

        write_wav(
            &in_path,
            &Wav {
                sample_rate: TOOL_SAMPLE_RATE,
                channels: 1,
                samples: input.to_vec(),
            },
            WavFormat::F32,
        )
        .map_err(|error| {
            DenoiseError::Io(format!(
                "could not write `{}` for the helper: {error}",
                in_path.display()
            ))
        })?;

        let mut command = Command::new(&self.host);
        command.arg(&self.plugin).arg(&in_path).arg(&out_path);

        let result = run_with_timeout(&mut command, self.timeout)?;
        if result.code != Some(0) {
            return Err(DenoiseError::Process {
                code: result.code,
                stderr: result.stderr.trim().to_string(),
            });
        }

        if !out_path.is_file() {
            return Err(DenoiseError::InvalidOutput(format!(
                "the LADSPA helper wrote nothing to `{}`",
                out_path.display()
            )));
        }
        let wav = read_wav(&out_path).map_err(|error| {
            DenoiseError::Io(format!(
                "could not read `{}` back from the helper: {error}",
                out_path.display()
            ))
        })?;
        if wav.sample_rate != TOOL_SAMPLE_RATE || wav.channels != 1 {
            return Err(DenoiseError::InvalidOutput(format!(
                "the helper returned {} Hz with {} channel(s); {} Hz mono is required",
                wav.sample_rate, wav.channels, TOOL_SAMPLE_RATE
            )));
        }
        Ok(wav.samples)
    }
}

/// DeepFilterNet as a [`DenoiseBackend`](crate::DenoiseBackend), at the
/// configured plugin and helper.
pub fn backend() -> ExternalBackend<DeepFilterLadspaTool> {
    ExternalBackend::new(DeepFilterLadspaTool::from_config())
}
