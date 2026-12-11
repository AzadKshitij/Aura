//! `.aura` project file: the edit list, saved next to the take (MOD-04).
//!
//! The audio is never stored in the project file. The take stays the source of
//! truth: the file records the source WAV path plus the take's sample rate,
//! channel count and frame count, and [`Project::load`] re-reads that WAV and
//! checks the three values before accepting the file.
//!
//! # Schema
//!
//! The file is UTF-8 JSON. Top-level fields are all required except `origin`:
//!
//! ```json
//! {
//!   "format": "aura.project",
//!   "version": 1,
//!   "source": "take.wav",
//!   "origin": "C:\\music\\voice.mp3",
//!   "sample_rate": 48000,
//!   "channels": 2,
//!   "frames": 1024,
//!   "edits": []
//! }
//! ```
//!
//! `origin` records the original imported file. It is optional: a project that
//! did not come from an import omits it, and a file written before imported
//! audio existed loads with no origin.
//!
//! Each edit is a tagged object, `"op"` naming the variant:
//! `gain`, `fade_in`, `fade_out`, `normalize`, `silence`, `room_tone`, `delete`
//! and `cleanup`. Ranges are `{"start": …, "end": …}` in frames. A cleanup entry
//! carries `settings`, a serializable mirror of [`aura_dsp::CleanupSettings`];
//! its `high_pass_hz` and `tone` keys are optional (Slice 9), so a file written
//! before they existed loads with both off.
//!
//! Unknown fields are ignored on read, so a newer writer that only adds
//! optional fields still loads. A file whose `version` is not
//! [`FORMAT_VERSION`] is rejected with [`ProjectError::UnsupportedVersion`].
//!
//! # Source path rule
//!
//! The recorded `source` is used as-is when it is absolute. A relative path is
//! resolved against the directory containing the `.aura` file, not the current
//! working directory, so a take and its project can be moved together. Paths
//! are not canonicalised: no `..` collapsing or symlink resolution happens.
//!
//! # Atomic save
//!
//! [`Project::save`] writes `<file>.tmp` in the same directory, flushes it, and
//! renames it over the target. A crash leaves either the previous file or the
//! new one, never a truncated `.aura`. When the destination cannot be replaced
//! (read-only, or held open by another program) the error says so and keeps the
//! OS error as its source.
//!
//! # What load validates
//!
//! The take is identified by path plus sample rate, channel count and frame
//! count only. A WAV replaced by different audio of the same shape is accepted
//! and the edit list still applies to it; a content hash is deliberately out of
//! scope for v1.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aura_dsp::{
    CleanupSettings, DeEssSettings, DeHumSettings, HumTarget, LevelerSettings, LoudnessTarget,
    ToneSettings,
};
use aura_io::{IoError, read_wav};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{Edit, Marker, Project, Range};

/// Format id stored in every project file.
pub const FORMAT_ID: &str = "aura.project";

/// Schema version written by this build.
pub const FORMAT_VERSION: u32 = 1;

/// Everything that can go wrong saving or loading a project file.
#[derive(Debug, Error)]
pub enum ProjectError {
    /// The file could not be read or written, or the source WAV could not be
    /// read. WAV and file-system failures reuse [`aura_io::IoError`].
    #[error("project i/o error: {0}")]
    Io(#[from] IoError),
    /// The file is not valid JSON (syntax error or truncated input).
    #[error("project file is not valid JSON: {message}")]
    InvalidJson {
        /// Parser message.
        message: String,
    },
    /// The JSON is well formed but does not match the project schema.
    #[error("project file does not match the schema: {message}")]
    Schema {
        /// Parser message, including the offending field.
        message: String,
    },
    /// The file's schema version is not the one this build understands.
    #[error("{}", format_unsupported_version(*found, *supported))]
    UnsupportedVersion {
        /// Version recorded in the file.
        found: u32,
        /// Version this build supports.
        supported: u32,
    },
    /// The WAV on disk no longer matches what the project file records.
    #[error("source {field} mismatch: project records {recorded}, WAV has {actual}")]
    SourceMismatch {
        /// Which recorded value differs (`sample_rate`, `channels`, `frames`).
        field: &'static str,
        /// Value recorded in the project file.
        recorded: u64,
        /// Value read from the WAV.
        actual: u64,
    },
    /// An edit parameter is not a finite number and cannot be saved as JSON.
    #[error("edit parameter {field} is not a finite number")]
    NonFinite {
        /// Human-readable name of the parameter.
        field: &'static str,
    },
    /// The destination file exists but cannot be replaced: it is read-only, or
    /// another program has it open.
    #[error(
        "cannot replace {}: it is read-only or in use; close it or fix its \
         permissions and try again",
        path.display()
    )]
    CannotReplace {
        /// The project file that could not be replaced.
        path: PathBuf,
        /// The OS error behind the failure, kept for [`std::error::Error::source`].
        #[source]
        source: io::Error,
    },
    /// The source path is not valid UTF-8 and cannot be stored in the file.
    #[error("the source path is not valid UTF-8 and cannot be stored")]
    NonUtf8Path,
}

fn format_unsupported_version(found: u32, supported: u32) -> String {
    if found > supported {
        format!(
            "project file version {found} is newer than this build supports \
             (version {supported}); update Aura to open it"
        )
    } else {
        format!(
            "project file version {found} is not supported \
             (this build writes version {supported})"
        )
    }
}

impl From<serde_json::Error> for ProjectError {
    fn from(err: serde_json::Error) -> Self {
        // A syntax/trailing-input failure means the bytes are not JSON at all;
        // everything else (missing field, wrong type, unknown enum tag) is a
        // schema mismatch.
        match err.classify() {
            serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                ProjectError::InvalidJson {
                    message: err.to_string(),
                }
            }
            _ => ProjectError::Schema {
                message: err.to_string(),
            },
        }
    }
}

/// Top-level shape written by [`Project::save`].
#[derive(Serialize)]
struct ProjectFile {
    format: String,
    version: u32,
    source: String,
    /// The original imported file, when the take came from an import. Omitted
    /// from the JSON when `None`, so a project without an origin writes exactly
    /// the v1 shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    sample_rate: u32,
    channels: u16,
    frames: u64,
    edits: Vec<EditRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    markers: Vec<MarkerRecord>,
}

/// Top-level shape read by [`Project::load`].
///
/// Edits stay as raw JSON until the version check has passed, so a newer file
/// whose edit list uses an unknown operation still reports a version error
/// instead of a schema error.
#[derive(Deserialize)]
struct ProjectFileRaw {
    format: String,
    version: u32,
    source: String,
    /// Optional: a file written before imported audio existed has no `origin`.
    #[serde(default)]
    origin: Option<String>,
    sample_rate: u32,
    channels: u16,
    frames: u64,
    edits: Vec<serde_json::Value>,
    #[serde(default)]
    markers: Vec<MarkerRecord>,
}

/// Serialized form of one [`Marker`].
#[derive(Serialize, Deserialize)]
struct MarkerRecord {
    frame: usize,
    label: String,
}

/// Serialized form of one [`Edit`].
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum EditRecord {
    Gain {
        range: FileRange,
        db: f32,
    },
    FadeIn {
        range: FileRange,
    },
    FadeOut {
        range: FileRange,
    },
    Normalize {
        range: FileRange,
        target: f32,
    },
    Silence {
        range: FileRange,
    },
    Delete {
        range: FileRange,
    },
    /// `room_tone` on the wire; the variant name already snake_cases to it.
    #[serde(rename = "room_tone")]
    RoomTone {
        range: FileRange,
    },
    Cleanup {
        settings: CleanupRecord,
    },
}

/// Serialized half-open frame range.
#[derive(Serialize, Deserialize)]
struct FileRange {
    start: usize,
    end: usize,
}

/// Serializable mirror of [`CleanupSettings`]; `aura-dsp` does not depend on serde.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct CleanupRecord {
    noise_removal: Option<f32>,
    de_hum: Option<DeHumRecord>,
    de_ess: Option<DeEssRecord>,
    /// High-Pass cutoff (Slice 9). Omitted when off, so a v1 file keeps its shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    high_pass_hz: Option<f32>,
    /// Voice Tone band gains (Slice 9). Omitted when off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tone: Option<ToneRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leveler: Option<LevelerRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loudness: Option<LoudnessTargetRecord>,
}

/// Serializable mirror of [`ToneSettings`].
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ToneRecord {
    warmth_db: f32,
    presence_db: f32,
    air_db: f32,
}

/// Serializable mirror of [`LevelerSettings`].
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct LevelerRecord {
    amount: f32,
}

impl Default for LevelerRecord {
    fn default() -> Self {
        Self {
            amount: LevelerSettings::default().amount,
        }
    }
}

/// Serializable mirror of [`LoudnessTarget`].
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum LoudnessTargetRecord {
    Lufs14,
    Lufs16,
    Lufs23,
}

/// Serializable mirror of [`DeHumSettings`].
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct DeHumRecord {
    target: HumTargetRecord,
    harmonics: u8,
    amount: f32,
}

impl Default for DeHumRecord {
    fn default() -> Self {
        let defaults = DeHumSettings::default();
        Self {
            target: defaults.target.into(),
            harmonics: defaults.harmonics,
            amount: defaults.amount,
        }
    }
}

/// Serializable mirror of [`DeEssSettings`].
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct DeEssRecord {
    center_hz: f32,
    amount: f32,
}

impl Default for DeEssRecord {
    fn default() -> Self {
        let defaults = DeEssSettings::default();
        Self {
            center_hz: defaults.center_hz,
            amount: defaults.amount,
        }
    }
}

/// Serializable mirror of [`HumTarget`].
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum HumTargetRecord {
    Auto,
    Hz50,
    Hz60,
}

impl From<Range> for FileRange {
    fn from(range: Range) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}

impl From<FileRange> for Range {
    fn from(range: FileRange) -> Self {
        Range::new(range.start, range.end)
    }
}

impl From<HumTarget> for HumTargetRecord {
    fn from(target: HumTarget) -> Self {
        match target {
            HumTarget::Auto => HumTargetRecord::Auto,
            HumTarget::Hz50 => HumTargetRecord::Hz50,
            HumTarget::Hz60 => HumTargetRecord::Hz60,
        }
    }
}

impl From<HumTargetRecord> for HumTarget {
    fn from(target: HumTargetRecord) -> Self {
        match target {
            HumTargetRecord::Auto => HumTarget::Auto,
            HumTargetRecord::Hz50 => HumTarget::Hz50,
            HumTargetRecord::Hz60 => HumTarget::Hz60,
        }
    }
}

impl From<LoudnessTarget> for LoudnessTargetRecord {
    fn from(target: LoudnessTarget) -> Self {
        match target {
            LoudnessTarget::Lufs14 => LoudnessTargetRecord::Lufs14,
            LoudnessTarget::Lufs16 => LoudnessTargetRecord::Lufs16,
            LoudnessTarget::Lufs23 => LoudnessTargetRecord::Lufs23,
        }
    }
}

impl From<LoudnessTargetRecord> for LoudnessTarget {
    fn from(target: LoudnessTargetRecord) -> Self {
        match target {
            LoudnessTargetRecord::Lufs14 => LoudnessTarget::Lufs14,
            LoudnessTargetRecord::Lufs16 => LoudnessTarget::Lufs16,
            LoudnessTargetRecord::Lufs23 => LoudnessTarget::Lufs23,
        }
    }
}

impl From<&CleanupSettings> for CleanupRecord {
    fn from(settings: &CleanupSettings) -> Self {
        Self {
            noise_removal: settings.noise_removal,
            de_hum: settings.de_hum.map(|hum| DeHumRecord {
                target: hum.target.into(),
                harmonics: hum.harmonics,
                amount: hum.amount,
            }),
            de_ess: settings.de_ess.map(|ess| DeEssRecord {
                center_hz: ess.center_hz,
                amount: ess.amount,
            }),
            high_pass_hz: settings.high_pass_hz,
            tone: settings.tone.map(|tone| ToneRecord {
                warmth_db: tone.warmth_db,
                presence_db: tone.presence_db,
                air_db: tone.air_db,
            }),
            leveler: settings.leveler.map(|leveler| LevelerRecord {
                amount: leveler.amount,
            }),
            loudness: settings.loudness.map(LoudnessTargetRecord::from),
        }
    }
}

impl From<CleanupRecord> for CleanupSettings {
    fn from(record: CleanupRecord) -> Self {
        CleanupSettings {
            noise_removal: record.noise_removal,
            de_hum: record.de_hum.map(|hum| DeHumSettings {
                target: hum.target.into(),
                harmonics: hum.harmonics,
                amount: hum.amount,
            }),
            de_ess: record.de_ess.map(|ess| DeEssSettings {
                center_hz: ess.center_hz,
                amount: ess.amount,
            }),
            high_pass_hz: record.high_pass_hz,
            tone: record.tone.map(|tone| ToneSettings {
                warmth_db: tone.warmth_db,
                presence_db: tone.presence_db,
                air_db: tone.air_db,
            }),
            leveler: record.leveler.map(|leveler| LevelerSettings {
                amount: leveler.amount,
            }),
            loudness: record.loudness.map(LoudnessTarget::from),
        }
    }
}

impl From<&Edit> for EditRecord {
    fn from(edit: &Edit) -> Self {
        match *edit {
            Edit::Gain { range, db } => EditRecord::Gain {
                range: range.into(),
                db,
            },
            Edit::FadeIn { range } => EditRecord::FadeIn {
                range: range.into(),
            },
            Edit::FadeOut { range } => EditRecord::FadeOut {
                range: range.into(),
            },
            Edit::Normalize { range, target } => EditRecord::Normalize {
                range: range.into(),
                target,
            },
            Edit::Silence { range } => EditRecord::Silence {
                range: range.into(),
            },
            Edit::Delete { range } => EditRecord::Delete {
                range: range.into(),
            },
            Edit::RoomTone { range } => EditRecord::RoomTone {
                range: range.into(),
            },
            Edit::Cleanup { settings } => EditRecord::Cleanup {
                settings: CleanupRecord::from(&settings),
            },
        }
    }
}

impl From<EditRecord> for Edit {
    fn from(record: EditRecord) -> Self {
        match record {
            EditRecord::Gain { range, db } => Edit::Gain {
                range: range.into(),
                db,
            },
            EditRecord::FadeIn { range } => Edit::FadeIn {
                range: range.into(),
            },
            EditRecord::FadeOut { range } => Edit::FadeOut {
                range: range.into(),
            },
            EditRecord::Normalize { range, target } => Edit::Normalize {
                range: range.into(),
                target,
            },
            EditRecord::Silence { range } => Edit::Silence {
                range: range.into(),
            },
            EditRecord::Delete { range } => Edit::Delete {
                range: range.into(),
            },
            EditRecord::RoomTone { range } => Edit::RoomTone {
                range: range.into(),
            },
            EditRecord::Cleanup { settings } => Edit::Cleanup {
                settings: settings.into(),
            },
        }
    }
}

impl Project {
    /// Save the project as a `.aura` file at `path`.
    ///
    /// `source_path` is stored as the take's location: absolute paths are kept
    /// verbatim, relative paths are interpreted by [`Project::load`] against the
    /// project file's directory. The audio is not written; only the edit list
    /// and the take's format are.
    ///
    /// The project's [`origin`](Project::origin), when set, is recorded as an
    /// optional `origin` field, stored verbatim with no canonicalisation or
    /// relative rewriting. An origin that is not valid UTF-8 is rejected with
    /// [`ProjectError::NonUtf8Path`].
    ///
    /// The write is atomic: the JSON goes to `<path>.tmp` in the same
    /// directory, is flushed to disk, then renamed over `path`. A failure
    /// leaves the previous file untouched.
    pub fn save(&self, path: &Path, source_path: &Path) -> Result<(), ProjectError> {
        let source = source_path
            .to_str()
            .ok_or(ProjectError::NonUtf8Path)?
            .to_owned();
        let origin = match &self.origin {
            Some(origin) => Some(origin.to_str().ok_or(ProjectError::NonUtf8Path)?.to_owned()),
            None => None,
        };

        let mut edits = Vec::with_capacity(self.edits.len());
        for edit in &self.edits {
            check_finite(edit)?;
            edits.push(EditRecord::from(edit));
        }

        let file = ProjectFile {
            format: FORMAT_ID.to_owned(),
            version: FORMAT_VERSION,
            source,
            origin,
            sample_rate: self.source.sample_rate,
            channels: self.source.channels,
            frames: self.source.frames() as u64,
            edits,
            markers: self
                .markers
                .iter()
                .map(|marker| MarkerRecord {
                    frame: marker.frame,
                    label: marker.label.clone(),
                })
                .collect(),
        };
        let json = serde_json::to_vec_pretty(&file).map_err(|err| ProjectError::Schema {
            message: err.to_string(),
        })?;

        atomic_write(path, &json)?;
        Ok(())
    }

    /// Load the project file at `path`, returning the project and the resolved
    /// source WAV path.
    ///
    /// The referenced WAV is read through [`aura_io::read_wav`] and its sample
    /// rate, channel count and frame count must match what the file records;
    /// otherwise [`ProjectError::SourceMismatch`] is returned. Those three
    /// values plus the path are the whole identity check: a WAV replaced by
    /// different audio of the same shape is accepted. The returned project
    /// starts with empty undo/redo history.
    ///
    /// A relative `source` resolves against the project file's directory (see
    /// the module docs).
    pub fn load(path: &Path) -> Result<(Self, PathBuf), ProjectError> {
        let bytes = fs::read(path).map_err(IoError::Io)?;
        let raw: ProjectFileRaw = serde_json::from_slice(&bytes)?;

        if raw.version != FORMAT_VERSION {
            return Err(ProjectError::UnsupportedVersion {
                found: raw.version,
                supported: FORMAT_VERSION,
            });
        }
        if raw.format != FORMAT_ID {
            return Err(ProjectError::Schema {
                message: format!("format must be \"{FORMAT_ID}\", found \"{}\"", raw.format),
            });
        }

        let base = path.parent().unwrap_or(Path::new(""));
        let source_path = resolve_source(&raw.source, base);
        let wav = read_wav(&source_path)?;

        if wav.sample_rate != raw.sample_rate {
            return Err(ProjectError::SourceMismatch {
                field: "sample_rate",
                recorded: u64::from(raw.sample_rate),
                actual: u64::from(wav.sample_rate),
            });
        }
        if wav.channels != raw.channels {
            return Err(ProjectError::SourceMismatch {
                field: "channels",
                recorded: u64::from(raw.channels),
                actual: u64::from(wav.channels),
            });
        }
        let frames = wav.frames() as u64;
        if frames != raw.frames {
            return Err(ProjectError::SourceMismatch {
                field: "frames",
                recorded: raw.frames,
                actual: frames,
            });
        }

        let mut edits = Vec::with_capacity(raw.edits.len());
        for value in raw.edits {
            let record: EditRecord = serde_json::from_value(value)?;
            let edit = Edit::from(record);
            check_finite(&edit)?;
            edits.push(edit);
        }

        let mut markers: Vec<Marker> = raw
            .markers
            .into_iter()
            .map(|record| Marker {
                frame: record.frame,
                label: record.label,
            })
            .collect();
        markers.sort_by_key(|marker| marker.frame);

        Ok((
            Project {
                source: Arc::new(wav),
                origin: raw.origin.map(PathBuf::from),
                edits,
                markers,
                undo: Vec::new(),
                redo: Vec::new(),
            },
            source_path,
        ))
    }
}

/// Read only the `origin` field from a project file, without reading the WAV.
///
/// This is a **display helper**, not a loader: it parses just the optional
/// top-level `origin` string and ignores every other field, so it does not
/// validate the project, its version, its edit list or its source WAV, and it
/// never opens the WAV the project points at. A file without an `origin` field
/// (every file written before imports existed) returns `Ok(None)`.
pub fn read_origin(project_file: &Path) -> Result<Option<PathBuf>, ProjectError> {
    #[derive(Deserialize)]
    struct OriginOnly {
        #[serde(default)]
        origin: Option<String>,
    }

    let bytes = fs::read(project_file).map_err(IoError::Io)?;
    let parsed: OriginOnly = serde_json::from_slice(&bytes)?;
    Ok(parsed.origin.map(PathBuf::from))
}

/// Resolve a recorded source path against the project file's directory.
fn resolve_source(source: &str, base: &Path) -> PathBuf {
    let path = PathBuf::from(source);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// Write `bytes` to `path` atomically through a sibling temp file.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ProjectError> {
    let file_name = path.file_name().ok_or_else(|| {
        ProjectError::Io(IoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project path has no file name",
        )))
    })?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(".tmp");
    let temp_path = path.with_file_name(temp_name);

    let written = fs::File::create(&temp_path).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(err) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(ProjectError::Io(IoError::Io(err)));
    }

    fs::rename(&temp_path, path).map_err(|err| {
        let _ = fs::remove_file(&temp_path);
        replace_error(path, err)
    })
}

/// Classify a failed rename over the destination.
///
/// A read-only destination or one held open by another program is the common
/// case on Windows, where the bare OS text ("Access is denied") does not tell
/// the user what to do. Those become [`ProjectError::CannotReplace`], which
/// keeps the OS error as its source; anything else stays a plain i/o error.
fn replace_error(path: &Path, err: io::Error) -> ProjectError {
    if is_replace_blocked(&err) {
        ProjectError::CannotReplace {
            path: path.to_path_buf(),
            source: err,
        }
    } else {
        ProjectError::Io(IoError::Io(err))
    }
}

/// Whether `err` means the destination cannot be replaced right now.
fn is_replace_blocked(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    // ERROR_SHARING_VIOLATION (32) and ERROR_LOCK_VIOLATION (33) have no
    // portable ErrorKind, and they mean "in use" on Windows.
    matches!(err.raw_os_error(), Some(32) | Some(33))
}

/// Reject edit parameters that JSON cannot represent (NaN, infinities).
fn check_finite(edit: &Edit) -> Result<(), ProjectError> {
    fn require(value: f32, field: &'static str) -> Result<(), ProjectError> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(ProjectError::NonFinite { field })
        }
    }

    match *edit {
        Edit::Gain { db, .. } => require(db, "gain db"),
        Edit::Normalize { target, .. } => require(target, "normalize target"),
        Edit::Cleanup { settings } => {
            if let Some(db) = settings.noise_removal {
                require(db, "cleanup noise_removal")?;
            }
            if let Some(hum) = settings.de_hum {
                require(hum.amount, "cleanup de_hum amount")?;
            }
            if let Some(ess) = settings.de_ess {
                require(ess.center_hz, "cleanup de_ess center_hz")?;
                require(ess.amount, "cleanup de_ess amount")?;
            }
            if let Some(leveler) = settings.leveler {
                require(leveler.amount, "cleanup leveler amount")?;
            }
            if let Some(cutoff_hz) = settings.high_pass_hz {
                require(cutoff_hz, "cleanup high_pass_hz")?;
            }
            if let Some(tone) = settings.tone {
                require(tone.warmth_db, "cleanup tone warmth_db")?;
                require(tone.presence_db, "cleanup tone presence_db")?;
                require(tone.air_db, "cleanup tone air_db")?;
            }
            Ok(())
        }
        Edit::FadeIn { .. }
        | Edit::FadeOut { .. }
        | Edit::Silence { .. }
        | Edit::RoomTone { .. }
        | Edit::Delete { .. } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Project;
    use aura_dsp::{CleanupSettings, DeEssSettings, DeHumSettings, HumTarget, ToneSettings};
    use aura_io::{Wav, WavFormat, write_wav};
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A scratch directory removed when the test ends.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("aura-doc-{}-{unique}-{tag}", std::process::id()));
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

    /// Deterministic noise so cleanup measurably changes the audio.
    fn noise(len: usize, seed: u32) -> Vec<f32> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    fn source_wav() -> Wav {
        Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: noise(2048, 5),
        }
    }

    fn sample_cleanup() -> CleanupSettings {
        CleanupSettings {
            noise_removal: Some(-18.0),
            de_hum: Some(DeHumSettings {
                target: HumTarget::Hz60,
                harmonics: 4,
                amount: 55.0,
            }),
            de_ess: Some(DeEssSettings {
                center_hz: 6200.0,
                amount: 35.0,
            }),
            leveler: Some(LevelerSettings { amount: 45.0 }),
            loudness: Some(LoudnessTarget::Lufs16),
            ..CleanupSettings::default()
        }
    }

    /// Write the take, then build a project with one of every edit kind.
    fn sample_project(dir: &TempDir) -> (Project, PathBuf) {
        let source = dir.file("take.wav");
        write_wav(&source, &source_wav(), WavFormat::Pcm16).unwrap();
        let mut project = Project::new(read_wav(&source).unwrap());
        project.push(Edit::Gain {
            range: Range::new(0, 100),
            db: 2.5,
        });
        project.push(Edit::FadeIn {
            range: Range::new(100, 200),
        });
        project.push(Edit::FadeOut {
            range: Range::new(200, 300),
        });
        project.push(Edit::Normalize {
            range: Range::new(0, 512),
            target: 0.7,
        });
        project.push(Edit::Silence {
            range: Range::new(10, 20),
        });
        project.push(Edit::Delete {
            range: Range::new(300, 320),
        });
        project.set_cleanup(sample_cleanup());
        (project, source)
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn write_json(path: &Path, value: &serde_json::Value) {
        fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    #[test]
    fn round_trip_preserves_edits_and_render() {
        let dir = TempDir::new("round-trip");
        let (project, source) = sample_project(&dir);
        let expected_render = project.render();
        let file = dir.file("take.aura");

        project.save(&file, &source).unwrap();
        let (loaded, loaded_source) = Project::load(&file).unwrap();

        assert_eq!(loaded_source, source, "the stored path comes back");
        assert_eq!(
            loaded.edits(),
            project.edits(),
            "the edit list is unchanged"
        );
        assert!(
            loaded
                .edits()
                .iter()
                .any(|edit| matches!(edit, Edit::Cleanup { .. })),
            "the round trip kept the cleanup operation"
        );
        assert_eq!(
            loaded.render().samples,
            expected_render.samples,
            "both projects render identical samples"
        );
        assert_eq!(loaded.sample_rate(), project.sample_rate());
        assert_eq!(loaded.channels(), project.channels());
    }

    #[test]
    fn save_replaces_an_existing_file_atomically() {
        let dir = TempDir::new("replace");
        let (mut project, source) = sample_project(&dir);
        let file = dir.file("take.aura");

        project.save(&file, &source).unwrap();
        let first = read_json(&file);
        assert_eq!(first["version"], serde_json::json!(FORMAT_VERSION));

        project.push(Edit::Gain {
            range: Range::new(0, 1),
            db: -3.0,
        });
        let expected: Vec<Edit> = project.edits().to_vec();
        project.save(&file, &source).unwrap();

        let (loaded, _) = Project::load(&file).unwrap();
        assert_eq!(loaded.edits(), expected.as_slice());
        assert!(
            !file.with_extension("aura.tmp").exists(),
            "the temp file is renamed away, not left behind"
        );
    }

    #[test]
    fn failed_save_leaves_the_previous_file_intact() {
        let dir = TempDir::new("failed-save");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");

        project.save(&file, &source).unwrap();
        let previous = fs::read(&file).unwrap();

        // Make the temp path un-writable by putting a directory there.
        fs::create_dir(dir.file("take.aura.tmp")).unwrap();
        let result = project.save(&file, &source);

        assert!(
            matches!(&result, Err(ProjectError::Io(_))),
            "the save fails with an i/o error, got {result:?}"
        );
        assert_eq!(
            fs::read(&file).unwrap(),
            previous,
            "the previous project file survives a failed save"
        );
        assert!(Project::load(&file).is_ok(), "it is still a valid file");
    }

    #[test]
    fn malformed_json_is_a_typed_error() {
        let dir = TempDir::new("malformed");
        let file = dir.file("take.aura");
        fs::write(&file, br#"{"format": "aura.project", "version": 1"#).unwrap();

        let err = Project::load(&file).unwrap_err();
        assert!(
            matches!(err, ProjectError::InvalidJson { .. }),
            "expected InvalidJson, got {err}"
        );
        assert!(err.to_string().contains("not valid JSON"));
    }

    #[test]
    fn missing_required_field_is_a_typed_error() {
        let dir = TempDir::new("missing-field");
        let file = dir.file("take.aura");
        fs::write(
            &file,
            br#"{
                "format": "aura.project",
                "version": 1,
                "source": "take.wav",
                "sample_rate": 48000,
                "channels": 2,
                "edits": []
            }"#,
        )
        .unwrap();

        let err = Project::load(&file).unwrap_err();
        assert!(
            matches!(err, ProjectError::Schema { .. }),
            "expected Schema, got {err}"
        );
        assert!(
            err.to_string().contains("frames"),
            "the message names the missing field: {err}"
        );
    }

    #[test]
    fn newer_version_is_a_typed_error() {
        let dir = TempDir::new("newer");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();

        let mut json = read_json(&file);
        json["version"] = serde_json::json!(FORMAT_VERSION + 1);
        write_json(&file, &json);

        let err = Project::load(&file).unwrap_err();
        match &err {
            ProjectError::UnsupportedVersion { found, supported } => {
                assert_eq!(*found, FORMAT_VERSION + 1);
                assert_eq!(*supported, FORMAT_VERSION);
            }
            other => panic!("expected UnsupportedVersion, got {other}"),
        }
        assert!(
            err.to_string().contains("newer"),
            "the message says the file is newer: {err}"
        );
    }

    #[test]
    fn a_newer_version_with_unknown_ops_is_still_a_version_error() {
        let dir = TempDir::new("newer-ops");
        let file = dir.file("take.aura");
        fs::write(
            &file,
            br#"{
                "format": "aura.project",
                "version": 99,
                "source": "take.wav",
                "sample_rate": 48000,
                "channels": 2,
                "frames": 1024,
                "edits": [{"op": "time_warp", "factor": 2.0}]
            }"#,
        )
        .unwrap();

        let err = Project::load(&file).unwrap_err();
        assert!(
            matches!(err, ProjectError::UnsupportedVersion { .. }),
            "the version check runs before the edit list is decoded, got {err}"
        );
    }

    #[test]
    fn wav_frame_count_mismatch_is_a_typed_error() {
        let dir = TempDir::new("frames");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();

        let mut json = read_json(&file);
        json["frames"] = serde_json::json!(999_999u64);
        write_json(&file, &json);

        let err = Project::load(&file).unwrap_err();
        match err {
            ProjectError::SourceMismatch {
                field, recorded, ..
            } => {
                assert_eq!(field, "frames");
                assert_eq!(recorded, 999_999);
            }
            other => panic!("expected SourceMismatch, got {other}"),
        }
    }

    #[test]
    fn unknown_fields_are_ignored_on_load() {
        let dir = TempDir::new("unknown");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();

        let mut json = read_json(&file);
        json["future_field"] = serde_json::json!({"note": "added by a later build"});
        json["edits"][0]["comment"] = serde_json::json!("also ignored");
        write_json(&file, &json);

        let (loaded, _) = Project::load(&file).unwrap();
        assert_eq!(loaded.edits(), project.edits());
    }

    #[test]
    fn relative_source_resolves_from_the_project_directory() {
        let dir = TempDir::new("relative");
        let (project, _) = sample_project(&dir);
        let file = dir.file("take.aura");

        // Store only the file name, not the absolute path.
        project.save(&file, Path::new("take.wav")).unwrap();
        assert_eq!(
            read_json(&file)["source"],
            "take.wav",
            "the relative path is stored verbatim"
        );

        // The WAV lives next to the project, and the working directory is the
        // crate root, so only the project-directory rule can find it.
        let (loaded, resolved) = Project::load(&file).unwrap();
        assert_eq!(
            resolved,
            dir.path().join("take.wav"),
            "the returned source path is resolved against the project directory"
        );
        assert_eq!(loaded.edits(), project.edits());
    }

    #[test]
    fn load_resets_undo_and_redo_history() {
        let dir = TempDir::new("history");
        let (project, source) = sample_project(&dir);
        assert!(project.can_undo(), "the project has history before saving");
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();

        let (mut loaded, _) = Project::load(&file).unwrap();
        assert!(!loaded.can_undo(), "a loaded project starts with no undo");
        assert!(!loaded.can_redo(), "a loaded project starts with no redo");
        assert!(!loaded.undo(), "undo is a no-op on a fresh load");
        assert_eq!(loaded.edits(), project.edits());
    }

    fn cleanup_with_target(target: HumTarget) -> CleanupSettings {
        CleanupSettings {
            noise_removal: Some(-22.0),
            de_hum: Some(DeHumSettings {
                target,
                harmonics: 2,
                amount: 80.0,
            }),
            de_ess: Some(DeEssSettings {
                center_hz: 5200.0,
                amount: 65.0,
            }),
            ..CleanupSettings::default()
        }
    }

    fn assert_cleanup_round_trip(target: HumTarget) {
        let dir = TempDir::new("cleanup-target");
        let source = dir.file("take.wav");
        write_wav(&source, &source_wav(), WavFormat::Pcm16).unwrap();
        let mut project = Project::new(read_wav(&source).unwrap());
        let settings = cleanup_with_target(target);
        project.set_cleanup(settings);

        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();
        let (loaded, _) = Project::load(&file).unwrap();

        assert_eq!(loaded.edits(), project.edits());
        let loaded_settings = match loaded.edits() {
            [Edit::Cleanup { settings }] => *settings,
            other => panic!("expected one cleanup edit, got {other:?}"),
        };
        assert_eq!(loaded_settings, settings, "every setting survives");
        let hum = loaded_settings.de_hum.expect("de-hum is on");
        assert_eq!(hum.target, target, "the hum target itself survives");
        assert_eq!(hum.harmonics, 2);
        assert_eq!(hum.amount, 80.0);
        assert_eq!(loaded_settings.noise_removal, Some(-22.0));
        assert_eq!(
            loaded_settings.de_ess,
            Some(DeEssSettings {
                center_hz: 5200.0,
                amount: 65.0,
            })
        );
    }

    #[test]
    fn cleanup_hz50_target_round_trips_intact() {
        assert_cleanup_round_trip(HumTarget::Hz50);
    }

    #[test]
    fn cleanup_auto_target_round_trips_intact() {
        assert_cleanup_round_trip(HumTarget::Auto);
    }

    #[test]
    fn cleanup_high_pass_tone_and_room_tone_round_trip_in_project_file() {
        let dir = TempDir::new("slice9-round-trip");
        let source = dir.file("take.wav");
        write_wav(&source, &source_wav(), WavFormat::Pcm16).unwrap();
        let mut project = Project::new(read_wav(&source).unwrap());
        let settings = CleanupSettings {
            high_pass_hz: Some(80.0),
            tone: Some(ToneSettings {
                warmth_db: 2.0,
                presence_db: 3.0,
                air_db: 1.0,
            }),
            loudness: Some(LoudnessTarget::Lufs16),
            ..CleanupSettings::default()
        };
        project.set_cleanup(settings);
        project.push(Edit::RoomTone {
            range: Range::new(10, 20),
        });

        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();
        let json = read_json(&file);
        assert_eq!(
            json["edits"][0]["settings"]["high_pass_hz"],
            serde_json::json!(80.0),
            "the high-pass cutoff is written"
        );
        assert_eq!(
            json["edits"][0]["settings"]["tone"]["presence_db"],
            serde_json::json!(3.0),
            "the tone bands are written"
        );
        assert_eq!(
            json["edits"][1]["op"], "room_tone",
            "the room-tone fill serialises as room_tone"
        );

        let (loaded, _) = Project::load(&file).unwrap();
        assert_eq!(loaded.edits(), project.edits(), "the edit list round-trips");

        // An older file without the two optional keys loads with both off.
        let mut legacy = json.clone();
        let settings_value = legacy["edits"][0]["settings"]
            .as_object_mut()
            .expect("the cleanup settings are an object");
        settings_value.remove("high_pass_hz");
        settings_value.remove("tone");
        let legacy_file = dir.file("legacy.aura");
        write_json(&legacy_file, &legacy);

        let (loaded_legacy, _) = Project::load(&legacy_file).unwrap();
        let loaded_settings = match loaded_legacy.edits() {
            [Edit::Cleanup { settings }, Edit::RoomTone { range }] => {
                assert_eq!(*range, Range::new(10, 20), "the room-tone range survives");
                *settings
            }
            other => panic!("expected the cleanup and the room tone, got {other:?}"),
        };
        assert_eq!(loaded_settings.high_pass_hz, None);
        assert_eq!(loaded_settings.tone, None);
        assert_eq!(loaded_settings.loudness, Some(LoudnessTarget::Lufs16));
    }

    #[test]
    fn relative_source_with_parent_component_resolves_from_the_project_directory() {
        let dir = TempDir::new("relative-parent");
        let source = dir.file("take.wav");
        write_wav(&source, &source_wav(), WavFormat::Pcm16).unwrap();
        let project = Project::new(read_wav(&source).unwrap());
        let project_dir = dir.file("projects");
        fs::create_dir(&project_dir).unwrap();
        let file = project_dir.join("take.aura");

        project.save(&file, Path::new("../take.wav")).unwrap();
        assert_eq!(read_json(&file)["source"], "../take.wav");

        let (loaded, resolved) = Project::load(&file).unwrap();
        assert_eq!(
            resolved,
            project_dir.join("../take.wav"),
            "the path is joined, not canonicalised"
        );
        assert_eq!(loaded.edits(), project.edits());
        assert_eq!(
            loaded.source().samples,
            read_wav(&source).unwrap().samples,
            "the joined path opens the take"
        );
    }

    #[test]
    fn a_replaced_wav_with_the_same_shape_still_loads() {
        // Documented limitation: the take is identified by path and shape, not
        // by content, so different audio of the same length is accepted.
        let dir = TempDir::new("replaced-wav");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();
        let original = read_wav(&source).unwrap();

        let replacement = Wav {
            sample_rate: original.sample_rate,
            channels: original.channels,
            samples: noise(original.samples.len(), 77),
        };
        write_wav(&source, &replacement, WavFormat::Pcm16).unwrap();

        let (loaded, _) = Project::load(&file).unwrap();
        assert_eq!(loaded.source().frames(), original.frames());
        assert_ne!(
            loaded.source().samples,
            original.samples,
            "the different audio is visible in the loaded project"
        );
        assert_eq!(loaded.edits(), project.edits());
    }

    #[allow(clippy::permissions_set_readonly_false)]
    #[test]
    fn a_read_only_destination_reports_an_actionable_error() {
        let dir = TempDir::new("read-only");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();
        let previous = fs::read(&file).unwrap();

        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();

        let result = project.save(&file, &source);

        // Clear the attribute so the scratch directory can be removed.
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&file, permissions).unwrap();

        let err = result.unwrap_err();
        assert!(
            matches!(&err, ProjectError::CannotReplace { .. }),
            "expected CannotReplace, got {err}"
        );
        assert!(
            err.to_string().contains("read-only or in use"),
            "the message says what to fix: {err}"
        );
        assert!(err.source().is_some(), "the OS error is kept as the source");
        assert_eq!(
            fs::read(&file).unwrap(),
            previous,
            "the previous project file survives"
        );
    }

    #[test]
    fn a_missing_source_wav_is_a_typed_error() {
        let dir = TempDir::new("missing-wav");
        let (project, source) = sample_project(&dir);
        let file = dir.file("take.aura");
        project.save(&file, &source).unwrap();
        fs::remove_file(&source).unwrap();

        let err = Project::load(&file).unwrap_err();
        assert!(
            matches!(err, ProjectError::Io(IoError::Io(_))),
            "a missing WAV is an i/o error, not a panic: {err}"
        );
    }

    #[test]
    fn non_finite_parameters_are_rejected_before_writing() {
        let dir = TempDir::new("non-finite");
        let (mut project, source) = sample_project(&dir);
        project.push(Edit::Gain {
            range: Range::new(0, 1),
            db: f32::NAN,
        });
        let file = dir.file("take.aura");

        let err = project.save(&file, &source).unwrap_err();
        assert!(
            matches!(&err, ProjectError::NonFinite { field } if *field == "gain db"),
            "expected NonFinite for the gain, got {err}"
        );
        assert!(!file.exists(), "nothing was written");
    }

    #[test]
    fn origin_round_trips() {
        let dir = TempDir::new("origin");
        let (project, source) = sample_project(&dir);
        let origin = PathBuf::from(r"C:\music\voice.mp3");
        let project = project.with_origin(origin.clone());
        let file = dir.file("take.aura");

        project.save(&file, &source).unwrap();
        assert_eq!(
            read_json(&file)["origin"],
            serde_json::json!("C:\\music\\voice.mp3"),
            "the origin is stored verbatim"
        );

        let (loaded, _) = Project::load(&file).unwrap();
        assert_eq!(loaded.origin(), Some(origin.as_path()));

        // A project without an origin writes no key and loads with none.
        let plain = Project::new(read_wav(&source).unwrap());
        let plain_file = dir.file("plain.aura");
        plain.save(&plain_file, &source).unwrap();
        assert!(
            read_json(&plain_file).get("origin").is_none(),
            "no origin key when the project has no origin"
        );
        let (loaded_plain, _) = Project::load(&plain_file).unwrap();
        assert_eq!(loaded_plain.origin(), None);
    }

    #[test]
    fn an_old_file_without_origin_still_loads() {
        // A file written before imported audio existed has no `origin` field.
        let dir = TempDir::new("old-file");
        let source = dir.file("take.wav");
        write_wav(&source, &source_wav(), WavFormat::Pcm16).unwrap();
        let frames = read_wav(&source).unwrap().frames();
        let file = dir.file("take.aura");
        fs::write(
            &file,
            format!(
                r#"{{
                    "format": "aura.project",
                    "version": 1,
                    "source": "take.wav",
                    "sample_rate": 48000,
                    "channels": 2,
                    "frames": {frames},
                    "edits": []
                }}"#
            ),
        )
        .unwrap();

        let (loaded, resolved) = Project::load(&file).unwrap();
        assert_eq!(resolved, source);
        assert_eq!(loaded.origin(), None, "an old file has no origin");
        assert!(loaded.edits().is_empty());
    }

    #[test]
    fn read_origin_reads_the_field_without_the_wav() {
        // `source` points at a WAV that does not exist: reading the origin must
        // not try to open it.
        let dir = TempDir::new("read-origin");
        let file = dir.file("take.aura");
        fs::write(
            &file,
            br#"{
                "format": "aura.project",
                "version": 1,
                "source": "missing.wav",
                "origin": "C:\\music\\voice.mp3",
                "sample_rate": 48000,
                "channels": 2,
                "frames": 1024,
                "edits": []
            }"#,
        )
        .unwrap();

        assert_eq!(
            read_origin(&file).unwrap(),
            Some(PathBuf::from(r"C:\music\voice.mp3")),
            "the origin is read without touching the source WAV"
        );
        assert!(
            Project::load(&file).is_err(),
            "loading, by contrast, needs the missing WAV"
        );

        // A file with no origin field returns None.
        let plain = dir.file("plain.aura");
        fs::write(
            &plain,
            br#"{
                "format": "aura.project",
                "version": 1,
                "source": "take.wav",
                "sample_rate": 48000,
                "channels": 2,
                "frames": 1024,
                "edits": []
            }"#,
        )
        .unwrap();
        assert_eq!(read_origin(&plain).unwrap(), None);
    }

    #[test]
    fn markers_round_trip_and_old_files_default_to_empty() {
        let dir = TempDir::new("markers-round-trip");
        let wav_path = dir.file("take.wav");
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 1024],
        };
        write_wav(&wav_path, &wav, WavFormat::Pcm16).unwrap();

        let mut project = Project::new(wav);
        project.add_marker(500, "Retake here");
        project.add_marker(100, "Intro");
        let aura_path = dir.file("take.aura");
        project.save(&aura_path, &wav_path).unwrap();

        let (loaded, _) = Project::load(&aura_path).unwrap();
        assert_eq!(loaded.markers().len(), 2);
        assert_eq!(loaded.markers()[0].frame, 100);
        assert_eq!(loaded.markers()[0].label, "Intro");
        assert_eq!(loaded.markers()[1].frame, 500);
        assert_eq!(loaded.markers()[1].label, "Retake here");

        // An older .aura file without a `markers` key still loads with an empty marker list.
        let legacy = dir.file("legacy.aura");
        fs::write(
            &legacy,
            br#"{
                "format": "aura.project",
                "version": 1,
                "source": "take.wav",
                "sample_rate": 48000,
                "channels": 1,
                "frames": 1024,
                "edits": []
            }"#,
        )
        .unwrap();
        let (legacy_loaded, _) = Project::load(&legacy).unwrap();
        assert!(legacy_loaded.markers().is_empty());
    }
}
