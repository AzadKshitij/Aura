//! RIFF/WAVE reading (via `symphonia`) and writing (via `hound`).
//!
//! Reads PCM 8-bit unsigned, PCM 16-bit signed, PCM 24-bit signed, IEEE 32-bit
//! float and `WAVE_FORMAT_EXTENSIBLE` containers. Unknown chunks are skipped.
//! Writing supports 16-bit PCM and 32-bit float, the two formats v1 exports,
//! either in one call ([`write_wav`]) or as audio arrives ([`WavWriter`]).

use std::fs;
use std::io::{self, BufWriter, Read};
use std::path::Path;

use thiserror::Error;

/// Largest `data` chunk body whose size still fits the 32-bit `data` field:
/// the RIFF size is those bytes plus the 36 bytes of header before the body.
const MAX_DATA_BYTES: u64 = u32::MAX as u64 - 36;

/// Sample data as interleaved `f32`, one value per channel per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Wav {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count, at least 1.
    pub channels: u16,
    /// Interleaved samples: frame `f`, channel `c` is at `f * channels + c`.
    ///
    /// Values are nominally `-1.0..=1.0`. Reading integer PCM scales to that
    /// range; reading float WAV keeps the stored values unchanged.
    pub samples: Vec<f32>,
}

impl Wav {
    /// Number of sample frames, i.e. samples per channel.
    pub fn frames(&self) -> usize {
        if self.channels == 0 {
            0
        } else {
            self.samples.len() / usize::from(self.channels)
        }
    }

    /// Playback length in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames() as f64 / f64::from(self.sample_rate)
        }
    }
}

/// Encoding used when writing a WAV file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavFormat {
    /// 16-bit signed PCM (`WAVE_FORMAT_PCM`, 2 bytes per sample).
    Pcm16,
    /// 32-bit IEEE float (`WAVE_FORMAT_IEEE_FLOAT`, 4 bytes per sample).
    F32,
}

impl WavFormat {
    fn bits(self) -> u16 {
        match self {
            WavFormat::Pcm16 => 16,
            WavFormat::F32 => 32,
        }
    }

    fn hound_format(self) -> hound::SampleFormat {
        match self {
            WavFormat::Pcm16 => hound::SampleFormat::Int,
            WavFormat::F32 => hound::SampleFormat::Float,
        }
    }
}

/// Bytes per stored sample for `format`.
fn bytes_per_sample(format: WavFormat) -> usize {
    usize::from(format.bits() / 8)
}

/// Map a `hound` error into [`IoError`].
fn map_hound_error(error: hound::Error) -> IoError {
    match error {
        hound::Error::IoError(io) => IoError::Io(io),
        other => IoError::Encoder(other.to_string()),
    }
}

/// Everything that can go wrong reading or writing a WAV file.
#[derive(Debug, Error)]
pub enum IoError {
    /// The underlying file could not be read or written.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// The file does not start with `RIFF`.
    #[error("not a RIFF file")]
    NotRiff,
    /// The `RIFF` form type is not `WAVE`.
    #[error("RIFF file is not a WAVE file")]
    NotWave,
    /// The file ended before the header or a chunk body was complete.
    #[error("file ends inside a chunk at byte {offset}")]
    Truncated { offset: usize },
    /// The `fmt ` chunk is too short or internally inconsistent.
    #[error("malformed fmt chunk: {reason}")]
    MalformedFmt { reason: &'static str },
    /// A format tag, bit depth or `valid_bits` combination is not supported.
    #[error("unsupported WAV format: tag 0x{format_tag:04X}, {bits} bits per sample")]
    UnsupportedFormat { format_tag: u16, bits: u16 },
    /// A required chunk is absent.
    #[error("missing {0} chunk")]
    MissingChunk(&'static str),
    /// The `data` chunk holds no audio frames.
    #[error("data chunk contains no audio")]
    EmptyAudio,
    /// The `data` chunk is not a whole number of frames.
    #[error("data chunk of {bytes} bytes is not a whole number of {frame_bytes}-byte frames")]
    MisalignedData { bytes: usize, frame_bytes: usize },
    /// A channel count of zero has no meaning.
    #[error("channel count is zero")]
    InvalidChannels,
    /// A sample rate of zero has no meaning.
    #[error("sample rate is zero")]
    InvalidSampleRate,
    /// The sample buffer does not split evenly into channels.
    #[error("{samples} samples do not split evenly across {channels} channels")]
    InvalidSampleCount { samples: usize, channels: u16 },
    /// A streaming write ended with samples that do not fill a whole frame.
    #[error(
        "stream ends with {samples} leftover samples, not a whole frame of {channels} channels"
    )]
    IncompleteFrame { samples: usize, channels: u16 },
    /// The file would exceed the 4 GiB RIFF size limit.
    #[error("{bytes} bytes exceeds the 4 GiB audio limit")]
    TooLarge { bytes: usize },
    /// A derived header field does not fit its 32-bit WAV field.
    #[error("{field} does not fit its 32-bit WAV field")]
    FieldOverflow { field: &'static str },
    /// The export was cancelled; its partial file has been removed.
    #[error("export cancelled")]
    Cancelled,
    /// An audio encoder failed.
    #[error("encoder error: {0}")]
    Encoder(String),
    /// The file extension is not one Aura can import.
    #[error("unsupported audio file extension: .{extension}")]
    UnsupportedExtension { extension: String },
    /// The audio is longer than the import limit allows.
    #[error(
        "audio is {:.1} h long; the limit is {:.1} h",
        seconds / 3600.0,
        max_seconds / 3600.0
    )]
    TooLong { seconds: f64, max_seconds: f64 },
    /// An audio decoder reported an error.
    #[error("decode error: {0}")]
    Decode(String),
}

/// Check the 12-byte RIFF/WAVE prefix so non-RIFF and truncated headers surface
/// as typed [`IoError`] variants before handing the file to `symphonia`.
fn verify_riff_header(path: &Path) -> Result<(), IoError> {
    let mut file = fs::File::open(path)?;
    let mut header = [0u8; 12];
    let mut read = 0;
    while read < header.len() {
        let n = file.read(&mut header[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    if read >= 4 && &header[0..4] != b"RIFF" {
        return Err(IoError::NotRiff);
    }
    if read < 12 {
        return Err(IoError::Truncated { offset: read });
    }
    if &header[8..12] != b"WAVE" {
        return Err(IoError::NotWave);
    }
    Ok(())
}

/// Read a WAV file from `path`.
///
/// Reads PCM 8/16/24-bit, IEEE 32-bit float and `WAVE_FORMAT_EXTENSIBLE`
/// through `symphonia`. Unknown chunks are skipped; malformed input returns a
/// typed [`IoError`].
pub fn read_wav(path: &Path) -> Result<Wav, IoError> {
    verify_riff_header(path)?;
    crate::audio::decode_wav_with_symphonia(path)
}

/// Write `wav` to `path` in `format`, clipping integer samples to full scale.
///
/// Returns [`IoError::EmptyAudio`] for a file with no frames, because a WAV
/// with an empty `data` chunk is also rejected on read.
pub fn write_wav(path: &Path, wav: &Wav, format: WavFormat) -> Result<(), IoError> {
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

    let data_len = wav.samples.len() * bytes_per_sample(format);
    if data_len as u64 > MAX_DATA_BYTES {
        return Err(IoError::TooLarge { bytes: data_len });
    }

    let mut writer = WavWriter::create(path, wav.sample_rate, wav.channels, format)?;
    writer.write(&wav.samples)?;
    writer.finish()
}

/// Streaming WAV writer backed by `hound::WavWriter` for takes that must not
/// live in memory.
///
/// [`create`](Self::create) writes and flushes a complete placeholder header
/// declaring an empty `data` chunk (`RIFF` size `36`, `data` size `0`), so the
/// file is already a valid header-only WAV before the first write.
///
/// Both [`finish`](Self::finish) and `Drop` finalize the header via `hound` and
/// truncate any trailing bytes past the committed frames. A trailing partial
/// frame is buffered across [`write`](Self::write) calls and never committed
/// incomplete.
pub struct WavWriter {
    writer: Option<hound::WavWriter<BufWriter<fs::File>>>,
    /// Cloned handle used to trim any trailing bytes past committed frames.
    file: fs::File,
    header_bytes: u64,
    sample_rate: u32,
    channels: u16,
    format: WavFormat,
    bytes_per_sample: usize,
    /// Bytes of audio committed to the file, excluding any buffered partial frame.
    data_bytes: u64,
    /// Whole frames committed to the file.
    frames: usize,
    /// Samples of a frame split across calls, fewer than `channels`.
    pending: Vec<f32>,
    /// Bytes of audio between header patches while recording, `0` when off.
    checkpoint_bytes: u64,
    /// `data_bytes` at the last header patch.
    last_checkpoint: u64,
}

impl std::fmt::Debug for WavWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WavWriter")
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .field("format", &self.format)
            .field("frames", &self.frames)
            .finish()
    }
}

impl WavWriter {
    /// Create `path` and write a placeholder header for `format`.
    ///
    /// Rejects zero channels and a zero rate like [`write_wav`]. The header is
    /// flushed, so the file is already a valid heading-only WAV on return.
    pub fn create(
        path: &Path,
        sample_rate: u32,
        channels: u16,
        format: WavFormat,
    ) -> Result<Self, IoError> {
        if channels == 0 {
            return Err(IoError::InvalidChannels);
        }
        if sample_rate == 0 {
            return Err(IoError::InvalidSampleRate);
        }
        let block_align = usize::from(channels) * bytes_per_sample(format);
        let block_align = u16::try_from(block_align).map_err(|_| IoError::FieldOverflow {
            field: "block align",
        })?;
        let byte_rate = u64::from(sample_rate) * u64::from(block_align);
        u32::try_from(byte_rate).map_err(|_| IoError::FieldOverflow { field: "byte rate" })?;

        let raw_file = fs::File::create(path)?;
        let file = raw_file.try_clone()?;
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: format.bits(),
            sample_format: format.hound_format(),
        };
        let mut writer =
            hound::WavWriter::new(BufWriter::new(raw_file), spec).map_err(map_hound_error)?;
        // Flush writes the real placeholder RIFF/data sizes (36, 0) to disk.
        writer.flush().map_err(map_hound_error)?;
        let header_bytes = file.metadata()?.len();

        Ok(Self {
            writer: Some(writer),
            file,
            header_bytes,
            sample_rate,
            channels,
            format,
            bytes_per_sample: bytes_per_sample(format),
            data_bytes: 0,
            frames: 0,
            pending: Vec::with_capacity(usize::from(channels)),
            checkpoint_bytes: 0,
            last_checkpoint: 0,
        })
    }

    /// Patch the header every `seconds` of audio, so a crash loses at most that much.
    ///
    /// A recording needs this: the header is otherwise written only by [`finish`](Self::finish)
    /// or `Drop`, neither of which runs when the process is killed, and the take would read as
    /// empty. Each patch flushes the buffered audio first, then writes the sizes for the audio
    /// already on disk, so the header never declares bytes the file does not hold. It costs one
    /// small write per interval, which an export does not need, so it is off by default.
    /// `seconds` is clamped to at least 0.1 s.
    pub fn checkpoint_every(mut self, seconds: f64) -> Self {
        let frame_bytes = u64::from(self.channels) * self.bytes_per_sample as u64;
        let frames = (seconds.max(0.1) * f64::from(self.sample_rate)) as u64;
        self.checkpoint_bytes = (frames * frame_bytes).max(frame_bytes);
        self
    }

    /// Flush the audio written so far and patch the header to match.
    ///
    /// Called by [`checkpoint_every`](Self::checkpoint_every) while writing; also usable on its
    /// own, for instance when a take is paused.
    pub fn checkpoint(&mut self) -> Result<(), IoError> {
        let writer = self
            .writer
            .as_mut()
            .expect("writer stays present until finalized");
        writer.flush().map_err(map_hound_error)?;
        self.last_checkpoint = self.data_bytes;
        Ok(())
    }

    /// Append interleaved samples, converting them with [`write_wav`]'s scaling.
    ///
    /// A call may end in the middle of a frame: the leftover samples are kept
    /// and completed by the next call, never dropped. Each call writes only
    /// whole frames. Exceeding the 4 GiB RIFF limit returns [`IoError::TooLarge`]
    /// before any size field is touched.
    pub fn write(&mut self, samples: &[f32]) -> Result<(), IoError> {
        let channels = usize::from(self.channels);
        let mut start = 0;

        // Finish the frame left over from the previous call first.
        if !self.pending.is_empty() {
            let take = (channels - self.pending.len()).min(samples.len());
            self.pending.extend_from_slice(&samples[..take]);
            start = take;
            if self.pending.len() == channels {
                let frame = self.pending.clone();
                self.write_frames(&frame)?;
                self.pending.clear();
            }
        }

        let rest = &samples[start..];
        let usable = rest.len() / channels * channels;
        if usable > 0 {
            self.write_frames(&rest[..usable])?;
        }
        self.pending.extend_from_slice(&rest[usable..]);
        Ok(())
    }

    /// Whole sample frames written to the file so far.
    pub fn frames_written(&self) -> usize {
        self.frames
    }

    /// Length of the audio written so far, in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.frames as f64 / f64::from(self.sample_rate)
    }

    /// Patch the RIFF and `data` sizes to what was written, flush, and consume.
    ///
    /// An empty stream finalizes as a header-only WAV and returns
    /// [`IoError::EmptyAudio`], matching [`write_wav`]. Samples left over from an
    /// incomplete frame are not written; the file keeps all whole frames and
    /// `finish` returns [`IoError::IncompleteFrame`].
    pub fn finish(mut self) -> Result<(), IoError> {
        self.finalize_inner()?;
        let pending = self.pending.len();
        if pending > 0 {
            return Err(IoError::IncompleteFrame {
                samples: pending,
                channels: self.channels,
            });
        }
        if self.frames == 0 {
            return Err(IoError::EmptyAudio);
        }
        Ok(())
    }

    /// Encode whole frames and append them, enforcing the 4 GiB limit first.
    fn write_frames(&mut self, frames: &[f32]) -> Result<(), IoError> {
        let bytes = frames.len() as u64 * self.bytes_per_sample as u64;
        let total = self
            .data_bytes
            .checked_add(bytes)
            .ok_or(IoError::TooLarge { bytes: usize::MAX })?;
        if total > MAX_DATA_BYTES {
            return Err(IoError::TooLarge {
                bytes: usize::try_from(total).unwrap_or(usize::MAX),
            });
        }

        let writer = self
            .writer
            .as_mut()
            .expect("writer stays present until finalized");
        match self.format {
            WavFormat::Pcm16 => {
                for &sample in frames {
                    let scaled = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    writer.write_sample(scaled).map_err(map_hound_error)?;
                }
            }
            WavFormat::F32 => {
                for &sample in frames {
                    writer.write_sample(sample).map_err(map_hound_error)?;
                }
            }
        }

        self.data_bytes = total;
        self.frames += frames.len() / usize::from(self.channels);
        if self.checkpoint_bytes > 0 && total - self.last_checkpoint >= self.checkpoint_bytes {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Finalize the `hound` writer and trim any bytes past the committed frames.
    fn finalize_inner(&mut self) -> Result<(), IoError> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        writer.finalize().map_err(map_hound_error)?;
        let committed_len = self.header_bytes + self.data_bytes;
        if self.file.metadata()?.len() > committed_len {
            self.file.set_len(committed_len)?;
        }
        Ok(())
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        // Best effort: finalize and trim, ignoring errors because Drop must not panic.
        let _ = self.finalize_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the writer to `data_bytes` just below the 4 GiB cap without writing
    /// 4 GiB, then show the guard rejects the next sample instead of overflowing.
    #[test]
    fn size_guard_rejects_before_the_size_fields_overflow() {
        let path =
            std::env::temp_dir().join(format!("aura-io-size-guard-{}.wav", std::process::id()));
        {
            let mut writer =
                WavWriter::create(&path, 48_000, 1, WavFormat::Pcm16).expect("create writer");
            writer.data_bytes = MAX_DATA_BYTES - 1;
            let error = writer
                .write(&[0.0])
                .expect_err("one more sample exceeds 4 GiB");
            assert!(matches!(error, IoError::TooLarge { .. }), "got {error:?}");
            // The rejected write changed neither the audio nor the frame count.
            assert_eq!(writer.frames_written(), 0);
            // Leave a clean header so the drop path patches a truthful size.
            writer.data_bytes = 0;
        }
        let _ = std::fs::remove_file(&path);
    }
}
