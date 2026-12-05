//! End-to-end WAV tests against the public API. Fixtures are built in memory
//! and written to the system temp directory; nothing depends on the repo.

use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aura_io::{IoError, Wav, WavFormat, read_wav, write_wav};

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
        chunk(b"LIST", b"INFOodd"), // odd size: followed by a pad byte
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
