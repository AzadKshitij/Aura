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
| `aura-doc` | Project, take metadata, edit list, undo, autosave | Touch the audio device |
| `aura-audio` | Output device, transport, preview cache, scheduling | Decode or write files |
| `aura-record` | WASAPI capture (mic and loopback), levels, device events | Apply cleanup |
| `aura-dsp` | Trim, fade, normalize, gain, de-hum, de-ess, loudness | Know about the UI |
| `aura-ai` | Model runtime, noise removal, model install and status | Block the audio callback |
| `aura-io` | WAV/MP3/FLAC read and write, paths, recovery, export | Own playback |
| `aura-wave` | Peak pyramids, waveform geometry, hit testing | Render widgets |

Rune appears only in `aura-ui`. `aura-app` passes plain data and commands across the boundary.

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

**Cleanup preview.** Render the range once, apply the enabled passes in order, cache the result. The before/after view uses the original and cleaned caches; the divider only changes what is drawn.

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
| Export WAV | ≥ 20× realtime |
| Export MP3 | ≥ 5× realtime |
| Memory, 1 h take | < 250 MB, peaks included |

## Testing

- **Unit:** range math, edit-list application, undo/redo, zero-crossing snap, WAV round-trip, resampling.
- **Golden audio:** fixed WAV through trim, fade, normalize, gain and each cleanup pass; compare peak, RMS and sample hash where deterministic.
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
6. `aura-ai`: noise removal and first-run model install.
7. Export: WAV, MP3, FLAC, progress, done, errors.
8. Polish: keyboard map, confirmations, recovery, performance.

## Open engineering questions

1. **Mono or stereo system audio?** v1 assumes mono for a simple edit model; downmixing loopback loses spatial information.
2. **Model and runtime.** Noise removal needs a small, fast, redistributable model. Candidate: DeepFilterNet-class via a Rust runtime; benchmark before lock.
3. **Rune revision.** Pin the `dev` commit and record it in the workspace. Check whether waveform drawing needs a custom paint path.
4. **Playback backend.** WASAPI directly or `cpal`; loopback capture likely needs the `wasapi` crate regardless.
5. **MP3 encoder.** Bundle LAME or use a Rust encoder; confirm licensing and size.
6. **Crash recovery.** Autosave covers the edit list; decide whether a partial recording gets a recovery entry on next launch.
7. **Project format.** JSON is easy; a binary format is faster for long edit lists. Start with JSON plus a version field.
