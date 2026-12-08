//! CLN-17: a bounded scan that finds what is wrong with a take and proposes cleanup settings.
//!
//! # What it looks at
//!
//! Never the whole take (D3). A take of up to a minute is read in full as consecutive 5 s slices;
//! a longer one is read as 12 five-second slices spread evenly from the first frame to the last.
//! The first two seconds of the first slice also give the mains probe, as `resolve_hum_target`
//! does. Every slice is cut into 20 ms frames, and four band levels are kept per frame:
//!
//! * **full** — the signal above 200 Hz, whose quietest frames are the noise floor (hiss);
//! * **speech** — 200 Hz to 3.4 kHz, the reference the other bands are compared with;
//! * **rumble** — 15 to 45 Hz, below mains hum so a hum never counts as rumble;
//! * **sibilance** — 4.5 to 9 kHz, the band `de_ess` works on.
//!
//! Frames more than 15 dB above the noise floor are "active" (someone is talking). Rumble and
//! sibilance are judged against the speech band of active frames only, so a pause never dilutes
//! them. The function is pure: no threads, no randomness, the same input gives the same output
//! (D4).
//!
//! # Honesty
//!
//! [`Findings::scanned_secs`] says how much audio was read, so the UI can say `Scanned 12 spots
//! · 1 min of 38 min` instead of implying the whole take was checked. The thresholds are
//! starting points tuned on synthetic fixtures; real recordings are checked by hand.

use crate::biquad::Biquad;
use crate::deess::DeEssSettings;
use crate::dehum::{DeHumSettings, HumTarget};
use crate::loudness::{LoudnessTarget, measure_loudness};
use crate::tone::HIGH_PASS_CHOICES_HZ;
use crate::util::sanitize_sample;
use crate::{CleanupSettings, DEFAULT_LEVELER_AMOUNT, LevelerSettings};

/// How loud a finding is. Ordered, so the worst of several is `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Severity {
    #[default]
    None,
    Mild,
    Moderate,
    Strong,
}

/// What a finding is about. One per cleanup pass the scan can propose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindingKind {
    Hiss,
    Hum,
    Rumble,
    Sibilance,
    /// Quiet and loud phrases far apart: the leveler's job.
    Levels,
    /// The take is outside the broadcast range.
    Loudness,
}

/// Mains hum found at the take's start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HumFinding {
    /// `50.0` or `60.0`.
    pub hz: f32,
    /// How far the tone stands above its neighbours, in dB.
    pub level_db: f32,
}

/// One place worth a pin on the timeline (Slice 15).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    /// Middle of the slice the worst reading came from.
    pub secs: f32,
    pub kind: FindingKind,
    pub severity: Severity,
}

/// One scanned slice and the worst reading in it, for the issue band (Slice 15).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub start_secs: f32,
    pub end_secs: f32,
    /// The worst of hiss, rumble and sibilance in this slice, read against its own floor.
    pub severity: Severity,
}

/// What the scan found.
#[derive(Clone, Debug, PartialEq)]
pub struct Findings {
    pub hiss: Severity,
    /// 10th percentile of the above-200 Hz frame level, in dBFS (`-120` when silent).
    pub noise_floor_db: f32,
    pub hum: Option<HumFinding>,
    pub rumble: Severity,
    pub sibilance: Severity,
    /// 90th minus 25th percentile of the active frame level, in dB. Large means uneven phrases.
    pub level_spread_db: f32,
    pub loudness_lufs: Option<f32>,
    /// Seconds of audio actually read.
    pub scanned_secs: f32,
    /// How many slices were read.
    pub slices: usize,
    /// Length of the take, in seconds.
    pub take_secs: f32,
    /// The worst slice per kind, worst first.
    pub worst_spots: Vec<Spot>,
    /// Every scanned slice with its worst severity, in time order (at most 12).
    pub cells: Vec<Cell>,
}

/// Slice length and cap (D3): at most 12 × 5 s are ever read.
const SLICE_SECS: f64 = 5.0;
const MAX_SLICES: usize = 12;
const FRAME_SECS: f64 = 0.02;
const HUM_PROBE_SECS: f64 = 2.0;
const ACTIVE_ABOVE_FLOOR_DB: f32 = 15.0;
/// The spread above which the leveler is worth proposing.
const LEVELER_SPREAD_DB: f32 = 12.0;
/// The broadcast range outside which loudness is proposed.
const LOUDNESS_RANGE_LUFS: (f32, f32) = (-23.0, -14.0);

/// Noise floors above these are mild, moderate and strong hiss (dBFS).
const HISS_DB: [f32; 3] = [-60.0, -50.0, -42.0];
/// Rumble-to-speech ratios above these (dB).
const RUMBLE_DB: [f32; 3] = [-12.0, -8.0, -4.0];
/// Sibilance-to-speech ratios above these (dB).
const SIBILANCE_DB: [f32; 3] = [-16.0, -12.0, -8.0];
/// Level spreads above these (dB).
const SPREAD_DB: [f32; 3] = [12.0, 16.0, 20.0];

impl Findings {
    /// Nothing the scan would propose to fix (CLN-17 `Nothing to fix`).
    pub fn is_clean(&self) -> bool {
        suggest(self).is_empty()
    }

    /// The findings that have a fix, in the order the dock lists them.
    pub fn items(&self) -> Vec<(FindingKind, Severity)> {
        let mut items = Vec::new();
        if self.hiss > Severity::None {
            items.push((FindingKind::Hiss, self.hiss));
        }
        if let Some(hum) = self.hum {
            items.push((FindingKind::Hum, hum_severity(hum.level_db)));
        }
        if self.rumble > Severity::None {
            items.push((FindingKind::Rumble, self.rumble));
        }
        if self.sibilance > Severity::None {
            items.push((FindingKind::Sibilance, self.sibilance));
        }
        let levels = severity_above(self.level_spread_db, SPREAD_DB);
        if levels > Severity::None {
            items.push((FindingKind::Levels, levels));
        }
        if let Some(lufs) = self.loudness_lufs {
            let outside = if lufs < LOUDNESS_RANGE_LUFS.0 {
                LOUDNESS_RANGE_LUFS.0 - lufs
            } else if lufs > LOUDNESS_RANGE_LUFS.1 {
                lufs - LOUDNESS_RANGE_LUFS.1
            } else {
                0.0
            };
            if outside > 0.0 {
                items.push((
                    FindingKind::Loudness,
                    if outside < 3.0 {
                        Severity::Mild
                    } else if outside < 8.0 {
                        Severity::Moderate
                    } else {
                        Severity::Strong
                    },
                ));
            }
        }
        items
    }
}

fn hum_severity(level_db: f32) -> Severity {
    severity_above(level_db, [12.0, 24.0, 36.0])
}

fn severity_above(value: f32, thresholds: [f32; 3]) -> Severity {
    if value > thresholds[2] {
        Severity::Strong
    } else if value > thresholds[1] {
        Severity::Moderate
    } else if value > thresholds[0] {
        Severity::Mild
    } else {
        Severity::None
    }
}

/// One 20 ms frame's mean-square level in each band.
#[derive(Clone, Copy)]
struct Frame {
    slice: usize,
    full: f32,
    speech: f32,
    rumble: f32,
    sibilance: f32,
}

fn db(power: f32) -> f32 {
    10.0 * power.max(1e-12).log10()
}

/// The `p` percentile (`0..=1`) of `values`, which need not be sorted.
fn percentile(values: &[f32], p: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let index = ((sorted.len() - 1) as f32 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[index]
}

/// The `(start, end)` frames to read for a take of `len` frames.
fn slice_ranges(len: usize, sample_rate: u32) -> Vec<(usize, usize)> {
    let slice_len = ((f64::from(sample_rate) * SLICE_SECS) as usize).max(1);
    if len <= slice_len {
        return if len == 0 { Vec::new() } else { vec![(0, len)] };
    }
    let chunks = len.div_ceil(slice_len);
    if chunks <= MAX_SLICES {
        return (0..chunks)
            .map(|i| (i * slice_len, ((i + 1) * slice_len).min(len)))
            .collect();
    }
    let last_start = len - slice_len;
    (0..MAX_SLICES)
        .map(|i| {
            let start = last_start * i / (MAX_SLICES - 1);
            (start, start + slice_len)
        })
        .collect()
}

/// Cut one slice into frames, filtering it into the four bands.
fn slice_frames(samples: &[f32], sample_rate: u32, slice: usize, frames: &mut Vec<Frame>) {
    let rate = sample_rate as f32;
    let frame_len = ((f64::from(sample_rate) * FRAME_SECS) as usize).max(1);
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let top_hz = (0.45 * rate).min(9_000.0);
    let mut above_200 = Biquad::high_pass(rate, 200.0, q);
    let mut speech_low = Biquad::low_pass(rate, 3_400.0_f32.min(0.45 * rate), q);
    let mut rumble_high = Biquad::high_pass(rate, 15.0, q);
    let mut rumble_low = Biquad::low_pass(rate, 45.0, q);
    let has_sibilance = top_hz > 5_500.0;
    let mut sib_high = Biquad::high_pass(rate, 4_500.0, q);
    let mut sib_low = Biquad::low_pass(rate, top_hz, q);

    // Run a quarter second through first so the filters' start-up does not read as rumble.
    let prime = (sample_rate as usize / 4).min(samples.len());
    let mut run = |sample: f32, record: bool, acc: &mut [f64; 4]| {
        let x = sanitize_sample(sample);
        let hp = above_200.process(x);
        let speech = speech_low.process(hp);
        let rumble = rumble_low.process(rumble_high.process(x));
        let sib = if has_sibilance {
            sib_low.process(sib_high.process(x))
        } else {
            0.0
        };
        if record {
            acc[0] += f64::from(hp) * f64::from(hp);
            acc[1] += f64::from(speech) * f64::from(speech);
            acc[2] += f64::from(rumble) * f64::from(rumble);
            acc[3] += f64::from(sib) * f64::from(sib);
        }
    };
    let mut scratch = [0.0_f64; 4];
    for &sample in &samples[..prime] {
        run(sample, false, &mut scratch);
    }
    for chunk in samples.chunks_exact(frame_len) {
        let mut acc = [0.0_f64; 4];
        for &sample in chunk {
            run(sample, true, &mut acc);
        }
        let n = chunk.len() as f64;
        frames.push(Frame {
            slice,
            full: (acc[0] / n) as f32,
            speech: (acc[1] / n) as f32,
            rumble: (acc[2] / n) as f32,
            sibilance: (acc[3] / n) as f32,
        });
    }
}

/// Goertzel amplitude of a tone at `freq`, in linear full scale.
fn tone_amplitude(samples: &[f32], sample_rate: f32, freq: f32) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let omega = 2.0 * std::f64::consts::PI * f64::from(freq) / f64::from(sample_rate);
    let coeff = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0_f64, 0.0_f64);
    for &sample in samples {
        let s0 = f64::from(sanitize_sample(sample)) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
    2.0 * power.sqrt() / samples.len() as f64
}

/// Whether a steady 50 or 60 Hz tone stands well above its neighbours in `probe`.
fn find_hum(probe: &[f32], sample_rate: u32) -> Option<HumFinding> {
    let rate = sample_rate as f32;
    [50.0_f32, 60.0]
        .into_iter()
        .filter_map(|hz| {
            let peak = tone_amplitude(probe, rate, hz);
            let near = 0.5
                * (tone_amplitude(probe, rate, hz * 0.85) + tone_amplitude(probe, rate, hz * 1.15));
            let level_db = (20.0 * (peak / near.max(1e-9)).log10()) as f32;
            // Louder than -75 dBFS and 12 dB above the neighbours.
            (peak > 1.8e-4 && level_db > 12.0).then_some(HumFinding { hz, level_db })
        })
        .max_by(|a, b| a.level_db.total_cmp(&b.level_db))
}

/// The band readings of `frames`, judged against `floor_db`.
struct Readings {
    rumble: Severity,
    sibilance: Severity,
}

fn read_frames(frames: &[&Frame], floor_db: f32) -> Readings {
    let active: Vec<&&Frame> = frames
        .iter()
        .filter(|f| db(f.full) > floor_db + ACTIVE_ABOVE_FLOOR_DB)
        .collect();
    if active.is_empty() {
        return Readings {
            rumble: Severity::None,
            sibilance: Severity::None,
        };
    }
    let mean = |values: &mut dyn Iterator<Item = f32>| {
        let (sum, n) = values.fold((0.0_f64, 0usize), |(s, n), v| (s + f64::from(v), n + 1));
        if n == 0 { 0.0 } else { (sum / n as f64) as f32 }
    };
    let speech = mean(&mut active.iter().map(|f| f.speech));
    let rumble = mean(&mut frames.iter().map(|f| f.rumble));
    let sibilance = mean(&mut active.iter().map(|f| f.sibilance));
    Readings {
        rumble: severity_above(db(rumble) - db(speech), RUMBLE_DB),
        sibilance: severity_above(db(sibilance) - db(speech), SIBILANCE_DB),
    }
}

/// Scan `samples` (mono) and report what is wrong with them. Reads at most 12 five-second
/// slices, however long the take is.
pub fn analyze(samples: &[f32], sample_rate: u32) -> Findings {
    let take_secs = if sample_rate == 0 {
        0.0
    } else {
        samples.len() as f32 / sample_rate as f32
    };
    let ranges = if sample_rate == 0 {
        Vec::new()
    } else {
        slice_ranges(samples.len(), sample_rate)
    };
    let mut findings = Findings {
        hiss: Severity::None,
        noise_floor_db: -120.0,
        hum: None,
        rumble: Severity::None,
        sibilance: Severity::None,
        level_spread_db: 0.0,
        loudness_lufs: None,
        scanned_secs: 0.0,
        slices: ranges.len(),
        take_secs,
        worst_spots: Vec::new(),
        cells: Vec::new(),
    };
    if ranges.is_empty() {
        return findings;
    }

    let mut frames = Vec::new();
    let mut scanned = Vec::new();
    for (index, &(start, end)) in ranges.iter().enumerate() {
        slice_frames(&samples[start..end], sample_rate, index, &mut frames);
        scanned.extend_from_slice(&samples[start..end]);
    }
    findings.scanned_secs = scanned.len() as f32 / sample_rate as f32;
    findings.loudness_lufs =
        measure_loudness(&scanned, sample_rate).map(|m| m.integrated_lufs as f32);

    let probe_len = ((f64::from(sample_rate) * HUM_PROBE_SECS) as usize)
        .min(ranges[0].1 - ranges[0].0)
        .min(samples.len());
    findings.hum = find_hum(&samples[..probe_len], sample_rate);

    if frames.is_empty() {
        return findings;
    }
    let full_db: Vec<f32> = frames.iter().map(|f| db(f.full)).collect();
    let floor = percentile(&full_db, 0.10);
    findings.noise_floor_db = floor;
    findings.hiss = severity_above(floor, HISS_DB);

    let all: Vec<&Frame> = frames.iter().collect();
    let global = read_frames(&all, floor);
    findings.rumble = global.rumble;
    findings.sibilance = global.sibilance;

    let active_db: Vec<f32> = full_db
        .iter()
        .copied()
        .filter(|level| *level > floor + ACTIVE_ABOVE_FLOOR_DB)
        .collect();
    if active_db.len() >= 10 {
        findings.level_spread_db = percentile(&active_db, 0.90) - percentile(&active_db, 0.25);
    }

    // The worst slice per kind, from each slice's own floor and bands.
    let mut spots = Vec::new();
    let mut cell_severity = vec![Severity::None; ranges.len()];
    for kind in [
        FindingKind::Hiss,
        FindingKind::Rumble,
        FindingKind::Sibilance,
    ] {
        let mut worst: Option<Spot> = None;
        for (index, &(start, end)) in ranges.iter().enumerate() {
            let own: Vec<&Frame> = frames.iter().filter(|f| f.slice == index).collect();
            if own.is_empty() {
                continue;
            }
            let own_db: Vec<f32> = own.iter().map(|f| db(f.full)).collect();
            let local_floor = percentile(&own_db, 0.10);
            let severity = match kind {
                FindingKind::Hiss => severity_above(local_floor, HISS_DB),
                FindingKind::Rumble => read_frames(&own, local_floor).rumble,
                _ => read_frames(&own, local_floor).sibilance,
            };
            let secs = (start + end) as f32 * 0.5 / sample_rate as f32;
            cell_severity[index] = cell_severity[index].max(severity);
            if severity > Severity::None && worst.is_none_or(|w| severity > w.severity) {
                worst = Some(Spot {
                    secs,
                    kind,
                    severity,
                });
            }
        }
        spots.extend(worst);
    }
    spots.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.secs.total_cmp(&b.secs)));
    findings.worst_spots = spots;
    findings.cells = ranges
        .iter()
        .zip(cell_severity)
        .map(|(&(start, end), severity)| Cell {
            start_secs: start as f32 / sample_rate as f32,
            end_secs: end as f32 / sample_rate as f32,
            severity,
        })
        .collect();
    findings
}

/// Turn findings into settings (CLN-17): hiss → noise removal sized to its severity, hum →
/// de-hum at the found frequency, rumble → a high-pass sized to it, sibilance → de-ess, uneven
/// phrases → leveler, and loudness only for a take outside −23..−14 LUFS. Tone is never
/// proposed: it is taste, not repair.
pub fn suggest(findings: &Findings) -> CleanupSettings {
    let mut settings = CleanupSettings::default();
    for (kind, severity) in findings.items() {
        let step = match severity {
            Severity::None | Severity::Mild => 0,
            Severity::Moderate => 1,
            Severity::Strong => 2,
        };
        match kind {
            FindingKind::Hiss => settings.noise_removal = Some([-14.0, -20.0, -26.0][step]),
            FindingKind::Hum => {
                let hz = findings.hum.map_or(50.0, |hum| hum.hz);
                settings.de_hum = Some(DeHumSettings {
                    target: if hz > 55.0 {
                        HumTarget::Hz60
                    } else {
                        HumTarget::Hz50
                    },
                    ..DeHumSettings::default()
                });
            }
            FindingKind::Rumble => {
                settings.high_pass_hz = Some(f32::from(HIGH_PASS_CHOICES_HZ[step]));
            }
            FindingKind::Sibilance => {
                settings.de_ess = Some(DeEssSettings {
                    amount: [30.0, 45.0, 60.0][step],
                    ..DeEssSettings::default()
                });
            }
            FindingKind::Levels => {
                let extra = (findings.level_spread_db - LEVELER_SPREAD_DB).max(0.0) * 3.0;
                settings.leveler = Some(LevelerSettings {
                    amount: (DEFAULT_LEVELER_AMOUNT + extra).clamp(DEFAULT_LEVELER_AMOUNT, 70.0),
                });
            }
            FindingKind::Loudness => settings.loudness = Some(LoudnessTarget::Lufs16),
        }
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize_loudness;

    const RATE: u32 = 32_000;

    struct Rng(u32);
    impl Rng {
        /// Uniform in `-1..1`.
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as f32 / (1_u32 << 23) as f32 - 1.0
        }
    }

    /// Voiced phrases (0.7 s on, 0.5 s off) with harmonics up to 3 kHz, at `-18 LUFS` while on.
    fn speech(secs: f32) -> Vec<f32> {
        let n = (secs * RATE as f32) as usize;
        let mut out = vec![0.0_f32; n];
        for (i, sample) in out.iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            let phase = t % 1.2;
            if phase < 0.7 {
                let env = (std::f32::consts::PI * phase / 0.7).sin().powf(0.7);
                // A steady pitch: a swept `f0 * t` phase would drift the harmonics up the spectrum.
                let voiced: f32 = (1..=20)
                    .map(|k| (std::f32::consts::TAU * 140.0 * k as f32 * t).sin() / k as f32)
                    .sum();
                *sample = voiced * env * 0.25;
            }
        }
        let lufs = measure_loudness(&out, RATE).expect("loud").integrated_lufs;
        let gain = 10.0_f32.powf((-18.0 - lufs as f32) / 20.0);
        out.iter().map(|s| s * gain).collect()
    }

    fn add_hiss(samples: &mut [f32], rms_db: f32) {
        let amp = 10.0_f32.powf(rms_db / 20.0) * 3.0_f32.sqrt();
        let mut rng = Rng(7);
        for s in samples.iter_mut() {
            *s += rng.next() * amp;
        }
    }

    fn add_tone(samples: &mut [f32], hz: f32, amp: f32) {
        for (i, s) in samples.iter_mut().enumerate() {
            *s += amp * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin();
        }
    }

    /// A 5–8 kHz burst at the end of every phrase, `gain` times the noise's own level.
    fn add_sibilance(samples: &mut [f32], gain: f32) {
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let mut high = Biquad::high_pass(RATE as f32, 5_000.0, q);
        let mut low = Biquad::low_pass(RATE as f32, 8_500.0, q);
        let mut rng = Rng(99);
        for (i, s) in samples.iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            let band = low.process(high.process(rng.next()));
            if (t % 1.2) > 0.5 && (t % 1.2) < 0.7 {
                *s += band * gain;
            }
        }
    }

    fn clean() -> Vec<f32> {
        let mut s = speech(20.0);
        add_hiss(&mut s, -75.0);
        s
    }

    #[test]
    fn clean_fixture_has_no_findings() {
        // D2: nothing to fix, and nothing proposed.
        let findings = analyze(&clean(), RATE);
        assert_eq!(findings.hiss, Severity::None, "{findings:?}");
        assert!(findings.hum.is_none(), "{findings:?}");
        assert_eq!(findings.rumble, Severity::None, "{findings:?}");
        assert_eq!(findings.sibilance, Severity::None, "{findings:?}");
        assert!(findings.level_spread_db < LEVELER_SPREAD_DB, "{findings:?}");
        assert!(findings.is_clean(), "{findings:?}");
        assert!(findings.items().is_empty());
        assert!(findings.worst_spots.is_empty());
    }

    #[test]
    fn hiss_severity_tracks_snr() {
        let severity_at = |rms_db: f32| {
            let mut s = speech(20.0);
            add_hiss(&mut s, rms_db);
            analyze(&s, RATE).hiss
        };
        assert_eq!(severity_at(-70.0), Severity::None);
        assert_eq!(severity_at(-56.0), Severity::Mild);
        assert_eq!(severity_at(-46.0), Severity::Moderate);
        assert_eq!(severity_at(-36.0), Severity::Strong);
    }

    #[test]
    fn hum_found_at_50_and_60() {
        // D1.
        for hz in [50.0_f32, 60.0] {
            let mut s = speech(20.0);
            add_hiss(&mut s, -75.0);
            add_tone(&mut s, hz, 0.012);
            add_tone(&mut s, hz * 2.0, 0.006);
            let findings = analyze(&s, RATE);
            let hum = findings
                .hum
                .unwrap_or_else(|| panic!("no hum at {hz}: {findings:?}"));
            assert_eq!(hum.hz, hz);
            assert_eq!(findings.rumble, Severity::None, "hum is not rumble");
            let settings = suggest(&findings);
            assert_eq!(
                settings.de_hum.map(|h| h.target),
                Some(if hz > 55.0 {
                    HumTarget::Hz60
                } else {
                    HumTarget::Hz50
                })
            );
        }
    }

    #[test]
    fn rumble_found() {
        let mut s = speech(20.0);
        add_hiss(&mut s, -75.0);
        add_tone(&mut s, 30.0, 0.18);
        let findings = analyze(&s, RATE);
        assert!(findings.rumble >= Severity::Moderate, "{findings:?}");
        assert!(findings.hum.is_none(), "{findings:?}");
        assert!(suggest(&findings).high_pass_hz.is_some());
    }

    #[test]
    fn sibilance_found() {
        let mut s = speech(20.0);
        add_hiss(&mut s, -75.0);
        add_sibilance(&mut s, 0.5);
        let findings = analyze(&s, RATE);
        assert!(findings.sibilance >= Severity::Moderate, "{findings:?}");
        assert!(suggest(&findings).de_ess.is_some());
    }

    #[test]
    fn combined_fixture_finds_all_three() {
        let mut s = speech(20.0);
        add_hiss(&mut s, -48.0);
        add_tone(&mut s, 50.0, 0.012);
        add_tone(&mut s, 30.0, 0.18);
        let findings = analyze(&s, RATE);
        assert!(findings.hiss > Severity::None, "{findings:?}");
        assert!(findings.hum.is_some(), "{findings:?}");
        assert!(findings.rumble > Severity::None, "{findings:?}");
        let settings = suggest(&findings);
        assert!(settings.noise_removal.is_some());
        assert!(settings.de_hum.is_some());
        assert!(settings.high_pass_hz.is_some());
        assert!(findings.items().len() >= 3);
    }

    #[test]
    fn uneven_phrases_get_a_leveler() {
        let mut s = speech(24.0);
        // Every other phrase 18 dB quieter.
        for (i, sample) in s.iter_mut().enumerate() {
            if ((i as f32 / RATE as f32) / 1.2) as usize % 2 == 1 {
                *sample *= 0.125;
            }
        }
        add_hiss(&mut s, -80.0);
        let findings = analyze(&s, RATE);
        assert!(findings.level_spread_db > LEVELER_SPREAD_DB, "{findings:?}");
        let settings = suggest(&findings);
        let amount = settings.leveler.expect("leveler").amount;
        assert!((DEFAULT_LEVELER_AMOUNT..=70.0).contains(&amount));
    }

    #[test]
    fn analyze_is_deterministic() {
        // D4.
        let mut s = speech(20.0);
        add_hiss(&mut s, -50.0);
        add_tone(&mut s, 50.0, 0.01);
        assert_eq!(analyze(&s, RATE), analyze(&s, RATE));
    }

    #[test]
    fn analyze_cost_is_bounded_for_long_take() {
        // D3: an hour is read as twelve 5 s slices, so it takes about as long as a minute.
        let rate = 8_000_u32;
        let hour = rate as usize * 3_600;
        let mut s = vec![0.0_f32; hour];
        for (i, sample) in s.iter_mut().enumerate() {
            *sample = ((i as f32) * 0.05).sin() * 0.1;
        }
        let started = std::time::Instant::now();
        let findings = analyze(&s, rate);
        let took = started.elapsed();
        assert_eq!(findings.slices, MAX_SLICES);
        assert!((findings.scanned_secs - 60.0).abs() < 0.1, "{findings:?}");
        assert!((findings.take_secs - 3_600.0).abs() < 0.1);
        assert!(took.as_secs_f32() < 5.0, "took {took:?}");
    }

    #[test]
    fn short_takes_are_read_whole_and_long_ones_are_spread() {
        let ranges = slice_ranges(RATE as usize * 12, RATE);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges.last().map(|r| r.1), Some(RATE as usize * 12));
        let long = slice_ranges(RATE as usize * 600, RATE);
        assert_eq!(long.len(), MAX_SLICES);
        assert_eq!(long[0].0, 0);
        assert_eq!(long.last().map(|r| r.1), Some(RATE as usize * 600));
        assert!(slice_ranges(0, RATE).is_empty());
    }

    #[test]
    fn degenerate_input_is_clean_and_does_not_panic() {
        assert!(analyze(&[], RATE).is_clean());
        assert!(analyze(&[0.5], RATE).is_clean());
        assert!(analyze(&vec![0.0; RATE as usize * 3], RATE).is_clean());
        let nan = vec![f32::NAN; RATE as usize];
        assert!(analyze(&nan, RATE).worst_spots.is_empty());
        assert_eq!(analyze(&[0.1; 100], 0).slices, 0);
    }

    #[test]
    fn suggest_never_enables_tone() {
        let mut s = speech(20.0);
        add_hiss(&mut s, -40.0);
        add_tone(&mut s, 50.0, 0.02);
        add_tone(&mut s, 30.0, 0.3);
        add_sibilance(&mut s, 1.0);
        let settings = suggest(&analyze(&s, RATE));
        assert!(settings.tone.is_none());
        assert!(settings.noise_removal.is_some());
    }

    #[test]
    fn suggest_enables_loudness_only_outside_range() {
        let base = clean();
        assert!(
            suggest(&analyze(&base, RATE)).loudness.is_none(),
            "-18 LUFS is in range"
        );

        let quiet: Vec<f32> = base.iter().map(|s| s * 0.05).collect();
        assert!(
            suggest(&analyze(&quiet, RATE)).loudness.is_some(),
            "far too quiet"
        );

        let loud = normalize_loudness(&base, RATE, LoudnessTarget::Lufs14);
        let loud: Vec<f32> = loud.iter().map(|s| s * 1.2).collect();
        assert!(
            suggest(&analyze(&loud, RATE)).loudness.is_some(),
            "louder than -14"
        );
    }

    #[test]
    fn suggest_is_empty_for_clean() {
        assert!(suggest(&analyze(&clean(), RATE)).is_empty());
    }

    #[test]
    fn worst_spots_point_at_the_noisy_slice() {
        // Hiss only in seconds 10..15 of a 20 s take: the pin lands in that slice.
        let mut s = speech(20.0);
        let (from, to) = (RATE as usize * 10, RATE as usize * 15);
        let amp = 10.0_f32.powf(-40.0 / 20.0) * 3.0_f32.sqrt();
        let mut rng = Rng(5);
        for sample in &mut s[from..to] {
            *sample += rng.next() * amp;
        }
        let findings = analyze(&s, RATE);
        let spot = findings
            .worst_spots
            .iter()
            .find(|spot| spot.kind == FindingKind::Hiss)
            .copied()
            .unwrap_or_else(|| panic!("no hiss spot: {findings:?}"));
        assert!((10.0..15.0).contains(&spot.secs), "{spot:?}");
        assert!(spot.severity >= Severity::Moderate);
    }

    #[test]
    fn cells_cover_each_slice_and_flag_the_noisy_one() {
        let mut s = speech(20.0);
        let (from, to) = (RATE as usize * 10, RATE as usize * 15);
        let amp = 10.0_f32.powf(-40.0 / 20.0) * 3.0_f32.sqrt();
        let mut rng = Rng(5);
        for sample in &mut s[from..to] {
            *sample += rng.next() * amp;
        }
        let findings = analyze(&s, RATE);
        assert_eq!(findings.cells.len(), findings.slices);
        assert_eq!(findings.cells.len(), 4);
        for pair in findings.cells.windows(2) {
            assert!(pair[0].end_secs <= pair[1].start_secs + 1e-3, "time order");
        }
        let noisy = findings.cells[2];
        assert!((noisy.start_secs - 10.0).abs() < 0.01 && (noisy.end_secs - 15.0).abs() < 0.01);
        assert!(noisy.severity >= Severity::Moderate, "{noisy:?}");
        assert!(findings.cells[0].severity < noisy.severity);
    }

    #[test]
    fn degenerate_input_has_no_cells() {
        assert!(analyze(&[], RATE).cells.is_empty());
        assert!(analyze(&[0.1; 100], 0).cells.is_empty());
    }
}
