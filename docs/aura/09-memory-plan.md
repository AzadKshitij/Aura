---
title: Aura — Memory plan (Slices 17–22)
status: D-37 accepted 2026-12-11 (Phase A first, Phase B decided after measuring); Slices 17A and 17 landed; Slice 17B done, uncommitted; 18 not started
related: 01-product.md, 04-engineering.md, 05-decisions.md, 08-cleanup-redesign-plan.md
---

# Memory plan — a 1 h take in 250 MB

## 1. The problem, measured

`aura-app --open` on a 1 h mono 48 kHz take (691 MB as `f32`), release build, 2026-12-11, sampled with `crates/aura-bench/measure-app-memory.ps1`:

| State | Private memory | Budget (`04` § Performance budgets) |
|---|---|---|
| Idle app, no take | 130 MB | — |
| Peak while opening | 2.6 GB | — |
| Steady, take open, no edits | 1.46 GB | 250 MB |

The UI stayed responsive throughout. The budget fails by about 6×, and the spec allows imports up to 2 h (about 3 GB steady, over 5 GB at peak).

## 2. Where the copies are

Read from the code, not yet profiled. `T` is one whole take as `f32` (691 MB per hour).

| # | Copy | Where | Lives |
|---|---|---|---|
| 1 | Source `Wav` | `open_wav` → `read_wav` → `Project::new` (`edit.rs`, `aura-doc/src/lib.rs`) | as long as the project |
| 2 | Rendered `Wav` | `Project::render_with` starts with `source.samples.clone()`, even with no edits | as long as the take (held in an `Arc` by the UI, player, export) |
| 3 | Project clone per edit | `schedule_refresh` does `loaded.project.clone()`, which clones the source | transient, every edit |
| 4 | Project clone per autosave | `autosave.rs:244` `project.clone()` to write a few KB of JSON | transient, every autosave |
| 5 | Render buffer per edit | `render_with` clones the source again while the old rendered take is still alive | transient, every edit |
| 6 | Playback copies | `prepare_playback_wav` resamples when the device is not 48 kHz, stretches above 1.01× (`aura-audio/src/output.rs`) | while playing |
| 7 | Cleanup Apply, and any edit refresh with a Cleanup in the list | `cleanup_wav` and `Project::render` clone, deinterleave per channel, and every pass allocates its output; the RNNoise path alone keeps about seven take-sized buffers (`embedded_denoise`, `model_pass`, `run_model`) | transient. **Measured: peak working set 9.1× the take** (1001 MB for a 110 MB take, 504 MB for a 55 MB take), so about 6.3 GB for 1 h (extrapolated, not run at 1 h) |
| ? | About 1 T unexplained at open | the 2.6 GB peak is 3.75 T; copies 1 and 2 are 2 T | transient; found in Slice 17 as two clones in `import_audio_limited` |

Steady state today is copies 1 + 2 = 2 T. An edit briefly holds 1, 2, 3 and 5 together, about 4 T (2.8 GB for 1 h) before the old render is released.

A second cost has the same cause. Every edit re-renders the whole take from the source, so one `Gain` on 5 s of a 1 h take re-applies every earlier edit. With a Cleanup in the list that is every cleanup pass over the whole hour. Measured with `aura-bench --cleanup-memory`: all seven passes took 3.5 s on 5 min and 10.8 s on 10 min of audio (86× and 56× realtime). That is roughly 40–65 s per edit on 1 h and about 6 GB of peak memory, extrapolated and not run at 1 h; the step from 5 to 10 min was worse than linear and I have not explained why. It runs on a worker (D-18), so the UI stays up, but the result is late and the memory spike is real.

## 3. Why a quick fix cannot reach 250 MB

A take held as one `f32` buffer is 691 MB per hour, so any design with one whole-take buffer misses 250 MB. In-memory fixes get to about 1 T steady; reaching the budget needs the take to stay on disk and be read in blocks. That gives two phases:

- **Phase A, Slices 17–18.** Remove the copies. No format or UI change. About 1 T steady (0.85 GB for 1 h with the 130 MB idle app), and up to 2 T (1.5 GB) while an edit renders.
- **Phase B, Slices 19–22.** Block-based render. Meets the 250 MB budget and removes the per-edit full re-render.

## 4. Reference: how Audacity handles a 1 h take

Design reference only. Audacity is GPL: copy no code. These notes come from another session that read Audacity's source on GitHub; I did not read it myself. Items marked **[unverified]** came from truncated pages.

| Stage | Audacity | This plan |
|---|---|---|
| Open | Reads the block index, not audio: about 600 blocks for 1 h mono at 44.1 kHz, one small metadata query each. **[unverified]** for the open path itself | Phase A still reads the whole source at open (Slice 18). Only Phase B plus the peaks sidecar opens by reading metadata |
| Storage | A track is a list of immutable blocks of 131,072–262,144 samples (3–6 s), stored as SQLite rows | Immutable source file plus an edit list; baked cleanup in cache files (Slices 19, 22) |
| Waveform | Each block stores min/max/RMS per 256 and per 65,536 samples; the coarser summary is used when one pixel covers that many samples, raw samples below 256 | `Peaks` already has a min/max pyramid; Slice 21 persists it as a sidecar |
| Reads | No block cache: a partial read pulls the whole block (up to 1 MiB), so deep zoom on a long file is costly | Slice 19: capped block cache |
| Delete, cut, paste | Interior blocks are re-referenced; only the two boundary blocks are rewritten | Piece table (Slice 20); nothing is rewritten, the source is immutable |
| Gain, fade, silence | Rewrites only the selected range as new blocks; silence uses shared blocks with no data on disk. Earlier edits are never replayed | Range operations evaluated per block (Slice 20); see the edit-model choice in §7 |
| Undo | A new block list sharing the same block objects; a block is deleted when its last reference goes | Already so for the edit list: undo snapshots hold edits and markers, never audio |
| Playback | A ring buffer per channel of about 0.25 s; a worker ticks every 10 ms and tops up in 50 ms batches; on underrun the callback outputs zeros | Slice 21 starting values; validate by measurement |
| Resample, speed | A mixer resamples to the device rate per block; speed is a time-warp envelope. No pitch-preserving stretch seen in the files read | Aura keeps pitch at 1.25×–2×, so `time_scale_speech` must run per block around the playhead |
| Effects | Not read. **[unverified]** time-stretch and pitch work in 1,024-frame chunks | Slice 22 |

What this plan takes from it:

- **Peaks sidecar.** Audacity stores summaries with the blocks. For Aura, write `<take>.peaks` keyed on the source's size, modification time and a format version. `Peaks::build` is cheap (1.4 ms/min in the benchmark), so what the sidecar saves is the read of the whole file at open. Peaks over a range an edit changed are recomputed; the rest come from the sidecar.
- **Playback numbers** as a starting point (§6, Slice 21). Aura's player reads an `Arc<Wav>` today, so it cannot underrun; a ring buffer can, so underruns become something to test.
- **Smaller blocks.** Audacity's 3–6 s blocks suggest the block store should read about 1 MB at a time, not 4 MB, so a seek or deep zoom touches less data (Slice 19).

What it does not change:

- **Edits stay non-destructive.** Audacity rewrites the selected range; Aura keeps an immutable source and an edit list, so every action stays reversible until export and `.aura` stays a few KB (`01-product.md`, success criteria). The cost is the per-edit re-render in §2, which Slices 20 and 22 remove.
- **Audacity has no cache for partial reads and no pitch-preserving speed.** The cache is this plan's own design, and block-wise stretch is still the hard part of Slice 21.

### Storage engine: Audacity's SQLite blocks or plain files

Audacity keeps audio in the `.aup3` project, a SQLite database with one row per sample block. Each block also stores min/max/RMS summaries at two zoom levels. The database runs in WAL mode with `synchronous=NORMAL`, SQLite's automatic checkpointing is off, a dedicated thread does non-blocking checkpoints so disk stalls never reach the audio path, and closing the project waits for pending checkpoints and truncates the log.

**Verdict: do not store Aura's audio in SQLite.** It is the right engine for Audacity's model and the wrong one for ours.

Why it fits Audacity: audio there is mutable. Edits replace blocks, undo shares blocks between snapshots, and the project is one file that must survive a crash mid-edit. A transactional store solves all three.

Why it does not fit Aura:

| Concern | SQLite blocks | Plain files (this plan) |
|---|---|---|
| Is audio ever rewritten? | Yes, that is the design | No. The source is immutable and edits are an edit list (`01-product.md`, `03` MOD-04), so there is nothing to make transactional |
| Range reads | Whole block per partial read unless incremental blob I/O is used | WAV frame `n` sits at header + `n` × 4 bytes, so an exact range is one `seek_read` |
| The take as a file | Audio lives inside the database; other tools need an export | A take is a standard WAV (glossary: "Take", "Source"); an import's original is never modified (D-27) |
| Existing readers | `hound`, `symphonia`, `ebur128` and the FLAC encoder read files, not blobs | Unchanged |
| Moving parts | WAL and shared-memory files beside the project, plus Audacity's own checkpoint thread (the cost its design had to work around) | Temp file plus rename, already used by `.aura` autosave (`atomic_write`) and export |
| Dependency | A wrapper over C SQLite (for example `rusqlite` with the bundled library), which needs a C compiler and conflicts with the rule in `07` § 0 against dependencies that require `unsafe` | None new |
| Summaries beside audio | Stored per block | The peaks sidecar in Slice 21 does the same job |

Measured on this machine (`take-1h.wav`, 691 MB, `seek_read`, Windows, release build; the file was recently read, so the OS cache is warm and a cold disk will be slower):

| Read | Median | p99 |
|---|---|---|
| Random 48 KB (one playback ring refill) | 0.29 ms | 0.57 ms |
| Random 1 MB (one block) | 1.3 ms | 2.4 ms |
| Random 4 MB | 2.4 ms | 6.4 ms |
| Whole 1 h file, sequential | 0.19 s | — |

So a range read from the WAV is nowhere near the 50 ms click-to-sound budget. Slice 19 re-measures cold-cache reads before it sets the block size; if a cold random 1 MB read has a median over about 10 ms, revisit this choice.

What SQLite would genuinely give Aura, and what to do instead:

- **One-file project.** `.aura` and its WAV are two files joined by a relative path, so they can be separated. This is a known trade-off of D-26 and D-27, not a reason to move the audio.
- **Atomic multi-part updates.** The edit list is one small JSON file written with temp plus rename. Cache files (baked cleanup, peaks) are derived and rebuildable, so a torn one is detected by its key and thrown away.
- **Crash recovery while recording.** This is the one real gap, and the fix is small (next).

Revisit if any of these appear: audio that is rewritten in place (for example committing a cleanup into the source), multitrack (a non-goal in `01-product.md`), a requirement for a single-file project, or cold-read measurements that miss the budget.

**Found while checking: a recording killed mid-take cannot be opened.** The Record screen writes the take through `WavWriter`, which writes a placeholder header (`data` size 0) and patches the sizes only in `finish` or `Drop` (`aura-io/src/wav.rs`). A hard kill, power loss or cable pull skips both. A probe that wrote 5 s and skipped `Drop` left a 958,532-byte file, about 5 s of audio, and `read_wav` returned "data chunk contains no audio". This was simulated by leaking the writer, not by killing a process. It conflicts with the success criterion "No take is lost to a crash, a cable pull or a closed window" (`01-product.md`) and is not covered by acceptance scenario 10, which tests an edited take.

## 5. Phase A — remove the copies

### Slice 17A — Crash-safe recording (independent, do first)

Two options, either is small, and neither needs a database:

- **Patch the header while recording.** After every second of audio, `WavWriter` seeks back, writes the RIFF and `data` sizes for the frames committed so far, flushes and seeks forward. A kill then loses at most the last second.
- **Recover on open.** When `read_wav` finds a `data` size of 0 and bytes after the header, treat the rest of the file as audio, rounded down to whole frames. A header that declares more audio than the file holds stays an error, because that is a damaged copy, not an unfinished take. This also rescues takes already recorded this way.

Recommendation: both. The patch bounds the loss, and recover-on-open handles the old files and any path the patch misses. Acceptance: a test that leaks a `WavWriter` after writing 5 s and then reads back at least 4 s; a real-process kill test is a manual check with `taskkill /F` on the running app mid-recording, recorded in the slice report. Add the case to the `03` acceptance list as scenario 11.

**As landed (2026-12-11, `31c62c6`).** `WavWriter::checkpoint_every(seconds)` patches the header through `hound`'s `flush`, which writes the buffered audio before the sizes, so the header never declares bytes the file lacks; the Record screen turns it on at 1 s (`RECORDING_CHECKPOINT_SECS`), and export leaves it off. Recovery is `aura-io/src/recover.rs`: the decoder is handed a read-only view of the file with the two size fields corrected, so nothing on disk is rewritten; it applies to every WAV read, including `probe_audio`. Requirement REC-13 and acceptance scenario 11 are in `03`. Six tests cover it in `aura-io/tests/wav.rs` (both sample formats, checkpoint exactness, file untouched, probe, empty take, truncated copy still an error). `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass. Real kill test (`crates/aura-bench/kill-recording-test.ps1`, release app, 6 s recording, `Stop-Process -Force`): the file held 529,068 bytes, the header declared 447,104 bytes of audio (5.07 s), and Aura read 223,552 frames (5.07 s). The last patch was about 0.9 s before the kill and the audio after it is on disk but not read; reading it would need a rule for trailing bytes that is not worth it at a 1 s bound. Recorded takes are 16-bit PCM at the device rate (44.1 kHz here); a take killed before its first patch (header `data` size 0) is recovered by the second mechanism, covered by the unit tests but not by the real kill.

### Slice 17 — Stop the clones

- `Project.source` becomes `Arc<Wav>`. `Project::clone` then costs the edit list and markers, which removes copies 3 and 4 with no change to autosave or the render worker.
- `Project::render_shared() -> Arc<Wav>` returns the source `Arc` itself when the edit list is empty, and a new buffer otherwise. `rendered_take` uses it, so an unedited take is 1 T, not 2 T. `render` and `render_reporting` stay as they are for tests and export.
- Find and remove the unexplained copy at open (`read_wav` growth, `mono_samples`, loudness measurement). Profile first; do not guess.
- Add GLB-08 Memory to `03` and the `04` row with the measured figures.

Acceptance: a `ptr_eq` test that an unedited render shares the source (same style as `edit.rs` ~16145); a test that `Project::clone` does not copy samples; app memory on the 1 h take at most 0.9 GB steady unedited and 1.5 GB peak at open.

**As landed (2026-12-11, uncommitted).**

- `Project.source` is an `Arc<Wav>` (`from_shared`, `source_arc`), so cloning a project costs the edit list and markers only.
- `render_shared`/`render_shared_reporting` return the source `Arc` itself when the edit list is empty. The editor's cached take, the audio output and the preview all use them.
- `read_wav` reserves its decode buffer at the exact length (capped by the file size, so a header that lies cannot make it reserve more).
- The unexplained copy was in import, found by reading the code: `import_audio_limited` cloned the mono take in `downmix` and again in `resample_to`, which returns a copy when the length already matches. A take at 48 kHz mono is now moved through both.
- Tests: four in `aura-doc` (clone shares the source, an unedited render is the source, an edited render is a new matching buffer, editing a clone leaves the original alone), one in `aura-ui` (`ptr_eq` of the cached take and the project source, unequal after a Gain edit), two in `aura-io` (exact reservation, lying header). `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass.
- **Measured** (`measure-app-memory.ps1`, release app, 1 h mono 48 kHz take = 691 MB): steady **801 MB private** (was 1.46 GB), peak **812 MB** (was 2.6 GB; 2.1 GB after the shared render alone, before the import fix). Both meet the acceptance figures. The 250 MB budget still fails until Slice 18 moves the source to disk. An edited take still costs a second buffer, which Slice 18 and Phase B address.

### Slice 17B — Cut cleanup temporaries

Phase A as first written did not touch the largest spike: a cleanup over a take peaks at 9.1× the take (§ 2, item 7), about 6 GB for 1 h, whatever Slices 17 and 18 do. Without changing any output:

- `embedded_denoise`: drop `dry` once `dry_at_rate` exists (they are the same buffer at 48 kHz, so do not clone it), lift and scale in place, reuse one buffer for `in_buf` and `out_buf`, and apply the wet/dry mix into the existing buffer.
- `cleanup` in `aura-doc` and `apply_cleanup` in `aura-dsp`: stop collecting a per-channel copy for a mono take, and drop each pass's input before the next pass allocates.
- Passes that return a new `Vec` stay as they are unless a profile shows a copy that cannot be avoided.

Acceptance: the existing golden tests pass unchanged (output sample for sample); `measure-cleanup-memory.ps1` on a 10 min take reports a peak of at most 5× the take (from 9.1×). A deeper cut needs the streaming passes of Slice 22.

**As landed (2026-12-11, uncommitted).**

- `embedded_denoise` (`aura-ai`): the sanitised buffer is moved, not cloned, at 48 kHz and dropped as soon as a resample exists at any other rate. `run_model` lifts and scales one 480-frame window at a time into a small buffer, so `lifted` and `in_buf` no longer exist, and it turns its output back to the input level in place. The wet/dry mix is written into the dry buffer. At most two whole-take buffers are live in the denoiser (was five to six).
- `apply_cleanup_owned` (`aura-dsp`) takes the buffer by value, so a take is not copied before its first pass; `apply_cleanup` is a thin wrapper. `normalize_loudness` applies its gain in the sanitised buffer instead of a third copy, which was the peak at the limiter.
- `cleanup` (`aura-doc`) takes `&mut Vec<f32>` and moves a mono take out of `samples` and back instead of collecting a copy.
- Not changed: passes still return a new `Vec` (each pass holds its input and output together), the preview's staged path (`stages.rs`, short samples only), and `cleanup_wav`, which clones the rendered take it is given.
- Tests: `the_lean_denoiser_matches_the_buffer_per_stage_one_bit_for_bit` keeps a copy of the old pipeline and compares `to_bits` over six lengths and rates (whole windows, ragged tail, shorter than a window, one sample, 44.1 kHz, 16 kHz) at three strengths; `the_owned_entry_point_gives_the_same_samples` in `aura-dsp`. Every existing golden test passes unchanged. `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass.
- **Measured** (`measure-cleanup-memory.ps1`, release `aura-bench`, 10 min mono 48 kHz take = 110 MB, all seven passes on, process working set including the bench's own copy of the take): Apply **451 MB, 4.1×**; edit-refresh render **451 MB, 4.1×**; was 1001 MB, 9.1×. Cleanup time is unchanged (5.8 s and 6.0 s, was 5.5 s and 7.6 s). Extrapolated to 1 h: about 2.8 GB, from about 6.3 GB. A 1 h cleanup was not run on this 15 GB machine.
- What is left, from reading the code and not profiled per pass: the loudness limiter holds its input, its output and a whole-take window-peak buffer, and the denoiser holds two. Going below that needs the streaming passes of Slice 22.

### Slice 18 — Source on disk

- `Project` holds a `Source` handle: path, sample rate, channels, frames, and an optional cached `Arc<Wav>`. The source is already an immutable file on disk and `.aura` already stores only a path and the edit list (`project_file.rs`), so no format change.
- A render streams the source from disk into the render buffer, so an edited take is 1 T steady (the rendered buffer), 2 T during an edit (old and new render).

Acceptance: 1 h take at most 0.9 GB steady after an edit and 1.6 GB while an edit renders (no Cleanup in the edit list; 17B covers Cleanup); golden tests unchanged (render output identical sample for sample).

This is the floor for whole-buffer rendering. Slices 17–18 are small enough to land together with the two-slice launch check from `AGENTS.md`.

## 6. Phase B — block-based render

Only worth doing if D-37 keeps the 250 MB budget or per-edit latency on cleaned takes matters. Render, export and cleanup output stays bit-identical to today's, with the current whole-buffer functions kept as the test oracle. Playback speed stretch is the exception (Slice 21): it is stateful, so audio started after a seek is equivalent to the whole-take stretch only after a short settle, not sample for sample.

### Slice 19 — Block store

A `BlockStore` reads `[start, start+len)` frames from a file through a capped block cache (1 MB blocks, about 5.5 s at 48 kHz mono, 64 MB cap; both are starting values to tune by measuring seek and deep-zoom reads). It uses `std::os::windows::fs::FileExt::seek_read`, no `unsafe` and no memory-mapping crate. Used for the source and for baked cleanup files.

### Slice 20 — Render plan

Turn the edit list into a `RenderPlan`: `Delete` becomes a piece table (output frame → source frame), local edits (`Gain`, `Fade`, `Normalize`, `Silence`, `RoomTone`) become range operations, `Cleanup` becomes a baked stage. Until Slice 22 the bake runs today's whole-buffer cleanup and writes the result to its cache file, so memory still spikes to about 9 T (measured, see § 2) during a bake; Slice 22 removes that spike. `plan.render_range(start, len, out)` evaluates one block. `Normalize` needs a peak scan of its range, which is also a block pass.

Acceptance: for generated edit lists, `plan.render_range(0..N)` equals `Project::render()` exactly.

### Slice 21 — Consumers read blocks

- Peaks: `Peaks::build` fed block by block, and recomputed only over the range an edit changed. The source's pyramid is persisted as `<take>.peaks`, keyed on the source's size, modification time and a format version, so opening a take reads the header and the sidecar, not the audio. A missing or stale sidecar is rebuilt in the background.
- Loudness: `ebur128` takes frames incrementally.
- Export: WAV export already writes in blocks (`write_wav_file`), and the FLAC path already pulls blocks through `flacenc`'s `Source::read_samples` (`WavSource`), so both only need their sample source changed from `&wav.samples` to `render_range`. One separate memory cost: `write_flac_file` builds the whole encoded stream in a `ByteSink` and writes it at the end, on the stated assumption that it is a few MB. For 1 h that is on the order of 150–250 MB (estimated, not measured), so write the frames to the `.part` file as they are encoded.
- Playback: `aura-audio` reads blocks through a worker that fills a ring buffer for the audio thread. This is the largest change (`output.rs` is 2460 lines). Today the callback does `try_lock` on a `Mutex<Player>` and `Player::pull` indexes an `Arc<Wav>`, writing silence when the UI holds the lock. Do it in two steps: first put `Player::pull` behind a small `SampleSource` trait whose only implementation is today's in-memory `Wav` (no behaviour change, existing player tests prove it), then add the block-fed ring as a second implementation. `Preview` and the audition swap (`swap_audition`, `adopt`) compare `Arc<Wav>` pointers today and need a source identity that is not a pointer. Speed stretch (`time_scale_speech`, WSOLA) carries `previous_start` from one window to the next, so it can continue across blocks during playback but must cold-start (with its own short fade-in) after a seek. Resampling to the device rate and speed stretch (`time_scale_speech`) must run per block around the playhead instead of over the whole take. Starting values from Audacity's player: a ring of about 0.25 s per channel, a worker tick every 10 ms topping up in 50 ms batches, and zero-fill on underrun. A seek flushes the ring and refills it from the new position.

Acceptance for the slice: click to sound under 50 ms on a 1 h take including the ring refill (the existing budget, now at risk), no underrun while playing, seeking and looping on a 1 h take, and a sidecar-backed open of the 1 h take that reads under 20 MB.

### Slice 22 — Streaming cleanup bake

Each pass gets a block-fed form with explicit state. Read from the code:

- **High-pass, de-hum, de-ess, tone:** filters; state carries over blocks.
- **Leveler:** a measuring pass (RMS of active 20 ms blocks) then a causal pass.
- **Loudness:** a measuring pass (`ebur128`), then a gain and a 5 ms lookahead limiter.
- **Noise, embedded RNNoise (the app's default, `embedded_denoise`):** not frame by frame alone. It first needs two whole-take facts (the all-silent check and `model_gain`, an RMS over the take), then runs the 480-frame model with one frame of latency, then mixes wet and dry. A take that is not 48 kHz is also resampled in and out with the zero-phase sinc in `aura-dsp`, so the streaming form needs a block overlap equal to the kernel half-length to stay identical.
- **Noise, external DeepFilterNet:** takes a whole file and writes one, so it suits the bake as is, fed from the block store.
- **STFT noise gate in `aura-dsp::noise_removal`:** the app's render path does not call it (`aura-doc`'s `cleanup` turns it off and uses the registry), so it stays whole-buffer unless that changes. It would need three passes (energies, profile, gate) because its noise profile comes from the quietest 20% of frames over the whole take. The whole-buffer functions become one-block wrappers, so existing tests stay valid. Cleanup output is written once to a cache file keyed by source id, edit-list prefix and denoise backend. Edits after the Cleanup then cost the edited range only, which removes the 40–65 s per-edit cost measured in § 2 (the bake itself runs once, in the background, and its memory is bounded by the block size).

Acceptance: streaming output equals whole-buffer output exactly for each pass at several block sizes (including one-sample blocks); 1 h take at most 250 MB steady with edits and a baked cleanup.

## 7. Decision (D-37): option 3 accepted

Accepted 2026-12-11: Phase A now, Phase B decided after measuring (see `05-decisions.md`). The options as they were put:

The budget row says 250 MB for a 1 h take and `01-product.md` says "fast is a feature". Choose one:

1. **Keep 250 MB.** Needs Phase B (four large slices, with playback the riskiest). Record the gap until then.
2. **Revise the budget** to "at most 1.3× the take size as `f32`, app included" (about 0.9 GB for 1 h), reachable after Phase A, and lower the import cap from 2 h to match.
3. **Phase A now, decide on B after measuring** edit latency on a cleaned 1 h take in the app. Recommended: A is two small slices that remove most of the memory and the autosave cost, and the measurement settles whether B earns its cost.

### Edit model, a second part of D-37 (applies to Phase B only)

How Slice 20 stores the result of an edit:

- **Lazy plan (as written).** Cheap range edits (`Gain`, `Fade`, `Silence`, `Normalize` once its peak is known) are arithmetic applied while a block is read; only `Cleanup` is materialized. No per-edit files, nothing to clean up, exact by construction. Risk: reading a block replays every edit that covers it, so many stacked edits over one range slow reads.
- **Per-range edit cache (from the Audacity comparison).** Keep the edit list, but when an edit is added, render only its range into its own cache file. Reading takes the newest layer covering a frame; undo drops the file. Edits are never replayed and read cost stays flat. Costs: a `Delete` shifts every later coordinate, so the layers after it need remapping, which the piece table does anyway; `RoomTone` needs a scan of the take at that point in the history; each whole-take edit is a whole-take file on disk, and 100 undo states can pin many of them; the cache must be rebuildable from the edit list because `.aura` stores only the edit list and the source path.

Recommendation: the lazy plan, materializing only costly stages (`Cleanup`, and `Normalize` or `RoomTone` scans if they prove slow). Per-range files add a file lifecycle (undo, crash cleanup, rebuild on reopen) to save replay cost that Slice 20's tests can measure first. If stacked edits make reads too slow, switch to per-range caching for the layers that are slow, behind the same `render_range` interface.

## 8. Verification for every slice

```bash
cargo fmt
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run --release -p aura-bench -- --check
cargo run --release -p aura-bench -- --minutes 60 --write-wav take-1h.wav
powershell -File crates/aura-bench/measure-cleanup-memory.ps1 -Exe target/release/aura-bench.exe -Path apply -Minutes 10
powershell -File crates/aura-bench/measure-app-memory.ps1 -Exe target/release/aura-app.exe -Take take-1h.wav
```

Record the measured private memory in the slice's report, and launch the app after every two landed slices (`AGENTS.md`).
