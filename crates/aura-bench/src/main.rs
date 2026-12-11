//! Performance budget harness (docs/aura/04-engineering.md, "Performance budgets").
//!
//! Run in release mode, the only build whose numbers mean anything:
//!
//! ```text
//! cargo run --release -p aura-bench                 # report
//! cargo run --release -p aura-bench -- --check      # exit 1 when a budget fails
//! cargo run --release -p aura-bench -- --minutes 60 # peak build on a 1 h take
//! ```
//!
//! Every row is a budget from the table, measured on a deterministic synthetic
//! voice (harmonics, syllable envelope, room noise, 50 Hz hum, sibilance). Rows
//! the harness cannot reach from a library crate are listed as `n/a` with the
//! reason, so a gap in coverage is visible rather than silent. Timings are the
//! median of several runs so one scheduler hiccup does not fail a budget.

#![forbid(unsafe_code)]

mod signal;

use std::hint::black_box;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use aura_dsp::{
    CleanupSettings, DeEssSettings, DeHumSettings, LevelerSettings, LoudnessTarget, ToneSettings,
};
use aura_io::{ExportFormat, Wav, WavFormat};
use aura_wave::Peaks;

const SAMPLE_RATE: u32 = 48_000;

/// The cleanup preview is the 7 s sample of the Cleanup dock (CLN-13, acceptance 3).
const PREVIEW_SECS: f64 = 7.0;

/// Seconds of audio for the realtime-factor rows (noise model, export).
const REALTIME_SECS: f64 = 60.0;

/// Width of the waveform lane in columns for the zoom rows.
const LANE_COLUMNS: usize = 2_000;

struct Options {
    check: bool,
    minutes: f64,
    /// Write a synthetic take of `minutes` here and exit, for checks in the real app.
    write_wav: Option<std::path::PathBuf>,
    /// Run one whole-take cleanup of `minutes` and exit, so a wrapper can sample the
    /// process's peak memory (`measure-cleanup-memory.ps1`).
    cleanup_memory: Option<CleanupPath>,
    /// Read this WAV and print what Aura sees, for checking a take after a kill.
    read_wav: Option<std::path::PathBuf>,
}

/// The two whole-take cleanup paths the app uses.
#[derive(Clone, Copy)]
enum CleanupPath {
    /// The Cleanup dock's Apply: `aura_doc::cleanup_wav` on the rendered take.
    Apply,
    /// An edit refresh with a Cleanup in the edit list: `Project::render`.
    Render,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options {
        check: false,
        minutes: 10.0,
        write_wav: None,
        cleanup_memory: None,
        read_wav: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => options.check = true,
            "--write-wav" => {
                let value = args.next().ok_or("--write-wav needs a path")?;
                options.write_wav = Some(value.into());
            }
            "--read-wav" => {
                let value = args.next().ok_or("--read-wav needs a path")?;
                options.read_wav = Some(value.into());
            }
            "--cleanup-memory" => {
                options.cleanup_memory = Some(match args.next().as_deref() {
                    Some("apply") => CleanupPath::Apply,
                    Some("render") => CleanupPath::Render,
                    _ => return Err("--cleanup-memory needs `apply` or `render`".to_owned()),
                });
            }
            "--minutes" => {
                let value = args.next().ok_or("--minutes needs a number")?;
                options.minutes = value
                    .parse::<f64>()
                    .ok()
                    .filter(|m| m.is_finite() && *m > 0.0)
                    .ok_or("--minutes needs a positive number")?;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(options)
}

enum Limit {
    /// Measured value must stay at or below this.
    AtMost(f64),
    /// Measured value must reach at least this.
    AtLeast(f64),
    /// Reported only; the docs set no budget for it.
    Info,
}

enum Outcome {
    Measured(f64),
    NotApplicable(&'static str),
}

struct Row {
    name: String,
    unit: &'static str,
    limit: Limit,
    outcome: Outcome,
}

impl Row {
    fn passed(&self) -> Option<bool> {
        match (&self.outcome, &self.limit) {
            (Outcome::Measured(value), Limit::AtMost(max)) => Some(value <= max),
            (Outcome::Measured(value), Limit::AtLeast(min)) => Some(value >= min),
            _ => None,
        }
    }
}

struct Report {
    rows: Vec<Row>,
}

impl Report {
    fn measured(&mut self, name: impl Into<String>, unit: &'static str, limit: Limit, value: f64) {
        self.rows.push(Row {
            name: name.into(),
            unit,
            limit,
            outcome: Outcome::Measured(value),
        });
    }

    fn not_applicable(&mut self, name: &str, unit: &'static str, limit: Limit, why: &'static str) {
        self.rows.push(Row {
            name: name.to_owned(),
            unit,
            limit,
            outcome: Outcome::NotApplicable(why),
        });
    }

    fn print(&self) {
        let width = self.rows.iter().map(|r| r.name.len()).max().unwrap_or(0);
        println!(
            "{:<width$}  {:>14}  {:>14}  status",
            "path", "measured", "budget"
        );
        for row in &self.rows {
            let budget = match row.limit {
                Limit::AtMost(max) => format!("<= {max:.0} {}", row.unit),
                Limit::AtLeast(min) => format!(">= {min:.0} {}", row.unit),
                Limit::Info => "-".to_owned(),
            };
            let (measured, status) = match &row.outcome {
                Outcome::Measured(value) => (
                    format!("{value:.1} {}", row.unit),
                    match row.passed() {
                        Some(true) => "ok".to_owned(),
                        Some(false) => "FAIL".to_owned(),
                        None => "info".to_owned(),
                    },
                ),
                Outcome::NotApplicable(why) => ("n/a".to_owned(), format!("n/a - {why}")),
            };
            println!(
                "{:<width$}  {measured:>14}  {budget:>14}  {status}",
                row.name
            );
        }
    }

    fn failures(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.passed() == Some(false))
            .count()
    }
}

/// Median wall time of `runs` executions of `work`, in seconds.
fn median_secs<T>(runs: usize, mut work: impl FnMut() -> T) -> f64 {
    let mut times: Vec<f64> = (0..runs)
        .map(|_| {
            let start = Instant::now();
            black_box(work());
            start.elapsed().as_secs_f64()
        })
        .collect();
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

fn ms(secs: f64) -> f64 {
    secs * 1_000.0
}

fn realtime_factor(audio_secs: f64, work_secs: f64) -> f64 {
    audio_secs / work_secs.max(f64::EPSILON)
}

fn bench_peaks(report: &mut Report, minutes: f64) {
    let secs = minutes * 60.0;
    let samples = signal::voice(secs, SAMPLE_RATE, 1);

    let build = median_secs(5, || Peaks::build(&samples, SAMPLE_RATE));
    report.measured(
        format!("Peak build ({minutes:.0} min take)"),
        "ms/min",
        Limit::AtMost(100.0),
        ms(build) / minutes,
    );

    let peaks = Peaks::build(&samples, SAMPLE_RATE);
    let frames = peaks.frames();

    // Zoom redraw: the editor asks for one pair per lane column. Measure the
    // views a user actually reaches: the whole take, a quarter, and a few
    // seconds. The slowest is the one that has to fit in a 16 ms frame.
    let views: [(&str, usize, usize); 3] = [
        ("whole take", 0, frames),
        ("quarter", frames / 4, frames / 2),
        (
            "10 s",
            frames / 2,
            (frames / 2 + 10 * SAMPLE_RATE as usize).min(frames),
        ),
    ];
    let worst = views
        .iter()
        .map(|(_, start, end)| median_secs(21, || peaks.columns(*start, *end, LANE_COLUMNS)))
        .fold(0.0_f64, f64::max);
    report.measured(
        format!("Zoom/scroll: columns() worst view ({minutes:.0} min)"),
        "ms",
        Limit::AtMost(16.0),
        ms(worst),
    );
    for (label, start, end) in views {
        let secs = median_secs(21, || peaks.columns(start, end, LANE_COLUMNS));
        report.measured(format!("  columns() {label}"), "ms", Limit::Info, ms(secs));
    }

    // Peaks memory, the part of the 250 MB budget this crate owns. The rest
    // (the source samples) is the application's choice and is not measurable here.
    let peak_bytes: usize = peaks
        .levels()
        .iter()
        .map(|level| (level.min().len() + level.max().len()) * std::mem::size_of::<f32>())
        .sum();
    report.measured(
        format!("Peak pyramid memory ({minutes:.0} min)"),
        "MB",
        Limit::Info,
        peak_bytes as f64 / 1_048_576.0,
    );
}

fn bench_noise_model(report: &mut Report) {
    let samples = signal::voice(REALTIME_SECS, SAMPLE_RATE, 2);
    let work = median_secs(3, || {
        aura_ai::registry().denoise(&samples, SAMPLE_RATE, -18.0)
    });
    report.measured(
        "Noise model (embedded RNNoise, 48 kHz mono)",
        "x realtime",
        Limit::AtLeast(10.0),
        realtime_factor(REALTIME_SECS, work),
    );
}

/// All seven cleanup passes on, at their defaults.
fn all_passes() -> CleanupSettings {
    CleanupSettings {
        high_pass_hz: Some(80.0),
        noise_removal: Some(aura_dsp::DEFAULT_NOISE_REDUCTION_DB),
        de_hum: Some(DeHumSettings::default()),
        de_ess: Some(DeEssSettings::default()),
        tone: Some(ToneSettings {
            warmth_db: 2.0,
            presence_db: 2.0,
            air_db: 1.0,
        }),
        leveler: Some(LevelerSettings::default()),
        loudness: Some(LoudnessTarget::Lufs16),
    }
}

fn bench_cleanup(report: &mut Report) {
    let preview = signal::voice(PREVIEW_SECS, SAMPLE_RATE, 3);

    let passes: [(&str, CleanupSettings); 7] = [
        (
            "high-pass",
            CleanupSettings {
                high_pass_hz: Some(80.0),
                ..CleanupSettings::default()
            },
        ),
        (
            "noise removal",
            CleanupSettings {
                noise_removal: Some(aura_dsp::DEFAULT_NOISE_REDUCTION_DB),
                ..CleanupSettings::default()
            },
        ),
        (
            "de-hum",
            CleanupSettings {
                de_hum: Some(DeHumSettings::default()),
                ..CleanupSettings::default()
            },
        ),
        (
            "de-ess",
            CleanupSettings {
                de_ess: Some(DeEssSettings::default()),
                ..CleanupSettings::default()
            },
        ),
        (
            "voice tone",
            CleanupSettings {
                tone: Some(ToneSettings {
                    warmth_db: 2.0,
                    presence_db: 2.0,
                    air_db: 1.0,
                }),
                ..CleanupSettings::default()
            },
        ),
        (
            "voice leveler",
            CleanupSettings {
                leveler: Some(LevelerSettings::default()),
                ..CleanupSettings::default()
            },
        ),
        (
            "loudness",
            CleanupSettings {
                loudness: Some(LoudnessTarget::Lufs16),
                ..CleanupSettings::default()
            },
        ),
    ];

    for (name, settings) in &passes {
        let work = median_secs(5, || {
            aura_dsp::apply_cleanup(&preview, SAMPLE_RATE, settings)
        });
        report.measured(
            format!("  cleanup pass: {name} (7 s sample)"),
            "ms",
            Limit::Info,
            ms(work),
        );
    }

    let all = all_passes();
    let work = median_secs(5, || aura_dsp::apply_cleanup(&preview, SAMPLE_RATE, &all));
    report.measured(
        "Cleanup preview: all seven passes, 7 s sample",
        "ms",
        Limit::AtMost(300.0),
        ms(work),
    );

    let scan = median_secs(5, || aura_dsp::analyze(&preview, SAMPLE_RATE));
    report.measured(
        "  Auto-detect scan (7 s sample)",
        "ms",
        Limit::Info,
        ms(scan),
    );
}

fn bench_export(report: &mut Report) -> Result<(), String> {
    let wav = Wav {
        sample_rate: SAMPLE_RATE,
        channels: 1,
        samples: signal::voice(REALTIME_SECS, SAMPLE_RATE, 4),
    };
    let dir = tempfile::tempdir().map_err(|e| format!("temp dir: {e}"))?;
    let cancel = AtomicBool::new(false);

    let cases: [(&str, ExportFormat, Limit); 3] = [
        (
            "Export WAV (32-bit float)",
            ExportFormat::Wav(WavFormat::F32),
            Limit::AtLeast(20.0),
        ),
        (
            "Export WAV (16-bit PCM)",
            ExportFormat::Wav(WavFormat::Pcm16),
            Limit::AtLeast(20.0),
        ),
        ("Export FLAC (16-bit)", ExportFormat::Flac, Limit::Info),
    ];

    for (index, (name, format, limit)) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("bench-{index}.out"));
        let mut failure = None;
        let work = median_secs(3, || {
            let result = aura_io::export(&path, &wav, format, &mut |_| {}, &cancel);
            if let Err(error) = result {
                failure = Some(error.to_string());
            }
        });
        if let Some(error) = failure {
            return Err(format!("{name}: {error}"));
        }
        report.measured(
            name,
            "x realtime",
            limit,
            realtime_factor(REALTIME_SECS, work),
        );
    }

    // Import: not budgeted, but the first thing a user waits on after Open.
    let wav_path = dir.path().join("import.wav");
    aura_io::write_wav(&wav_path, &wav, WavFormat::F32).map_err(|e| format!("write: {e}"))?;
    let read = median_secs(3, || aura_io::read_audio(&wav_path));
    report.measured(
        "  Import: read WAV (32-bit float)",
        "x realtime",
        Limit::Info,
        realtime_factor(REALTIME_SECS, read),
    );

    report.not_applicable(
        "Export MP3",
        "x realtime",
        Limit::AtLeast(5.0),
        "aura-io has no MP3 encoder yet",
    );
    Ok(())
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("aura-bench: {message}");
            return ExitCode::from(2);
        }
    };

    if let Some(path) = &options.write_wav {
        let wav = Wav {
            sample_rate: SAMPLE_RATE,
            channels: 1,
            samples: signal::voice(options.minutes * 60.0, SAMPLE_RATE, 1),
        };
        return match aura_io::write_wav(path, &wav, WavFormat::F32) {
            Ok(()) => {
                println!("wrote {:.0} min to {}", options.minutes, path.display());
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("aura-bench: {}: {error}", path.display());
                ExitCode::from(2)
            }
        };
    }

    if let Some(path) = &options.read_wav {
        return match aura_io::read_wav(path) {
            Ok(wav) => {
                println!(
                    "{}: {} Hz, {} ch, {} frames, {:.2} s",
                    path.display(),
                    wav.sample_rate,
                    wav.channels,
                    wav.frames(),
                    wav.duration_secs()
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                println!("{}: cannot read: {error}", path.display());
                ExitCode::FAILURE
            }
        };
    }

    if let Some(path) = options.cleanup_memory {
        let wav = Wav {
            sample_rate: SAMPLE_RATE,
            channels: 1,
            samples: signal::voice(options.minutes * 60.0, SAMPLE_RATE, 1),
        };
        let take_mb = (wav.samples.len() * std::mem::size_of::<f32>()) as f64 / 1_048_576.0;
        println!("take {take_mb:.0} MB ({:.0} min)", options.minutes);
        let started = Instant::now();
        let out_frames = match path {
            CleanupPath::Apply => {
                let rendered = aura_doc::cleanup_wav(&wav, all_passes());
                black_box(rendered.wav.frames())
            }
            CleanupPath::Render => {
                let mut project = aura_doc::Project::new(wav);
                project.set_cleanup(all_passes());
                black_box(project.render().frames())
            }
        };
        println!(
            "cleanup done: {out_frames} frames in {:.1} s",
            started.elapsed().as_secs_f64()
        );
        return ExitCode::SUCCESS;
    }

    if cfg!(debug_assertions) {
        eprintln!("warning: debug build, the numbers below are not meaningful; use --release\n");
    }

    let started = Instant::now();
    let mut report = Report { rows: Vec::new() };

    bench_peaks(&mut report, options.minutes);
    bench_noise_model(&mut report);
    bench_cleanup(&mut report);
    if let Err(message) = bench_export(&mut report) {
        eprintln!("aura-bench: {message}");
        return ExitCode::from(2);
    }

    report.not_applicable(
        "Click to sound",
        "ms",
        Limit::AtMost(50.0),
        "needs the audio device and window",
    );
    report.not_applicable("Record UI", "fps", Limit::AtLeast(30.0), "needs the window");
    report.not_applicable(
        "UI poll while a worker renders",
        "ms",
        Limit::AtMost(50.0),
        "covered by the aura-ui responsiveness test",
    );
    report.not_applicable(
        "Memory, 1 h take",
        "MB",
        Limit::AtMost(250.0),
        "whole-process figure; see Peak pyramid memory",
    );

    report.print();
    let elapsed: Duration = started.elapsed();
    let failures = report.failures();
    println!(
        "\n{failures} budget(s) failed, harness took {:.1} s",
        elapsed.as_secs_f64()
    );

    if options.check && failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
