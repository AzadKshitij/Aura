//! Running a denoise model that lives outside this process (D-19).
//!
//! An external model — a bundled executable — is adapted to the in-process
//! [`DenoiseBackend`] seam by [`ExternalBackend`]. The adapter owns everything
//! the seam requires and a tool must not: rate conversion, the wet/dry amount,
//! length preservation and sanitising. A tool therefore only sees 48 kHz mono
//! audio and returns 48 kHz mono audio; it never needs to know the caller's rate
//! or the cleanup amount.
//!
//! Failures are reported as [`DenoiseError`] values, so the registry can fall
//! back to the embedded model instead of losing a take. Nothing here touches the
//! UI or the document layer.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{
    DenoiseBackend, DenoiseError, MODEL_SAMPLE_RATE, ModelInfo, resample_to, sanitize_sample,
    scaled_len, strength_from_db,
};

/// Interval between checks that a child process has exited.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// One external denoiser: an executable or a plugin behind a host.
///
/// Implementations are cheap values stored in an [`ExternalBackend`]; they are
/// `Send + Sync` so the registry can keep them in a [`OnceLock`].
///
/// [`OnceLock`]: std::sync::OnceLock
pub trait DenoiseTool: Send + Sync {
    /// Metadata shown in the UI's "On device" chip (CLN-02).
    fn info(&self) -> ModelInfo;
    /// Whether the tool can run right now: its executable, plugin and model
    /// files are present and usable.
    ///
    /// The default is available. Return [`DenoiseError::Unavailable`] with a
    /// path and a hint so the caller can tell the user what to install.
    fn available(&self) -> Result<(), DenoiseError> {
        Ok(())
    }
    /// Denoise one take.
    ///
    /// `input` is always 48 kHz mono, finite `f32` samples with the caller's
    /// length, and never empty or all zero. The return value must be 48 kHz
    /// mono `f32` of the same length; the adapter pads or truncates a shorter or
    /// longer result rather than failing.
    fn run(&self, input: &[f32]) -> Result<Vec<f32>, DenoiseError>;
}

/// Adapts a [`DenoiseTool`] to the in-process [`DenoiseBackend`] seam (D-19).
///
/// The adapter does the work the seam promises: it sanitises the input, moves it
/// to the tool's 48 kHz rate, applies the cleanup amount as a wet/dry mix, and
/// returns audio of exactly the caller's length at the caller's rate.
pub struct ExternalBackend<T: DenoiseTool> {
    tool: T,
}

impl<T: DenoiseTool> ExternalBackend<T> {
    /// Wrap `tool` as a [`DenoiseBackend`].
    pub fn new(tool: T) -> Self {
        Self { tool }
    }
}

impl<T: DenoiseTool> DenoiseBackend for ExternalBackend<T> {
    fn info(&self) -> ModelInfo {
        self.tool.info()
    }

    fn available(&self) -> bool {
        self.tool.available().is_ok()
    }

    fn denoise(
        &self,
        input: &[f32],
        sample_rate: u32,
        reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        if sample_rate == 0 {
            return Ok(input.to_vec());
        }

        // Non-finite samples become silence; working samples sit in a safe range.
        let dry: Vec<f32> = input
            .iter()
            .map(|&sample| sanitize_sample(sample))
            .collect();

        // Pure silence stays bit-exact silence and never needs the tool.
        if dry.iter().all(|&sample| sample == 0.0) {
            return Ok(vec![0.0; dry.len()]);
        }

        // A missing tool is reported before any work is done.
        self.tool.available()?;

        let strength = strength_from_db(reduction_db);

        // Move to the tool's rate, keeping the dry signal there for the mix.
        let at_48 = if sample_rate == MODEL_SAMPLE_RATE {
            dry.clone()
        } else {
            let target = scaled_len(dry.len(), sample_rate, MODEL_SAMPLE_RATE);
            resample_to(&dry, target)
        };

        let mut wet = self.tool.run(&at_48)?;
        if wet.iter().any(|sample| !sample.is_finite()) {
            return Err(DenoiseError::InvalidOutput(
                "the tool returned a sample that is not a finite number".to_string(),
            ));
        }

        // A tool's length is not guaranteed; pad or truncate so the mix pairs up.
        wet.resize(at_48.len(), 0.0);
        for sample in &mut wet {
            *sample = sanitize_sample(*sample);
        }

        // Wet/dry mix at the tool's rate; strength is applied once.
        let mixed: Vec<f32> = at_48
            .iter()
            .zip(wet.iter())
            .map(|(&dry, &wet)| dry + strength * (wet - dry))
            .collect();

        // Back to the caller's rate, then pin the length and sanitise.
        let mut out = if sample_rate == MODEL_SAMPLE_RATE {
            mixed
        } else {
            resample_to(&mixed, dry.len())
        };
        out.truncate(dry.len());
        if out.len() < dry.len() {
            out.resize(dry.len(), 0.0);
        }
        for sample in &mut out {
            *sample = sanitize_sample(*sample);
        }
        Ok(out)
    }
}

/// What a finished child process left behind.
pub struct CommandResult {
    /// Exit code, or `None` when the process was ended without one.
    pub code: Option<i32>,
    /// Everything the process wrote on standard error, as UTF-8 (lossy).
    pub stderr: String,
}

/// Run `command` to completion, stopping it at `timeout`.
///
/// Standard output goes nowhere (a tool's audio arrives through its output
/// file, never stdout) and standard error is captured, so a failure can be
/// shown to the user. A nonzero exit code is **not** an error here: the caller
/// decides whether the code means failure.
pub fn run_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<CommandResult, DenoiseError> {
    command.stdout(Stdio::null()).stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            DenoiseError::Unavailable(format!("`{}` does not exist", executable_label(command)))
        } else {
            DenoiseError::Io(format!("`{}`: {error}", executable_label(command)))
        }
    })?;

    // Drain stderr on its own thread: a tool that logs a lot would otherwise
    // block on a full pipe while we wait for it.
    let stderr_pipe = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = stderr_pipe {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        text
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(DenoiseError::Timeout {
                        secs: timeout.as_secs().max(1),
                    });
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(DenoiseError::Io(format!(
                    "`{}`: {error}",
                    executable_label(command)
                )));
            }
        }
    };

    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(CommandResult {
        code: status.code(),
        stderr,
    })
}

/// How to name the command's executable in a message to the user.
fn executable_label(command: &Command) -> String {
    command.get_program().to_string_lossy().into_owned()
}

/// The last `max_chars` of `text`, for a failure message.
///
/// A long log is cut from the front, which is where a banner sits and where the
/// actual error is not. Counting characters (not bytes) keeps a multi-byte
/// message whole.
pub fn tail(text: &str, max_chars: usize) -> String {
    let excess = text.chars().count().saturating_sub(max_chars);
    text.chars().skip(excess).collect()
}

#[cfg(test)]
mod tests {
    use super::tail;

    #[test]
    fn the_tail_keeps_the_end_of_a_long_message() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("0123456789", 4), "6789");
        assert_eq!(tail("", 4), "");
        assert_eq!(tail("éééé", 2), "éé", "characters, not bytes");
    }
}
