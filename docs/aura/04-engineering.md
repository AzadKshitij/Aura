---
title: Aura — engineering notes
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
| `aura-doc` | Project, take metadata, edit list, undo, autosave, the single render path (model noise, then DSP passes) | Touch the audio device |
| `aura-audio` | Output device, transport, preview cache, scheduling | Decode or write files |
| `aura-record` | WASAPI capture (mic and loopback), levels, device events | Apply cleanup |
| `aura-dsp` | Trim, fade, normalize, gain, de-hum, de-ess, loudness | Know about the UI |
| `aura-ai` | Denoise backend trait + model registry, embedded noise model, external DeepFilterNet adapters (EXE, LADSPA client), explicit model downloader, strength mapping, resampling, model metadata | Block the audio callback; touch the UI; touch the network except for explicit user-initiated model downloads (D-20) |
| `aura-ladspa-host` | LADSPA FFI in a separate process, crash containment, `deep_filter_mono` / `deep_filter_stereo` descriptors | Hold app state; be linked into the main binary |
| `aura-io` | WAV/MP3/FLAC read and write, paths, recovery, export | Own playback |
| `aura-wave` | Peak pyramids, waveform geometry, hit testing | Render widgets |

Rune appears only in `aura-ui`. `aura-app` passes plain data and commands across the boundary. `aura-ladspa-host` runs as a child process (D-20) and is the only crate allowed `unsafe`; `aura-app` and `aura-ai` keep `#![forbid(unsafe_code)]`.

**Packaging invariant.** Production discovers the external tools relative to the installed app directory: `tools/deep-filter.exe`, `tools/deep_filter_ladspa.dll` and `tools/aura-ladspa-host.exe` beside the `aura-app` executable (D-20). `AURA_TOOLS_DIR`, `AURA_DEEP_FILTER_EXE`, `AURA_DEEP_FILTER_LADSPA_DLL` and `AURA_LADSPA_HOST_EXE` override that layout for development and tests; no machine-specific absolute path is a production default. The backend chosen in the Cleanup model list is saved in `%APPDATA%\Aura\denoise-backend.txt` (`AURA_SETTINGS_DIR` overrides the folder) and restored at startup; `AURA_DENOISE_BACKEND` still wins over the saved file. A model downloaded from that list lands in the same `tools/` directory and is verified against a pinned SHA-256 before it is used.

## Data model

```rust
struct Project {
    take: Take,
    edits: Vec<EditOp>,
    cleanup: Option<CleanupSettings>, // one adjustable operation
}

struct Take {
    source: PathBuf,   // immutable WAV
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
- `Cleanup` is one entry. Reapplying replaces its settings; it never stacks.
- Undo stores edit-list snapshots. They are small because the audio is not copied.
- Selection, zoom and playhead live in the UI and are not serialized.
- Autosave writes `<take>.aura` atomically (temp file, then rename). Keep a schema version.

## Pipelines

**Record.** Device → 10 ms chunks → ring buffer → WAV writer (24-bit PCM, 48 kHz mono, **proposed**) plus an incremental peak builder → UI at 30 fps. Stop writes the RIFF sizes, flushes, then finalizes peaks. Capture and writing happen off the UI thread.

**Preview.** Source → edit list → f32 segment → preview cache. Cache key: take id + edit-list hash + range + cleanup settings. Playback streams from the cache, so transport never waits on DSP.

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
| Noise model | at least 10× realtime, mono 48 kHz |
| UI poll while a worker renders | < 50 ms per call |
| Export WAV | ≥ 20× realtime |
| Export MP3 | ≥ 5× realtime |
| Memory, 1 h take | < 250 MB, peaks included |

## Testing

- **Unit:** range math, edit-list application, undo/redo, zero-crossing snap, WAV round-trip, resampling.
- **Golden audio:** fixed WAV through trim, fade, normalize, gain and each cleanup pass; compare peak, RMS and sample hash where deterministic. The denoiser has its own golden tests in `crates/aura-ai/tests`: length, finiteness, determinism, a noise-only RMS drop and a speech-like retention tolerance, plus the amount-to-strength mapping.
- **Responsiveness:** a UI test holds a worker busy on a long take and asserts the poll callback returns in under 50 ms with the processing indicator set.
- **External denoisers:** adapter tests against a fake child process and a fake plugin cover success, missing model, non-zero exit, crash mid-render and timeout, and assert Cleanup falls back to the embedded backend in each failure. Real-tool smoke tests (`deep-filter.exe`, the LADSPA DLL, the `aura-ladspa-host` helper) run only when the explicit `AURA_DEEP_FILTER_EXE`, `AURA_DEEP_FILTER_LADSPA_DLL` / `AURA_LADSPA_HOST_EXE` overrides are set, and are skipped with a `SKIP:` line by the default `cargo test --workspace` (D-20). Downloader tests run against a local HTTP server with a fixture file, never an external network, and cover cancel, bad checksum and progress.
- **Integration:** record 5 s → select → trim → clean → export → reopen; assert file sizes and durations.
- **UI:** view-model tests for every requirement ID. If Rune has no headless harness, test the view model and keep rendering thin.
- **Benchmarks:** playback latency, preview time, export speed, peak build.
- **Acceptance:** run the ten scenarios in `03-interaction-spec.md` before calling v1 done.

## Build order

1. `aura-io` + `aura-wave` + `aura-doc`: open a WAV, build peaks, apply an edit list, undo.
2. `aura-ui` shell + Edit: waveform, selection, trim, undo, transport layout.
3. `aura-record` + Record: capture, live waveform, stop, save.
4. `aura-audio`: playback, transport, follow.
5. `aura-dsp` + Cleanup: fade, normalize, gain, de-hum, de-ess, loudness.
6. `aura-ai`: embedded noise model, strength mapping, then Cleanup uses it (D-16). No required first-run install (D-17). External DeepFilterNet adapters (EXE, then `aura-ladspa-host`) and the explicit downloader follow once the embedded path is green (D-20).
7. Export: WAV, MP3, FLAC, progress, done, errors.
8. Polish: keyboard map, confirmations, recovery, performance.

## Open engineering questions

1. **Mono or stereo system audio?** v1 assumes mono for a simple edit model; downmixing loopback loses spatial information.
2. ~~**Model and runtime.**~~ Answered by D-16: `nnnoiseless` (BSD-3) with embedded Xiph weights, pure Rust, in `aura-ai`.
3. **Rune revision.** Pin the `dev` commit and record it in the workspace. Check whether waveform drawing needs a custom paint path.
4. **Playback backend.** WASAPI directly or `cpal`; loopback capture likely needs the `wasapi` crate regardless.
5. **MP3 encoder.** Bundle LAME or use a Rust encoder; confirm licensing and size.
6. **Crash recovery.** Autosave covers the edit list; decide whether a partial recording gets a recovery entry on next launch.
7. **Project format.** JSON is easy; a binary format is faster for long edit lists. Start with JSON plus a version field.
