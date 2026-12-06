//! Multi-format audio import: WAV, FLAC and MP3.
//!
//! WAV keeps the hand-written reader in [`crate::wav`]; FLAC and MP3 are decoded
//! with symphonia into the same [`Wav`] value, at the container's real channel
//! count and sample rate. [`probe_audio`] reads metadata without decoding, and
//! [`read_audio_limited`] refuses files that exceed the import caps, stopping a
//! compressed decode as soon as it passes the duration cap.
//!
//! Dispatch is by file extension, so a `.wav` is always read by the local
//! reader and never by symphonia.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::wav::{IoError, Wav, read_wav};

/// File extensions Aura can import, lowercased. Matching ignores case.
pub const SUPPORTED_EXTENSIONS: &[&str] = &["wav", "flac", "mp3"];

/// Metadata read without decoding the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    /// Sample rate in Hz, or `0` when the container does not say.
    pub sample_rate: u32,
    /// Channel count, or `0` when the container does not say.
    pub channels: u16,
    /// Sample frames, or `0` when the container does not say.
    pub frames: u64,
}

/// Caps applied when importing a file for editing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImportLimits {
    /// Longest accepted audio, in seconds.
    pub max_seconds: f64,
    /// Largest accepted file, in bytes.
    pub max_bytes: u64,
}

impl Default for ImportLimits {
    /// Two hours and 4 GiB, the same size cap the WAV writer enforces.
    fn default() -> Self {
        Self {
            max_seconds: 7200.0,
            max_bytes: 4 * 1024 * 1024 * 1024,
        }
    }
}

/// Whether `path` names a format [`read_audio`] can import.
///
/// The check is case-insensitive and looks only at the extension.
pub fn is_supported_audio(path: &Path) -> bool {
    extension_of(path).is_some_and(|extension| {
        SUPPORTED_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// Decode `path` into interleaved `f32` samples.
///
/// `.wav` goes through [`read_wav`]; `.flac` and `.mp3` are decoded with
/// symphonia. The container's channel count and sample rate are preserved: mono
/// downmix is a later editing step, not part of reading.
pub fn read_audio(path: &Path) -> Result<Wav, IoError> {
    match dispatch(path)? {
        AudioFormat::Wav => read_wav(path),
        AudioFormat::Symphonia => decode_with_symphonia(path, None),
    }
}

/// Read rate, channels and frame count without decoding the samples.
///
/// WAV is probed by walking the chunk headers with `Seek`; FLAC and MP3 report
/// what their container metadata says, which may leave `frames` at `0`.
pub fn probe_audio(path: &Path) -> Result<AudioInfo, IoError> {
    match dispatch(path)? {
        AudioFormat::Wav => probe_wav(path),
        AudioFormat::Symphonia => probe_with_symphonia(path),
    }
}

/// Decode `path` after refusing files that break the import caps.
///
/// The file size is checked first, then the length the container reports. FLAC
/// and MP3 are additionally capped while decoding, because their containers may
/// not report a length; WAV keeps the header-based check. The decoded length is
/// re-checked at the end. Nothing is written to disk.
pub fn read_audio_limited(path: &Path, limits: &ImportLimits) -> Result<Wav, IoError> {
    let size = fs::metadata(path)?.len();
    if size > limits.max_bytes {
        return Err(IoError::TooLarge {
            bytes: usize::try_from(size).unwrap_or(usize::MAX),
        });
    }

    let info = probe_audio(path)?;
    if info.frames > 0 && info.sample_rate > 0 {
        let seconds = info.frames as f64 / f64::from(info.sample_rate);
        if seconds > limits.max_seconds {
            return Err(IoError::TooLong {
                seconds,
                max_seconds: limits.max_seconds,
            });
        }
    }

    let wav = match dispatch(path)? {
        AudioFormat::Wav => read_wav(path)?,
        AudioFormat::Symphonia => decode_with_symphonia(path, Some(limits.max_seconds))?,
    };
    let seconds = wav.duration_secs();
    if seconds > limits.max_seconds {
        return Err(IoError::TooLong {
            seconds,
            max_seconds: limits.max_seconds,
        });
    }
    Ok(wav)
}

/// Which reader a path's extension selects.
enum AudioFormat {
    Wav,
    Symphonia,
}

/// Map an extension to its reader, or reject it before any file is opened.
fn dispatch(path: &Path) -> Result<AudioFormat, IoError> {
    match extension_of(path).as_deref() {
        Some("wav") => Ok(AudioFormat::Wav),
        Some("flac" | "mp3") => Ok(AudioFormat::Symphonia),
        extension => Err(IoError::UnsupportedExtension {
            extension: extension.unwrap_or_default().to_string(),
        }),
    }
}

/// The lowercased extension of `path`, if it has one.
fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

/// Open `path` and probe it with symphonia, hinting at its extension.
fn open_format(path: &Path) -> Result<Box<dyn symphonia::core::formats::FormatReader>, IoError> {
    let file = File::open(path)?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = extension_of(path) {
        hint.with_extension(&extension);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(decode_error)?;
    Ok(probed.format)
}

/// The first track that is not the null (unsupported) codec.
fn audio_track(
    format: &dyn symphonia::core::formats::FormatReader,
) -> Result<&symphonia::core::formats::Track, IoError> {
    format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| IoError::Decode("container has no audio track".to_string()))
}

/// Read rate, channels and frame count from the container metadata.
fn probe_with_symphonia(path: &Path) -> Result<AudioInfo, IoError> {
    let format = open_format(path)?;
    let params = &audio_track(format.as_ref())?.codec_params;
    Ok(AudioInfo {
        sample_rate: params.sample_rate.unwrap_or(0),
        channels: params
            .channels
            .and_then(|channels| u16::try_from(channels.count()).ok())
            .unwrap_or(0),
        frames: params.n_frames.unwrap_or(0),
    })
}

/// Decode every audio packet into interleaved `f32`.
///
/// When `max_seconds` is set, the loop stops as soon as the decoded audio
/// passes that length and returns [`IoError::TooLong`], so a long compressed
/// stream is never held in memory in full. The partial sample vector is dropped
/// with the error.
fn decode_with_symphonia(path: &Path, max_seconds: Option<f64>) -> Result<Wav, IoError> {
    let mut format = open_format(path)?;
    let (track_id, params) = {
        let track = audio_track(format.as_ref())?;
        (track.id, track.codec_params.clone())
    };
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(decode_error)?;

    let mut samples: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            // A clean EOF ends the stream.
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            // Anything else aborts the read unless real audio was already
            // decoded: then the error is a corrupt tail to drop, not the whole
            // take.
            Err(err) => {
                if samples.is_empty() {
                    return Err(decode_error(err));
                }
                break;
            }
        };
        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let capacity = decoded.capacity() as u64;
                let packet_channels = u16::try_from(spec.channels.count())
                    .map_err(|_| IoError::Decode("channel count overflows u16".to_string()))?;
                if sample_buf.is_none() {
                    sample_buf = Some(SampleBuffer::<f32>::new(capacity, spec));
                }
                let buffer = sample_buf.as_mut().expect("sample buffer was just created");
                buffer.copy_interleaved_ref(decoded);
                sample_rate = spec.rate;
                channels = packet_channels;
                samples.extend_from_slice(buffer.samples());

                if let Some(max_seconds) = max_seconds {
                    let seconds = decoded_seconds(samples.len(), channels, sample_rate);
                    if seconds > max_seconds {
                        return Err(IoError::TooLong {
                            seconds,
                            max_seconds,
                        });
                    }
                }
            }
            // The decoder asks for a reset; the next packet is demuxed fresh.
            Err(SymphoniaError::ResetRequired) => continue,
            // A corrupt packet is skipped; the stream may continue.
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(err) => {
                if samples.is_empty() {
                    return Err(decode_error(err));
                }
                break;
            }
        }
    }

    if samples.is_empty() {
        return Err(IoError::EmptyAudio);
    }
    if sample_rate == 0 {
        return Err(IoError::Decode(
            "container reports no sample rate".to_string(),
        ));
    }
    if channels == 0 {
        return Err(IoError::InvalidChannels);
    }

    Ok(Wav {
        sample_rate,
        channels,
        samples,
    })
}

/// Read a WAV header without decoding its samples.
///
/// Walks `RIFF`/`WAVE` chunks with `Seek`, taking rate, channels and block
/// alignment from `fmt ` and the body length from `data`. A `data` size that
/// does not divide evenly into frames leaves `frames` at `0`.
fn probe_wav(path: &Path) -> Result<AudioInfo, IoError> {
    let mut file = File::open(path)?;

    let mut riff = [0u8; 12];
    file.read_exact(&mut riff).map_err(|err| match err.kind() {
        ErrorKind::UnexpectedEof => IoError::Truncated { offset: 0 },
        _ => IoError::Io(err),
    })?;
    if &riff[0..4] != b"RIFF" {
        return Err(IoError::NotRiff);
    }
    if &riff[8..12] != b"WAVE" {
        return Err(IoError::NotWave);
    }

    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut block_align = 0u16;
    let mut fmt_seen = false;
    let mut data_bytes: Option<u64> = None;
    let mut pos = 12u64;

    loop {
        file.seek(SeekFrom::Start(pos))?;
        let mut header = [0u8; 8];
        // A short final chunk header means there is nothing more to read.
        if file.read_exact(&mut header).is_err() {
            break;
        }
        let id = [header[0], header[1], header[2], header[3]];
        let size = u64::from(u32::from_le_bytes([
            header[4], header[5], header[6], header[7],
        ]));
        let body_start = pos + 8;

        if &id == b"fmt " {
            let mut fmt = [0u8; 16];
            file.seek(SeekFrom::Start(body_start))?;
            file.read_exact(&mut fmt).map_err(|err| match err.kind() {
                ErrorKind::UnexpectedEof => IoError::Truncated {
                    offset: usize::try_from(pos).unwrap_or(usize::MAX),
                },
                _ => IoError::Io(err),
            })?;
            channels = u16::from_le_bytes([fmt[2], fmt[3]]);
            sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            block_align = u16::from_le_bytes([fmt[12], fmt[13]]);
            fmt_seen = true;
        } else if &id == b"data" {
            data_bytes = Some(size);
        }

        if fmt_seen && data_bytes.is_some() {
            break;
        }
        // Chunks are word-aligned: an odd size is followed by a pad byte.
        pos = match body_start
            .checked_add(size)
            .and_then(|end| end.checked_add(size & 1))
        {
            Some(next) => next,
            None => break,
        };
    }

    if !fmt_seen {
        return Err(IoError::MissingChunk("fmt "));
    }

    let frames = match data_bytes {
        Some(bytes) if block_align > 0 => bytes / u64::from(block_align),
        _ => 0,
    };

    Ok(AudioInfo {
        sample_rate,
        channels,
        frames,
    })
}

/// Length in seconds of `samples` interleaved across `channels` at `sample_rate`.
fn decoded_seconds(samples: usize, channels: u16, sample_rate: u32) -> f64 {
    if channels == 0 || sample_rate == 0 {
        return 0.0;
    }
    let frames = samples / usize::from(channels);
    frames as f64 / f64::from(sample_rate)
}

/// Map a symphonia error to [`IoError::Decode`], keeping its message.
fn decode_error(error: SymphoniaError) -> IoError {
    IoError::Decode(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The committed no-Xing MP3 gets an estimated frame count from symphonia,
    /// so the decode-time cap is exercised directly: the loop must stop just
    /// past the cap instead of decoding (and holding) the whole stream.
    #[test]
    fn decode_cap_stops_a_compressed_stream_midway() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("tone-440-3s-mono-44k-noxing.mp3");

        match decode_with_symphonia(&path, Some(1.0)) {
            Err(IoError::TooLong {
                seconds,
                max_seconds,
            }) => {
                assert!(
                    (1.0..2.0).contains(&seconds),
                    "the cap trips just past one second, got {seconds} s"
                );
                assert_eq!(max_seconds, 1.0);
            }
            other => panic!("expected TooLong, got {other:?}"),
        }

        // The same file decodes fully without a cap.
        let wav = decode_with_symphonia(&path, None).expect("uncapped decode");
        assert!(
            (132_300..=140_000).contains(&wav.frames()),
            "the full three seconds decode, got {} frames",
            wav.frames()
        );
    }
}
