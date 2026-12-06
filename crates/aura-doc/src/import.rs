//! Import an audio file into an editing project (REC: one take, one track).
//!
//! [`import_audio`] reads any supported audio ([`aura_io::read_audio_limited`]),
//! downmixes it to mono, resamples it to the app's 48 kHz working rate and writes
//! an atomic F32 working WAV next to the destination. The original file is only
//! read, never modified.
//!
//! The working WAV is the project's source take; the project records the original
//! file as its [`origin`](crate::Project::origin). The `.aura` itself is not
//! written here — the UI autosaves it.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use aura_dsp::resample::{resample_to, scaled_len};
use aura_io::{ImportLimits, IoError, Wav, WavFormat, read_audio_limited, write_wav};

use crate::Project;

/// The working sample rate every imported take is resampled to.
const WORKING_SAMPLE_RATE: u32 = 48_000;

/// The result of a successful import.
#[derive(Debug)]
pub struct Imported {
    /// The project over the working WAV, with its origin recorded.
    pub project: Project,
    /// The working WAV that was written: `<dest>/<stem>.wav`.
    pub working_path: PathBuf,
    /// The original file, untouched.
    pub origin: PathBuf,
    /// Set when the stem was suffixed to avoid replacing an existing import.
    pub notice: Option<String>,
}

/// Everything that can go wrong importing an audio file.
#[derive(Debug)]
pub enum ImportError {
    /// The source could not be read or decoded, or broke an import cap.
    Audio(IoError),
    /// The working WAV could not be written.
    Io(std::io::Error),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::Audio(err) => write!(f, "could not read the audio file: {err}"),
            ImportError::Io(err) => write!(f, "could not write the imported audio: {err}"),
        }
    }
}

impl Error for ImportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ImportError::Audio(err) => Some(err),
            ImportError::Io(err) => Some(err),
        }
    }
}

impl From<IoError> for ImportError {
    fn from(err: IoError) -> Self {
        ImportError::Audio(err)
    }
}

impl From<std::io::Error> for ImportError {
    fn from(err: std::io::Error) -> Self {
        ImportError::Io(err)
    }
}

/// Import `origin` into `dest_dir` using the default import caps.
///
/// See [`import_audio_limited`].
pub fn import_audio(origin: &Path, dest_dir: &Path) -> Result<Imported, ImportError> {
    import_audio_limited(origin, dest_dir, &ImportLimits::default())
}

/// Import `origin` into `dest_dir`, refusing files past `limits`.
///
/// The pipeline runs in this order so a refused file never writes anything:
///
/// 1. Read and decode through [`aura_io::read_audio_limited`], which enforces the
///    size then length caps before a full decode.
/// 2. Downmix to mono by channel average (a mono source is cloned).
/// 3. Resample to 48 kHz.
/// 4. Create `dest_dir` if it does not exist.
/// 5. Choose `<stem>.wav`, suffixing `-2`, `-3`, … so an existing import is
///    never overwritten.
/// 6. Write the working WAV to a `.part` file and rename it into place; on any
///    failure the `.part` is removed and the error returned.
///
/// The original is only read. The returned project's source is the working WAV
/// (built from the samples already in memory, not re-read) with its origin set.
pub fn import_audio_limited(
    origin: &Path,
    dest_dir: &Path,
    limits: &ImportLimits,
) -> Result<Imported, ImportError> {
    // (a) Decode and cap check. Nothing is written before this succeeds.
    let wav = read_audio_limited(origin, limits)?;

    // (b) Downmix to mono.
    let mono = downmix(&wav);

    // (c) Resample to the working rate.
    let target_len = scaled_len(mono.len(), wav.sample_rate, WORKING_SAMPLE_RATE);
    let samples = resample_to(&mono, target_len);
    let working = Wav {
        sample_rate: WORKING_SAMPLE_RATE,
        channels: 1,
        samples,
    };

    // (d) The destination may not exist yet.
    fs::create_dir_all(dest_dir)?;

    // (e) Pick a name that never replaces an existing working file.
    let stem = sanitize_stem(origin);
    let (target, notice) = choose_target(dest_dir, &stem);

    // (f) Write atomically; the original is only read.
    write_atomic(&target, &working)?;

    // (g) Build the project from the samples already held, not by re-reading.
    let project = Project::new(working).with_origin(origin.to_path_buf());

    Ok(Imported {
        project,
        working_path: target,
        origin: origin.to_path_buf(),
        notice,
    })
}

/// Downmix interleaved audio to mono by averaging each frame's channels.
///
/// A mono (or channel-less) take is cloned. The average is accumulated in `f64`
/// so two near-max `f32` samples cannot overflow; a frame whose average is not
/// finite becomes `0.0`.
fn downmix(wav: &Wav) -> Vec<f32> {
    let channels = usize::from(wav.channels);
    if channels <= 1 {
        return wav.samples.clone();
    }
    let frames = wav.samples.len() / channels;
    let mut mono = Vec::with_capacity(frames);
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0_f64;
        for sample in &wav.samples[base..base + channels] {
            sum += f64::from(*sample);
        }
        let average = sum / channels as f64;
        let value = average as f32;
        mono.push(if value.is_finite() { value } else { 0.0 });
    }
    mono
}

/// A file-name stem safe to use as a working WAV name.
///
/// Keeps ASCII alphanumerics, `-`, `_` and spaces, replaces every other
/// character with `_`, trims, and falls back to `imported` when empty.
fn sanitize_stem(origin: &Path) -> String {
    let raw = origin
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let mut cleaned = String::with_capacity(raw.len());
    for character in raw.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ' ') {
            cleaned.push(character);
        } else {
            cleaned.push('_');
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "imported".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Pick a working WAV path in `dest_dir` that does not yet exist.
///
/// Returns the path and, when the plain `<stem>.wav` was taken and a suffix was
/// added, a user-facing notice naming the chosen file.
fn choose_target(dest_dir: &Path, stem: &str) -> (PathBuf, Option<String>) {
    let preferred = dest_dir.join(format!("{stem}.wav"));
    if !preferred.exists() {
        return (preferred, None);
    }
    let mut index = 2u32;
    loop {
        let name = format!("{stem}-{index}.wav");
        let candidate = dest_dir.join(&name);
        if !candidate.exists() {
            let notice = format!("Saved as {name} to avoid replacing an existing import.");
            return (candidate, Some(notice));
        }
        index += 1;
    }
}

/// Write `wav` to `target` through a `.part` sibling and rename it into place.
///
/// On any failure the `.part` file is removed and the error returned, so a
/// failed import leaves no partial working file.
fn write_atomic(target: &Path, wav: &Wav) -> Result<(), ImportError> {
    let mut part_name = target
        .file_name()
        .map(|name| name.to_os_string())
        .ok_or_else(|| {
            ImportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "working path has no file name",
            ))
        })?;
    part_name.push(".part");
    let part = target.with_file_name(part_name);

    let result = write_wav(&part, wav, WavFormat::F32)
        .map_err(ImportError::Audio)
        .and_then(|()| fs::rename(&part, target).map_err(ImportError::Io));
    if let Err(err) = result {
        let _ = fs::remove_file(&part);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_io::read_wav;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A scratch directory removed when the test ends.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "aura-doc-import-{}-{unique}-{tag}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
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

    fn stereo_44100(frames: usize, left: f32, right: f32) -> Wav {
        let mut samples = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            samples.push(left);
            samples.push(right);
        }
        Wav {
            sample_rate: 44_100,
            channels: 2,
            samples,
        }
    }

    /// The `fmt ` chunk's format tag (3 = IEEE float, 1 = PCM), read from the raw
    /// bytes since [`Wav`] keeps no record of the on-disk encoding.
    fn wav_format_tag(path: &Path) -> u16 {
        let bytes = fs::read(path).unwrap();
        u16::from_le_bytes([bytes[20], bytes[21]])
    }

    #[test]
    fn import_downmixes_and_resamples() {
        let source_dir = TempDir::new("src");
        let dest_dir = TempDir::new("dest");
        let origin = source_dir.file("voice.wav");

        let frames = 4_410;
        write_wav(&origin, &stereo_44100(frames, 0.5, -0.25), WavFormat::F32).unwrap();
        let before = fs::read(&origin).unwrap();

        let imported = import_audio(&origin, dest_dir.path()).unwrap();

        assert_eq!(imported.working_path, dest_dir.file("voice.wav"));
        assert_eq!(imported.origin, origin);
        assert!(imported.notice.is_none());

        let working = read_wav(&imported.working_path).unwrap();
        assert_eq!(working.sample_rate, 48_000, "resampled to the working rate");
        assert_eq!(working.channels, 1, "downmixed to mono");
        assert_eq!(
            wav_format_tag(&imported.working_path),
            3,
            "written as 32-bit IEEE float"
        );
        let expected = scaled_len(frames, 44_100, 48_000);
        assert!(
            working.frames().abs_diff(expected) <= 1,
            "frames {} vs expected {expected}",
            working.frames()
        );

        // The mono sample is the channel average (0.5 + -0.25) / 2 = 0.125.
        let inner = &working.samples[10..working.samples.len() - 10];
        assert!(
            inner.iter().all(|sample| (sample - 0.125).abs() <= 1e-3),
            "every body sample is the channel average"
        );

        assert_eq!(imported.project.sample_rate(), 48_000);
        assert_eq!(imported.project.channels(), 1);
        assert_eq!(imported.project.origin(), Some(origin.as_path()));

        let after = fs::read(&origin).unwrap();
        assert_eq!(
            before, after,
            "the original file is only read, never written"
        );
    }

    #[test]
    fn import_never_overwrites_and_suffixes() {
        let source_dir = TempDir::new("src");
        let dest_dir = TempDir::new("dest");
        let origin = source_dir.file("take.wav");
        let mono = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 480],
        };
        write_wav(&origin, &mono, WavFormat::F32).unwrap();

        let first = import_audio(&origin, dest_dir.path()).unwrap();
        let second = import_audio(&origin, dest_dir.path()).unwrap();

        assert_ne!(first.working_path, second.working_path);
        assert_eq!(second.working_path, dest_dir.file("take-2.wav"));
        assert!(second.notice.is_some(), "the suffix is announced");
        assert!(first.working_path.exists());
        assert!(second.working_path.exists());
    }

    #[test]
    fn import_refuses_over_the_cap_before_writing() {
        let source_dir = TempDir::new("src");
        let dest_dir = TempDir::new("dest");
        let origin = source_dir.file("long.wav");
        write_wav(&origin, &stereo_44100(4_410, 0.5, -0.25), WavFormat::F32).unwrap();

        let limits = ImportLimits {
            max_seconds: 0.001,
            max_bytes: 4 * 1024 * 1024 * 1024,
        };
        let err = import_audio_limited(&origin, dest_dir.path(), &limits).unwrap_err();

        assert!(
            matches!(err, ImportError::Audio(IoError::TooLong { .. })),
            "expected a TooLong audio error, got {err}"
        );
        assert_eq!(
            fs::read_dir(dest_dir.path()).unwrap().count(),
            0,
            "the refused import wrote nothing"
        );
    }

    #[test]
    fn a_corrupt_source_leaves_no_working_file() {
        let source_dir = TempDir::new("src");
        let dest_dir = TempDir::new("dest");
        let origin = source_dir.file("x.flac");
        fs::write(&origin, vec![0u8; 200]).unwrap();

        let err = import_audio(&origin, dest_dir.path()).unwrap_err();

        assert!(
            matches!(err, ImportError::Audio(_)),
            "a corrupt source is an audio error, got {err}"
        );
        assert_eq!(
            fs::read_dir(dest_dir.path()).unwrap().count(),
            0,
            "no working file or .part remains"
        );
    }

    #[test]
    fn a_mono_48k_source_imports_unchanged_in_length() {
        let source_dir = TempDir::new("src");
        let dest_dir = TempDir::new("dest");
        let origin = source_dir.file("mono.wav");
        let frames = 1_000;
        let mono = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.2; frames],
        };
        write_wav(&origin, &mono, WavFormat::F32).unwrap();

        let imported = import_audio(&origin, dest_dir.path()).unwrap();
        let working = read_wav(&imported.working_path).unwrap();

        assert_eq!(working.sample_rate, 48_000);
        assert_eq!(working.channels, 1);
        assert_eq!(
            working.frames(),
            frames,
            "no resample drift when the rate and count already match"
        );
    }
}
