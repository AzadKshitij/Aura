---
title: Aura â€” engineering notes
status: proposed, not yet validated
related: 03-interaction-spec.md, 05-decisions.md
---

# Engineering notes

This is the implementation shape implied by the behavior spec. It is not a final architecture. Anything marked **proposed** needs a benchmark or a spike before it is locked.

## Crate map

| Crate | Owns | Must not |
|---|---|---|
| `aura-app` | Process, window lifecycle, command routing, wiring | Contain Rune view code |
| `aura-ui` | Rune views, theme, input mapping, view models | Leak Rune types to other crates |
| `aura-doc` | Project, take metadata, edit list, undo, autosave, the single render path (model noise, then DSP passes), the import pipeline (decode with caps, mono downmix, resample, working-copy write, `origin`) | Touch the audio device |
| `aura-audio` | Output device, transport, preview cache, scheduling | Decode or write files |
| `aura-record` | WASAPI capture (mic and loopback), levels, device events | Apply cleanup |
| `aura-dsp` | Trim, fade, normalize, gain, de-hum, de-ess, loudness, sample-rate conversion for import (D-27) | Know about the UI |
| `aura-ai` | Denoise backend trait + model registry, embedded noise model, the external DeepFilterNet CLI adapter, explicit model downloader, strength mapping, resampling, model metadata | Block the audio callback; touch the UI; touch the network except for explicit user-initiated model downloads (D-20) |
| `aura-io` | WAV/MP3/FLAC read (Symphonia for FLAC and MP3, the existing reader for WAV) and write, paths, recovery, export | Own playback |
| `aura-wave` | Peak pyramids, waveform geometry, hit testing | Render widgets |

Rune appears only in `aura-ui`. `aura-app` passes plain data and commands across the boundary. Every crate keeps `#![forbid(unsafe_code)]`; the LADSPA helper that needed `unsafe` was withdrawn with D-20's narrowing.

**Packaging invariant.** Production discovers the external tool relative to the installed app directory: `tools/deep-filter.exe` beside the `aura-app` executable (D-20). `AURA_TOOLS_DIR` and `AURA_DEEP_FILTER_EXE` override that layout for development and tests; no machine-specific absolute path is a production default. The backend chosen in the Cleanup model list is saved in `%APPDATA%\Aura\denoise-backend.txt` (`AURA_SETTINGS_DIR` overrides the folder) and restored at startup; `AURA_DENOISE_BACKEND` still wins over the saved file. A model downloaded from that list lands in the same `tools/` directory and is verified against a pinned SHA-256 before it is used.

## Data model

```rust
struct Project {
    take: Take,
    edits: Vec<EditOp>, // ordered; a Cleanup pass may appear more than once
}

struct Take {
    source: PathBuf,   // immutable WAV (the working copy, for an import)
    origin: Option<PathBuf>, // untouched original an import came from (D-27)
    sample_rate: u32,
    channels: u16,     // mono in v1
    frames: u64,
}

enum EditOp {
    Trim { range: Range },
    RippleDelete { range: Range },
    Silence { range: Range },
    Fade { range: Range, kind: FadeKind, curve: Curve },
    Gain { range: Range, db: f32 },
    Normalize { range: Range, target: Target },
    Cleanup { settings: CleanupSettings },
    Paste { at: Frame, source: ClipId },
}
```

- The source is read-only. Every edit is a range operation on the edit list.
- An import's `source` is its working copy under `%APPDATA%\Aura\imports` (`AURA_IMPORTS_DIR` overrides the folder); `origin` is metadata only and the original is opened read-only, never for writing (D-27).
- `Cleanup` passes stack in list order: a second Apply appends another pass and processes the first pass's output (D-24). `Remove last cleanup` removes the most recent pass; each pass is one undo step.
- Undo stores edit-list snapshots. They are small because the audio is not copied.
- Selection, zoom and playhead live in the UI and are not serialized.
- Autosave writes `<take>.aura` atomically (temp file, then rename). Keep a schema version.

## Pipelines

**Record.** Device â†’ 10 ms chunks â†’ ring buffer â†’ WAV writer (24-bit PCM, 48 kHz mono, **proposed**) plus an incremental peak builder â†’ UI at 30 fps. Stop writes the RIFF sizes, flushes, then finalizes peaks. Capture and writing happen off the UI thread.

**Import.** Read the chosen WAV, FLAC or MP3 in `aura-io` (Symphonia for FLAC and MP3, the existing WAV reader for WAV) with the caps applied while decoding: stop past 2 hours of decoded audio or a 4 GiB input and write nothing (D-27). Downmix to mono by channel average, resample to 48 kHz in `aura-dsp`, then write the F32 working WAV atomically (`.part`, then rename) into `%APPDATA%\Aura\imports`, save its `.aura` beside it, and record `origin`. The original is opened read-only and the whole conversion runs off the UI thread, so a failed or cancelled import leaves no working file (D-18, D-27).

**Preview.** Source â†’ edit list â†’ f32 segment â†’ preview cache. Cache key: take id + edit-list hash + range + cleanup settings. Playback streams from the cache, so transport never waits on DSP.

**Cleanup preview.** Render the range once on a worker (D-18), apply the enabled passes in order, cache the result. The before/after view uses the original and cleaned caches; the divider only changes what is drawn. A preview render that is still running shows a processing line and never blocks a frame.

**Edit refresh.** Every edit commits to the edit list immediately, then a worker renders a clone of the project and builds peaks. The UI keeps painting the previous peaks plus a processing line and swaps the result in when it lands, keyed by a generation so a superseded render is discarded. Export waits for a pending render instead of encoding stale audio.

**Export.** Offline worker renders the edit list to the chosen encoder. WAV is streamed; MP3 and FLAC use the same render path. Progress every 100 ms. Cancel sets an atomic flag and deletes the `.part`.

**Playback.** WASAPI shared mode, 10 ms buffer, target under 20 ms latency (**proposed**). Transport commands cross to the audio thread through a lock-free queue. Stop returns to the start position; the second stop goes to zero.

## Performance budgets

| Path | Budget |
|---|---|
| Click to sound | < 50 ms |
| Zoom and scroll | < 16 ms per frame |
| Record UI | 30 fps, no dropped seconds |
| Peak build | < 100 ms per minute |
| Cleanup preview | < 300 ms after a change |
| Noise model | at least 10Ã— realtime, mono 48 kHz |
| UI poll while a worker renders | < 50 ms per call |
| Export WAV | â‰¥ 20Ã— realtime |
| Export MP3 | â‰¥ 5Ã— realtime |
| Memory, 1 h take | < 250 MB, peaks included |

`cargo run --release -p aura-bench` measures the rows a library crate can reach (peak build, zoom columns, noise model, cleanup preview on the 7 s sample, WAV/FLAC export) and lists the rest as `n/a` with the reason; `-- --check` exits 1 on a failed budget and `-- --minutes 60` runs the peak rows on a 1 h take. `-- --minutes 60 --write-wav take.wav` writes a synthetic take instead, for checks in the running app. Click to sound and Record UI fps need the running app and are not covered. Measured 2026-12-11 with `aura-app --open` on a 1 h mono 48 kHz take: **the memory budget fails** (recorded as unmet by D-37; fix plan in `09-memory-plan.md`), 1.46 GB private steady state after open (idle app 130 MB) and a 2.6 GB peak while opening, against 250 MB. The editor holds the source `Wav` and the rendered `Wav` as whole `f32` buffers (691 MB each). After Slice 17 (shared source, import without copies) the same take measures **801 MB private steady and 812 MB peak** at open, still over 250 MB until the source moves to disk (Slice 18). A whole-take Cleanup peaks at 4.1× the take after Slice 17B (451 MB for a 110 MB take; was 9.1×). MP3 export is not measured because `aura-io` has no MP3 encoder yet.

## Testing

- **Unit:** range math, edit-list application, undo/redo, zero-crossing snap, WAV round-trip, resampling.
- **Import:** committed FLAC and MP3 fixtures (44.1 kHz mono) and the stereo 44.1 kHz WAVs written by the `aura-doc` tests run through the pipeline and assert a mono 48 kHz F32 working WAV, an unchanged hash of the input, `origin` set and the `.aura` beside the working file. The caps are exercised with scaled-down limits (0.001 s, 0.5 s and 1 s, and 1000 bytes) plus the decode-time cap on a real 3 s MP3 written without an Xing header, so no multi-hour or 4 GiB file is needed; a corrupt and a cancelled import each assert no working file is left behind (D-27).
- **Golden audio:** fixed WAV through trim, fade, normalize, gain and each cleanup pass; compare peak, RMS and sample hash where deterministic. The denoiser has its own golden tests in `crates/aura-ai/tests`: length, finiteness, determinism, a noise-only RMS drop and a speech-like retention tolerance, plus the amount-to-strength mapping.
- **Responsiveness:** a UI test holds a worker busy on a long take and asserts the poll callback returns in under 50 ms with the processing indicator set.
- **External denoisers:** adapter tests against a fake child process cover success, missing model, non-zero exit, crash mid-render and timeout, and assert Cleanup falls back to the embedded backend in each failure. Real-tool smoke tests (`deep-filter.exe`) run only when the explicit `AURA_DEEP_FILTER_EXE` override is set, and are skipped with a `SKIP:` line by the default `cargo test --workspace` (D-20). Downloader tests run against a local HTTP server with a fixture file, never an external network, and cover cancel, bad checksum and progress, `Range` resume, a server that ignores the range, a slow body that is not cut off by a total timeout, and a stalled body that times out; a pinned-download smoke stays skipped unless `AURA_DOWNLOAD_SMOKE=1`.
- **Real recording:** a gated test (`AURA_REAL_RECORDING` plus `AURA_REAL_CLEAN`) runs a noisy take and its clean reference through the registry and reports the SNR, the quiet-window noise floor and the speech correlation for RNNoise and the CLI. It writes every cleaned take to `%TEMP%` for listening, so a regression in noise removal is measurable, not just "the file was written".
- **Integration:** record 5 s â†’ select â†’ trim â†’ clean â†’ export â†’ reopen; assert file sizes and durations.
- **UI:** view-model tests for every requirement ID. If Rune has no headless harness, test the view model and keep rendering thin.
- **Benchmarks:** playback latency, preview time, export speed, peak build.
- **Acceptance:** run every scenario in `03-interaction-spec.md` before calling v1 done.

## Build order

1. `aura-io` + `aura-wave` + `aura-doc`: open a WAV, build peaks, apply an edit list, undo.
2. `aura-ui` shell + Edit: waveform, selection, trim, undo, transport layout.
3. `aura-record` + Record: capture, live waveform, stop, save.
4. `aura-audio`: playback, transport, follow.
5. `aura-dsp` + Cleanup: fade, normalize, gain, de-hum, de-ess, loudness.
6. `aura-ai`: embedded noise model, strength mapping, then Cleanup uses it (D-16). No required first-run install (D-17). The external DeepFilterNet CLI adapter and the explicit downloader follow once the embedded path is green (D-20).
7. Export: WAV, MP3, FLAC, progress, done, errors.
8. Import (D-27): WAV, FLAC and MP3 decode, the mono/48 kHz conversion, the caps, the working copy and `Recent`. Do this before the polish pass, so the drop overlay and the replace confirmation land on a working import.
9. Polish: keyboard map, confirmations, recovery, performance.

## Open engineering questions

1. **Mono or stereo system audio?** v1 assumes mono for a simple edit model; downmixing loopback loses spatial information.
2. ~~**Model and runtime.**~~ Answered by D-16: `nnnoiseless` (BSD-3) with embedded Xiph weights, pure Rust, in `aura-ai`.
3. **Rune revision.** Pin the `dev` commit and record it in the workspace. Check whether waveform drawing needs a custom paint path.
4. **Playback backend.** WASAPI directly or `cpal`; loopback capture likely needs the `wasapi` crate regardless.
5. **MP3 encoder.** Bundle LAME or use a Rust encoder; confirm licensing and size.
6. **Crash safety.** Autosave keeps the edit list on disk and the source WAV intact; a launch starts on Record (D-26). A recovery entry on next launch is not part of v1.
7. **Project format.** JSON is easy; a binary format is faster for long edit lists. Start with JSON plus a version field.
