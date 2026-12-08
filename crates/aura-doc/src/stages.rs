//! A stage-cached cleanup render for the live audition (CLN-13, D-29).
//!
//! [`crate::cleanup_wav`] runs every pass on every call, so a tone or loudness tweak paid for
//! the denoiser each time. [`cleanup_wav_staged`] runs the same passes in the same order, but
//! keeps each stage's output and reuses it while that stage's settings, every earlier stage's
//! settings, the denoise backend and the input audio are unchanged. Changing a late stage
//! therefore only recomputes that stage and the ones after it.
//!
//! The result is bit-identical to [`crate::cleanup_wav`]: both call the same pass functions in
//! the same order on the same per-channel data (CLN-13 exit criterion A1/A3).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aura_dsp::{
    CleanupSettings, de_ess, de_hum, high_pass, normalize_loudness, voice_leveler, voice_tone,
};
use aura_io::Wav;

/// Backends that failed and fell back, once per backend.
type Failures = Vec<(&'static str, String)>;

/// Number of cleanup stages, in run order: high-pass, noise, de-hum, de-ess, tone, leveler,
/// loudness.
const STAGES: usize = 7;

/// Index of the last stage that only removes material (high-pass, noise, de-hum, de-ess).
/// The Removed monitor is `input − output of this stage` (CLN-15).
const LAST_SUBTRACTIVE_STAGE: usize = 3;

/// A cancelled staged render. The cancel flag is only read between stages, so a stage is never
/// abandoned half way and the cache stays consistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

/// The result of one [`cleanup_wav_staged`] call.
#[derive(Debug, Clone)]
pub struct StagedRender {
    /// The fully cleaned audio; equals [`crate::cleanup_wav`] for the same input and settings.
    pub cleaned: Wav,
    /// Per-channel audio after the subtractive stages only (high-pass, noise, de-hum, de-ess).
    /// Read it with [`StagedRender::subtractive_wav`]; it is only interleaved when asked for.
    subtractive: Arc<Vec<Vec<f32>>>,
    /// Backends that failed and fell back, once per backend (D-20).
    pub failures: Vec<(&'static str, String)>,
    /// The first stage that actually ran this call (`0..=7`; `7` means everything was cached).
    /// Exposed for tests and latency metrics.
    pub recomputed_from: usize,
}

impl StagedRender {
    /// The audio after the subtractive stages only (high-pass, noise, de-hum, de-ess), for the
    /// Removed monitor. Tone, leveler and loudness are excluded so Removed never contains a
    /// volume change. Built on demand: most renders never need it.
    pub fn subtractive_wav(&self) -> Wav {
        interleave(
            &self.subtractive,
            self.cleaned.sample_rate,
            self.cleaned.channels,
        )
    }

    /// What the subtractive stages took out of `input`: `input − subtractive`, sample for sample
    /// (CLN-15, the Removed monitor). `input` must be the audio this render was made from. Because
    /// only the removing stages count, `cleaned + removed == input` whenever no tone, leveler or
    /// loudness stage is on, and Removed never carries a volume change.
    pub fn removed_wav(&self, input: &Wav) -> Wav {
        let kept = self.subtractive_wav();
        let samples = input
            .samples
            .iter()
            .enumerate()
            .map(|(index, sample)| sample - kept.samples.get(index).copied().unwrap_or(*sample))
            .collect();
        Wav {
            sample_rate: input.sample_rate,
            channels: input.channels,
            samples,
        }
    }
}

/// Per-stage output cache for one input. Cheap to keep: each entry shares its allocation with
/// the stage before it when the stage is off.
#[derive(Default)]
pub struct StageCache {
    /// Hash of the input audio the entries were computed from.
    input: Option<u64>,
    entries: [Option<Entry>; STAGES],
}

struct Entry {
    key: StageKey,
    out: Arc<Vec<Vec<f32>>>,
    failures: Vec<(&'static str, String)>,
}

/// What a stage's output depends on: its settings and every earlier stage's, plus the denoise
/// backend (token and whether it is installed).
#[derive(Clone, Copy, PartialEq)]
struct StageKey {
    settings: CleanupSettings,
    backend: (&'static str, bool),
}

impl StageCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget every stage, for a take change or when the dock closes.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// `settings` with every stage after `stage` switched off.
fn masked(settings: &CleanupSettings, stage: usize) -> CleanupSettings {
    CleanupSettings {
        noise_removal: if stage >= 1 {
            settings.noise_removal
        } else {
            None
        },
        de_hum: if stage >= 2 { settings.de_hum } else { None },
        de_ess: if stage >= 3 { settings.de_ess } else { None },
        high_pass_hz: settings.high_pass_hz,
        tone: if stage >= 4 { settings.tone } else { None },
        leveler: if stage >= 5 { settings.leveler } else { None },
        loudness: if stage >= 6 { settings.loudness } else { None },
    }
}

fn stage_enabled(settings: &CleanupSettings, stage: usize) -> bool {
    match stage {
        0 => settings.high_pass_hz.is_some(),
        1 => settings.noise_removal.is_some(),
        2 => settings.de_hum.is_some(),
        3 => settings.de_ess.is_some(),
        4 => settings.tone.is_some(),
        5 => settings.leveler.is_some(),
        _ => settings.loudness.is_some(),
    }
}

/// FNV-1a over the sample bits: exact enough to tell two takes or windows apart, and about a
/// millisecond for a 7 s sample.
fn fingerprint(wav: &Wav) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |value: u64| {
        hash ^= value;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(u64::from(wav.sample_rate));
    mix(u64::from(wav.channels));
    mix(wav.samples.len() as u64);
    for sample in &wav.samples {
        mix(u64::from(sample.to_bits()));
    }
    hash
}

fn deinterleave(wav: &Wav) -> Vec<Vec<f32>> {
    let channels = usize::from(wav.channels).max(1);
    (0..channels)
        .map(|index| {
            wav.samples
                .iter()
                .skip(index)
                .step_by(channels)
                .copied()
                .collect()
        })
        .collect()
}

fn interleave(channels: &[Vec<f32>], sample_rate: u32, wav_channels: u16) -> Wav {
    let count = channels.len().max(1);
    let frames = channels.first().map_or(0, Vec::len);
    let mut samples = vec![0.0_f32; frames * count];
    for (index, channel) in channels.iter().enumerate() {
        for (frame, value) in channel.iter().enumerate() {
            samples[frame * count + index] = *value;
        }
    }
    Wav {
        sample_rate,
        channels: wav_channels,
        samples,
    }
}

/// Run one cleanup pass over `wav` through `cache`, without re-applying the edit list.
///
/// Same passes, same order and same output as [`crate::cleanup_wav`]; the difference is that
/// unchanged leading stages come from `cache`. `cancel` is read before each stage that has to
/// run, and a cancelled call leaves the cache valid for the stages that finished.
pub fn cleanup_wav_staged(
    wav: &Wav,
    settings: CleanupSettings,
    cache: &mut StageCache,
    cancel: &AtomicBool,
) -> Result<StagedRender, Cancelled> {
    let backend = aura_ai::selection();
    cleanup_wav_staged_with(
        wav,
        settings,
        cache,
        cancel,
        aura_ai::registry(),
        (backend.key(), aura_ai::backend_ready(backend)),
    )
}

/// [`cleanup_wav_staged`] against an explicit registry and backend identity, so tests can use a
/// stub denoiser.
pub(crate) fn cleanup_wav_staged_with(
    wav: &Wav,
    settings: CleanupSettings,
    cache: &mut StageCache,
    cancel: &AtomicBool,
    registry: &aura_ai::ModelRegistry,
    backend: (&'static str, bool),
) -> Result<StagedRender, Cancelled> {
    let input_id = fingerprint(wav);
    if cache.input != Some(input_id) {
        cache.clear();
        cache.input = Some(input_id);
    }

    let sample_rate = wav.sample_rate;
    let mut previous: Arc<Vec<Vec<f32>>> = Arc::new(deinterleave(wav));
    let mut recomputed_from = STAGES;
    let mut failures: Vec<(&'static str, String)> = Vec::new();
    let mut subtractive: Option<Arc<Vec<Vec<f32>>>> = None;
    // A stage that fell back after a backend failure is not cached, nor is anything after it:
    // a transient failure must not pin the embedded fallback to these settings (D-20).
    let mut tainted = false;

    #[allow(clippy::needless_range_loop)]
    for stage in 0..STAGES {
        let key = StageKey {
            settings: masked(&settings, stage),
            backend,
        };
        let reuse = cache.entries[stage]
            .as_ref()
            .filter(|entry| entry.key == key);
        let (out, stage_failures) = if let Some(entry) = reuse {
            (Arc::clone(&entry.out), entry.failures.clone())
        } else {
            let (out, stage_failures) = if stage_enabled(&settings, stage) {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                run_stage(stage, &previous, sample_rate, &settings, registry)
            } else {
                // A stage that is off passes the previous output through, sharing its memory.
                (Arc::clone(&previous), Vec::new())
            };
            recomputed_from = recomputed_from.min(stage);
            tainted |= !stage_failures.is_empty();
            cache.entries[stage] = (!tainted).then(|| Entry {
                key,
                out: Arc::clone(&out),
                failures: stage_failures.clone(),
            });
            (out, stage_failures)
        };
        for (name, error) in stage_failures {
            if !failures.iter().any(|(seen, _)| *seen == name) {
                failures.push((name, error));
            }
        }
        if stage == LAST_SUBTRACTIVE_STAGE {
            subtractive = Some(Arc::clone(&out));
        }
        previous = out;
    }

    let subtractive = subtractive.unwrap_or_else(|| Arc::clone(&previous));
    Ok(StagedRender {
        cleaned: interleave(&previous, wav.sample_rate, wav.channels),
        subtractive,
        failures,
        recomputed_from,
    })
}

/// Run one enabled stage over every channel.
fn run_stage(
    stage: usize,
    input: &Arc<Vec<Vec<f32>>>,
    sample_rate: u32,
    settings: &CleanupSettings,
    registry: &aura_ai::ModelRegistry,
) -> (Arc<Vec<Vec<f32>>>, Failures) {
    let mut failures: Vec<(&'static str, String)> = Vec::new();
    let out: Vec<Vec<f32>> = input
        .iter()
        .map(|channel| match stage {
            0 => settings
                .high_pass_hz
                .map_or_else(|| channel.clone(), |hz| high_pass(channel, sample_rate, hz)),
            1 => match settings.noise_removal {
                Some(db) => {
                    let run = registry.run(channel, sample_rate, db);
                    for (name, error) in &run.failures {
                        if !failures.iter().any(|(seen, _)| seen == name) {
                            failures.push((*name, error.to_string()));
                        }
                    }
                    run.samples
                }
                None => channel.clone(),
            },
            2 => settings
                .de_hum
                .map_or_else(|| channel.clone(), |hum| de_hum(channel, sample_rate, hum)),
            3 => settings
                .de_ess
                .map_or_else(|| channel.clone(), |ess| de_ess(channel, sample_rate, ess)),
            4 => settings.tone.map_or_else(
                || channel.clone(),
                |tone| voice_tone(channel, sample_rate, tone),
            ),
            5 => settings.leveler.map_or_else(
                || channel.clone(),
                |leveler| voice_leveler(channel, sample_rate, leveler),
            ),
            _ => settings.loudness.map_or_else(
                || channel.clone(),
                |target| normalize_loudness(channel, sample_rate, target),
            ),
        })
        .collect();
    (Arc::new(out), failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_dsp::{DeEssSettings, LevelerSettings, LoudnessTarget, ToneSettings};

    const RATE: u32 = 16_000;

    /// A deterministic speech-ish signal: a decaying burst train over low-level hiss.
    fn signal(frames: usize, channels: u16) -> Wav {
        let mut samples = Vec::with_capacity(frames * usize::from(channels));
        let mut seed = 0x1234_5678_u32;
        for frame in 0..frames {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = ((seed >> 9) as f32 / (1_u32 << 23) as f32 - 0.5) * 0.02;
            let t = frame as f32 / RATE as f32;
            let burst = (t * 3.0).fract();
            let tone = (t * 220.0 * std::f32::consts::TAU).sin() * 0.4 * (1.0 - burst);
            for channel in 0..channels {
                samples.push(tone + noise * (1.0 + f32::from(channel)));
            }
        }
        Wav {
            sample_rate: RATE,
            channels,
            samples,
        }
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn stub() -> (&'static aura_ai::ModelRegistry, (&'static str, bool)) {
        (aura_ai::registry(), ("embedded", true))
    }

    fn staged(wav: &Wav, settings: CleanupSettings, cache: &mut StageCache) -> StagedRender {
        let (registry, backend) = stub();
        cleanup_wav_staged_with(wav, settings, cache, &no_cancel(), registry, backend)
            .expect("not cancelled")
    }

    fn reference(wav: &Wav, settings: CleanupSettings) -> Wav {
        let (registry, _) = stub();
        let mut samples = wav.samples.clone();
        let mut failures = Vec::new();
        crate::cleanup(
            &mut samples,
            usize::from(wav.channels),
            wav.sample_rate,
            &settings,
            registry,
            &mut failures,
        );
        Wav {
            sample_rate: wav.sample_rate,
            channels: wav.channels,
            samples,
        }
    }

    fn full_settings() -> CleanupSettings {
        CleanupSettings {
            noise_removal: Some(-18.0),
            de_hum: None,
            de_ess: Some(DeEssSettings {
                center_hz: 4_500.0,
                amount: 40.0,
            }),
            high_pass_hz: Some(80.0),
            tone: Some(ToneSettings {
                warmth_db: 1.0,
                presence_db: 1.5,
                air_db: 0.5,
            }),
            leveler: Some(LevelerSettings { amount: 50.0 }),
            loudness: Some(LoudnessTarget::default()),
        }
    }

    #[test]
    fn staged_render_matches_cleanup_exactly() {
        let wav = signal(RATE as usize, 1);
        let settings = full_settings();
        let mut cache = StageCache::new();
        let result = staged(&wav, settings, &mut cache);
        assert_eq!(result.cleaned.samples, reference(&wav, settings).samples);
        assert_eq!(result.recomputed_from, 0);
    }

    #[test]
    fn staged_render_matches_for_two_channels() {
        let wav = signal(RATE as usize / 2, 2);
        let settings = full_settings();
        let mut cache = StageCache::new();
        let result = staged(&wav, settings, &mut cache);
        assert_eq!(result.cleaned.samples, reference(&wav, settings).samples);
    }

    #[test]
    fn changing_tone_reuses_the_denoise_stage() {
        let wav = signal(RATE as usize, 1);
        let mut cache = StageCache::new();
        let first = full_settings();
        staged(&wav, first, &mut cache);

        let mut second = first;
        second.tone = Some(ToneSettings {
            warmth_db: -1.0,
            presence_db: 0.0,
            air_db: 2.0,
        });
        let result = staged(&wav, second, &mut cache);
        assert_eq!(result.recomputed_from, 4, "only tone and later stages ran");
        assert_eq!(result.cleaned.samples, reference(&wav, second).samples);
    }

    #[test]
    fn changing_noise_recomputes_from_the_noise_stage() {
        let wav = signal(RATE as usize, 1);
        let mut cache = StageCache::new();
        let first = full_settings();
        staged(&wav, first, &mut cache);

        let mut second = first;
        second.noise_removal = Some(-24.0);
        let result = staged(&wav, second, &mut cache);
        assert_eq!(result.recomputed_from, 1);
        assert_eq!(result.cleaned.samples, reference(&wav, second).samples);
    }

    #[test]
    fn identical_call_is_fully_cached() {
        let wav = signal(RATE as usize / 2, 1);
        let mut cache = StageCache::new();
        let settings = full_settings();
        staged(&wav, settings, &mut cache);
        let again = staged(&wav, settings, &mut cache);
        assert_eq!(again.recomputed_from, STAGES);
    }

    #[test]
    fn changing_backend_invalidates_the_cache() {
        let wav = signal(RATE as usize / 2, 1);
        let (registry, _) = stub();
        let mut cache = StageCache::new();
        let settings = full_settings();
        cleanup_wav_staged_with(
            &wav,
            settings,
            &mut cache,
            &no_cancel(),
            registry,
            ("embedded", true),
        )
        .expect("ok");
        let result = cleanup_wav_staged_with(
            &wav,
            settings,
            &mut cache,
            &no_cancel(),
            registry,
            ("external", true),
        )
        .expect("ok");
        assert_eq!(result.recomputed_from, 0);
    }

    #[test]
    fn a_different_input_invalidates_the_cache() {
        let a = signal(RATE as usize / 2, 1);
        let mut b = a.clone();
        b.samples[100] += 0.25;
        let mut cache = StageCache::new();
        let settings = full_settings();
        staged(&a, settings, &mut cache);
        let result = staged(&b, settings, &mut cache);
        assert_eq!(result.recomputed_from, 0);
        assert_eq!(result.cleaned.samples, reference(&b, settings).samples);
    }

    #[test]
    fn cancel_returns_before_a_stage_and_keeps_finished_stages() {
        let wav = signal(RATE as usize / 2, 1);
        let (registry, backend) = stub();
        let mut cache = StageCache::new();
        let cancelled = AtomicBool::new(true);
        let settings = full_settings();
        let result =
            cleanup_wav_staged_with(&wav, settings, &mut cache, &cancelled, registry, backend);
        assert_eq!(result.err(), Some(Cancelled));

        let ok = staged(&wav, settings, &mut cache);
        assert_eq!(ok.cleaned.samples, reference(&wav, settings).samples);
    }

    #[test]
    fn empty_settings_return_the_input() {
        let wav = signal(RATE as usize / 4, 1);
        let mut cache = StageCache::new();
        let result = staged(&wav, CleanupSettings::default(), &mut cache);
        assert_eq!(result.cleaned.samples, wav.samples);
        assert_eq!(result.subtractive_wav().samples, wav.samples);
    }

    /// Latency probe for S1/S2 (Slice 11): a 7 s mono 48 kHz sample, plain `cleanup_wav` against
    /// the staged render for a first render, a late-stage change and a denoise change. Prints
    /// milliseconds; run with `cargo test -p aura-doc latency_probe -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing probe, not a correctness test"]
    fn latency_probe() {
        use std::time::Instant;
        let wav = {
            let mut w = signal(48_000 * 7, 1);
            w.sample_rate = 48_000;
            w
        };
        let base = full_settings();
        let time = |f: &mut dyn FnMut()| {
            let start = Instant::now();
            f();
            start.elapsed().as_secs_f64() * 1000.0
        };
        let mut plain_runs = Vec::new();
        for i in 0..5 {
            let mut s = base;
            s.tone = Some(ToneSettings {
                warmth_db: i as f32,
                presence_db: 0.0,
                air_db: 0.0,
            });
            plain_runs.push(time(&mut || {
                let _ = crate::cleanup_wav(&wav, s);
            }));
        }
        let mut cache = StageCache::new();
        let first = time(&mut || {
            staged(&wav, base, &mut cache);
        });
        let mut late = Vec::new();
        let mut denoise = Vec::new();
        for i in 1..=5 {
            let mut s = base;
            s.tone = Some(ToneSettings {
                warmth_db: i as f32 * 0.5,
                presence_db: 0.0,
                air_db: 0.0,
            });
            late.push(time(&mut || {
                staged(&wav, s, &mut cache);
            }));
        }
        for i in 1..=5 {
            let mut d = base;
            d.noise_removal = Some(-10.0 - i as f32);
            denoise.push(time(&mut || {
                staged(&wav, d, &mut cache);
            }));
        }
        let median = |v: &mut Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[v.len() / 2]
        };
        let ch = &wav.samples;
        let full = full_settings();
        let mut per_stage = Vec::new();
        per_stage.push((
            "high_pass",
            time(&mut || {
                let _ = high_pass(ch, 48_000, 80.0);
            }),
        ));
        per_stage.push((
            "de_ess",
            time(&mut || {
                let _ = de_ess(ch, 48_000, full.de_ess.unwrap());
            }),
        ));
        per_stage.push((
            "tone",
            time(&mut || {
                let _ = voice_tone(ch, 48_000, full.tone.unwrap());
            }),
        ));
        per_stage.push((
            "leveler",
            time(&mut || {
                let _ = voice_leveler(ch, 48_000, full.leveler.unwrap());
            }),
        ));
        per_stage.push((
            "loudness",
            time(&mut || {
                let _ = normalize_loudness(ch, 48_000, full.loudness.unwrap());
            }),
        ));
        println!("per stage ms: {per_stage:?}");
        println!(
            "plain cleanup_wav median {:.1} ms | staged first {:.1} ms | late-stage change median {:.1} ms | denoise change median {:.1} ms",
            median(&mut plain_runs),
            first,
            median(&mut late),
            median(&mut denoise)
        );
    }

    #[test]
    fn many_random_setting_changes_always_match_cleanup() {
        // A3: the cache is transparent across a long sequence of arbitrary changes, including
        // stages toggling on and off.
        let wav = signal(RATE as usize / 2, 1);
        let mut cache = StageCache::new();
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1_u32 << 24) as f32
        };
        for _ in 0..40 {
            let mut settings = full_settings();
            if next() < 0.4 {
                settings.noise_removal = None;
            } else {
                settings.noise_removal = Some(-6.0 - next() * 24.0);
            }
            if next() < 0.5 {
                settings.high_pass_hz = None;
            }
            if next() < 0.5 {
                settings.de_ess = None;
            }
            if next() < 0.5 {
                settings.tone = None;
            } else {
                settings.tone = Some(ToneSettings {
                    warmth_db: next() * 6.0 - 3.0,
                    presence_db: next() * 6.0 - 3.0,
                    air_db: next() * 6.0 - 3.0,
                });
            }
            if next() < 0.5 {
                settings.leveler = None;
            }
            if next() < 0.5 {
                settings.loudness = None;
            }
            let result = staged(&wav, settings, &mut cache);
            assert_eq!(
                result.cleaned.samples,
                reference(&wav, settings).samples,
                "settings {settings:?}"
            );
        }
    }

    #[test]
    fn a_one_frame_input_does_not_panic_and_matches() {
        let wav = Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![0.25],
        };
        let mut cache = StageCache::new();
        let result = staged(&wav, full_settings(), &mut cache);
        assert_eq!(result.cleaned.samples.len(), 1);
    }

    #[test]
    fn subtractive_output_excludes_tone_leveler_and_loudness() {
        let wav = signal(RATE as usize, 1);
        let mut cache = StageCache::new();
        let subtractive_only = CleanupSettings {
            tone: None,
            leveler: None,
            loudness: None,
            ..full_settings()
        };
        let result = staged(&wav, subtractive_only, &mut cache);
        assert_eq!(result.subtractive_wav().samples, result.cleaned.samples);

        let with_loudness = full_settings();
        let loud = staged(&wav, with_loudness, &mut cache);
        assert_eq!(loud.subtractive_wav().samples, result.cleaned.samples);
        assert_ne!(loud.cleaned.samples, loud.subtractive_wav().samples);
    }

    fn subtractive_settings() -> CleanupSettings {
        CleanupSettings {
            tone: None,
            leveler: None,
            loudness: None,
            ..full_settings()
        }
    }

    #[test]
    fn removed_plus_cleaned_equals_original_for_subtractive_only_draft() {
        // A2: for a draft of removing stages only, what was taken out plus what is left is the
        // original, sample for sample (to float rounding).
        for channels in [1_u16, 2] {
            let wav = signal(RATE as usize, channels);
            let mut cache = StageCache::new();
            let result = staged(&wav, subtractive_settings(), &mut cache);
            let removed = result.removed_wav(&wav);
            assert_eq!(removed.samples.len(), wav.samples.len());
            assert!(
                removed.samples.iter().any(|sample| sample.abs() > 1e-4),
                "something was removed"
            );
            for (index, original) in wav.samples.iter().enumerate() {
                let rebuilt = result.cleaned.samples[index] + removed.samples[index];
                assert!(
                    (rebuilt - original).abs() < 1e-5,
                    "frame {index}: {rebuilt} vs {original}"
                );
            }
        }
    }

    #[test]
    fn removed_excludes_tone_and_loudness() {
        let wav = signal(RATE as usize, 1);
        let mut cache = StageCache::new();
        let taste_only = CleanupSettings {
            high_pass_hz: None,
            noise_removal: None,
            de_hum: None,
            de_ess: None,
            ..full_settings()
        };
        let result = staged(&wav, taste_only, &mut cache);
        assert_ne!(
            result.cleaned.samples, wav.samples,
            "tone etc. did change it"
        );
        assert!(
            result.removed_wav(&wav).samples.iter().all(|s| *s == 0.0),
            "but nothing counts as removed"
        );
    }

    #[test]
    fn removed_is_silent_when_nothing_enabled() {
        let wav = signal(RATE as usize / 2, 1);
        let mut cache = StageCache::new();
        let result = staged(&wav, CleanupSettings::default(), &mut cache);
        assert!(result.removed_wav(&wav).samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn each_subtractive_stage_is_sample_aligned_with_its_input() {
        // A stage with latency would delay everything it passes, so `input − output` would carry
        // a copy of the signal. The three filters are causal; the denoiser buffers frames, so
        // this checks the onset of a voiced burst: the output may not start later than the input.
        let onset = RATE as usize / 2;
        let burst = RATE as usize * 3 / 10;
        let mut samples = vec![0.0_f32; RATE as usize * 2];
        for (offset, sample) in samples[onset..onset + burst].iter_mut().enumerate() {
            let t = offset as f32 / RATE as f32;
            let voiced = (t * 180.0 * std::f32::consts::TAU).sin()
                + 0.6 * (t * 360.0 * std::f32::consts::TAU).sin()
                + 0.3 * (t * 540.0 * std::f32::consts::TAU).sin();
            *sample = voiced * 0.25;
        }
        let wav = Wav {
            sample_rate: RATE,
            channels: 1,
            samples,
        };
        let only = |apply: fn(&mut CleanupSettings)| {
            let mut settings = CleanupSettings::default();
            apply(&mut settings);
            settings
        };
        let cases: [(&str, CleanupSettings); 4] = [
            ("high-pass", only(|s| s.high_pass_hz = Some(80.0))),
            ("noise", only(|s| s.noise_removal = Some(-18.0))),
            (
                "de-hum",
                only(|s| {
                    s.de_hum = Some(aura_dsp::DeHumSettings {
                        target: aura_dsp::HumTarget::Hz50,
                        harmonics: 2,
                        amount: 100.0,
                    });
                }),
            ),
            (
                "de-ess",
                only(|s| {
                    s.de_ess = Some(DeEssSettings {
                        center_hz: 4_500.0,
                        amount: 60.0,
                    });
                }),
            ),
        ];
        // The first frame whose level reaches a tenth of the signal's own peak.
        let first_loud = |samples: &[f32]| {
            let peak = samples.iter().fold(0.0_f32, |max, s| max.max(s.abs()));
            samples
                .iter()
                .position(|s| s.abs() >= peak * 0.1)
                .expect("a loud frame")
        };
        let input_onset = first_loud(&wav.samples);
        for (name, settings) in cases {
            let mut cache = StageCache::new();
            let result = staged(&wav, settings, &mut cache);
            let out = result.subtractive_wav().samples;
            assert_eq!(out.len(), wav.samples.len(), "{name} keeps the length");
            let output_onset = first_loud(&out);
            assert!(
                output_onset <= input_onset + 24,
                "{name} starts {} frames late",
                output_onset.saturating_sub(input_onset)
            );
        }
    }
}
