//! DeepFilterNet run as a bundled executable, adapted through
//! [`DenoiseTool`](crate::external::DenoiseTool) (D-19).
//!
//! [`DeepFilterExeTool`] writes the take to a scratch WAV, runs
//! `deep-filter.exe` on it in a child process, and reads the processed WAV back.
//! Everything the seam promises — the caller's rate, the cleanup amount, the
//! length — is the adapter's work; this tool only ever sees 48 kHz mono audio.
//!
//! The CLI is given `-a 100` (full attenuation) because the adapter applies the
//! user's amount as a wet/dry mix afterwards. It is also given `-D`
//! (`--compensate-delay`), and the input is padded with [`MODEL_DELAY`] zeros:
//! the model delays its output by that many samples, so without compensation the
//! wet signal would lag the dry one and the mix would comb-filter. The padding
//! keeps the returned audio at the input length while the CLI removes the delay,
//! so the wet signal lines up with the dry signal sample for sample.
//!
//! A missing executable, a nonzero exit and a run that overruns its timeout are
//! reported as [`DenoiseError`] values, so the registry can fall back to the
//! embedded model instead of losing a take.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aura_io::{Wav, WavFormat, read_wav, write_wav};

use crate::config::{DEEP_FILTER_EXE_ENV, deep_filter_exe_path};
use crate::external::{DenoiseTool, ExternalBackend, run_with_timeout, tail};
use crate::{DenoiseError, ModelInfo};

/// Rate a [`DenoiseTool`] sees and returns, in Hz.
const TOOL_SAMPLE_RATE: u32 = 48_000;

/// Denoise amount handed to the CLI (`-a <dB>`); the adapter mixes the amount.
const ATTENUATION_DB: &str = "100";

/// Samples the DeepFilterNet 3 model delays its output by: the STFT window less
/// one hop (`960 - 480`) plus two lookahead hops (`2 * 480`). The CLI's
/// `--compensate-delay` removes exactly this much, so the input is padded by it
/// to keep the take's length after the slice.
const MODEL_DELAY: usize = 1_440;

/// Limit on one run when the caller does not set one.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How much of the tool's standard error is kept in a failure message.
const STDERR_TAIL_CHARS: usize = 2_000;

/// DeepFilterNet as the `deep-filter.exe` command-line tool (D-19).
///
/// Cheap to build and `Send + Sync`, so it can sit in a registry. The executable
/// is resolved once, at construction: from [`new`](Self::new)'s argument or from
/// [`config`](crate::config), and never re-read per take.
pub struct DeepFilterExeTool {
    exe: PathBuf,
    timeout: Duration,
}

impl DeepFilterExeTool {
    /// A tool that runs `exe`, giving each run [`DEFAULT_TIMEOUT`].
    pub fn new(exe: impl Into<PathBuf>) -> Self {
        Self {
            exe: exe.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// A tool at the configured location:
    /// [`DEEP_FILTER_EXE_ENV`](crate::config::DEEP_FILTER_EXE_ENV), else the
    /// documented install path.
    pub fn from_config() -> Self {
        Self::new(deep_filter_exe_path())
    }

    /// Stop a run after `timeout` and report [`DenoiseError::Timeout`].
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The executable this tool runs.
    pub fn exe(&self) -> &Path {
        &self.exe
    }
}

impl DenoiseTool for DeepFilterExeTool {
    fn info(&self) -> ModelInfo {
        ModelInfo {
            name: "DeepFilterNet3 (CLI)",
            version: "0.5.6",
            size_bytes: std::fs::metadata(&self.exe)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            sample_rate: TOOL_SAMPLE_RATE,
        }
    }

    fn available(&self) -> Result<(), DenoiseError> {
        if self.exe.is_file() {
            Ok(())
        } else {
            Err(DenoiseError::Unavailable(format!(
                "`{}` was not found; install deep-filter.exe there, or set `{DEEP_FILTER_EXE_ENV}` \
                 to the executable's path",
                self.exe.display()
            )))
        }
    }

    fn run(&self, input: &[f32]) -> Result<Vec<f32>, DenoiseError> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        self.available()?;

        let dir = tempfile::Builder::new()
            .prefix("aura-df-exe-")
            .tempdir()
            .map_err(|error| DenoiseError::Io(format!("no scratch directory: {error}")))?;
        let in_path = dir.path().join("input.wav");
        let out_dir = dir.path().join("out");

        // Pad the tail by the model's delay, then ask the CLI to remove it, so
        // the processed audio lines up with the dry signal and keeps its length.
        let mut padded = input.to_vec();
        padded.resize(input.len() + MODEL_DELAY, 0.0);
        write_wav(
            &in_path,
            &Wav {
                sample_rate: TOOL_SAMPLE_RATE,
                channels: 1,
                samples: padded,
            },
            WavFormat::F32,
        )
        .map_err(|error| {
            DenoiseError::Io(format!(
                "could not write `{}` for the tool: {error}",
                in_path.display()
            ))
        })?;
        std::fs::create_dir(&out_dir).map_err(|error| {
            DenoiseError::Io(format!(
                "could not create `{}` for the tool: {error}",
                out_dir.display()
            ))
        })?;

        let mut command = Command::new(&self.exe);
        command
            .arg("-a")
            .arg(ATTENUATION_DB)
            .arg("-D")
            .arg("-o")
            .arg(&out_dir)
            .arg(&in_path);

        let result = run_with_timeout(&mut command, self.timeout)?;
        if result.code != Some(0) {
            return Err(DenoiseError::Process {
                code: result.code,
                stderr: tail(&result.stderr, STDERR_TAIL_CHARS),
            });
        }

        // The CLI writes the processed file under the input's own name.
        let out_path = out_dir.join("input.wav");
        if !out_path.is_file() {
            return Err(DenoiseError::InvalidOutput(format!(
                "the tool wrote nothing to `{}`",
                out_path.display()
            )));
        }
        let wav = read_wav(&out_path).map_err(|error| {
            DenoiseError::Io(format!(
                "could not read `{}` back from the tool: {error}",
                out_path.display()
            ))
        })?;
        if wav.sample_rate != TOOL_SAMPLE_RATE || wav.channels != 1 {
            return Err(DenoiseError::InvalidOutput(format!(
                "the tool returned {} Hz with {} channel(s); {} Hz mono is required",
                wav.sample_rate, wav.channels, TOOL_SAMPLE_RATE
            )));
        }
        Ok(wav.samples)
    }
}

/// DeepFilterNet as a [`DenoiseBackend`](crate::DenoiseBackend), at the
/// configured executable.
pub fn backend() -> ExternalBackend<DeepFilterExeTool> {
    ExternalBackend::new(DeepFilterExeTool::from_config())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_executable_is_unavailable() {
        let tool = DeepFilterExeTool::new(r"C:\no-such\deep-filter.exe");
        let error = match tool.available() {
            Ok(()) => panic!("a nonexistent executable cannot be available"),
            Err(error) => error,
        };
        assert!(
            matches!(error, DenoiseError::Unavailable(_)),
            "got {error:?}"
        );
        let info = tool.info();
        assert_eq!(info.name, "DeepFilterNet3 (CLI)");
        assert_eq!(info.version, "0.5.6");
        assert_eq!(info.size_bytes, 0, "no file means no size");
        assert_eq!(info.sample_rate, 48_000);
    }

    #[cfg(windows)]
    #[test]
    fn a_run_that_overruns_the_timeout_is_stopped() {
        fn slow(timeout: Duration) -> DenoiseError {
            let mut command = Command::new("powershell.exe");
            command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 5"]);
            match run_with_timeout(&mut command, timeout) {
                Ok(result) => panic!(
                    "a five second sleep cannot finish in {} ms (code {:?})",
                    timeout.as_millis(),
                    result.code
                ),
                Err(error) => error,
            }
        }

        let started = std::time::Instant::now();
        let error = slow(Duration::from_millis(150));
        let elapsed = started.elapsed();
        assert!(
            matches!(error, DenoiseError::Timeout { .. }),
            "got {error:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "the child was killed at the timeout, not waited out ({elapsed:?})"
        );

        // A killed child leaves the helper usable: a second run times out too.
        let again = slow(Duration::from_millis(150));
        assert!(
            matches!(again, DenoiseError::Timeout { .. }),
            "got {again:?}"
        );
    }
}
