//! Aura I/O: WAV/MP3/FLAC read and write, export.
//!
//! v1 implements RIFF/WAVE reading and writing with no dependencies. Audio is
//! held in memory as interleaved `f32` samples in `-1.0..=1.0`; recordings are
//! streamed to disk with [`WavWriter`] instead.
//!
//! ```no_run
//! use std::path::Path;
//! use aura_io::{read_wav, write_wav, WavFormat};
//!
//! # fn main() -> Result<(), aura_io::IoError> {
//! let wav = read_wav(Path::new("take.wav"))?;
//! println!("{} Hz, {} ch, {:.2} s", wav.sample_rate, wav.channels, wav.duration_secs());
//! write_wav(Path::new("copy.wav"), &wav, WavFormat::Pcm16)?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod wav;

pub use wav::{IoError, Wav, WavFormat, WavWriter, read_wav, write_wav};
