//! Aura I/O: WAV/FLAC read and write, export.
//!
//! v1 implements RIFF/WAVE reading and writing with no dependencies beyond the
//! FLAC encoder. Audio is held in memory as interleaved `f32` samples in
//! `-1.0..=1.0`; recordings are streamed to disk with [`WavWriter`] instead.
//! [`export`] turns already-rendered samples into a finished WAV or FLAC file
//! through a `.part` file, reporting progress and honouring cancellation.
//!
//! ```no_run
//! use std::path::Path;
//! use std::sync::atomic::AtomicBool;
//! use aura_io::{ExportFormat, WavFormat, export, read_wav};
//!
//! # fn main() -> Result<(), aura_io::IoError> {
//! let wav = read_wav(Path::new("take.wav"))?;
//! let cancel = AtomicBool::new(false);
//! let report = export(
//!     Path::new("take.flac"),
//!     &wav,
//!     ExportFormat::Flac,
//!     &mut |fraction| println!("{:.0}%", fraction * 100.0),
//!     &cancel,
//! )?;
//! println!("{} bytes in {:.2} s", report.bytes, report.duration_secs);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod audio;
pub mod export;
mod recover;
pub mod wav;

pub use audio::{
    AudioInfo, ImportLimits, SUPPORTED_EXTENSIONS, is_supported_audio, probe_audio, read_audio,
    read_audio_limited,
};
pub use export::{ExportFormat, ExportReport, export};
pub use wav::{IoError, Wav, WavFormat, WavWriter, read_wav, write_wav};
