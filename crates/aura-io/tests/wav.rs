//! End-to-end WAV tests against the public API. Fixtures are built in memory
//! and written to the system temp directory; nothing depends on the repo.

use std::f32::consts::PI;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aura_io::{IoError, Wav, WavFormat, WavWriter, read_wav, write_wav};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A temp file removed when the test ends, including on panic.
struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("aura-io-{}-{id}-{label}.wav", std::process::id()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn put(&self, bytes: &[u8]) {
        std::fs::write(&self.path, bytes).expect("write fixture to temp dir");
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn sine(rate: u32, channels: u16, frames: usize, frequency: f32) -> Vec<f32> {
    let mut samples = Vec::with_capacity(frames * usize::from(channels));
    for frame in 0..frames {
        let seconds = frame as f32 / rate as f32;
        let value = (2.0 * PI * frequency * seconds).sin() * 0.8;
        for _ in 0..channels {
            samples.push(value);
        }
    }
    samples
}

fn roundtrip(format: WavFormat, channels: u16, tolerance: f32) {
    let rate = 48_000;
    let frames = 4_800;
    let source = Wav {
        sample_rate: rate,
        channels,
        samples: sine(rate, channels, frames, 440.0),
    };

    let file = TempFile::new("roundtrip");
    write_wav(file.path(), &source, format).expect("write wav");

    let read = read_wav(file.path()).expect("read wav");
    assert_eq!(
        read.sample_rate, rate,
        "sample rate survives the round trip"
    );
    assert_eq!(
        read.channels, channels,
        "channel count survives the round trip"
    );
    assert_eq!(read.frames(), frames, "frame count survives the round trip");
    assert_eq!(read.samples.len(), source.samples.len());
    assert!((read.duration_secs() - 0.1).abs() < 1e-9);

    for (index, (written, decoded)) in source.samples.iter().zip(&read.samples).enumerate() {
        assert!(
            (written - decoded).abs() <= tolerance,
            "sample {index}: wrote {written}, read {decoded}"
        );
    }
}

#[test]
fn roundtrip_pcm16_sine() {
    let tolerance = 2.0 / 32_768.0;
    roundtrip(WavFormat::Pcm16, 1, tolerance);
    roundtrip(WavFormat::Pcm16, 2, tolerance);
}

#[test]
fn roundtrip_f32_sine() {
    let tolerance = 1e-6;
    roundtrip(WavFormat::F32, 1, tolerance);
    roundtrip(WavFormat::F32, 2, tolerance);
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(id);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = chunks.concat();
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(4 + body.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&body);
    out
}

fn fmt_body(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let block_align = channels * bits.div_ceil(8);
    let mut out = Vec::new();
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out
}

fn extensible_fmt(channels: u16, rate: u32, bits: u16, valid_bits: u16, sub_tag: u16) -> Vec<u8> {
    let mut out = fmt_body(0xFFFE, channels, rate, bits);
    out.extend_from_slice(&22u16.to_le_bytes()); // cbSize
    out.extend_from_slice(&valid_bits.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // channel mask
    out.extend_from_slice(&sub_tag.to_le_bytes());
    out.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
    ]);
    out
}

#[test]
fn decodes_24_bit_pcm_fixture() {
    let values: [i32; 5] = [0, 8_388_607, -8_388_608, 4_194_304, -2_097_152];
    let expected: [f32; 5] = [0.0, 8_388_607.0 / 8_388_608.0, -1.0, 0.5, -0.25];

    let mut data = Vec::new();
    for value in values {
        let bytes = (value as u32).to_le_bytes();
        data.extend_from_slice(&bytes[..3]);
    }

    let file = TempFile::new("pcm24");
    file.put(&riff(&[
        chunk(b"fmt ", &fmt_body(0x0001, 1, 48_000, 24)),
        chunk(b"data", &data),
    ]));

    let wav = read_wav(file.path()).expect("decode 24-bit fixture");
    assert_eq!(wav.channels, 1);
    assert_eq!(wav.frames(), values.len());
    for (index, (got, want)) in wav.samples.iter().zip(expected).enumerate() {
        assert!(
            (got - want).abs() < 1e-6,
            "sample {index}: got {got}, want {want}"
        );
    }
}

#[test]
fn decodes_extensible_24_in_32() {
    let values: [i32; 3] = [8_388_607, -8_388_608, 4_194_304];
    let expected: [f32; 3] = [8_388_607.0 / 8_388_608.0, -1.0, 0.5];

    let mut data = Vec::new();
    for value in values {
        data.extend_from_slice(&(value << 8).to_le_bytes());
    }

    let file = TempFile::new("extensible");
    file.put(&riff(&[
        chunk(b"fmt ", &extensible_fmt(1, 48_000, 32, 24, 0x0001)),
        chunk(b"data", &data),
    ]));

    let wav = read_wav(file.path()).expect("decode extensible fixture");
    assert_eq!(wav.channels, 1);
    assert_eq!(wav.frames(), values.len());
    for (index, (got, want)) in wav.samples.iter().zip(expected).enumerate() {
        assert!(
            (got - want).abs() < 1e-6,
            "sample {index}: got {got}, want {want}"
        );
    }
}

#[test]
fn decodes_8_bit_unsigned() {
    let data = [0u8, 255, 128, 64];
    let expected = [-1.0f32, 127.0 / 128.0, 0.0, -0.5];

    let file = TempFile::new("pcm8");
    file.put(&riff(&[
        chunk(b"fmt ", &fmt_body(0x0001, 1, 44_100, 8)),
        chunk(b"data", &data),
    ]));

    let wav = read_wav(file.path()).expect("decode 8-bit fixture");
    assert_eq!(wav.sample_rate, 44_100);
    for (index, (got, want)) in wav.samples.iter().zip(expected).enumerate() {
        assert!(
            (got - want).abs() < 1e-6,
            "sample {index}: got {got}, want {want}"
        );
    }
}

#[test]
fn skips_unknown_chunks_before_data() {
    let stored: i16 = 0x1234;
    let expected = f32::from(stored) / 32_768.0;

    let file = TempFile::new("unknown-chunks");
    file.put(&riff(&[
        chunk(b"JUNK", &[0u8; 10]),
        chunk(b"fmt ", &fmt_body(0x0001, 1, 48_000, 16)),
        chunk(b"XTRA", b"oddsize"), // odd size: followed by a pad byte
        chunk(b"fact", &4u32.to_le_bytes()),
        chunk(b"data", &stored.to_le_bytes()),
    ]));

    let wav = read_wav(file.path()).expect("unknown chunks are skipped");
    assert_eq!(wav.frames(), 1);
    assert!((wav.samples[0] - expected).abs() < 1e-6);
}

#[test]
fn rejects_truncated_header() {
    let file = TempFile::new("truncated-header");
    file.put(b"RIFF\x24\x00\x00\x00WAV");
    assert!(matches!(
        read_wav(file.path()),
        Err(IoError::Truncated { .. })
    ));

    // A data chunk that promises more bytes than the file holds.
    let mut bytes = riff(&[
        chunk(b"fmt ", &fmt_body(0x0001, 1, 48_000, 16)),
        chunk(b"data", &[0u8; 8]),
    ]);
    let data_header = bytes
        .windows(4)
        .position(|window| window == b"data")
        .expect("fixture contains a data chunk");
    bytes[data_header + 4..data_header + 8].copy_from_slice(&1_000u32.to_le_bytes());
    file.put(&bytes);
    assert!(matches!(
        read_wav(file.path()),
        Err(IoError::Truncated { .. })
    ));
}

#[test]
fn rejects_non_riff_file() {
    let file = TempFile::new("not-riff");
    file.put(b"this is plainly not a RIFF/WAVE file");
    assert!(matches!(read_wav(file.path()), Err(IoError::NotRiff)));
}

#[test]
fn rejects_empty_data_chunk() {
    let file = TempFile::new("empty-data");
    file.put(&riff(&[
        chunk(b"fmt ", &fmt_body(0x0001, 1, 48_000, 16)),
        chunk(b"data", &[]),
    ]));
    assert!(matches!(read_wav(file.path()), Err(IoError::EmptyAudio)));
}

/// The RIFF and `data` chunk sizes read straight from disk (works for both
/// 44-byte `PCMWAVEFORMAT` and 68-byte `WAVEFORMATEXTENSIBLE` headers).
fn header_sizes(path: &Path) -> (u32, u32) {
    let bytes = std::fs::read(path).expect("read header");
    assert!(bytes.len() >= 44, "file has a full header");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]);
        if id == b"data" {
            return (riff_size, size);
        }
        pos += 8 + size as usize + (size as usize & 1);
    }
    panic!("WAV header has no data chunk");
}

#[test]
fn streaming_writer_matches_one_shot_for_every_format() {
    let rate = 48_000;
    let channels = 2;
    let frames = 4_800;
    let samples = sine(rate, channels, frames, 440.0);

    for format in [WavFormat::Pcm16, WavFormat::F32] {
        let one_shot = TempFile::new("stream-one-shot");
        write_wav(
            one_shot.path(),
            &Wav {
                sample_rate: rate,
                channels,
                samples: samples.clone(),
            },
            format,
        )
        .expect("one-shot write");

        let streamed = TempFile::new("stream-chunked");
        let mut writer =
            WavWriter::create(streamed.path(), rate, channels, format).expect("create writer");
        // 501 is not a multiple of two channels: the writer must buffer across calls.
        for chunk in samples.chunks(501) {
            writer.write(chunk).expect("stream write");
        }
        assert_eq!(writer.frames_written(), frames);
        assert!((writer.duration_secs() - 0.1).abs() < 1e-9);
        writer.finish().expect("stream finish");

        let expected = read_wav(one_shot.path()).expect("read one-shot");
        let actual = read_wav(streamed.path()).expect("read streamed");
        assert_eq!(actual.sample_rate, expected.sample_rate);
        assert_eq!(actual.channels, expected.channels);
        assert_eq!(actual.frames(), expected.frames());
        assert_eq!(actual.samples, expected.samples);

        let tolerance = match format {
            WavFormat::Pcm16 => 2.0 / 32_768.0,
            WavFormat::F32 => 1e-6,
        };
        for (index, (written, decoded)) in samples.iter().zip(&actual.samples).enumerate() {
            assert!(
                (written - decoded).abs() <= tolerance,
                "{format:?} sample {index}: wrote {written}, read {decoded}"
            );
        }
    }
}

#[test]
fn placeholder_header_declares_an_empty_data_chunk() {
    let file = TempFile::new("placeholder");
    let writer =
        WavWriter::create(file.path(), 48_000, 1, WavFormat::Pcm16).expect("create writer");
    let bytes = std::fs::read(file.path()).expect("read placeholder");
    assert_eq!(bytes.len(), 44, "placeholder is a complete 44-byte header");
    assert_eq!(header_sizes(file.path()), (36, 0));
    assert_eq!(
        u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
        48_000,
        "rate is already real in the placeholder"
    );
    drop(writer);
}

#[test]
fn partial_frames_are_buffered_across_writes() {
    let file = TempFile::new("partial-buffered");
    let samples = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
    let mut writer =
        WavWriter::create(file.path(), 48_000, 2, WavFormat::F32).expect("create writer");
    // 3, 3 and 2 samples: every call but the last ends inside a frame.
    writer.write(&samples[0..3]).expect("write 3");
    writer.write(&samples[3..6]).expect("write 3");
    assert_eq!(writer.frames_written(), 3, "only whole frames are counted");
    writer.write(&samples[6..8]).expect("write 2");
    assert_eq!(writer.frames_written(), 4);
    writer.finish().expect("finish");

    let wav = read_wav(file.path()).expect("read streamed");
    assert_eq!(wav.channels, 2);
    assert_eq!(wav.frames(), 4);
    assert_eq!(wav.samples, samples, "no sample was dropped or reordered");
}

#[test]
fn finish_rejects_a_trailing_partial_frame() {
    let file = TempFile::new("partial-leftover");
    let mut writer =
        WavWriter::create(file.path(), 48_000, 2, WavFormat::F32).expect("create writer");
    writer
        .write(&[0.1, 0.2, 0.3])
        .expect("one whole frame plus one sample");
    assert_eq!(writer.frames_written(), 1);
    assert!(matches!(
        writer.finish(),
        Err(IoError::IncompleteFrame {
            samples: 1,
            channels: 2
        })
    ));

    let wav = read_wav(file.path()).expect("whole frame survives the error");
    assert_eq!(wav.frames(), 1);
    assert_eq!(wav.samples, [0.1, 0.2]);
}

#[test]
fn drop_without_finish_leaves_a_readable_file() {
    let file = TempFile::new("dropped");
    let samples = [0.5f32, -0.5, 0.25, -0.25];
    {
        let mut writer =
            WavWriter::create(file.path(), 48_000, 1, WavFormat::F32).expect("create writer");
        writer.write(&samples).expect("stream write");
        // No finish: Drop must patch the sizes and not panic.
    }

    let (riff_size, data_size) = header_sizes(file.path());
    let file_len = std::fs::metadata(file.path()).expect("metadata").len() as u32;
    assert_eq!(
        (riff_size, data_size),
        (file_len - 8, 16),
        "dropped writer patches the real sizes"
    );
    let wav = read_wav(file.path()).expect("dropped file is readable");
    assert_eq!(wav.frames(), 4);
    assert_eq!(wav.samples, samples);
}

#[test]
fn drop_truncates_bytes_past_the_committed_frames() {
    // Stands in for a `write_all` that failed after some bytes reached the
    // disk: garbage appears past the committed audio, and the header must not
    // leave it for `read_wav` to parse as chunk headers.
    let file = TempFile::new("trailing-garbage");
    // Two exact 64 KiB blocks of PCM16 go straight through the BufWriter to
    // the file, so the appended bytes really land after all committed audio.
    let samples = vec![0.25f32; 65_536];
    {
        let mut writer =
            WavWriter::create(file.path(), 48_000, 1, WavFormat::Pcm16).expect("create writer");
        writer.write(&samples).expect("stream write");
        assert_eq!(writer.frames_written(), 65_536);
        let mut garbage = std::fs::OpenOptions::new()
            .append(true)
            .open(file.path())
            .expect("open second handle");
        garbage
            .write_all(b"JUNK\xe8\x03\x00\x00")
            .expect("append a bogus chunk header past the committed frames");
    }

    assert_eq!(
        std::fs::metadata(file.path()).expect("metadata").len(),
        44 + 131_072,
        "the drop truncated the bogus chunk header"
    );
    assert_eq!(
        header_sizes(file.path()),
        (36 + 131_072, 131_072),
        "the drop repaired the sizes and removed the trailing bytes"
    );
    let wav = read_wav(file.path()).expect("file is readable after the repair");
    assert_eq!(wav.frames(), 65_536);
    assert_eq!(wav.samples.len(), samples.len());
    for (index, value) in wav.samples.iter().enumerate() {
        assert!(
            (value - 0.25).abs() <= 2.0 / 32_768.0,
            "sample {index} is {value}"
        );
    }
}

#[test]
fn create_rejects_zero_channels_and_zero_rate() {
    let file = TempFile::new("bad-create");
    assert!(matches!(
        WavWriter::create(file.path(), 48_000, 0, WavFormat::Pcm16),
        Err(IoError::InvalidChannels)
    ));
    assert!(!file.path().exists(), "a rejected create leaves no file");

    assert!(matches!(
        WavWriter::create(file.path(), 0, 1, WavFormat::Pcm16),
        Err(IoError::InvalidSampleRate)
    ));
}

#[test]
fn finishing_an_empty_stream_is_a_typed_error() {
    let file = TempFile::new("empty-stream");
    let writer =
        WavWriter::create(file.path(), 48_000, 1, WavFormat::Pcm16).expect("create writer");
    assert!(matches!(writer.finish(), Err(IoError::EmptyAudio)));

    assert_eq!(
        header_sizes(file.path()),
        (36, 0),
        "empty finish leaves a well-formed, frame-less WAV"
    );
    assert!(matches!(read_wav(file.path()), Err(IoError::EmptyAudio)));
}

#[test]
fn write_rejects_empty_and_misaligned_samples() {
    let file = TempFile::new("bad-write");
    let empty = Wav {
        sample_rate: 48_000,
        channels: 1,
        samples: Vec::new(),
    };
    assert!(matches!(
        write_wav(file.path(), &empty, WavFormat::Pcm16),
        Err(IoError::EmptyAudio)
    ));

    let misaligned = Wav {
        sample_rate: 48_000,
        channels: 2,
        samples: vec![0.0; 3],
    };
    assert!(matches!(
        write_wav(file.path(), &misaligned, WavFormat::F32),
        Err(IoError::InvalidSampleCount { .. })
    ));
    assert!(!file.path().exists(), "rejected writes create no file");
}

// ---------------------------------------------------------------------------
// Slice 17A: a take that is killed mid-recording stays readable.
//
// A killed process never runs `Drop`, so the header keeps whatever was last patched. These
// tests stand in for that kill with `std::mem::forget`, which skips `Drop` the same way and
// also loses whatever the writer still buffered.

/// Write `samples` in 0.1 s chunks like the Record screen does, then skip `Drop`.
fn write_then_kill(
    path: &Path,
    rate: u32,
    format: WavFormat,
    samples: &[f32],
    checkpoint_secs: Option<f64>,
) {
    let mut writer = WavWriter::create(path, rate, 1, format).expect("create writer");
    if let Some(seconds) = checkpoint_secs {
        writer = writer.checkpoint_every(seconds);
    }
    for chunk in samples.chunks(rate as usize / 10) {
        writer.write(chunk).expect("write chunk");
    }
    std::mem::forget(writer);
}

/// Bytes the writer's `BufWriter` can still hold when it is killed (its 8 KiB default).
const KILLED_BUFFER_BYTES: usize = 8 * 1024;

#[test]
fn unfinished_take_with_an_unpatched_header_is_recovered() {
    for (format, bytes_per_sample, tolerance) in [
        (WavFormat::Pcm16, 2usize, 1.5 / 32768.0),
        (WavFormat::F32, 4usize, 0.0),
    ] {
        let rate = 8_000;
        let samples = sine(rate, 1, 5 * rate as usize, 220.0);
        let file = TempFile::new("killed-unpatched");
        write_then_kill(file.path(), rate, format, &samples, None);

        let wav = read_wav(file.path()).expect("an unfinished take reads");
        assert_eq!(wav.sample_rate, rate);
        assert_eq!(wav.channels, 1);
        let lost = samples.len() - wav.samples.len();
        assert!(
            lost * bytes_per_sample <= KILLED_BUFFER_BYTES,
            "{format:?}: lost {lost} samples, more than one buffer"
        );
        for (index, (got, want)) in wav.samples.iter().zip(&samples).enumerate() {
            assert!(
                (got - want).abs() <= tolerance,
                "{format:?}: sample {index} is {got}, expected {want}"
            );
        }
    }
}

#[test]
fn a_checkpointed_recording_keeps_everything_up_to_the_last_patch() {
    let rate = 8_000;
    let samples = sine(rate, 1, 3 * rate as usize + rate as usize / 2, 220.0);
    let file = TempFile::new("killed-checkpointed");
    write_then_kill(file.path(), rate, WavFormat::F32, &samples, Some(1.0));

    // Patches land at 1 s, 2 s and 3 s; the half second after the last one is the loss.
    let wav = read_wav(file.path()).expect("a checkpointed take reads");
    assert_eq!(wav.frames(), 3 * rate as usize);
    assert_eq!(wav.samples, samples[..3 * rate as usize]);
}

#[test]
fn recovering_a_take_does_not_rewrite_the_file() {
    let rate = 8_000;
    let samples = sine(rate, 1, 2 * rate as usize, 330.0);
    let file = TempFile::new("killed-untouched");
    write_then_kill(file.path(), rate, WavFormat::Pcm16, &samples, None);

    let before = std::fs::read(file.path()).expect("read bytes");
    read_wav(file.path()).expect("recovers");
    let after = std::fs::read(file.path()).expect("read bytes again");
    assert_eq!(before, after, "recovery is a read-time view only");
}

#[test]
fn probing_an_unfinished_take_reports_its_length() {
    let rate = 8_000;
    let samples = sine(rate, 1, 2 * rate as usize, 330.0);
    let file = TempFile::new("killed-probe");
    write_then_kill(file.path(), rate, WavFormat::Pcm16, &samples, None);

    let info = aura_io::probe_audio(file.path()).expect("probe");
    let wav = read_wav(file.path()).expect("read");
    assert_eq!(info.frames, wav.frames() as u64);
    assert_eq!(info.sample_rate, rate);
}

#[test]
fn a_take_killed_before_any_audio_is_still_empty() {
    let file = TempFile::new("killed-empty");
    write_then_kill(file.path(), 8_000, WavFormat::Pcm16, &[], None);
    assert!(matches!(read_wav(file.path()), Err(IoError::EmptyAudio)));
}

#[test]
fn a_truncated_copy_is_still_an_error() {
    // A finished file cut short declares more audio than it holds. That is a damaged copy,
    // not an unfinished take, so it must not turn into a quietly shorter take.
    let rate = 8_000;
    let source = Wav {
        sample_rate: rate,
        channels: 1,
        samples: sine(rate, 1, 2 * rate as usize, 440.0),
    };
    let whole = TempFile::new("whole");
    write_wav(whole.path(), &source, WavFormat::Pcm16).expect("write");
    let bytes = std::fs::read(whole.path()).expect("read");

    let cut = TempFile::new("cut");
    cut.put(&bytes[..bytes.len() / 2]);
    assert!(matches!(
        read_wav(cut.path()),
        Err(IoError::Truncated { .. })
    ));
}

#[test]
fn reading_a_wav_reserves_exactly_its_length() {
    // Slice 17: a decode buffer that doubles as packets arrive holds up to twice the audio, which
    // for an hour-long take is most of its memory at open. The announced length sizes it once.
    let rate = 8_000;
    let source = Wav {
        sample_rate: rate,
        channels: 1,
        samples: sine(rate, 1, 3 * rate as usize + 123, 440.0),
    };
    let file = TempFile::new("exact-capacity");
    write_wav(file.path(), &source, WavFormat::F32).expect("write");

    let wav = read_wav(file.path()).expect("read");
    assert_eq!(wav.samples.len(), source.samples.len());
    assert!(
        wav.samples.capacity() <= wav.samples.len() + wav.samples.len() / 64,
        "capacity {} for {} samples",
        wav.samples.capacity(),
        wav.samples.len()
    );
}

#[test]
fn a_header_that_lies_about_its_length_does_not_make_the_reader_reserve_it() {
    // A tiny file claiming a billion frames must fail as truncated, not try to allocate for them.
    let rate = 8_000;
    let source = Wav {
        sample_rate: rate,
        channels: 1,
        samples: sine(rate, 1, rate as usize, 440.0),
    };
    let honest = TempFile::new("honest");
    write_wav(honest.path(), &source, WavFormat::F32).expect("write");
    let mut bytes = std::fs::read(honest.path()).expect("read");
    let at = bytes
        .windows(4)
        .position(|window| window == b"data")
        .expect("data chunk")
        + 4;
    bytes[at..at + 4].copy_from_slice(&(3_000_000_000u32).to_le_bytes());

    let lying = TempFile::new("lying");
    lying.put(&bytes);
    assert!(matches!(
        read_wav(lying.path()),
        Err(IoError::Truncated { .. })
    ));
}
