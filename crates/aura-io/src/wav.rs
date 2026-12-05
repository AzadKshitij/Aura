//! RIFF/WAVE reading and writing.
//!
//! Reads PCM 8-bit unsigned, PCM 16-bit signed, PCM 24-bit signed, IEEE 32-bit
//! float and `WAVE_FORMAT_EXTENSIBLE` containers. Unknown chunks are skipped.
//! Writing supports 16-bit PCM and 32-bit float, the two formats v1 exports.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Write};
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
    /// The file would exceed the 4 GiB RIFF size limit.
    TooLarge { bytes: usize },
    /// A derived header field does not fit its 32-bit WAV field.
    FieldOverflow { field: &'static str },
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
            IoError::TooLarge { bytes } => {
                write!(f, "{bytes} bytes exceeds the 4 GiB RIFF limit")
            }
            IoError::FieldOverflow { field } => {
                write!(f, "{field} does not fit its 32-bit WAV field")
            }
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

    let bytes_per_sample = usize::from(format.bits() / 8);
    let block_align = usize::from(wav.channels) * bytes_per_sample;
    let block_align = u16::try_from(block_align).map_err(|_| IoError::FieldOverflow {
        field: "block align",
    })?;
    let block_align = usize::from(block_align);
    let data_len = wav.samples.len() * bytes_per_sample;
    let max_data = (u32::MAX as usize) - 36;
    if data_len > max_data {
        return Err(IoError::TooLarge { bytes: data_len });
    }

    let byte_rate = u64::from(wav.sample_rate) * block_align as u64;
    let byte_rate =
        u32::try_from(byte_rate).map_err(|_| IoError::FieldOverflow { field: "byte rate" })?;

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + data_len as u32).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&format.format_tag().to_le_bytes());
    header[22..24].copy_from_slice(&wav.channels.to_le_bytes());
    header[24..28].copy_from_slice(&wav.sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&(block_align as u16).to_le_bytes());
    header[34..36].copy_from_slice(&format.bits().to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());

    let file = fs::File::create(path)?;
    let mut out = BufWriter::new(file);
    out.write_all(&header)?;

    let mut block = Vec::with_capacity(64 * 1024);
    for &sample in &wav.samples {
        match format {
            WavFormat::Pcm16 => {
                let scaled = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                block.extend_from_slice(&scaled.to_le_bytes());
            }
            WavFormat::F32 => block.extend_from_slice(&sample.to_le_bytes()),
        }
        if block.len() >= 64 * 1024 {
            out.write_all(&block)?;
            block.clear();
        }
    }
    out.write_all(&block)?;
    out.flush()?;
    Ok(())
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
