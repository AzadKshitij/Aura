//! Multi-format audio import: WAV, FLAC and MP3.
//!
//! All three formats are probed and decoded through `symphonia` into the same
//! [`Wav`] value, at the container's real channel count and sample rate.
//! [`probe_audio`] reads metadata without decoding, and [`read_audio_limited`]
//! refuses files that exceed the import caps, stopping a decode as soon as it
//! passes the duration cap.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::recover;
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
/// Supports `.wav`, `.flac` and `.mp3` via `symphonia`. The container's channel
/// count and sample rate are preserved: mono downmix is a later editing step,
/// not part of reading.
pub fn read_audio(path: &Path) -> Result<Wav, IoError> {
    match dispatch(path)? {
        AudioFormat::Wav => read_wav(path),
        AudioFormat::Compressed => decode_with_symphonia(path, None, None),
    }
}

/// Read rate, channels and frame count without decoding the samples.
///
/// Reads container metadata via `symphonia`, which may leave `frames` at `0`
/// for compressed containers that do not announce a length.
pub fn probe_audio(path: &Path) -> Result<AudioInfo, IoError> {
    let _ = dispatch(path)?;
    probe_with_symphonia(path)
}

/// Decode `path` after refusing files that break the import caps.
///
/// The file size is checked first, then the length the container reports.
/// Streams are additionally capped while decoding, because compressed containers
/// may not report a length. The decoded length is re-checked at the end.
/// Nothing is written to disk.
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
        AudioFormat::Compressed => decode_with_symphonia(path, None, Some(limits.max_seconds))?,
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
    Compressed,
}

/// Map an extension to its reader, or reject it before any file is opened.
fn dispatch(path: &Path) -> Result<AudioFormat, IoError> {
    match extension_of(path).as_deref() {
        Some("wav") => Ok(AudioFormat::Wav),
        Some("flac" | "mp3") => Ok(AudioFormat::Compressed),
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

/// Open `path` and probe it with symphonia, hinting at `hint_ext` (or the
/// path's extension when `None`).
fn open_format(
    path: &Path,
    hint_ext: Option<&str>,
) -> Result<Box<dyn symphonia::core::formats::FormatReader>, IoError> {
    // A WAV whose header was never patched (a take cut short by a crash) is read as if it
    // had been; the file on disk is not touched (Slice 17A).
    let is_wav = hint_ext.map_or_else(
        || extension_of(path).as_deref() == Some("wav"),
        |extension| extension.eq_ignore_ascii_case("wav"),
    );
    let unfinished = if is_wav {
        recover::find_unfinished(path)?
    } else {
        None
    };
    let source: Box<dyn MediaSource> = match unfinished {
        Some(patch) => Box::new(recover::PatchedFile::new(File::open(path)?, patch)?),
        None => Box::new(File::open(path)?),
    };
    let stream = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = hint_ext {
        hint.with_extension(ext);
    } else if let Some(extension) = extension_of(path) {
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
    let format = open_format(path, None)?;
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

/// Decode a WAV file with symphonia, enforcing that the file yields all frames
/// declared by its `data` chunk header and mapping truncated RIFF/data errors
/// to [`IoError::Truncated`].
pub(crate) fn decode_wav_with_symphonia(path: &Path) -> Result<Wav, IoError> {
    let format = open_format(path, Some("wav")).map_err(|err| map_wav_truncation(path, err))?;
    let expected_frames = audio_track(format.as_ref())
        .ok()
        .and_then(|track| track.codec_params.n_frames);
    // Every sample takes at least one byte of the file, so the file's size bounds how much a
    // header that lies about its length can make the decoder reserve.
    let reserve_limit = fs::metadata(path)
        .ok()
        .and_then(|meta| usize::try_from(meta.len()).ok());
    let wav =
        decode_format(format, None, reserve_limit).map_err(|err| map_wav_truncation(path, err))?;
    if let Some(expected) = expected_frames
        && (wav.frames() as u64) < expected
    {
        return Err(truncated_at_eof(path));
    }
    Ok(wav)
}

fn truncated_at_eof(path: &Path) -> IoError {
    let file_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    IoError::Truncated {
        offset: usize::try_from(file_len).unwrap_or(usize::MAX),
    }
}

fn map_wav_truncation(path: &Path, err: IoError) -> IoError {
    match &err {
        IoError::Decode(msg)
            if msg.contains("end of stream")
                || msg.contains("unexpected eof")
                || msg.contains("chunk length exceeds") =>
        {
            truncated_at_eof(path)
        }
        _ => err,
    }
}

/// Decode every audio packet into interleaved `f32`.
///
/// When `max_seconds` is set, the loop stops as soon as the decoded audio
/// passes that length and returns [`IoError::TooLong`], so a long compressed
/// stream is never held in memory in full. The partial sample vector is dropped
/// with the error.
fn decode_with_symphonia(
    path: &Path,
    hint_ext: Option<&str>,
    max_seconds: Option<f64>,
) -> Result<Wav, IoError> {
    let format = open_format(path, hint_ext)?;
    decode_format(format, max_seconds, None)
}

/// `reserve_limit` is an upper bound on the sample count, when the caller has one (a WAV's file
/// size). With it, a container that announces its length gets exactly that much room up front,
/// instead of a buffer that doubles as packets arrive: a doubling buffer holds up to twice the
/// audio and copies it each time it grows, which is most of an hour-long take's memory at open.
fn decode_format(
    mut format: Box<dyn symphonia::core::formats::FormatReader>,
    max_seconds: Option<f64>,
    reserve_limit: Option<usize>,
) -> Result<Wav, IoError> {
    let (track_id, params) = {
        let track = audio_track(format.as_ref())?;
        (track.id, track.codec_params.clone())
    };
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(decode_error)?;

    let announced = reserve_limit.and_then(|limit| {
        let frames = params.n_frames?;
        let channels = u64::try_from(params.channels?.count()).ok()?;
        let samples = usize::try_from(frames.checked_mul(channels)?).ok()?;
        Some(samples.min(limit))
    });
    let mut samples: Vec<f32> = Vec::with_capacity(announced.unwrap_or(0));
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
                if sample_buf
                    .as_ref()
                    .is_none_or(|buf| buf.capacity() < decoded.capacity())
                {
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

        match decode_with_symphonia(&path, None, Some(1.0)) {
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
        let wav = decode_with_symphonia(&path, None, None).expect("uncapped decode");
        assert!(
            (132_300..=140_000).contains(&wav.frames()),
            "the full three seconds decode, got {} frames",
            wav.frames()
        );
    }
}
