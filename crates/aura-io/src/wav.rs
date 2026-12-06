//! RIFF/WAVE reading and writing.
//!
//! Reads PCM 8-bit unsigned, PCM 16-bit signed, PCM 24-bit signed, IEEE 32-bit
//! float and `WAVE_FORMAT_EXTENSIBLE` containers. Unknown chunks are skipped.
//! Writing supports 16-bit PCM and 32-bit float, the two formats v1 exports,
//! either in one call ([`write_wav`]) or as audio arrives ([`WavWriter`]).

use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// `WAVE_FORMAT_PCM` in a `fmt ` chunk.
const FORMAT_PCM: u16 = 0x0001;
/// `WAVE_FORMAT_IEEE_FLOAT` in a `fmt ` chunk.
const FORMAT_FLOAT: u16 = 0x0003;
/// `WAVE_FORMAT_EXTENSIBLE`; the real format is in the sub-format GUID.
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// The tail of the PCM and IEEE-float sub-format GUIDs (`...-0000-0010-8000-00AA00389B71`).
/// The leading 16 bits carry the format tag.
const SUBFORMAT_GUID_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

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

    fn format_tag(self) -> u16 {
        match self {
            WavFormat::Pcm16 => FORMAT_PCM,
            WavFormat::F32 => FORMAT_FLOAT,
        }
    }
}

/// Bytes per stored sample for `format`.
fn bytes_per_sample(format: WavFormat) -> usize {
    usize::from(format.bits() / 8)
}

/// Append one `f32` sample to `out` in `format`, clipping integers to full scale.
///
/// This is the single conversion path for both writers, so their rounding and
/// clipping cannot drift apart.
fn encode_sample(out: &mut Vec<u8>, format: WavFormat, sample: f32) {
    match format {
        WavFormat::Pcm16 => {
            let scaled = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&scaled.to_le_bytes());
        }
        WavFormat::F32 => out.extend_from_slice(&sample.to_le_bytes()),
    }
}

/// Build a canonical 44-byte RIFF/WAVE header for a `data` chunk of `data_len` bytes.
fn build_header(
    sample_rate: u32,
    channels: u16,
    format: WavFormat,
    data_len: u32,
) -> Result<[u8; 44], IoError> {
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
    let byte_rate =
        u32::try_from(byte_rate).map_err(|_| IoError::FieldOverflow { field: "byte rate" })?;
    let riff_len = data_len
        .checked_add(36)
        .ok_or(IoError::FieldOverflow { field: "RIFF size" })?;

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_len.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&format.format_tag().to_le_bytes());
    header[22..24].copy_from_slice(&channels.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&format.bits().to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    Ok(header)
}

/// Everything that can go wrong reading or writing a WAV file.
#[derive(Debug)]
pub enum IoError {
    /// The underlying file could not be read or written.
    Io(io::Error),
    /// The file does not start with `RIFF`.
    NotRiff,
    /// The `RIFF` form type is not `WAVE`.
    NotWave,
    /// The file ended before the header or a chunk body was complete.
    Truncated { offset: usize },
    /// The `fmt ` chunk is too short or internally inconsistent.
    MalformedFmt { reason: &'static str },
    /// A format tag, bit depth or `valid_bits` combination is not supported.
    UnsupportedFormat { format_tag: u16, bits: u16 },
    /// A required chunk is absent.
    MissingChunk(&'static str),
    /// The `data` chunk holds no audio frames.
    EmptyAudio,
    /// The `data` chunk is not a whole number of frames.
    MisalignedData { bytes: usize, frame_bytes: usize },
    /// A channel count of zero has no meaning.
    InvalidChannels,
    /// A sample rate of zero has no meaning.
    InvalidSampleRate,
    /// The sample buffer does not split evenly into channels.
    InvalidSampleCount { samples: usize, channels: u16 },
    /// A streaming write ended with samples that do not fill a whole frame.
    IncompleteFrame { samples: usize, channels: u16 },
    /// The file would exceed the 4 GiB RIFF size limit.
    TooLarge { bytes: usize },
    /// A derived header field does not fit its 32-bit WAV field.
    FieldOverflow { field: &'static str },
    /// The export was cancelled; its partial file has been removed.
    Cancelled,
    /// An audio encoder failed.
    Encoder(String),
    /// The file extension is not one Aura can import.
    UnsupportedExtension { extension: String },
    /// The audio is longer than the import limit allows.
    TooLong { seconds: f64, max_seconds: f64 },
    /// A FLAC or MP3 decoder reported an error.
    Decode(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoError::Io(err) => write!(f, "i/o error: {err}"),
            IoError::NotRiff => write!(f, "not a RIFF file"),
            IoError::NotWave => write!(f, "RIFF file is not a WAVE file"),
            IoError::Truncated { offset } => {
                write!(f, "file ends inside a chunk at byte {offset}")
            }
            IoError::MalformedFmt { reason } => write!(f, "malformed fmt chunk: {reason}"),
            IoError::UnsupportedFormat { format_tag, bits } => {
                write!(
                    f,
                    "unsupported WAV format: tag 0x{format_tag:04X}, {bits} bits per sample"
                )
            }
            IoError::MissingChunk(id) => write!(f, "missing {id} chunk"),
            IoError::EmptyAudio => write!(f, "data chunk contains no audio"),
            IoError::MisalignedData { bytes, frame_bytes } => write!(
                f,
                "data chunk of {bytes} bytes is not a whole number of {frame_bytes}-byte frames"
            ),
            IoError::InvalidChannels => write!(f, "channel count is zero"),
            IoError::InvalidSampleRate => write!(f, "sample rate is zero"),
            IoError::InvalidSampleCount { samples, channels } => write!(
                f,
                "{samples} samples do not split evenly across {channels} channels"
            ),
            IoError::IncompleteFrame { samples, channels } => write!(
                f,
                "stream ends with {samples} leftover samples, not a whole frame of {channels} channels"
            ),
            IoError::TooLarge { bytes } => {
                write!(f, "{bytes} bytes exceeds the 4 GiB audio limit")
            }
            IoError::FieldOverflow { field } => {
                write!(f, "{field} does not fit its 32-bit WAV field")
            }
            IoError::Cancelled => write!(f, "export cancelled"),
            IoError::Encoder(message) => write!(f, "encoder error: {message}"),
            IoError::UnsupportedExtension { extension } => {
                write!(f, "unsupported audio file extension: .{extension}")
            }
            IoError::TooLong {
                seconds,
                max_seconds,
            } => write!(
                f,
                "audio is {:.1} h long; the limit is {:.1} h",
                seconds / 3600.0,
                max_seconds / 3600.0
            ),
            IoError::Decode(message) => write!(f, "decode error: {message}"),
        }
    }
}

impl Error for IoError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            IoError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for IoError {
    fn from(err: io::Error) -> Self {
        IoError::Io(err)
    }
}

/// Parsed fields from a `fmt ` chunk.
struct Format {
    /// Effective tag after resolving `WAVE_FORMAT_EXTENSIBLE`.
    tag: u16,
    channels: u16,
    sample_rate: u32,
    /// Bits per stored sample (container width).
    bits: u16,
    /// Meaningful bits, left-justified in the container.
    valid_bits: u16,
}

/// Read a WAV file from `path`.
///
/// Reads PCM 8/16/24-bit, IEEE 32-bit float and `WAVE_FORMAT_EXTENSIBLE`.
/// Unknown chunks are skipped; malformed input returns a typed [`IoError`].
pub fn read_wav(path: &Path) -> Result<Wav, IoError> {
    let bytes = fs::read(path)?;
    decode_wav(&bytes)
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

    let header = build_header(wav.sample_rate, wav.channels, format, data_len as u32)?;

    let file = fs::File::create(path)?;
    let mut out = BufWriter::new(file);
    out.write_all(&header)?;

    let mut block = Vec::with_capacity(64 * 1024);
    for &sample in &wav.samples {
        encode_sample(&mut block, format, sample);
        if block.len() >= 64 * 1024 {
            out.write_all(&block)?;
            block.clear();
        }
    }
    out.write_all(&block)?;
    out.flush()?;
    Ok(())
}

/// Streaming WAV writer for a take that must not live in memory.
///
/// [`create`](Self::create) writes a complete 44-byte placeholder header that
/// declares an **empty** `data` chunk: RIFF size `36` and `data` size `0`, with
/// rate, channels and format already filled in. A reader that trusts the header
/// while the take is still being recorded therefore sees a valid WAV with no
/// frames, never audio bytes that do not exist. The file holds 44 header bytes
/// until the first [`write`](Self::write), then header plus interleaved samples.
///
/// Both [`finish`](Self::finish) and `Drop` flush, truncate the file to
/// `44 + data_bytes` so trailing bytes from a failed write are removed, then
/// patch the RIFF and `data` sizes. The header therefore never under-reports the
/// file: after a failed write or a drop, the file is a valid WAV holding exactly
/// the complete frames that were committed, never partial audio that a reader
/// would parse as chunk headers. `finish` reports that patch error and consumes
/// the writer; dropping without `finish` does the same work as a **best effort**
/// and ignores every error, because `Drop` must not panic. If the final patch
/// itself cannot be written, the placeholder header (0 frames) remains. A
/// trailing partial frame is never written, so a dropped file is readable up to
/// the complete frames written.
#[derive(Debug)]
pub struct WavWriter {
    out: BufWriter<fs::File>,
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
    /// Reused encoding buffer so each write does not allocate 64 KiB.
    scratch: Vec<u8>,
    /// Set once the sizes are patched, so `Drop` skips a second patch.
    finalized: bool,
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
        let header = build_header(sample_rate, channels, format, 0)?;
        let file = fs::File::create(path)?;
        let mut out = BufWriter::new(file);
        out.write_all(&header)?;
        out.flush()?;
        Ok(Self {
            out,
            sample_rate,
            channels,
            format,
            bytes_per_sample: bytes_per_sample(format),
            data_bytes: 0,
            frames: 0,
            pending: Vec::with_capacity(usize::from(channels)),
            scratch: Vec::with_capacity(64 * 1024),
            finalized: false,
        })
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
        self.patch_sizes()?;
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

        self.scratch.clear();
        for &sample in frames {
            encode_sample(&mut self.scratch, self.format, sample);
            if self.scratch.len() >= 64 * 1024 {
                self.out.write_all(&self.scratch)?;
                self.scratch.clear();
            }
        }
        self.out.write_all(&self.scratch)?;
        self.scratch.clear();

        self.data_bytes = total;
        self.frames += frames.len() / usize::from(self.channels);
        Ok(())
    }

    /// Flush, trim bytes past the committed frames, then write the real sizes.
    ///
    /// A `write_all` that fails part-way can leave bytes on disk while the
    /// counters still describe only the frames before it. Truncating to
    /// `44 + data_bytes` removes those bytes so the header never under-reports
    /// the file; otherwise a reader would parse trailing audio as chunk headers.
    /// On the success path the length already matches and the trim is a no-op.
    fn patch_sizes(&mut self) -> Result<(), IoError> {
        let data_len = u32::try_from(self.data_bytes).map_err(|_| IoError::TooLarge {
            bytes: self.data_bytes as usize,
        })?;
        let riff_len = data_len
            .checked_add(36)
            .ok_or(IoError::FieldOverflow { field: "RIFF size" })?;

        self.out.flush()?;
        let committed_len = 44 + self.data_bytes;
        if self.out.get_ref().metadata()?.len() > committed_len {
            self.out.get_ref().set_len(committed_len)?;
        }
        self.out.seek(SeekFrom::Start(4))?;
        self.out.write_all(&riff_len.to_le_bytes())?;
        self.out.seek(SeekFrom::Start(40))?;
        self.out.write_all(&data_len.to_le_bytes())?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        self.finalized = true;
        Ok(())
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        // Best effort: patch the sizes and flush, ignoring errors because Drop
        // must not panic. If this fails the placeholder header (0 frames) stays.
        let _ = self.patch_sizes();
    }
}

/// Decode a complete WAV file from memory.
fn decode_wav(bytes: &[u8]) -> Result<Wav, IoError> {
    if bytes.len() >= 4 && &bytes[0..4] != b"RIFF" {
        return Err(IoError::NotRiff);
    }
    if bytes.len() < 12 {
        return Err(IoError::Truncated {
            offset: bytes.len(),
        });
    }
    if &bytes[8..12] != b"WAVE" {
        return Err(IoError::NotWave);
    }

    let mut format = None;
    let mut data = None;
    let mut pos = 12usize;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]);
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(size as usize)
            .filter(|end| *end <= bytes.len())
            .ok_or(IoError::Truncated { offset: pos })?;
        let body = &bytes[body_start..body_end];

        if id == b"fmt " {
            format = Some(parse_fmt(body)?);
        } else if id == b"data" && data.is_none() {
            data = Some(body);
        }

        // Chunks are word-aligned: an odd size is followed by a pad byte.
        pos = body_end + (size as usize & 1);
    }

    let format = format.ok_or(IoError::MissingChunk("fmt "))?;
    let data = data.ok_or(IoError::MissingChunk("data"))?;
    decode_samples(&format, data)
}

/// Parse the `fmt ` chunk body, resolving `WAVE_FORMAT_EXTENSIBLE`.
fn parse_fmt(body: &[u8]) -> Result<Format, IoError> {
    if body.len() < 16 {
        return Err(IoError::MalformedFmt {
            reason: "shorter than the 16-byte base structure",
        });
    }

    let tag = u16::from_le_bytes([body[0], body[1]]);
    let channels = u16::from_le_bytes([body[2], body[3]]);
    let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let bits = u16::from_le_bytes([body[14], body[15]]);

    let mut format = Format {
        tag,
        channels,
        sample_rate,
        bits,
        valid_bits: bits,
    };

    if tag == FORMAT_EXTENSIBLE {
        if body.len() < 40 {
            return Err(IoError::MalformedFmt {
                reason: "extensible structure shorter than 40 bytes",
            });
        }
        let extension_size = u16::from_le_bytes([body[16], body[17]]);
        if extension_size < 22 {
            return Err(IoError::MalformedFmt {
                reason: "extensible extension is shorter than 22 bytes",
            });
        }
        let valid_bits = u16::from_le_bytes([body[18], body[19]]);
        if body[26..40] != SUBFORMAT_GUID_TAIL {
            return Err(IoError::MalformedFmt {
                reason: "unrecognised sub-format GUID",
            });
        }
        format.tag = u16::from_le_bytes([body[24], body[25]]);
        // Some writers leave valid_bits at zero; the container width is the best guess.
        if valid_bits != 0 {
            if valid_bits > bits {
                return Err(IoError::MalformedFmt {
                    reason: "valid bits exceed the container width",
                });
            }
            format.valid_bits = valid_bits;
        }
    }

    if format.valid_bits == 0 {
        return Err(IoError::MalformedFmt {
            reason: "zero bits per sample",
        });
    }

    Ok(format)
}

/// Convert the raw `data` chunk into interleaved `f32` samples.
fn decode_samples(format: &Format, data: &[u8]) -> Result<Wav, IoError> {
    if format.channels == 0 {
        return Err(IoError::InvalidChannels);
    }
    if format.sample_rate == 0 {
        return Err(IoError::InvalidSampleRate);
    }

    let supported = match (format.tag, format.bits) {
        (FORMAT_PCM, 8 | 16 | 24) => true,
        // 32-bit PCM containers are the usual home of 24- or 20-bit
        // left-justified samples in WAVE_FORMAT_EXTENSIBLE files.
        (FORMAT_PCM, 32) => format.valid_bits <= 24,
        (FORMAT_FLOAT, 32) => true,
        _ => false,
    };
    if !supported {
        return Err(IoError::UnsupportedFormat {
            format_tag: format.tag,
            bits: format.bits,
        });
    }
    if format.valid_bits > format.bits {
        return Err(IoError::MalformedFmt {
            reason: "valid bits exceed the container width",
        });
    }

    let bytes_per_sample = usize::from(format.bits / 8);
    let frame_bytes = usize::from(format.channels) * bytes_per_sample;
    if data.is_empty() {
        return Err(IoError::EmptyAudio);
    }
    if !data.len().is_multiple_of(frame_bytes) {
        return Err(IoError::MisalignedData {
            bytes: data.len(),
            frame_bytes,
        });
    }

    let mut samples = Vec::with_capacity(data.len() / bytes_per_sample);
    for frame in data.chunks_exact(frame_bytes) {
        for channel in 0..usize::from(format.channels) {
            let raw = &frame[channel * bytes_per_sample..(channel + 1) * bytes_per_sample];
            let value = match (format.tag, format.bits) {
                (FORMAT_PCM, 8) => unsigned_sample(raw[0], format.valid_bits),
                (FORMAT_PCM, 16) => {
                    signed_sample(i32::from(i16::from_le_bytes([raw[0], raw[1]])), format)
                }
                (FORMAT_PCM, 24) => {
                    let value =
                        i32::from(raw[0]) | (i32::from(raw[1]) << 8) | (i32::from(raw[2]) << 16);
                    // Sign-extend from 24 bits.
                    signed_sample((value << 8) >> 8, format)
                }
                (FORMAT_PCM, 32) => {
                    let value = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                    signed_sample(value, format)
                }
                (FORMAT_FLOAT, 32) => f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
                _ => {
                    return Err(IoError::UnsupportedFormat {
                        format_tag: format.tag,
                        bits: format.bits,
                    });
                }
            };
            samples.push(value);
        }
    }

    Ok(Wav {
        sample_rate: format.sample_rate,
        channels: format.channels,
        samples,
    })
}

/// Scale an unsigned 8-bit PCM sample, which uses an offset-binary encoding.
fn unsigned_sample(byte: u8, valid_bits: u16) -> f32 {
    let shift = 8 - u32::from(valid_bits);
    let value = i32::from(byte) >> shift;
    let center = 1i32 << (u32::from(valid_bits) - 1);
    (value - center) as f32 / center as f32
}

/// Scale a signed PCM sample whose meaningful bits are left-justified.
fn signed_sample(value: i32, format: &Format) -> f32 {
    let shift = u32::from(format.bits) - u32::from(format.valid_bits);
    let value = value >> shift;
    value as f32 / (1u32 << (u32::from(format.valid_bits) - 1)) as f32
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
