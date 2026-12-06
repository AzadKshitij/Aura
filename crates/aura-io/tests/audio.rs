//! End-to-end multi-format import tests. The FLAC and MP3 fixtures are committed;
//! the WAV fixture is written to the system temp directory.

use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aura_io::{
    ImportLimits, IoError, Wav, WavFormat, is_supported_audio, probe_audio, read_audio,
    read_audio_limited, read_wav, write_wav,
};

const FLAC: &str = "tone-440-1s-mono-44k.flac";
const MP3: &str = "tone-440-1s-mono-44k.mp3";
const NOXING_MP3: &str = "tone-440-3s-mono-44k-noxing.mp3";

/// Absolute path of a committed fixture.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A temp file with a given extension, removed when the test ends.
struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(label: &str, extension: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "aura-io-audio-{}-{id}-{label}.{extension}",
            std::process::id()
        ));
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

#[test]
fn flac_fixture_decodes_to_the_container_layout() {
    let wav = read_audio(&fixture(FLAC)).expect("decode flac fixture");
    assert_eq!(wav.sample_rate, 44_100, "flac keeps its sample rate");
    assert_eq!(wav.channels, 1, "flac keeps its channel count");
    assert_eq!(wav.frames(), 44_100, "flac decodes one second exactly");
    assert!(
        wav.samples.iter().any(|sample| sample.abs() > 0.1),
        "the fixture is a tone, not silence"
    );
    assert!(
        wav.samples.iter().all(|sample| sample.is_finite()),
        "every decoded sample is finite"
    );
}

#[test]
fn mp3_fixture_decodes_with_encoder_delay() {
    let wav = read_audio(&fixture(MP3)).expect("decode mp3 fixture");
    assert_eq!(wav.sample_rate, 44_100, "mp3 keeps its sample rate");
    assert_eq!(wav.channels, 1, "mp3 keeps its channel count");
    let frames = wav.frames();
    assert!(
        (44_100..=48_000).contains(&frames),
        "mp3 decodes about one second, got {frames} frames"
    );
    assert!(
        wav.samples.iter().any(|sample| sample.abs() > 0.1),
        "the fixture is a tone, not silence"
    );
}

#[test]
fn wav_through_read_audio_matches_read_wav() {
    let file = TempFile::new("roundtrip", "wav");
    let source = Wav {
        sample_rate: 48_000,
        channels: 2,
        samples: sine(48_000, 2, 4_800, 440.0),
    };
    write_wav(file.path(), &source, WavFormat::Pcm16).expect("write wav fixture");

    let via_audio = read_audio(file.path()).expect("read wav via read_audio");
    let via_wav = read_wav(file.path()).expect("read wav via read_wav");
    assert_eq!(via_audio, via_wav, "read_audio delegates to read_wav");
    assert_eq!(via_audio.frames(), 4_800);
}

#[test]
fn probe_agrees_with_read_audio() {
    for name in [FLAC, MP3] {
        let path = fixture(name);
        let info = probe_audio(&path).expect("probe compressed fixture");
        let wav = read_audio(&path).expect("decode compressed fixture");
        assert_eq!(info.sample_rate, wav.sample_rate, "{name}: rate");
        assert_eq!(info.channels, wav.channels, "{name}: channels");
    }

    let file = TempFile::new("probe", "wav");
    let source = Wav {
        sample_rate: 48_000,
        channels: 2,
        samples: sine(48_000, 2, 4_800, 440.0),
    };
    write_wav(file.path(), &source, WavFormat::Pcm16).expect("write wav fixture");

    let info = probe_audio(file.path()).expect("probe wav header");
    let wav = read_audio(file.path()).expect("decode wav");
    assert_eq!(info.sample_rate, wav.sample_rate);
    assert_eq!(info.channels, wav.channels);
    assert_eq!(info.frames, wav.frames() as u64, "wav probe counts frames");
}

#[test]
fn limits_refuse_long_and_large_files() {
    let short = ImportLimits {
        max_seconds: 0.5,
        ..ImportLimits::default()
    };
    for name in [FLAC, MP3] {
        let result = read_audio_limited(&fixture(name), &short);
        assert!(
            matches!(result, Err(IoError::TooLong { .. })),
            "{name} should be too long, got {result:?}"
        );
    }

    let tiny = ImportLimits {
        max_bytes: 1000,
        ..ImportLimits::default()
    };
    for name in [FLAC, MP3] {
        let result = read_audio_limited(&fixture(name), &tiny);
        assert!(
            matches!(result, Err(IoError::TooLarge { .. })),
            "{name} should be too large, got {result:?}"
        );
    }
}

#[test]
fn default_limits_accept_the_fixtures() {
    for name in [FLAC, MP3] {
        let wav = read_audio_limited(&fixture(name), &ImportLimits::default())
            .expect("default limits accept a one second tone");
        assert_eq!(wav.sample_rate, 44_100);
        assert!(wav.frames() > 0);
    }
}

#[test]
fn noxing_mp3_is_capped_and_still_reads_fully() {
    let path = fixture(NOXING_MP3);
    // The fixture has no Xing header, so symphonia estimates the frame count
    // from the bitrate (116 MPEG frames * 1152 samples) instead of reading one.
    let info = probe_audio(&path).expect("probe noxing mp3");
    assert_eq!(
        info.frames, 133_632,
        "the bitrate estimate stands in for the missing header"
    );

    let limits = ImportLimits {
        max_seconds: 1.0,
        ..ImportLimits::default()
    };
    match read_audio_limited(&path, &limits) {
        Err(IoError::TooLong {
            seconds,
            max_seconds,
        }) => {
            assert!(
                seconds > 1.0,
                "the file is longer than the cap, got {seconds} s"
            );
            assert_eq!(max_seconds, 1.0);
        }
        other => panic!("expected TooLong, got {other:?}"),
    }

    let wav = read_audio(&path).expect("a full read ignores the cap");
    assert_eq!(wav.sample_rate, 44_100);
    assert_eq!(wav.channels, 1);
    assert!(
        (132_300..=140_000).contains(&wav.frames()),
        "the full three seconds decode, got {} frames",
        wav.frames()
    );
}

#[test]
fn extensions_decide_support() {
    assert!(is_supported_audio(Path::new("take.WAV")));
    assert!(is_supported_audio(Path::new("take.FlAc")));
    assert!(is_supported_audio(Path::new("take.mp3")));
    assert!(is_supported_audio(Path::new("C:/takes/Voice.Mp3")));
    assert!(!is_supported_audio(Path::new("notes.txt")));
    assert!(!is_supported_audio(Path::new("no-extension")));
    assert!(!is_supported_audio(Path::new("archive.wav.tmp")));

    let file = TempFile::new("not-audio", "txt");
    file.put(b"plain text, not audio");
    match read_audio(file.path()) {
        Err(IoError::UnsupportedExtension { extension }) => assert_eq!(extension, "txt"),
        other => panic!("expected UnsupportedExtension, got {other:?}"),
    }
}

#[test]
fn truncated_compressed_files_error_instead_of_panicking() {
    for (source, extension) in [(FLAC, "flac"), (MP3, "mp3")] {
        let bytes = std::fs::read(fixture(source)).expect("read fixture");
        assert!(bytes.len() > 200, "fixture is larger than the truncation");
        let file = TempFile::new("truncated", extension);
        file.put(&bytes[..200]);
        assert!(
            read_audio(file.path()).is_err(),
            "a truncated {extension} must be an error"
        );
    }
}
