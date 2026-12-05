//! Export worker: encode already-rendered samples and write them as a file.
//!
//! The caller (the UI) renders the edit list and owns every decision about the
//! audio; this module only takes interleaved `f32` samples, encodes them as WAV
//! or FLAC, and manages the `.part` file. It knows nothing about edit lists,
//! rendering or the interface.
//!
//! Writes go to `path` with `.part` appended to the full file name, so
//! `take.flac` becomes `take.flac.part` and the intended extension stays
//! visible. Progress is reported monotonically as a fraction in `0.0..=1.0`;
//! the final `1.0` is only reported after the complete file has replaced the
//! destination. Cancellation is a [`IoError::Cancelled`]; the `.part` file is
//! removed on every failure path, so neither a partial file nor the final file
//! exists after a cancelled or failed export.
//!
//! On success the `.part` file is renamed over `path` with [`fs::rename`],
//! which on Windows replaces an existing file (`MoveFileEx` with
//! `MOVEFILE_REPLACE_EXISTING`). An export therefore never opens the
//! destination for writing, so a failed export cannot corrupt the file it was
//! meant to replace.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use flacenc::source::{Fill, Source};

use crate::wav::{IoError, Wav, WavFormat, WavWriter};

/// Frames per WAV write. Large enough to keep syscalls cheap, small enough to
/// report progress and observe cancellation regularly.
const WAV_BLOCK_FRAMES: usize = 8192;

/// FLAC bit depth. The input is `f32`, so 16 bits is the honest width: more
/// bits would store the dither of the conversion, not more audio.
const FLAC_BITS_PER_SAMPLE: usize = 16;

/// FLAC's channel limit, one of the codec's fixed stream parameters.
const FLAC_MAX_CHANNELS: usize = 8;

/// Progress reported while encoding. The remaining tenth is reported as `1.0`
/// only once the `.part` file has been renamed to its final name.
const ENCODE_PROGRESS: f32 = 0.9;

/// Container written by [`export`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// WAV in the given sample encoding.
    Wav(WavFormat),
    /// FLAC at 16 bits per sample.
    Flac,
}

/// What [`export`] wrote.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportReport {
    /// The format that was written.
    pub format: ExportFormat,
    /// Size of the finished file in bytes.
    pub bytes: u64,
    /// Audio length in seconds.
    pub duration_secs: f64,
    /// Sample frames written.
    pub frames: usize,
}

/// Encode `wav` to `path` in `format`, reporting progress and honouring `cancel`.
///
/// `path` is replaced on success, atomically from the caller's point of view:
/// audio is written to `<path>.part` first and renamed over `path` only when
/// complete. The `.part` file is removed when this function returns any error,
/// including [`IoError::Cancelled`]. An empty take is [`IoError::EmptyAudio`]
/// and writes nothing, matching [`crate::write_wav`].
///
/// `progress` is called with `0.0` before audio is written, with increasing
/// values while encoding (at most one call per block, far more often than the
/// 100 ms the caller needs), and with `1.0` after the rename. Values never
/// decrease. The callback runs on the calling thread, so the caller decides
/// whether that thread is a worker.
pub fn export(
    path: &Path,
    wav: &Wav,
    format: ExportFormat,
    progress: &mut impl FnMut(f32),
    cancel: &AtomicBool,
) -> Result<ExportReport, IoError> {
    validate(wav, format)?;
    if is_cancelled(cancel) {
        return Err(IoError::Cancelled);
    }

    let part = part_path(path)?;
    let mut partial = PartialFile::new(part.clone());

    progress(0.0);

    match format {
        ExportFormat::Wav(wav_format) => {
            write_wav_file(&part, wav, wav_format, progress, cancel)?;
        }
        ExportFormat::Flac => {
            write_flac_file(&part, wav, progress, cancel)?;
        }
    }

    if is_cancelled(cancel) {
        return Err(IoError::Cancelled);
    }

    let bytes = fs::metadata(&part)?.len();
    fs::rename(&part, path)?;
    partial.disarm();
    progress(1.0);

    Ok(ExportReport {
        format,
        bytes,
        duration_secs: wav.duration_secs(),
        frames: wav.frames(),
    })
}

/// Reject audio that no exporter can write, before any file is created.
fn validate(wav: &Wav, format: ExportFormat) -> Result<(), IoError> {
    if wav.channels == 0 {
        return Err(IoError::InvalidChannels);
    }
    if wav.sample_rate == 0 {
        return Err(IoError::InvalidSampleRate);
    }
    if !wav.samples.len().is_multiple_of(usize::from(wav.channels)) {
        return Err(IoError::InvalidSampleCount {
            samples: wav.samples.len(),
            channels: wav.channels,
        });
    }
    if wav.samples.is_empty() {
        return Err(IoError::EmptyAudio);
    }
    if matches!(format, ExportFormat::Flac) && usize::from(wav.channels) > FLAC_MAX_CHANNELS {
        return Err(IoError::Encoder(format!(
            "FLAC supports at most {FLAC_MAX_CHANNELS} channels, got {}",
            wav.channels
        )));
    }
    Ok(())
}

/// The partial file next to `path`: `take.flac` writes to `take.flac.part`.
fn part_path(path: &Path) -> Result<PathBuf, IoError> {
    let mut name = path
        .file_name()
        .ok_or_else(|| {
            IoError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "export path has no file name",
            ))
        })?
        .to_os_string();
    name.push(OsString::from(".part"));
    Ok(path.with_file_name(name))
}

fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// Progress for `done` of `total` frames, capped below the final `1.0`.
fn encode_progress(done: usize, total: usize) -> f32 {
    if total == 0 {
        return 0.0;
    }
    ENCODE_PROGRESS * (done as f32 / total as f32)
}

/// Removes the `.part` file on drop unless the export finished renaming it.
struct PartialFile {
    path: PathBuf,
    armed: bool,
}

impl PartialFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if self.armed {
            // Best effort: the error path is already returning a real error and
            // the file may not exist (e.g. the directory is unwritable).
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Stream WAV through [`WavWriter`], one block at a time.
fn write_wav_file(
    path: &Path,
    wav: &Wav,
    format: WavFormat,
    progress: &mut impl FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), IoError> {
    let channels = usize::from(wav.channels);
    let total_frames = wav.frames();
    let mut writer = WavWriter::create(path, wav.sample_rate, wav.channels, format)?;
    let mut done = 0usize;

    for block in wav.samples.chunks(WAV_BLOCK_FRAMES * channels) {
        if is_cancelled(cancel) {
            return Err(IoError::Cancelled);
        }
        writer.write(block)?;
        done += block.len() / channels;
        progress(encode_progress(done, total_frames));
    }

    writer.finish()?;
    Ok(())
}

/// Encode FLAC with `flacenc` and write the finished stream in one call.
///
/// Multi-threaded encoding is disabled so that every block passes through
/// [`WavSource::read_samples`], where cancellation is checked and progress is
/// reported. The encoded stream is a few megabytes for a take, so holding it
/// while it is written is cheaper than a second temp file.
fn write_flac_file(
    path: &Path,
    wav: &Wav,
    progress: &mut impl FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), IoError> {
    let mut config = flacenc::config::Encoder::default();
    config.multithread = false;
    let config = config
        .into_verified()
        .map_err(|(_, err)| IoError::Encoder(err.to_string()))?;

    let source = WavSource {
        samples: &wav.samples,
        channels: usize::from(wav.channels),
        sample_rate: wav.sample_rate as usize,
        total_frames: wav.frames(),
        cursor: 0,
        scratch: Vec::new(),
        progress: &mut *progress,
        cancel,
    };

    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|err| {
            if is_cancelled(cancel) {
                IoError::Cancelled
            } else {
                IoError::Encoder(err.to_string())
            }
        })?;

    let mut sink = ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|err| IoError::Encoder(err.to_string()))?;
    fs::write(path, sink.as_slice())?;
    Ok(())
}

/// [`Wav`] samples presented to `flacenc` block by block.
struct WavSource<'a, P: FnMut(f32)> {
    samples: &'a [f32],
    channels: usize,
    sample_rate: usize,
    total_frames: usize,
    /// Next interleaved sample index.
    cursor: usize,
    /// Reused conversion buffer, one `i32` per sample.
    scratch: Vec<i32>,
    progress: &'a mut P,
    cancel: &'a AtomicBool,
}

impl<P: FnMut(f32)> Source for WavSource<'_, P> {
    fn channels(&self) -> usize {
        self.channels
    }

    fn bits_per_sample(&self) -> usize {
        FLAC_BITS_PER_SAMPLE
    }

    fn sample_rate(&self) -> usize {
        self.sample_rate
    }

    fn read_samples<F: Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, flacenc::error::SourceError> {
        if is_cancelled(self.cancel) {
            return Err(flacenc::error::SourceError::from_io_error(io::Error::new(
                io::ErrorKind::Interrupted,
                "export cancelled",
            )));
        }

        let start = self.cursor;
        let remaining = self.total_frames - start / self.channels;
        let frames = remaining.min(block_size);
        if frames == 0 {
            return Ok(0);
        }
        let end = start + frames * self.channels;

        self.scratch.clear();
        self.scratch.extend(
            self.samples[start..end]
                .iter()
                .map(|&sample| to_flac_sample(sample)),
        );
        dest.fill_interleaved(&self.scratch)?;
        self.cursor = end;

        (self.progress)(encode_progress(end / self.channels, self.total_frames));
        Ok(frames)
    }

    fn len_hint(&self) -> Option<usize> {
        Some(self.total_frames)
    }
}

/// Convert one `f32` sample to a 16-bit FLAC integer, clipping to full scale.
fn to_flac_sample(sample: f32) -> i32 {
    i32::from((sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
}
