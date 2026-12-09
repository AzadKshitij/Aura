//! The live Cleanup audition (CLN-13, D-29).
//!
//! The Cleanup preview used to play one half of a 7 s sample and stop, and any change to the
//! draft dropped the audio, so every edit needed another press of Preview. [`LiveAudition`]
//! instead loops the chosen half until it is stopped, keeps its place when the user flips between
//! Original and Cleaned, and takes a freshly rendered buffer without stopping: the new audio is
//! crossfaded in at the playhead by [`aura_audio::Output::swap_buffer`].
//!
//! Nothing here uses Rune types; the pure helpers are unit tested without an audio device.

use std::sync::Arc;

use aura_audio::{Output, Player};
use aura_io::Wav;

/// Which segment of the audition buffer is monitored (CLN-15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupSide {
    Original,
    Cleaned,
    /// What the removing passes took out: `original − subtractive` (CLN-15).
    Removed,
}

impl CleanupSide {
    /// The monitor's segments, in the order the dock shows them.
    pub(crate) const ALL: [Self; 3] = [Self::Original, Self::Cleaned, Self::Removed];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Cleaned => "Cleaned",
            Self::Removed => "Removed",
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Original => 0,
            Self::Cleaned => 1,
            Self::Removed => 2,
        }
    }
}

/// The `start..end` frames of `side` in an audition buffer made of three `segment_frames`
/// segments: Original, Cleaned, then Removed (CLN-08, CLN-15).
pub(crate) fn side_range(side: CleanupSide, segment_frames: usize) -> (usize, usize) {
    let start = side.index() * segment_frames;
    (start, start + segment_frames)
}

/// How many segments an audition buffer holds.
pub(crate) const SEGMENTS: usize = CleanupSide::ALL.len();

/// The side `\` (Peek) moves the monitor to, and the side it returns to (CLN-16). A tap flips to
/// Original and a second tap goes back to the side that was playing. Peeking from Original has
/// nothing to flip to, so it is a no-op there. Pure so the flip is testable without Rune.
pub(crate) fn peek_toggle(
    current: CleanupSide,
    remembered: Option<CleanupSide>,
) -> (CleanupSide, Option<CleanupSide>) {
    match remembered {
        Some(previous) => (previous, None),
        None if current == CleanupSide::Original => (current, None),
        None => (CleanupSide::Original, Some(current)),
    }
}

/// Where `position` (a frame of the audition buffer, inside `from`'s half) lands in `to`'s half:
/// the same offset into the sample, clamped inside the half. A switch therefore never restarts
/// the sample or leaves a gap (S5).
pub(crate) fn retarget_position(
    position: usize,
    from: CleanupSide,
    to: CleanupSide,
    segment_frames: usize,
) -> usize {
    let (from_start, _) = side_range(from, segment_frames);
    let (to_start, _) = side_range(to, segment_frames);
    let offset = position
        .saturating_sub(from_start)
        .min(segment_frames.saturating_sub(1));
    to_start + offset
}

/// The window height at and above which pins carry names (CLN-22): the height at which the lane
/// still has room for a label row above the waveform.
pub(crate) const TALL_AT: f32 = 800.0;

/// The dock's height at the minimum window (640 pt tall) and at 800 pt, the two sizes the design
/// is drawn at; between them it grows in a straight line, and it holds at the ends (D-32).
pub(crate) const DOCK_H_AT_MIN: f32 = 152.0;
pub(crate) const DOCK_H_AT_800: f32 = 264.0;
/// The most the dock ever takes, in the tallest windows.
pub(crate) const DOCK_H_MAX: f32 = 280.0;
/// The dock height from which the Found list is a list of rows with a switch each; below it the
/// findings are one row of chips so the dock stays a strip.
pub(crate) const DOCK_ROWS_FROM: f32 = 240.0;

/// Side padding of the dock; it matches the timeline's.
pub(crate) const DOCK_PAD_X: f32 = 24.0;
/// Top and bottom padding of the dock.
pub(crate) const DOCK_PAD_Y: f32 = 12.0;

/// Width of one Start-from chip when the chips wrap in the middle column (label + padding).
const START_CHIP_W: f32 = 84.0;
/// Gap between wrapped chips.
const START_CHIP_GAP: f32 = 6.0;

/// Every size the Cleanup dock needs, derived from the window alone. Nothing is cached, so a
/// resize can lose nothing (R4, R5) and no tier is chosen by hand: the dock grows with the
/// window and changes form where the room says so, not at a named breakpoint (D-32).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DockLayout {
    /// The dock's height.
    pub(crate) height: f32,
    /// Found is a list of rows (tall docks); otherwise one row of chips.
    pub(crate) rows: bool,
    /// The window is tall enough for pins to carry names.
    pub(crate) tall: bool,
    /// Width inside the side padding.
    pub(crate) inner: f32,
    /// Gap between the dock's columns.
    pub(crate) gap: f32,
    /// Width of the Found column (rows form).
    pub(crate) found_w: f32,
    /// Width of the middle column (rows form).
    pub(crate) mid_w: f32,
    /// Width of the Monitor card.
    pub(crate) card_w: f32,
    /// Width of everything left of the card (strip form).
    pub(crate) zone_w: f32,
}

impl DockLayout {
    pub(crate) fn for_window(width: f32, height: f32) -> Self {
        let slope = (DOCK_H_AT_800 - DOCK_H_AT_MIN) / (TALL_AT - 640.0);
        let dock = (DOCK_H_AT_MIN + (height - 640.0) * slope).clamp(DOCK_H_AT_MIN, DOCK_H_MAX);
        let inner = (width - 2.0 * DOCK_PAD_X).max(0.0);
        let gap = (inner * 0.018).clamp(14.0, 22.0);
        let card_w = (inner * 0.22).clamp(232.0, 280.0);
        let found_w = (inner * 0.36).clamp(300.0, 450.0);
        Self {
            height: dock.round(),
            rows: dock >= DOCK_ROWS_FROM,
            tall: height >= TALL_AT,
            inner,
            gap,
            found_w,
            mid_w: (inner - found_w - card_w - 2.0 * gap).max(0.0),
            card_w,
            zone_w: (inner - card_w - gap).max(0.0),
        }
    }

    /// Whether `count` Start-from chips fit the middle column in at most two rows. When they do
    /// not, Start from is a menu.
    pub(crate) fn start_chips_wrap(&self, count: usize) -> bool {
        let per_row = count.div_ceil(2).max(1) as f32;
        self.mid_w >= per_row * START_CHIP_W + (per_row - 1.0) * START_CHIP_GAP
    }

    /// Height the Found rows may share: the dock's content less its header.
    pub(crate) fn found_rows_height(&self) -> f32 {
        (self.height - 2.0 * DOCK_PAD_Y - 1.0 - 32.0 - 6.0).max(0.0)
    }

    /// One Found row's height, and whether it has room for its second line.
    pub(crate) fn found_row(&self, count: usize) -> (f32, bool) {
        let each = self.found_rows_height() / count.max(1) as f32;
        let height = each.clamp(32.0, 44.0);
        (height, height >= 40.0)
    }
}

/// The follower values the Strength macro drives (CLN-14). Tone, high-pass and loudness are
/// taste and delivery, not repair, so Strength never touches them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StrengthValues {
    /// Noise removal in dB, `-30..=-6`; a larger magnitude removes more.
    pub(crate) noise_db: f32,
    /// De-hum amount, `0..=100`.
    pub(crate) hum_amount: f32,
    /// De-ess amount, `0..=100`.
    pub(crate) deess_amount: f32,
    /// Voice leveler amount, `0..=100`.
    pub(crate) leveler_amount: f32,
}

/// Where the macro sits when it equals the Podcast preset's repair values (CLN-14).
pub(crate) const STRENGTH_PODCAST: f32 = 0.6;

/// Piecewise-linear through `(0, at_zero)`, `(STRENGTH_PODCAST, at_preset)`, `(1, at_full)`.
fn anchored(strength: f32, at_zero: f32, at_preset: f32, at_full: f32) -> f32 {
    let strength = strength.clamp(0.0, 1.0);
    if strength <= STRENGTH_PODCAST {
        at_zero + (at_preset - at_zero) * (strength / STRENGTH_PODCAST)
    } else {
        at_preset
            + (at_full - at_preset) * ((strength - STRENGTH_PODCAST) / (1.0 - STRENGTH_PODCAST))
    }
}

/// The follower values for `strength` in `0.0..=1.0`. At [`STRENGTH_PODCAST`] they equal the
/// Podcast preset's repair values exactly (A4); the endpoints are the CLN-04..CLN-06 ranges.
pub(crate) fn values_for_strength(strength: f32) -> StrengthValues {
    use crate::edit::{
        CLEANUP_DEESS_DEFAULT_AMOUNT, CLEANUP_NOISE_DEFAULT_DB, CLEANUP_NOISE_MAX_DB,
        CLEANUP_NOISE_MIN_DB,
    };
    StrengthValues {
        noise_db: anchored(
            strength,
            CLEANUP_NOISE_MAX_DB,
            CLEANUP_NOISE_DEFAULT_DB,
            CLEANUP_NOISE_MIN_DB,
        ),
        hum_amount: anchored(strength, 0.0, 100.0, 100.0),
        deess_amount: anchored(strength, 0.0, CLEANUP_DEESS_DEFAULT_AMOUNT, 70.0),
        leveler_amount: anchored(strength, 0.0, aura_dsp::DEFAULT_LEVELER_AMOUNT, 80.0),
    }
}

/// The strength whose noise amount is `noise_db`. Noise is strictly monotonic over the whole
/// range, so it identifies the strength; it also places the knob when the draft reads `Custom`.
pub(crate) fn strength_from_noise(noise_db: f32) -> f32 {
    use crate::edit::{CLEANUP_NOISE_DEFAULT_DB, CLEANUP_NOISE_MAX_DB, CLEANUP_NOISE_MIN_DB};
    let noise = noise_db.clamp(CLEANUP_NOISE_MIN_DB, CLEANUP_NOISE_MAX_DB);
    let strength = if noise >= CLEANUP_NOISE_DEFAULT_DB {
        (CLEANUP_NOISE_MAX_DB - noise) / (CLEANUP_NOISE_MAX_DB - CLEANUP_NOISE_DEFAULT_DB)
            * STRENGTH_PODCAST
    } else {
        STRENGTH_PODCAST
            + (CLEANUP_NOISE_DEFAULT_DB - noise) / (CLEANUP_NOISE_DEFAULT_DB - CLEANUP_NOISE_MIN_DB)
                * (1.0 - STRENGTH_PODCAST)
    };
    strength.clamp(0.0, 1.0)
}

/// The strength that produces `values`, or `None` when they were edited by hand and no single
/// strength reproduces them (the control then reads `Custom`, CLN-14).
pub(crate) fn strength_for_values(values: StrengthValues) -> Option<f32> {
    let strength = strength_from_noise(values.noise_db);
    let expected = values_for_strength(strength);
    let close = |a: f32, b: f32| (a - b).abs() < 0.5;
    (close(values.noise_db, expected.noise_db)
        && close(values.hum_amount, expected.hum_amount)
        && close(values.deess_amount, expected.deess_amount)
        && close(values.leveler_amount, expected.leveler_amount))
    .then_some(strength.clamp(0.0, 1.0))
}

/// Above this strength the extra repair passes (de-hum, de-ess) switch on. At and below it they
/// stay off, so 60% is exactly the Podcast preset's repair set; the half-percent keeps a
/// slider's whole-percent steps on the right side of the line.
const EXTRA_REPAIR_ABOVE: f32 = STRENGTH_PODCAST + 0.005;

/// What the Strength control reads for a draft (CLN-14).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StrengthReadout {
    /// No repair pass is on.
    Off,
    /// The repair passes match this strength exactly.
    At(f32),
    /// A hand edit in Fine-tune moved a follower off the macro.
    Custom,
}

/// Drive the repair passes from one strength (CLN-14). `0` turns them all off; anything above
/// switches noise removal and the leveler on and sets every follower. High-pass, tone and
/// loudness are never touched.
pub(crate) fn apply_strength(draft: &mut crate::edit::CleanupDraft, strength: f32) {
    let strength = strength.clamp(0.0, 1.0);
    let on = strength > 0.0;
    let extra = strength > EXTRA_REPAIR_ABOVE;
    draft.noise_on = on;
    draft.leveler_on = on;
    draft.hum_on = extra;
    draft.deess_on = extra;
    if on {
        let values = values_for_strength(strength);
        draft.noise_db = values.noise_db;
        draft.hum_amount = values.hum_amount;
        draft.deess_amount = values.deess_amount;
        draft.leveler_amount = values.leveler_amount;
    }
}

/// The Strength control's reading of `draft`.
pub(crate) fn strength_readout(draft: &crate::edit::CleanupDraft) -> StrengthReadout {
    if !(draft.noise_on || draft.hum_on || draft.deess_on || draft.leveler_on) {
        return StrengthReadout::Off;
    }
    let found = strength_for_values(StrengthValues {
        noise_db: draft.noise_db,
        hum_amount: draft.hum_amount,
        deess_amount: draft.deess_amount,
        leveler_amount: draft.leveler_amount,
    });
    let extra = |strength: f32| strength > EXTRA_REPAIR_ABOVE;
    match found {
        Some(strength)
            if draft.noise_on
                && draft.leveler_on
                && draft.hum_on == extra(strength)
                && draft.deess_on == extra(strength) =>
        {
            StrengthReadout::At(strength)
        }
        _ => StrengthReadout::Custom,
    }
}

/// Where the Strength knob sits: the readout's strength, or the nearest one when the draft
/// reads `Custom`.
pub(crate) fn strength_knob(draft: &crate::edit::CleanupDraft) -> f32 {
    match strength_readout(draft) {
        StrengthReadout::Off => 0.0,
        StrengthReadout::At(strength) => strength,
        StrengthReadout::Custom => strength_from_noise(draft.noise_db),
    }
}

/// Where the draft starts from (CLN-18): the scan's proposal, one of the voice presets, or
/// nothing at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartFrom {
    Suggested,
    Preset(crate::edit::CleanupPreset),
    Nothing,
}

impl StartFrom {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Suggested => "Suggested",
            Self::Preset(preset) => preset.label(),
            Self::Nothing => "Nothing",
        }
    }
}

/// The Start from choices in order: `Suggested` first when the scan found something to propose,
/// then the voice presets, then `Nothing` (CLN-18).
pub(crate) fn start_options(has_suggestion: bool) -> Vec<StartFrom> {
    let mut options = Vec::with_capacity(6);
    if has_suggestion {
        options.push(StartFrom::Suggested);
    }
    options.extend(crate::edit::CleanupPreset::ALL.map(StartFrom::Preset));
    options.push(StartFrom::Nothing);
    options
}

/// The cleanup pass a finding turns on (CLN-19).
pub(crate) fn found_pass(kind: aura_dsp::FindingKind) -> crate::edit::CleanupPass {
    use crate::edit::CleanupPass;
    use aura_dsp::FindingKind;
    match kind {
        FindingKind::Hiss => CleanupPass::Noise,
        FindingKind::Hum => CleanupPass::Hum,
        FindingKind::Rumble => CleanupPass::HighPass,
        FindingKind::Sibilance => CleanupPass::DeEss,
        FindingKind::Levels => CleanupPass::Leveler,
        FindingKind::Loudness => CleanupPass::Loudness,
    }
}

/// A finding's chip label. Short, so six of them fit one row at the minimum width.
pub(crate) fn found_label(kind: aura_dsp::FindingKind) -> &'static str {
    use aura_dsp::FindingKind;
    match kind {
        FindingKind::Hiss => "Hiss",
        FindingKind::Hum => "Hum",
        FindingKind::Rumble => "Rumble",
        FindingKind::Sibilance => "Sibilance",
        FindingKind::Levels => "Levels",
        FindingKind::Loudness => "Loudness",
    }
}

/// `20 s`, `1 min`, `38 min`, `1 h 5 min`: coarse on purpose, it is a coverage readout.
pub(crate) fn human_duration(secs: f32) -> String {
    let secs = secs.max(0.0).round() as u32;
    if secs < 60 {
        return format!("{secs} s");
    }
    let minutes = (secs + 30) / 60;
    if minutes < 60 {
        format!("{minutes} min")
    } else if minutes.is_multiple_of(60) {
        format!("{} h", minutes / 60)
    } else {
        format!("{} h {} min", minutes / 60, minutes % 60)
    }
}

/// The honest coverage line (D5): how much of the take the scan read.
pub(crate) fn coverage_caption(findings: &aura_dsp::Findings) -> String {
    format!(
        "Scanned {} {} · {} of {}",
        findings.slices,
        if findings.slices == 1 {
            "spot"
        } else {
            "spots"
        },
        human_duration(findings.scanned_secs),
        human_duration(findings.take_secs)
    )
}

/// The dock's one-line summary of a finished scan.
pub(crate) fn found_summary(findings: &aura_dsp::Findings) -> String {
    match findings.items().len() {
        0 => "Nothing to fix".to_owned(),
        1 => "Found 1 thing".to_owned(),
        count => format!("Found {count} things"),
    }
}

/// A number with a typographic minus: `-18` reads `−18`.
fn signed(value: f32, decimals: usize) -> String {
    let text = format!("{:.decimals$}", value.abs());
    if value < 0.0 && text.chars().any(|c| c != '0' && c != '.') {
        format!("\u{2212}{text}")
    } else {
        text
    }
}

/// The Found row's name for a finding: what is wrong, in the user's words (CLN-19).
pub(crate) fn found_title(findings: &aura_dsp::Findings, kind: aura_dsp::FindingKind) -> String {
    use aura_dsp::FindingKind;
    match kind {
        FindingKind::Hiss => "Background hiss".to_owned(),
        FindingKind::Hum => match findings.hum {
            Some(hum) => format!("{:.0} Hz hum", hum.hz),
            None => "Hum".to_owned(),
        },
        FindingKind::Rumble => "Low rumble".to_owned(),
        FindingKind::Sibilance => "Harsh S".to_owned(),
        FindingKind::Levels => "Uneven level".to_owned(),
        FindingKind::Loudness => "Loudness".to_owned(),
    }
}

/// The Found row's second line: what its pass will do with the draft as it stands.
pub(crate) fn found_detail(
    draft: &crate::edit::CleanupDraft,
    kind: aura_dsp::FindingKind,
) -> String {
    use aura_dsp::FindingKind;
    match kind {
        FindingKind::Hiss => format!("Noise removal {} dB", signed(draft.noise_db, 0)),
        FindingKind::Hum => format!("De-hum \u{b7} {} harmonics", draft.hum_harmonics),
        FindingKind::Rumble => format!("High-pass {:.0} Hz", draft.high_pass_hz),
        FindingKind::Sibilance => format!("De-ess {:.0}%", draft.deess_amount),
        FindingKind::Levels => format!("Leveler {:.0}%", draft.leveler_amount),
        FindingKind::Loudness => format!(
            "Target {} LUFS",
            signed(draft.loudness_target.lufs() as f32, 0)
        ),
    }
}

/// What the scan measured for a finding, on the row's right: a reading, never a promise of how
/// much the fix will remove.
pub(crate) fn found_measure(
    findings: &aura_dsp::Findings,
    kind: aura_dsp::FindingKind,
    severity: aura_dsp::Severity,
) -> String {
    use aura_dsp::FindingKind;
    match kind {
        FindingKind::Hiss => format!("{} dBFS", signed(findings.noise_floor_db, 0)),
        FindingKind::Hum => match findings.hum {
            Some(hum) => format!("{:.0} dB", hum.level_db),
            None => String::new(),
        },
        FindingKind::Levels => format!("{:.0} dB", findings.level_spread_db),
        FindingKind::Loudness => match findings.loudness_lufs {
            Some(lufs) => format!("{} LUFS", signed(lufs, 1)),
            None => String::new(),
        },
        FindingKind::Rumble | FindingKind::Sibilance => severity_word(severity).to_owned(),
    }
}

/// `Mild`, `Moderate` or `Strong`.
pub(crate) fn severity_word(severity: aura_dsp::Severity) -> &'static str {
    use aura_dsp::Severity;
    match severity {
        Severity::None => "None",
        Severity::Mild => "Mild",
        Severity::Moderate => "Moderate",
        Severity::Strong => "Strong",
    }
}

/// How full a finding's severity bar is: a third, two thirds, all of it.
pub(crate) fn severity_fill(severity: aura_dsp::Severity) -> f32 {
    use aura_dsp::Severity;
    match severity {
        Severity::None => 0.0,
        Severity::Mild => 1.0 / 3.0,
        Severity::Moderate => 2.0 / 3.0,
        Severity::Strong => 1.0,
    }
}

/// Most pins the lane ever shows (CLN-22).
pub(crate) const PIN_MAX: usize = 4;
/// Pins closer than this many points merge into one `+N` dot.
pub(crate) const PIN_MERGE_PX: f32 = 24.0;
/// Room a labelled pin needs to its right.
pub(crate) const PIN_LABEL_PX: f32 = 84.0;
/// Below this lane width every pin is a dot.
pub(crate) const PIN_DOTS_BELOW: f32 = 700.0;

/// The pins worth drawing: the scan's worst spots, at most [`PIN_MAX`]. Every spot kind has a
/// pass that fixes it, so a pin always leads to something; plosives have no fix and no spot.
pub(crate) fn pin_spots(findings: &aura_dsp::Findings) -> Vec<aura_dsp::Spot> {
    findings.worst_spots.iter().copied().take(PIN_MAX).collect()
}

/// Whether pins draw as dots: a short window, an open Fine-tune sheet or a narrow lane (§4.3).
pub(crate) fn pins_are_dots(tall: bool, fine_open: bool, lane_width: f32) -> bool {
    !tall || fine_open || lane_width < PIN_DOTS_BELOW
}

/// One pin on the lane: a single spot, or several merged into a `+N` dot.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PinCluster {
    pub(crate) x: f32,
    pub(crate) spots: Vec<aura_dsp::Spot>,
    /// A single spot with room for its name beside it.
    pub(crate) labelled: bool,
}

/// Place `spots` across a lane `width` points wide showing `view_start..view_end` seconds. Spots
/// outside the view are dropped; spots within [`PIN_MERGE_PX`] of the previous one merge.
pub(crate) fn layout_pins(
    spots: &[aura_dsp::Spot],
    view_start: f64,
    view_end: f64,
    width: f32,
    dots: bool,
) -> Vec<PinCluster> {
    let span = view_end - view_start;
    if !(span > 0.0 && width.is_finite() && width > 0.0) {
        return Vec::new();
    }
    let mut placed: Vec<(f32, aura_dsp::Spot)> = spots
        .iter()
        .filter(|spot| {
            let secs = f64::from(spot.secs);
            secs >= view_start && secs <= view_end
        })
        .map(|spot| {
            let fraction = (f64::from(spot.secs) - view_start) / span;
            (fraction as f32 * width, *spot)
        })
        .collect();
    placed.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut clusters: Vec<PinCluster> = Vec::new();
    let mut last_x = f32::NEG_INFINITY;
    for (x, spot) in placed {
        match clusters.last_mut() {
            Some(cluster) if x - last_x < PIN_MERGE_PX => {
                cluster.spots.push(spot);
                let count = cluster.spots.len() as f32;
                cluster.x += (x - cluster.x) / count;
            }
            _ => clusters.push(PinCluster {
                x,
                spots: vec![spot],
                labelled: false,
            }),
        }
        last_x = x;
    }
    if !dots {
        let xs: Vec<f32> = clusters.iter().map(|cluster| cluster.x).collect();
        for (index, cluster) in clusters.iter_mut().enumerate() {
            let room = xs
                .get(index + 1)
                .map_or(width - cluster.x, |next| next - cluster.x);
            cluster.labelled = cluster.spots.len() == 1 && room >= PIN_LABEL_PX;
        }
    }
    clusters
}

/// How a band cell is tinted: only the theme's two tints, never a new colour (CLN-22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BandTint {
    Warning,
    Error,
}

/// The tint for a severity; a clean slice has none.
pub(crate) fn band_tint(severity: aura_dsp::Severity) -> Option<BandTint> {
    match severity {
        aura_dsp::Severity::None => None,
        aura_dsp::Severity::Mild | aura_dsp::Severity::Moderate => Some(BandTint::Warning),
        aura_dsp::Severity::Strong => Some(BandTint::Error),
    }
}

/// One issue-band cell in lane points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BandCell {
    pub(crate) x0: f32,
    pub(crate) x1: f32,
    pub(crate) tint: BandTint,
}

/// The tinted cells of the issue band for the visible window; clean slices draw nothing.
pub(crate) fn band_cells(
    findings: &aura_dsp::Findings,
    view_start: f64,
    view_end: f64,
    width: f32,
) -> Vec<BandCell> {
    let span = view_end - view_start;
    if !(span > 0.0 && width.is_finite() && width > 0.0) {
        return Vec::new();
    }
    let to_x = |secs: f32| (((f64::from(secs) - view_start) / span).clamp(0.0, 1.0) as f32) * width;
    findings
        .cells
        .iter()
        .filter_map(|cell| {
            let tint = band_tint(cell.severity)?;
            let (x0, x1) = (to_x(cell.start_secs), to_x(cell.end_secs));
            (x1 - x0 >= 1.0).then_some(BandCell { x0, x1, tint })
        })
        .collect()
}

/// The sample window a pin moves to: [`crate::edit::CLEANUP_SAMPLE_SECS`] centred on `secs`,
/// held inside the take (shifted rather than shortened near either end).
pub(crate) fn window_around(
    secs: f32,
    total_frames: usize,
    sample_rate: u32,
    sample_secs: f64,
) -> Option<(usize, usize)> {
    if total_frames == 0 || sample_rate == 0 || !secs.is_finite() {
        return None;
    }
    let rate = f64::from(sample_rate);
    let length = ((sample_secs * rate).round().max(1.0) as usize).min(total_frames);
    let centre = (f64::from(secs.max(0.0)) * rate).round() as usize;
    let start = centre.saturating_sub(length / 2).min(total_frames - length);
    Some((start, start + length))
}

/// The dedicated output that loops the audition buffer, so the main transport and playhead stay
/// untouched (CLN-08).
pub(crate) struct LiveAudition {
    output: Output,
    segment_frames: usize,
    side: CleanupSide,
    playing: bool,
}

impl LiveAudition {
    pub(crate) fn new(audition: Arc<Wav>, segment_frames: usize) -> Result<Self, String> {
        let output =
            Output::new(Player::from_buffer(audition)).map_err(|error| error.to_string())?;
        Ok(Self {
            output,
            segment_frames,
            side: CleanupSide::Cleaned,
            playing: false,
        })
    }

    pub(crate) fn set_monitor_muted(&self, muted: bool) {
        self.output.set_monitor_muted(muted);
    }

    /// Start looping `side` from its start, or keep looping from the current place when it is
    /// already playing.
    pub(crate) fn play(&mut self, side: CleanupSide) {
        if self.playing {
            self.set_side(side);
            return;
        }
        let (start, end) = side_range(side, self.segment_frames);
        self.side = side;
        self.output.set_stop_at(None);
        self.output.retarget((start, end), start);
        self.output.play();
        self.playing = true;
    }

    /// Flip the monitored half, keeping the position inside the sample. A paused audition only
    /// remembers the side.
    pub(crate) fn set_side(&mut self, side: CleanupSide) {
        if side == self.side {
            return;
        }
        if self.playing {
            let position = retarget_position(
                self.output.position_frames(),
                self.side,
                side,
                self.segment_frames,
            );
            let (start, end) = side_range(side, self.segment_frames);
            self.output.retarget((start, end), position);
        }
        self.side = side;
    }

    /// Take a freshly rendered buffer without stopping. The new audio crossfades in at the
    /// playhead; the position inside the sample and the play state are kept (D-29). If the
    /// sample length changed, the playhead is re-placed at the same offset afterwards, which is
    /// a plain jump; the sample window is fixed while the sheet is open, so this is not reached
    /// today.
    pub(crate) fn install(&mut self, buffer: Arc<Wav>, segment_frames: usize) {
        let (old_start, _) = side_range(self.side, self.segment_frames);
        let offset = self.output.position_frames().saturating_sub(old_start);
        self.output.swap_buffer(buffer);
        if segment_frames != self.segment_frames {
            self.segment_frames = segment_frames;
            let (start, end) = side_range(self.side, segment_frames);
            self.output.retarget(
                (start, end),
                start + offset.min(segment_frames.saturating_sub(1)),
            );
        }
    }

    pub(crate) fn pause(&mut self) {
        self.output.pause();
        self.output.set_loop_range(None);
        self.playing = false;
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.playing
    }

    /// Notice a device that stopped on its own; returns whether anything changed. The loop never
    /// ends by itself, so this only reports an output that went away.
    pub(crate) fn poll(&mut self) -> bool {
        if self.playing && !self.output.is_playing() {
            self.playing = false;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_dsp::{Cell, FindingKind, Findings, Severity, Spot, analyze};

    fn spot(secs: f32, kind: FindingKind, severity: Severity) -> Spot {
        Spot {
            secs,
            kind,
            severity,
        }
    }

    fn empty_findings() -> Findings {
        analyze(&[], 48_000)
    }

    #[test]
    fn pins_limited_to_four() {
        let mut findings = empty_findings();
        findings.worst_spots = (0..7)
            .map(|index| spot(index as f32 * 5.0, FindingKind::Hiss, Severity::Mild))
            .collect();
        let pins = pin_spots(&findings);
        assert_eq!(pins.len(), PIN_MAX);
        assert_eq!(pins[0].secs, 0.0, "the scan's order (worst first) is kept");
    }

    #[test]
    fn no_pin_without_a_fixing_pass() {
        // Plosives and other unfixable things never become spots; every pin kind maps to a pass.
        let mut findings = empty_findings();
        findings.worst_spots = vec![
            spot(1.0, FindingKind::Hiss, Severity::Strong),
            spot(9.0, FindingKind::Sibilance, Severity::Mild),
            spot(20.0, FindingKind::Rumble, Severity::Mild),
        ];
        for pin in pin_spots(&findings) {
            let _ = found_pass(pin.kind);
        }
    }

    #[test]
    fn pins_collapse_to_dots_when_narrow() {
        let wide_tall = DockLayout::for_window(1_440.0, 900.0).tall;
        let wide_short = DockLayout::for_window(1_280.0, 720.0).tall;
        assert!(
            !pins_are_dots(wide_tall, false, 1_400.0),
            "labels when roomy"
        );
        assert!(
            pins_are_dots(wide_short, false, 1_400.0),
            "short is dots (§4.3)"
        );
        assert!(
            pins_are_dots(wide_tall, true, 1_000.0),
            "Fine-tune open is dots"
        );
        assert!(
            pins_are_dots(wide_tall, false, 699.0),
            "a narrow lane is dots"
        );
        assert!(!pins_are_dots(wide_tall, false, 700.0));

        let spots = [spot(50.0, FindingKind::Hiss, Severity::Mild)];
        let labelled = layout_pins(&spots, 0.0, 100.0, 1_000.0, false);
        assert!(labelled[0].labelled);
        let dotted = layout_pins(&spots, 0.0, 100.0, 1_000.0, true);
        assert!(!dotted[0].labelled);
    }

    #[test]
    fn nearby_pins_merge() {
        let spots = [
            spot(10.0, FindingKind::Hiss, Severity::Mild),
            spot(10.5, FindingKind::Sibilance, Severity::Mild),
            spot(60.0, FindingKind::Rumble, Severity::Mild),
        ];
        // 10 px per second: the first two are 5 px apart, the third far away.
        let clusters = layout_pins(&spots, 0.0, 100.0, 1_000.0, false);
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].spots.len(), 2);
        assert!(!clusters[0].labelled, "a merged dot carries no label");
        assert!((clusters[0].x - 102.5).abs() < 0.01);
        assert!(clusters[1].labelled);
    }

    #[test]
    fn crowded_pins_lose_their_labels() {
        // 40 px apart: no merge, but not enough room for a name beside the first.
        let spots = [
            spot(10.0, FindingKind::Hiss, Severity::Mild),
            spot(14.0, FindingKind::Rumble, Severity::Mild),
        ];
        let clusters = layout_pins(&spots, 0.0, 100.0, 1_000.0, false);
        assert_eq!(clusters.len(), 2);
        assert!(!clusters[0].labelled);
        assert!(clusters[1].labelled);
    }

    #[test]
    fn pins_outside_the_view_are_dropped() {
        let spots = [
            spot(5.0, FindingKind::Hiss, Severity::Mild),
            spot(50.0, FindingKind::Hiss, Severity::Mild),
        ];
        let clusters = layout_pins(&spots, 40.0, 60.0, 800.0, true);
        assert_eq!(clusters.len(), 1);
        assert!((clusters[0].x - 400.0).abs() < 0.01);
        assert!(layout_pins(&spots, 10.0, 10.0, 800.0, true).is_empty());
    }

    #[test]
    fn band_cells_use_theme_tints_only() {
        assert_eq!(band_tint(Severity::None), None);
        assert_eq!(band_tint(Severity::Mild), Some(BandTint::Warning));
        assert_eq!(band_tint(Severity::Moderate), Some(BandTint::Warning));
        assert_eq!(band_tint(Severity::Strong), Some(BandTint::Error));

        let mut findings = empty_findings();
        findings.cells = vec![
            Cell {
                start_secs: 0.0,
                end_secs: 5.0,
                severity: Severity::None,
            },
            Cell {
                start_secs: 5.0,
                end_secs: 10.0,
                severity: Severity::Strong,
            },
            Cell {
                start_secs: 10.0,
                end_secs: 15.0,
                severity: Severity::Mild,
            },
        ];
        let cells = band_cells(&findings, 0.0, 15.0, 300.0);
        assert_eq!(cells.len(), 2, "a clean slice draws nothing");
        assert_eq!(
            (cells[0].x0, cells[0].x1, cells[0].tint),
            (100.0, 200.0, BandTint::Error)
        );
        assert_eq!(cells[1].tint, BandTint::Warning);

        // Zoomed in on 5..10 s, only that cell remains and it fills the lane.
        let zoomed = band_cells(&findings, 5.0, 10.0, 500.0);
        assert_eq!(zoomed.len(), 1);
        assert_eq!((zoomed[0].x0, zoomed[0].x1), (0.0, 500.0));
    }

    #[test]
    fn window_around_a_pin_is_centred_and_held_inside_the_take() {
        let rate = 1_000;
        let total = 60_000;
        assert_eq!(
            window_around(30.0, total, rate, 7.0),
            Some((26_500, 33_500))
        );
        assert_eq!(
            window_around(1.0, total, rate, 7.0),
            Some((0, 7_000)),
            "shifted at the start"
        );
        assert_eq!(
            window_around(59.0, total, rate, 7.0),
            Some((53_000, 60_000)),
            "shifted at the end"
        );
        assert_eq!(
            window_around(2.0, 3_000, rate, 7.0),
            Some((0, 3_000)),
            "a short take"
        );
        assert_eq!(window_around(1.0, 0, rate, 7.0), None);
        assert_eq!(window_around(f32::NAN, total, rate, 7.0), None);
    }

    #[test]
    fn dock_height_grows_with_the_window_and_holds_at_both_ends() {
        // D-32: 152 at the minimum, 264 at 800, a straight line between, 280 at the most.
        let h = |height: f32| DockLayout::for_window(1_280.0, height).height;
        assert_eq!(h(640.0), 152.0);
        assert_eq!(h(500.0), 152.0, "never below the strip");
        assert_eq!(h(800.0), 264.0);
        assert_eq!(h(1_200.0), 280.0, "never above the cap");
        let mut last = 0.0;
        for height in (640..=900).step_by(10) {
            let now = h(height as f32);
            assert!(now >= last, "{height}: {now} < {last}");
            last = now;
        }
        assert_eq!(h(720.0), 208.0);
    }

    #[test]
    fn found_is_rows_only_when_the_dock_is_tall_enough() {
        assert!(!DockLayout::for_window(1_024.0, 640.0).rows);
        assert!(!DockLayout::for_window(1_280.0, 720.0).rows);
        assert!(DockLayout::for_window(1_280.0, 800.0).rows);
        assert!(DockLayout::for_window(1_024.0, 800.0).rows);
        assert!(DockLayout::for_window(1_440.0, 900.0).rows);
    }

    #[test]
    fn columns_scale_with_the_width() {
        let narrow = DockLayout::for_window(1_024.0, 800.0);
        let wide = DockLayout::for_window(1_280.0, 800.0);
        let huge = DockLayout::for_window(2_000.0, 800.0);
        assert!(wide.found_w > narrow.found_w && wide.card_w > narrow.card_w);
        assert!(huge.found_w <= 450.0 && huge.card_w <= 280.0, "capped");
        assert!(narrow.card_w >= 232.0 && narrow.found_w >= 300.0, "floored");
        for layout in [narrow, wide, huge] {
            let used = layout.found_w + layout.mid_w + layout.card_w + 2.0 * layout.gap;
            assert!((used - layout.inner).abs() < 0.01, "columns fill the dock");
            assert!(layout.mid_w >= 280.0, "the middle column keeps room");
        }
    }

    #[test]
    fn start_chips_wrap_only_when_two_rows_fit() {
        assert!(DockLayout::for_window(1_024.0, 800.0).start_chips_wrap(6));
        assert!(DockLayout::for_window(1_280.0, 800.0).start_chips_wrap(6));
        let mut tight = DockLayout::for_window(1_024.0, 800.0);
        tight.mid_w = 200.0;
        assert!(!tight.start_chips_wrap(6), "a menu instead");
    }

    #[test]
    fn found_rows_share_the_height_and_drop_the_second_line_when_crowded() {
        let full = DockLayout::for_window(1_280.0, 800.0);
        let (five, detail_five) = full.found_row(5);
        assert!(
            (32.0..=44.0).contains(&five) && detail_five,
            "five rows have two lines"
        );
        let (six, detail_six) = full.found_row(6);
        assert!(six < five && !detail_six, "six rows are one line");
        assert_eq!(full.found_row(1).0, 44.0, "a lone row stays a row");
        assert_eq!(full.found_row(40).0, 32.0, "never under the hit height");
    }

    #[test]
    fn found_text_reads_in_the_users_words() {
        use aura_dsp::{FindingKind, HumFinding, Severity};
        let mut findings = empty_findings();
        findings.hum = Some(HumFinding {
            hz: 60.0,
            level_db: 18.4,
        });
        findings.noise_floor_db = -46.2;
        findings.level_spread_db = 13.6;
        findings.loudness_lufs = Some(-19.44);
        let draft = crate::edit::CleanupPreset::Podcast.draft();
        assert_eq!(found_title(&findings, FindingKind::Hum), "60 Hz hum");
        assert_eq!(found_title(&findings, FindingKind::Sibilance), "Harsh S");
        assert_eq!(
            found_measure(&findings, FindingKind::Hiss, Severity::Strong),
            "\u{2212}46 dBFS"
        );
        assert_eq!(
            found_measure(&findings, FindingKind::Loudness, Severity::Mild),
            "\u{2212}19.4 LUFS"
        );
        assert_eq!(
            found_measure(&findings, FindingKind::Rumble, Severity::Moderate),
            "Moderate"
        );
        assert!(found_detail(&draft, FindingKind::Hiss).starts_with("Noise removal \u{2212}"));
        assert_eq!(severity_fill(Severity::None), 0.0);
        assert!(severity_fill(Severity::Mild) < severity_fill(Severity::Strong));
        assert_eq!(signed(-0.04, 1), "0.0", "no minus on a zero");
    }

    #[test]
    fn strength_60_equals_the_podcast_preset() {
        // A4: the repair values of the Podcast preset, exactly.
        let podcast = crate::edit::CleanupPreset::Podcast.draft();
        let values = values_for_strength(STRENGTH_PODCAST);
        assert_eq!(values.noise_db, podcast.noise_db);
        assert_eq!(values.leveler_amount, podcast.leveler_amount);
        assert_eq!(values.deess_amount, podcast.deess_amount);
        assert_eq!(values.hum_amount, podcast.hum_amount);
    }

    #[test]
    fn strength_endpoints_match_the_ranges() {
        let none = values_for_strength(0.0);
        assert_eq!(none.noise_db, crate::edit::CLEANUP_NOISE_MAX_DB);
        assert_eq!(none.hum_amount, 0.0);
        assert_eq!(none.deess_amount, 0.0);
        assert_eq!(none.leveler_amount, 0.0);

        let full = values_for_strength(1.0);
        assert_eq!(full.noise_db, crate::edit::CLEANUP_NOISE_MIN_DB);
        assert_eq!(full.deess_amount, 70.0);
        assert_eq!(full.leveler_amount, 80.0);
    }

    #[test]
    fn strength_is_monotonic_and_clamped() {
        let mut last = values_for_strength(0.0);
        for step in 1..=20 {
            let now = values_for_strength(step as f32 / 20.0);
            assert!(now.noise_db <= last.noise_db, "noise grows stronger");
            assert!(now.deess_amount >= last.deess_amount);
            assert!(now.leveler_amount >= last.leveler_amount);
            last = now;
        }
        assert_eq!(values_for_strength(-1.0), values_for_strength(0.0));
        assert_eq!(values_for_strength(2.0), values_for_strength(1.0));
    }

    #[test]
    fn strength_round_trips_and_hand_edits_read_custom() {
        for strength in [0.0, 0.2, 0.45, 0.6, 0.8, 1.0] {
            let found = strength_for_values(values_for_strength(strength)).expect("a strength");
            assert!((found - strength).abs() < 0.01, "{strength} -> {found}");
        }
        let mut edited = values_for_strength(0.6);
        edited.leveler_amount = 75.0;
        assert_eq!(strength_for_values(edited), None, "hand edit is Custom");
    }

    #[test]
    fn strength_zero_turns_the_repair_passes_off_and_keeps_the_rest() {
        let mut draft = crate::edit::CleanupPreset::Podcast.draft();
        apply_strength(&mut draft, 0.0);
        assert!(!draft.noise_on && !draft.hum_on && !draft.deess_on && !draft.leveler_on);
        assert!(
            draft.high_pass_on && draft.tone_on && draft.loudness_on,
            "taste stays"
        );
        assert_eq!(strength_readout(&draft), StrengthReadout::Off);
        assert_eq!(strength_knob(&draft), 0.0);
    }

    #[test]
    fn strength_60_switches_on_exactly_the_podcast_repair_set() {
        let mut draft = crate::edit::CleanupDraft::default();
        apply_strength(&mut draft, STRENGTH_PODCAST);
        let podcast = crate::edit::CleanupPreset::Podcast.draft();
        assert_eq!(draft.noise_on, podcast.noise_on);
        assert_eq!(draft.hum_on, podcast.hum_on);
        assert_eq!(draft.deess_on, podcast.deess_on);
        assert_eq!(draft.leveler_on, podcast.leveler_on);
        assert_eq!(draft.noise_db, podcast.noise_db);
        assert_eq!(draft.leveler_amount, podcast.leveler_amount);
        match strength_readout(&draft) {
            StrengthReadout::At(strength) => assert!((strength - 0.6).abs() < 0.001),
            other => panic!("expected 60%, got {other:?}"),
        }
    }

    #[test]
    fn strength_above_60_adds_hum_and_deess() {
        let mut draft = crate::edit::CleanupDraft::default();
        apply_strength(&mut draft, 0.8);
        assert!(draft.hum_on && draft.deess_on);
        assert_eq!(draft.deess_amount, values_for_strength(0.8).deess_amount);
        assert!(matches!(strength_readout(&draft), StrengthReadout::At(_)));
    }

    #[test]
    fn strength_never_touches_high_pass_tone_or_loudness() {
        let before = crate::edit::CleanupPreset::Interview.draft();
        for step in 0..=20 {
            let mut draft = before;
            apply_strength(&mut draft, step as f32 / 20.0);
            assert_eq!(draft.high_pass_on, before.high_pass_on);
            assert_eq!(draft.high_pass_hz, before.high_pass_hz);
            assert_eq!(draft.tone_on, before.tone_on);
            assert_eq!(draft.tone_warmth_db, before.tone_warmth_db);
            assert_eq!(draft.loudness_on, before.loudness_on);
            assert_eq!(draft.loudness_target, before.loudness_target);
        }
    }

    #[test]
    fn hand_edit_makes_strength_custom() {
        let mut draft = crate::edit::CleanupDraft::default();
        apply_strength(&mut draft, 0.5);
        assert!(matches!(strength_readout(&draft), StrengthReadout::At(_)));
        draft.leveler_amount += 10.0;
        assert_eq!(strength_readout(&draft), StrengthReadout::Custom);
        // The knob stays near where the noise amount puts it, so it does not jump.
        assert!((strength_knob(&draft) - 0.5).abs() < 0.02);

        // A preset that is not on the macro line reads Custom too.
        let voiceover = crate::edit::CleanupPreset::Voiceover.draft();
        assert_eq!(strength_readout(&voiceover), StrengthReadout::Custom);
    }

    #[test]
    fn every_whole_percent_round_trips() {
        for percent in 1..=100 {
            let mut draft = crate::edit::CleanupDraft::default();
            apply_strength(&mut draft, percent as f32 / 100.0);
            match strength_readout(&draft) {
                StrengthReadout::At(found) => {
                    assert!(
                        (found * 100.0 - percent as f32).abs() < 0.6,
                        "{percent}% -> {found}"
                    );
                }
                other => panic!("{percent}%: {other:?}"),
            }
        }
    }

    #[test]
    fn start_options_lead_with_suggested_only_when_there_is_one() {
        let with = start_options(true);
        assert_eq!(with.first(), Some(&StartFrom::Suggested));
        assert_eq!(with.last(), Some(&StartFrom::Nothing));
        assert_eq!(with.len(), 6);
        let without = start_options(false);
        assert_eq!(
            without.first(),
            Some(&StartFrom::Preset(crate::edit::CleanupPreset::Podcast))
        );
        assert_eq!(without.len(), 5);
    }

    #[test]
    fn every_finding_maps_to_its_own_pass() {
        use aura_dsp::FindingKind::*;
        let passes: Vec<_> = [Hiss, Hum, Rumble, Sibilance, Levels, Loudness]
            .into_iter()
            .map(found_pass)
            .collect();
        for (i, a) in passes.iter().enumerate() {
            for b in &passes[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn durations_read_coarsely() {
        assert_eq!(human_duration(0.0), "0 s");
        assert_eq!(human_duration(20.0), "20 s");
        assert_eq!(human_duration(60.0), "1 min");
        assert_eq!(human_duration(38.0 * 60.0), "38 min");
        assert_eq!(human_duration(3_600.0), "1 h");
        assert_eq!(human_duration(3_900.0), "1 h 5 min");
    }

    #[test]
    fn scan_caption_states_coverage() {
        // D5: the caption says how much was read, never implies the whole take.
        let findings = aura_dsp::analyze(&vec![0.0_f32; 8_000 * 600], 8_000);
        assert_eq!(
            coverage_caption(&findings),
            "Scanned 12 spots · 1 min of 10 min"
        );
        let short = aura_dsp::analyze(&vec![0.0_f32; 8_000 * 3], 8_000);
        assert_eq!(coverage_caption(&short), "Scanned 1 spot · 3 s of 3 s");
        assert_eq!(found_summary(&short), "Nothing to fix");
    }

    #[test]
    fn side_ranges_are_the_three_segments() {
        assert_eq!(side_range(CleanupSide::Original, 100), (0, 100));
        assert_eq!(side_range(CleanupSide::Cleaned, 100), (100, 200));
        assert_eq!(side_range(CleanupSide::Removed, 100), (200, 300));
        assert_eq!(SEGMENTS, 3);
        for (index, side) in CleanupSide::ALL.into_iter().enumerate() {
            assert_eq!(side.index(), index);
        }
    }

    #[test]
    fn every_side_switch_keeps_the_offset_with_three_segments() {
        // S5 with a third segment: from any side to any other, the offset into the sample holds.
        for from in CleanupSide::ALL {
            for to in CleanupSide::ALL {
                for offset in [0, 1, 57, 99] {
                    let (start, _) = side_range(from, 100);
                    let there = retarget_position(start + offset, from, to, 100);
                    let (to_start, to_end) = side_range(to, 100);
                    assert_eq!(there, to_start + offset, "{from:?} -> {to:?}");
                    assert!(there < to_end);
                }
            }
        }
    }

    #[test]
    fn peek_toggle_flips_to_original_and_back() {
        use CleanupSide::{Cleaned, Original, Removed};
        assert_eq!(peek_toggle(Cleaned, None), (Original, Some(Cleaned)));
        assert_eq!(peek_toggle(Original, Some(Cleaned)), (Cleaned, None));
        assert_eq!(peek_toggle(Removed, None), (Original, Some(Removed)));
        assert_eq!(peek_toggle(Original, Some(Removed)), (Removed, None));
        assert_eq!(
            peek_toggle(Original, None),
            (Original, None),
            "nothing to flip to"
        );
    }

    #[test]
    fn side_switch_keeps_the_offset_into_the_sample() {
        assert_eq!(
            retarget_position(40, CleanupSide::Original, CleanupSide::Cleaned, 100),
            140
        );
        assert_eq!(
            retarget_position(140, CleanupSide::Cleaned, CleanupSide::Original, 100),
            40
        );
    }

    #[test]
    fn side_switch_is_gapless_round_trip() {
        for position in [0, 1, 57, 99] {
            let there =
                retarget_position(position, CleanupSide::Original, CleanupSide::Cleaned, 100);
            let back = retarget_position(there, CleanupSide::Cleaned, CleanupSide::Original, 100);
            assert_eq!(back, position);
        }
    }

    #[test]
    fn retarget_clamps_a_position_past_the_half() {
        assert_eq!(
            retarget_position(500, CleanupSide::Original, CleanupSide::Cleaned, 100),
            199
        );
        assert_eq!(
            retarget_position(0, CleanupSide::Cleaned, CleanupSide::Original, 100),
            0
        );
    }

    #[test]
    fn an_empty_segment_does_not_underflow() {
        assert_eq!(
            retarget_position(0, CleanupSide::Original, CleanupSide::Cleaned, 0),
            0
        );
    }
}
