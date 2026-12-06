//! `aura-ladspa-host`: run the DeepFilterNet LADSPA plugin out of process.
//!
//! The app and `aura-ai` stay `#![forbid(unsafe_code)]`; the only FFI lives in
//! this helper's [`ffi`] module, behind a process boundary so a plugin crash or
//! hang costs one child, not a take (D-19).
//!
//! Usage, with exactly three arguments:
//!
//! ```text
//! aura-ladspa-host <plugin.dll> <input.wav> <output.wav>
//! ```
//!
//! The input must be 48 kHz mono; the output is written as 48 kHz mono 32-bit
//! float with the same number of samples. Exit codes: `0` success, `2` bad
//! arguments, `3` bad input or a plugin failure.

#![deny(unsafe_op_in_unsafe_fn)]

mod ffi;

use std::path::PathBuf;
use std::process::ExitCode;

use aura_io::{Wav, WavFormat, read_wav, write_wav};

/// Sample rate the plugin runs at, in Hz.
const RATE: u32 = 48_000;

/// Usage line, shown on a bad command line.
const USAGE: &str = "usage: aura-ladspa-host <plugin.dll> <input.wav> <output.wav>";

/// A failure to report, with the exit code that goes with it.
struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    /// Wrong command line: exit `2`.
    fn usage() -> Self {
        Self {
            code: 2,
            message: USAGE.to_string(),
        }
    }

    /// Bad audio or a plugin failure: exit `3`.
    fn processing(message: impl Into<String>) -> Self {
        Self {
            code: 3,
            message: message.into(),
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("aura-ladspa-host: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

/// Parse the arguments, denoise the WAV and write the result.
fn run() -> Result<(), Failure> {
    let mut arguments = std::env::args_os().skip(1);
    let (Some(dll), Some(input), Some(output), None) = (
        arguments.next(),
        arguments.next(),
        arguments.next(),
        arguments.next(),
    ) else {
        return Err(Failure::usage());
    };

    let dll = PathBuf::from(dll);
    let input_path = PathBuf::from(input);
    let output_path = PathBuf::from(output);

    let wav = read_wav(&input_path).map_err(|error| {
        Failure::processing(format!("cannot read `{}`: {error}", input_path.display()))
    })?;
    if wav.sample_rate != RATE {
        return Err(Failure::processing(format!(
            "`{}` is {} Hz; the LADSPA host needs 48000 Hz",
            input_path.display(),
            wav.sample_rate
        )));
    }
    if wav.channels != 1 {
        return Err(Failure::processing(format!(
            "`{}` has {} channels; the LADSPA host needs mono",
            input_path.display(),
            wav.channels
        )));
    }

    let samples = ffi::process(&dll, &wav.samples).map_err(Failure::processing)?;

    let output_wav = Wav {
        sample_rate: RATE,
        channels: 1,
        samples,
    };
    write_wav(&output_path, &output_wav, WavFormat::F32).map_err(|error| {
        Failure::processing(format!("cannot write `{}`: {error}", output_path.display()))
    })?;
    Ok(())
}
