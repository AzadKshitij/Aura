//! End-to-end export tests against the public API: real files in a unique temp
//! directory, decoded back with `aura_io::read_wav` or `claxon`. Nothing
//! depends on the repository or on files left by another test.

use std::f32::consts::PI;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aura_io::{ExportFormat, IoError, Wav, WavFormat, export, read_wav};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A unique directory removed with everything in it when the test ends.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "aura-io-export-{}-{id}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The partial file the exporter must be using: extra `.part` after the name.
fn part_of(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .expect("temp file has a name")
        .to_os_string();
    name.push(OsString::from(".part"));
    path.with_file_name(name)
}

fn no_progress(_: f32) {}

const RATE: u32 = 48_000;

/// A take whose channels differ, so a channel swap cannot pass unnoticed.
fn take(rate: u32, channels: u16, frames: usize) -> Wav {
    let mut samples = Vec::with_capacity(frames * usize::from(channels));
    for frame in 0..frames {
        let seconds = frame as f32 / rate as f32;
        for channel in 0..channels {
            let frequency = 440.0 * f32::from(channel + 1);
            let value = (2.0 * PI * frequency * seconds).sin() * 0.8;
            samples.push(value);
        }
    }
    Wav {
        sample_rate: rate,
        channels,
        samples,
    }
}

fn assert_audio_matches(expected: &Wav, actual: &Wav, tolerance: f32) {
    assert_eq!(actual.sample_rate, expected.sample_rate);
    assert_eq!(actual.channels, expected.channels);
    assert_eq!(actual.frames(), expected.frames());
    assert_eq!(actual.samples.len(), expected.samples.len());
    for (index, (written, decoded)) in expected.samples.iter().zip(&actual.samples).enumerate() {
        assert!(
            (written - decoded).abs() <= tolerance,
            "sample {index}: wrote {written}, decoded {decoded}"
        );
    }
}

#[test]
fn wav16_export_roundtrips_rate_channels_frames_and_samples() {
    for channels in [1u16, 2] {
        let source = take(RATE, channels, 4_800);
        let dir = TempDir::new("wav16");
        let path = dir.file("take.wav");

        let report = export(
            &path,
            &source,
            ExportFormat::Wav(WavFormat::Pcm16),
            &mut no_progress,
            &AtomicBool::new(false),
        )
        .expect("export WAV16");

        assert_eq!(report.format, ExportFormat::Wav(WavFormat::Pcm16));
        assert_eq!(report.frames, source.frames());
        assert!((report.duration_secs - 0.1).abs() < 1e-9);
        assert_eq!(
            report.bytes,
            fs::metadata(&path).expect("metadata").len(),
            "report carries the finished file size"
        );

        let decoded = read_wav(&path).expect("read exported WAV");
        assert_audio_matches(&source, &decoded, 2.0 / 32_768.0);
        assert!(!part_of(&path).exists(), "the .part file was renamed away");
    }
}

#[test]
fn wav_float_export_roundtrips_rate_channels_frames_and_samples() {
    for channels in [1u16, 2] {
        let source = take(RATE, channels, 4_800);
        let dir = TempDir::new("wavf32");
        let path = dir.file("take.wav");

        let report = export(
            &path,
            &source,
            ExportFormat::Wav(WavFormat::F32),
            &mut no_progress,
            &AtomicBool::new(false),
        )
        .expect("export float WAV");

        assert_eq!(report.format, ExportFormat::Wav(WavFormat::F32));
        assert_eq!(report.frames, source.frames());

        let decoded = read_wav(&path).expect("read exported float WAV");
        assert_audio_matches(&source, &decoded, 1e-6);
        assert!(!part_of(&path).exists());
    }
}

#[test]
fn flac_export_decodes_to_the_same_audio() {
    for channels in [1u16, 2] {
        let source = take(RATE, channels, 4_800);
        let dir = TempDir::new("flac");
        let path = dir.file("take.flac");

        let report = export(
            &path,
            &source,
            ExportFormat::Flac,
            &mut no_progress,
            &AtomicBool::new(false),
        )
        .expect("export FLAC");

        assert_eq!(report.format, ExportFormat::Flac);
        assert_eq!(report.frames, source.frames());
        assert_eq!(report.bytes, fs::metadata(&path).expect("metadata").len());
        assert!(!part_of(&path).exists(), "the .part file was renamed away");

        let mut reader = claxon::FlacReader::open(&path).expect("decode FLAC");
        let info = reader.streaminfo();
        assert_eq!(info.sample_rate, RATE);
        assert_eq!(info.channels, u32::from(channels));
        assert_eq!(info.bits_per_sample, 16);

        let decoded: Vec<f32> = reader
            .samples()
            .map(|sample| sample.expect("decode sample") as f32 / 32_768.0)
            .collect();
        assert_eq!(
            decoded.len(),
            source.samples.len(),
            "frame count survives FLAC"
        );
        for (index, (written, read)) in source.samples.iter().zip(&decoded).enumerate() {
            assert!(
                (written - read).abs() <= 2.0 / 32_768.0,
                "sample {index}: wrote {written}, decoded {read}"
            );
        }
    }
}

#[test]
fn progress_is_monotonic_and_reaches_one_on_success() {
    for format in [ExportFormat::Wav(WavFormat::Pcm16), ExportFormat::Flac] {
        let source = take(RATE, 2, 96_000);
        let dir = TempDir::new("progress");
        let path = dir.file("take.audio");

        let mut values = Vec::new();
        export(
            &path,
            &source,
            format,
            &mut |fraction| values.push(fraction),
            &AtomicBool::new(false),
        )
        .expect("export for progress");

        assert!(
            values.len() > 2,
            "multi-block audio reports several values, got {values:?}"
        );
        assert!(
            values[0] <= 0.05,
            "progress starts near 0, got {}",
            values[0]
        );
        assert_eq!(
            values.last().copied(),
            Some(1.0),
            "progress ends at 1.0 on success"
        );
        assert!(
            values.windows(2).all(|pair| pair[0] <= pair[1]),
            "progress never decreases: {values:?}"
        );
        assert!(
            values.iter().all(|fraction| (0.0..=1.0).contains(fraction)),
            "progress stays in 0..=1: {values:?}"
        );
    }
}

#[test]
fn cancel_before_writing_leaves_no_part_and_no_output() {
    let source = take(RATE, 2, 4_800);
    let dir = TempDir::new("cancel-before");
    let path = dir.file("take.flac");
    let cancel = AtomicBool::new(true);

    let result = export(
        &path,
        &source,
        ExportFormat::Flac,
        &mut no_progress,
        &cancel,
    );

    assert!(
        matches!(result, Err(IoError::Cancelled)),
        "got {:?}",
        result.err()
    );
    assert!(!part_of(&path).exists(), "no .part file is created");
    assert!(!path.exists(), "no final file is created");
}

#[test]
fn cancel_during_writing_is_typed_and_cleans_up() {
    for format in [ExportFormat::Wav(WavFormat::Pcm16), ExportFormat::Flac] {
        let source = take(RATE, 2, 96_000);
        let dir = TempDir::new("cancel-during");
        let path = dir.file("take.audio");
        let part = part_of(&path);
        let cancel = AtomicBool::new(false);

        let result = export(
            &path,
            &source,
            format,
            &mut |fraction| {
                // FLAC has no file on disk until the stream is encoded, so the
                // partial file is only observable while WAV audio is written.
                if fraction > 0.0 && matches!(format, ExportFormat::Wav(_)) {
                    assert!(part.exists(), "audio is written to <name>.part");
                }
                if fraction > 0.1 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );

        assert!(
            matches!(result, Err(IoError::Cancelled)),
            "{format:?}: got {:?}",
            result.err()
        );
        assert!(!part.exists(), "{format:?}: the .part file is removed");
        assert!(!path.exists(), "{format:?}: the final file is not created");
    }
}

#[test]
fn an_existing_final_file_is_replaced() {
    let source = take(RATE, 1, 4_800);
    let dir = TempDir::new("replace");
    let path = dir.file("take.wav");
    fs::write(&path, b"a much older and shorter file").expect("seed destination");
    let seeded_len = fs::metadata(&path).expect("metadata").len();

    let report = export(
        &path,
        &source,
        ExportFormat::Wav(WavFormat::Pcm16),
        &mut no_progress,
        &AtomicBool::new(false),
    )
    .expect("replace existing file");

    let replaced_len = fs::metadata(&path).expect("metadata").len();
    assert_ne!(replaced_len, seeded_len, "the old file is gone");
    assert_eq!(report.bytes, replaced_len);
    let decoded = read_wav(&path).expect("the replacement is a valid WAV");
    assert_audio_matches(&source, &decoded, 2.0 / 32_768.0);
    assert!(!part_of(&path).exists());
}

#[test]
fn an_unwritable_path_is_a_typed_error_and_leaves_no_part() {
    let source = take(RATE, 1, 4_800);
    let dir = TempDir::new("unwritable");
    let path = dir.file("missing-directory").join("take.wav");

    let result = export(
        &path,
        &source,
        ExportFormat::Wav(WavFormat::Pcm16),
        &mut no_progress,
        &AtomicBool::new(false),
    );

    assert!(
        matches!(result, Err(IoError::Io(_))),
        "got {:?}",
        result.err()
    );
    assert!(!part_of(&path).exists(), "no .part file is left behind");
    assert!(!path.exists(), "no final file is created");
}

#[test]
fn an_empty_take_is_a_typed_error_and_writes_nothing() {
    let empty = Wav {
        sample_rate: RATE,
        channels: 2,
        samples: Vec::new(),
    };

    for format in [
        ExportFormat::Wav(WavFormat::Pcm16),
        ExportFormat::Wav(WavFormat::F32),
        ExportFormat::Flac,
    ] {
        let dir = TempDir::new("empty");
        let path = dir.file("take.audio");

        let result = export(
            &path,
            &empty,
            format,
            &mut no_progress,
            &AtomicBool::new(false),
        );

        assert!(
            matches!(result, Err(IoError::EmptyAudio)),
            "{format:?}: got {:?}",
            result.err()
        );
        assert!(!part_of(&path).exists(), "{format:?}: no .part file");
        assert!(!path.exists(), "{format:?}: no final file");
    }
}
