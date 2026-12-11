---
title: Aura â€” interaction specification
status: v1 behavior contract
related: 01-product.md, 02-design-contract.md, 04-engineering.md
---

# Interaction specification

Requirement IDs are stable. Cite them in commits, tests and reviews. Defaults are marked; change them only through `05-decisions.md`.

## Model

- **MOD-01 One take per window.** Every recording is written to disk immediately in `Documents\Aura Recordings`. Starting a new take never destroys the old file. An imported audio file becomes a working copy (IMP-02); the original is never modified.
- **MOD-02 Immutable source.** The take WAV is never rewritten. Trim, fade, normalize, clip gain and cleanup are ordered entries in an edit list; the waveform renders from that list.
- **MOD-03 Selection and playhead.** A selection is a time range; the playhead is a point. They are independent. Zoom, scroll and selection are view state and never dirty the project.
- **MOD-04 Autosave.** The edit list saves 1 s after the last change to `<take>.aura`, beside the take in `Documents\Aura Recordings`; an import autosaves beside its working WAV in the imports folder (IMP-02). There is no Save dialog and no Save As. A launch always starts on Record; a crash leaves the last autosave on disk (D-26).
- **MOD-05 Undo.** Undo/redo moves a pointer through 100 states. It covers every audio edit and cleanup. It does not cover selection, zoom, scroll or playhead.
- **MOD-06 Export flattens.** Export renders the edit list to a new file. The source and the project stay untouched.
- **MOD-07 One primary action per state.** Record â†’ Clean up â†’ Export. No state shows two competing primary buttons.

## Global

- **GLB-01 Keyboard scope.** Shortcuts work when the window has focus, except while a text field is focused. `Esc` always resolves the topmost layer first: preview â†’ sheet â†’ selection.
- **GLB-02 Toasts.** Destructive actions show a 6 s toast at bottom-left with `Undo`. Hover pauses the timer. One toast at a time; a new one replaces the old.
- **GLB-03 Errors.** Recoverable errors are inline rows with one recovery action. Only discard, new-recording and a drop that replaces the open take use a modal confirmation.
- **GLB-04 Confirmations.** Three: discard a take, start a new recording over an existing one, and replace the open take with a dropped file (IMP-04). Each states what is kept.
- **GLB-05 Window.** Minimum 1024 Ã— 640; remembers size and position. Under 1200 px the three edit actions collapse into an `Edit` menu (the Cleanup dock's width breakpoint is the code value, 1180 px: D-31). Under 900 px a sheet goes full width.
- **GLB-06 Reduced motion.** When the OS requests it, sheets and toasts use opacity only, 0 ms.
- **GLB-07 Performance.** Click to sound < 50 ms; zoom < 16 ms; cleanup preview < 300 ms after a change; export â‰¥ 20Ã— realtime for WAV, â‰¥ 5Ã— for MP3.
- **GLB-08 Memory.** A 1 h take stays under 250 MB (04-engineering). An unedited take is held once: opening it, rendering it for the waveform, and playing it share one buffer, and only an edit makes a second one (D-37, slice 17).

## Record

- **REC-01 Input device.** The input pill opens a WASAPI device list anchored below it, with a check on the active device and `Refresh` at the bottom. Choosing a device while idle reopens the stream. While recording the list is disabled with â€œStop to change inputâ€.
- **REC-02 Source.** `Mic / System` switches the source. System captures the current output through WASAPI loopback and the pill label becomes the output device. First use shows one line: â€œCaptures what this PC plays.â€ If loopback fails, an inline amber row offers `Open sound settings`.
- **REC-03 Input gain.** The meter is not a control. Clicking it opens input gain (âˆ’12 to +12 dB, default 0), a live meter and `Reset`. Gain affects the recorded signal.
- **REC-04 Arm status.** `ARMED` is a status, not a button. One track is always armed. Replace it with `MONO Â· 48 kHz` in the visual.
- **REC-05 Start.** Click the record button or press `Space`. Optional 3 s count-in, off by default. With no input the button sits at 40% with â€œNo input foundâ€.
- **REC-06 Live.** The record button becomes a 72 px stop square. The timecode counts in mono. The top bar shows a signal dot and â€œRecordingâ€. The meter moves. The take draws in vermilion at 120 px/s and scrolls after 20 s so the head sits at 70% of the canvas. The ruler appears.
- **REC-07 Stop.** Click, `Space` or `Esc`. Aura writes the WAV footer, builds peaks (< 100 ms per minute), and lands on Edit in 150 ms. The file is saved before the screen changes.
- **REC-08 Esc never discards.** `Esc` stops and keeps the take. Discard is explicit: track menu â†’ `Discard take`, with confirmation.
- **REC-09 Input loss.** If the input disappears, keep recording silence for 5 s with an amber banner â€œInput disconnected â€” recording silenceâ€. If it does not return, stop and keep the take.
- **REC-10 Disk low.** Warn at 5 minutes of remaining space. Stop safely at 30 seconds. Never leave an unfinalized WAV.
- **REC-11 Short take.** A take under 0.5 s is discarded with â€œToo short, try againâ€. Never open an empty editor.
- **REC-12 Overflow.** `Open recordingâ€¦`, `Recent` (5), ~~`Settings`~~, `Keyboard shortcuts`, `About`. `Settings` is dropped because v1 has no settings screen (D-27).
- **REC-13 Crash while recording.** The take's WAV header is patched every second while recording, so a killed app, a power loss or a cable pull loses at most the last second. A WAV whose `data` size is 0 but which holds audio after its header (a take from before the patch, or one killed before the first patch) opens with that audio, read as if its header were correct; the file on disk is not rewritten. A file that declares more audio than it holds is still a damaged copy and still errors (Slice 17A, D-37).

## Edit

### Pointer

- **EDT-01 Ruler.** Click seeks. Drag moves the playhead with a time bubble. No audio scrub in v1.
- **EDT-02 Click.** Clicking the waveform seeks and clears the selection. During playback it jumps playback to the new point.
- **EDT-03 Drag.** Dragging selects from the press point. Both edges show live times. A drag under 3 px counts as a click, not a selection. On release, edges snap to the nearest zero crossing (default on, 5 ms window) with a 1 s `âŒ` indicator.
- **EDT-04 Handles.** A released selection shows two 6 Ã— 16 px handles. Each has a 10 px hit area and `ew-resize`. The bubble shows the edge time and the delta; the opposite edge stays fixed.
- **EDT-05 Double-click and Esc.** Double-click selects the whole take. `Esc` clears the selection; if a sheet is open, it closes the sheet first.
- **EDT-06 Context menu.** Right-click opens: Cut, Copy, Paste, Delete (ripple), Silence, Fade in, Fade out, Normalize, Zoom to selection. Unavailable items sit at 40%.
- **EDT-07 Playhead.** Drag the triangle to seek. It follows the pointer without a bubble.
- **EDT-08 Overview.** The overview strip is a mini-map. Drag the viewport rectangle to scroll; click to center. Hidden when the whole take fits.
- **EDT-09 Wheel and zoom.** Wheel scrolls horizontally; `Shift`+wheel scrolls faster. `Ctrl`+wheel zooms at the pointer between 25% and 800%. Trackpad pinch maps to `Ctrl`+wheel. Middle-drag pans.
- **EDT-10 Readout.** The toolbar reads `Sel 0:08.4 â€“ 0:24.6 (16.2 s)`. Click it to type In/Out at millisecond precision; `Enter` applies, `Esc` cancels. Precision follows zoom: 0.1 s at 100%, 1 ms above 200%.
- **EDT-11 Minimum.** A selection is at least 10 ms. It survives playback, zoom and scroll.

### Actions

- **EDT-12 Trim.** Requires a selection. Removes outside the selection, moves the playhead to 0, clears the selection, refits the waveform. Toast: â€œTrimmed 16.2 s Â· Undoâ€. Shortcut `T`.
- **EDT-13 Fade.** Requires a selection. Popover: In / Out / Both, Duration (default = selection; Both = half at each end), Curve (Equal power default, Linear), `Apply`. Disabled with â€œSelect a range firstâ€. Shortcut `F`.
- **EDT-14 Normalize.** `Normalize` (or `N`) opens a popover under the button: a Peak level slider from −24 to 0 dBFS in 0.5 dB steps (−1.0 dBFS by default), where it applies (the selection, else the whole take) and `Apply`. Nothing changes until `Apply`; it is one undo step and the toast names the level. The Loudness (LUFS) target belongs to Export and Cleanup. (D-35)
- **EDT-15 Cleanup.** `Clean up audio` in the toolbar opens the Cleanup sheet, before and after the
  first apply, so the applied settings stay reachable. Shortcut `C`.
- **EDT-16 Track name.** Double-click the name to edit inline. `Enter` commits, `Esc` reverts, 60 characters.
- **EDT-17 Mute.** `M` mutes the monitor only: waveform dims to 40%, export is unaffected. Tooltip says â€œMute monitorâ€.
- **EDT-18 Solo.** `S` is disabled with â€œOne trackâ€. Remove it in the visual.
- **EDT-19 Clip gain.** The slider sets clip gain from âˆ’24 to +12 dB, default 0. Double-click resets; wheel nudges 0.5 dB. It is baked into playback and export, rescales the waveform, and is undoable. Tooltip: â€œClip gainâ€.
- **EDT-20 Track menu.** Rename, Reveal source file, Discard take (confirm).
- **EDT-21 Play.** `Space` or Play starts at the playhead. If a selection exists, playback stops at its out point; if the playhead is outside the selection, playback starts at its in point.
- **EDT-22 Stop.** Stop returns to where playback started; a second Stop goes to 0. During recording it ends the take.
- **EDT-23 Record from Edit.** Confirm: â€œStart a new recording? This take stays saved.â€ Then go to Record. Disabled while exporting.
- **EDT-24 Timecode.** Click toggles elapsed and remaining. It always follows the playhead and never opens an editor.
- **EDT-25 Zoom controls.** The top toolbar, on the right just before `Clean up audio`, carries zoom out, the zoom level as a number (`100%`), zoom in, Fit and Zoom to selection, all as icons. Out and in step through 25, 50, 100, 200, 400, 800. `0` fits; `Shift+Z` zooms to selection. The `···` menu does not repeat them. (D-33)
- **EDT-26 Delete and silence.** `Delete` ripple-deletes the selection (removes time). `Backspace` silences it (keeps time). Both require a selection and show an undo toast.
- **EDT-27 Clipboard.** Cut, copy and paste use an in-app clipboard at the playhead. Paste ripples.
- **EDT-28 Undo.** `Ctrl+Z` and `Ctrl+Shift+Z`, 100 steps. Selection, zoom and playhead are not undoable.
- **EDT-29 Follow.** Auto-scroll keeps the playhead at 70%. If the user scrolls during playback, follow pauses and a `Follow playhead` pill appears; click resumes.
- **EDT-31 Markers panel.** A flag button in the title bar, beside `···`, or `K` shows or hides a panel docked on the right of the lane (it never covers the lane). It lists every marker in time order with its time and name. A click selects one marker and moves the playhead to it; `Ctrl` + click toggles; `Shift` + click selects the range from the last click; `Select all` / `Select none` and `Delete n` act on the whole selection (one undo step). Double-clicking a row selects it and puts the caret in the rename field with the name highlighted; with exactly one marker selected the field renames it (`Enter` or `Rename`), and with none or several selected the panel says how to start. Selected markers show in the signal colour on the ruler and lane. The ruler pin's own popover still works. (D-35)
- **EDT-30 Clipping.** Samples at 0 dBFS get a 2 px signal tick at the top edge. Click jumps to the first clipped sample. The status bar reads â€œClipped Â· 1,204 samplesâ€. The right dB scale opens Linear / dB / Show RMS / Show clipping.

## Clean

- **CLN-01 Open and close.** *Superseded by D-28 (non-modal dock; see CLN-13..CLN-24).* The sheet is 360 px, slides in over 220 ms, dims the canvas 8%, and traps focus. Close with X (add it), `Esc`, or click-outside. Pending changes revert because `Apply` is explicit.
- **CLN-02 Header.** "Cleanup" and the `On device` chip. The chip reads the selected model's name, version and size from the model registry, e.g. `On device Â· RNNoise 0.5.2 Â· 85 KB`; a picked external backend that is not installed falls back to the embedded model, so the chip stays honest (D-16, D-17, D-19, D-20).
- **CLN-03 Rows.** Noise removal, De-hum, De-ess, Loudness. The toggle turns a pass on or off; off dims the row to 60% and shows â€œOffâ€. Click the row body to expand; one at a time.
- **CLN-04 Noise removal.** Amount -6 to -30 dB (default -18), mapped monotonically to model strength (D-16). `Reset` restores -18. The row also lists the model: RNNoise (built in) and DeepFilterNet 3 (CLI), each marked `Installed` or `Not installed` (D-20). Picking one switches the backend immediately and remembers it for the next launch. An external model that is not installed offers `Download`, which shows real progress and `Cancel`, downloads only on that press, and never retries in the background. While a picked external model is missing, or after it fails and falls back, the row says `Using RNNoise fallback`. `Learn noise` is superseded (D-17): the model estimates the noise itself, so there is no profile step.
- **CLN-05 De-hum.** Auto / 50 / 60 Hz, harmonics 2/3/4 (default 3), amount. Auto reads the first 2 s.
- **CLN-06 De-ess.** 4â€“9 kHz (default 4.5), amount 0â€“100 (default 40).
- **CLN-07 Loudness.** âˆ’14 / âˆ’16 / âˆ’23 LUFS / Off, true peak âˆ’1.0 dBTP. Marked â€œMatches Exportâ€; one value in two places.
- **CLN-08 Preview.** *The manual `Preview` button is superseded by D-29 (live loop, CLN-13); the 7 s window stays.* The sheet samples **7 s**: from a selection's in point when one exists (a shorter selection is used whole), otherwise from the playhead, shifted back near the end so the sample stays as long as the take allows. Only the sample is cleaned, never the whole take. An `Original / Cleaned` toggle chooses the side and `Preview` plays it; while playing the button becomes `Stop`, and changing the toggle switches halves instantly. `Space` activates the focused Preview/Stop button like any other button. The sample renders on a worker (D-18) and is cached until the settings or take change; a slider change waits 150 ms so a drag does not spawn a render per tick. First render targets about 200 ms. The main transport is paused and untouched.
- **CLN-09 Before/after.** *Amended: the lane shows the whole take and the 7 s sample is a framed region on it (D-28, 08 section 3.3); the split below applies inside that region.* With any pass on, the lane shows **only the sampled window** full width: Original is a 30% ghost and Cleaned is ink, split by a 24 px divider. The caption reads `Sample M:SS.d â€“ M:SS.d Â· 7.0 s`. Drag the divider; labels snap to 0/100; double-click resets 50%. Position is per session and not saved.
- **CLN-10 Apply.** Disabled when no pass is on, or while an edit render or another Apply is pending (a preview render never blocks Apply; starting Apply supersedes it). Apply runs the new pass over the current rendered audio on a worker (D-18), appends it to the edit list, and closes the sheet with â€œCleanup applied Â· Undoâ€ when the new waveform is ready. The sheet shows `Applyingâ€¦` with an indeterminate progress line and `Cancel` when it takes longer than 300 ms. `Cancel` discards the pending pass.
- **CLN-11 Stacking.** Every Apply appends a pass, so a second cleanup processes the first cleanup's output (D-24). The header shows `Applied` or `Applied Ã—N`; reopening loads the last pass's settings into the draft, and the footer reads `Add cleanup pass` once a pass exists. `Remove last cleanup` removes the most recent pass and keeps the earlier ones; each pass and each removal is one undo step.
- **CLN-12 Errors.** The embedded model is always available (D-17), so a take always runs. An optional external model that is not installed shows `Not installed` in the model list with a `Download` action (D-20). A processing failure shows inline with `Try again`; an external backend that fails or crashes is replaced by the embedded model and the row says it fell back.
- **CLN-13 Live audition.** The loop follows the draft: a change renders on a worker and the new audio crossfades in at the playhead (8 ms) while the old audio keeps playing until it is ready. Side switches are gapless and keep their place in the sample. `Listen` / `Stop` starts and stops the loop (D-29). Slice 11.
- **CLN-14 Strength.** One slider over the repair passes: Off, 1-100%, or `Custom` once any pass is edited by hand. 60% equals the Podcast preset exactly. It drives noise, de-hum amount, de-ess and leveler amounts and nothing else; hum and de-ess switch on only above 60%. Slice 12.
- **CLN-15 Monitor.** `Original`, `Cleaned`, `Removed`; keys `1`, `2`, `3`. `Removed` is what the removing passes took out (original minus the subtractive stages); tone and loudness are never in it. Slices 11 and 13.
- **CLN-16 Peek.** `\` flips the monitor to Original at the same place in the sample and a second press returns to the side that was playing (Rune gives no key-up, so it is a toggle, not a hold). A `Peeking at Original` pill shows at the lane's bottom right; `Esc` ends a Peek before anything else; choosing a side by hand ends it. Slice 13.
- **CLN-17 Scan.** Opening the dock starts a local, bounded, deterministic scan of the take on a worker (D-30) and says `Scanning on this device...`. When it finishes with something to propose, the draft becomes that proposal and the Cleaned loop starts by itself; a hand edit made during the scan wins. A clean take says `Nothing to fix` and stays on Original. The scan never proposes tone. Slice 14.
- **CLN-18 Start from.** `Suggested` (only when the scan has a proposal), the voice presets, then `Nothing`; the one the draft equals is marked, otherwise it reads `Custom`. Chips above 1180 px wide, a menu at or below it. If the scan fails the dock says `Scan unavailable - pick a preset` and the presets still work. Slice 14.
- **CLN-19 Found.** One chip per finding (Hiss, Hum, Rumble, Sibilance, Levels, Loudness) beside `Found N things`; each toggles its own pass and keeps that pass's values. The status line reads `Scanned 12 spots - 1 min of 38 min` and its tooltip says `Apply cleans the whole take`. Slice 14.
- **CLN-20 Dock layout (D-32).** `DockLayout::for_window` sizes the dock from the window alone: 152 px high at 640, 264 px at 800, linear between, 280 px at most; columns scale with the width. From 240 px up, Found is rows (a switch, the finding, what its pass will do, a severity bar and the scan's reading) beside Start from (chips that wrap onto two rows, else a menu), Strength and `Fine-tune`, and a Monitor card with `Listen`, `Close` and Apply. Below that, the findings are one chip row, one controls row holds Strength, Start from, `Fine-tune` and `Close`, and the card holds `Listen` and Apply. The heading row carries the scan state, the sample status, and `Cancel` while an apply runs or `Applied` and `Remove`. Every control is at least 32 px tall; none clips or overlaps from 1024 x 640 up. Slice 12, reshaped 2026-12-09.
- **CLN-21 Fine-tune.** The seven pass rows of CLN-03..CLN-07 unchanged, in a docked 360 px sheet beside the lane at every size (the wide-and-tall drawer is deferred); it never overlays the lane, and the lane keeps at least 600 px of width at 1024 px. Slice 12.
- **CLN-22 Pins and issue band.** While the dock is open and the scan is done, a band along the top of the lane tints each scanned slice by its worst severity (theme warning and error tints only), and up to four pins mark the worst spots. A pin is named when the window is tall, Fine-tune is closed and the lane is at least 700 px wide; otherwise a dot with a tooltip. Pins within 24 px merge into a `+N` dot that opens a list. A pin moves the 7 s sample there; the draft and monitor stay and the loop restarts on the new render. Plosives get no pin. Slice 15.
- **CLN-23 Keyboard.** `C` opens the dock. While it is open: `Space` listen or stop, `1` `2` `3` monitor, `\` peek, `Enter` apply, `Esc` closes the innermost layer first (Peek, pin list, Start from menu, model menu, Fine-tune) and then the dock, reverting the draft. Every other key is swallowed while the dock is open. Slices 12 and 13.
- **CLN-24 Performance.** The 7 s sample renders in about 40 ms for a non-denoise change and about 75 ms for a denoise change; the scan of a take of any length reads at most twelve 5 s slices and finishes in under 100 ms on the reference machine (worker path in a release build, Ryzen 7 PRO 8840U; see the Slice 16 report in `08` section 10.1). Slices 11 and 16.

## Export

- **EXP-01 Entry.** Overflow â†’ `Exportâ€¦`, `Ctrl+E`, and `Export audio â†’` as the toolbar's primary
  action from the first take, beside `Clean up audio`. This fixes the missing entry point in the
  Stitch screen.
- **EXP-02 Sheet.** 440 px, centered, dims the canvas 20%. `Esc` cancels unless exporting.
- **EXP-03 Filename.** `<take> cleaned`, selected on open. Invalid characters are stripped. Empty disables the action. An existing name auto-suffixes â€œ (2)â€.
- **EXP-04 Format.** WAV / MP3 / FLAC. The second row changes:
  - WAV: 44.1/48/96 kHz; 16/24/32-float.
  - MP3: 128/192/256/320 kbps; 44.1/48 kHz.
  - FLAC: 44.1/48/96 kHz; 16/24; Fast/Best.
- **EXP-05 Loudness.** Mirrors Cleanup. Choosing a target here turns the cleanup Loudness pass on.
- **EXP-06 Destination.** Default `Documents\Aura Recordings`; `Changeâ€¦` opens the native folder
  picker, and the choice is remembered for later exports in the session.
- **EXP-07 Estimate.** Exact for WAV, approximate for MP3/FLAC; updates with format and duration.
- **EXP-08 Action.** `Enter` submits. The form locks; playback stops.
- **EXP-09 Progress.** The footer becomes â€œRendering 42% Â· 0:18 leftâ€ plus `Cancel export`; a 2 px line runs across the sheet. The app stays responsive. Cancel deletes the `.part`.
- **EXP-10 Done.** The same sheet swaps content: moss check, `Exported`, name and size, `Show in Explorer`, `Done`. No auto-close.
- **EXP-11 Errors.** Disk full, permission and encoder failures are inline with `Try again`. The source is untouched and the partial file is removed.
- **EXP-12 Overwrite.** If the target exists, show inline â€œReplace existing file?â€ with `Replace` and `Cancel`.

## Import

- **IMP-01 Inputs.** Aura opens an existing WAV, FLAC or MP3 file, and a saved `.aura` project. Any other file is rejected with one inline row: `Aura opens WAV, FLAC, MP3 and .aura projects.`
- **IMP-02 Working copy.** An audio file is decoded, downmixed to mono by channel average, resampled to 48 kHz and written as a 32-bit-float WAV in `%APPDATA%\Aura\imports` (`AURA_IMPORTS_DIR` overrides the folder). Its `.aura` project is saved beside it and records the original path as `origin`. The working WAV is the project source; the original bytes are never modified. Opening a `.aura` reopens its working copy, not the original.
- **IMP-03 Caps.** An import is refused before any working file is written when the decoded audio exceeds 2 hours, or the input file exceeds 4 GiB. The refusal is one inline row naming the cap. A failed or cancelled import writes no working file and leaves the user on the screen they were on.
- **IMP-04 Drop.** A drop anywhere on the window opens the file; while a file is dragged over the window it shows the `Drop to open` overlay (delta 10). One file per drop. The drop is rejected with one inline reason and the current screen kept when it carries several files, a folder, an unsupported type, while recording, or while a sheet is open. On Edit with a take loaded it asks first â€” `Cancel` keeps the take, `Open` switches (GLB-04, delta 11).
- **IMP-05 Recent and launch.** `Recent` lists up to 5 projects across recordings and imports, newest first, each with its name and folder. A launch with no arguments starts on Record (D-26); `Recent` is the way back to the last project.
- **IMP-06 Open command.** `Ctrl+O` and the `Open recording…` entry of the Record and Edit overflows open the native file picker filtered to WAV, FLAC, MP3 and `.aura`. On Record the pick takes the window. On Edit it opens in a new window and the take being edited stays open and untouched (D-34). Neither asks to replace.
- **IMP-07 Windows.** Every window is its own process with its own take (MOD-01); any number can be open. A project is edited by one window at a time: asking for a project another window holds is refused with `Could not open <name>: it is already open in an Aura window.`, and an audio file with no project yet opens as a new working copy (IMP-02).

## First run

Superseded by D-17: the model is embedded in the binary, so there is no setup sheet, no
required `Install`, no `Later` and no `Models missing` state. The `On device` chip is always
active and shows the model name, version and size. Optional external models are not part of
first run: they download only from a press in the Cleanup model list (D-20).

- ~~**FR-01 Model setup.**~~ Removed (D-17).
- ~~**FR-02 Later.**~~ Removed (D-17).

## Keyboard

| Key | Action |
|---|---|
| `Space` | Play/pause (record on the Record screen) |
| `R` | Record / new recording |
| `Esc` | Close sheet, then clear selection |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Undo / redo |
| `Ctrl+A` | Select all |
| `Delete` / `Backspace` | Ripple delete / silence |
| `T` / `F` / `N` / `C` | Trim / fade / normalize / cleanup |
| `Ctrl+E` | Export |
| `Ctrl+O` | Open a recording or project (a new window on Edit) |
| `+` / `âˆ’` / `0` / `Shift+Z` | Zoom in / out / fit / to selection |
| `K` | Show or hide the Markers panel |
| `Home` / `End` | Start / end |
| `â†` / `â†’` | Nudge 10 ms (`Shift` 1 s) |
| `I` / `O` | Set selection in / out |
| `M` | Mute monitor |
| `Space` / `1` `2` `3` / `\` / `Enter` / `Esc` | With the Cleanup dock open: listen or stop / monitor Original, Cleaned, Removed / peek at Original / apply / close the innermost layer (CLN-23) |
| `?` | Shortcuts |

## Acceptance scenarios

1. **First recording.** Given an empty window, when `Space` is pressed, capture starts within 100 ms; after 3 s, `Space` stops, the file exists on disk, and Edit shows the waveform with `Clean up audio â†’` as the primary action.
2. **Selection and trim.** Given a take, when the user drags 0:08.4â€“0:24.6 and presses `T`, the waveform shortens by 16.2 s, the toast offers Undo, and `Ctrl+Z` restores the exact prior state.
3. **Cleanup preview and apply.** Given a take, when the user opens Cleanup, enables Noise removal, previews the 7 s sample on both Original and Cleaned, and applies, the sheet closes, the waveform updates, the toast offers Undo, and reopening shows `Applied` with the same settings; applying again adds a second pass on top of the first.
4. **Cleanup cancel.** Given pending cleanup changes, when the user presses `Esc`, the sheet closes, the waveform is unchanged, and reopening shows the last applied settings.
5. **Export WAV.** Given a cleaned take, when the user presses `Ctrl+E`, accepts the defaults and exports, progress reaches 100%, the done state shows the size, and the file opens from Explorer.
6. **Input loss.** Given a recording, when the microphone is unplugged, the banner appears, recording continues for 5 s, then stops and the take is playable.
7. **Delete versus silence.** Given a 10 s selection, `Delete` shortens the take by 10 s; `Backspace` keeps 10 s of silence. Both undo.
8. **Keyboard only.** A user can record, select with `I`/`O`, trim, clean, and export without a mouse.
9. **Export failure.** Given a destination with no space, export shows the inline error, removes the partial file, and the take is unchanged.
10. **Crash safety.** Given an edited take, when the process is killed and relaunched, the app starts on Record, the last autosave still holds its edits on disk, and the source WAV is intact.
11. **Crash while recording.** Given a recording in progress, when the process is killed, then the take file opens in Aura with at most about one second of audio missing (REC-13).
11. **Responsive processing.** Given a long take (2 minutes or more), when the user applies Cleanup or Normalize, the window keeps painting: the processing indicator (`Applyingâ€¦` for cleanup) is visible, the accessibility tree answers within 2 s while the render runs, and the result lands with the usual toast. No frame is blocked for the length of the render.
12. **Open a compressed file.** Given a 3-minute FLAC or MP3 on disk, when the user drops it on the window, the import lands on Edit as a mono 48 kHz working copy, the working WAV and its `.aura` sit in the imports folder, `origin` names the dropped file, and that file's size and hash are unchanged.
13. **Drop onto a loaded take.** Given a take open on Edit, when the user drops a second file, the confirmation appears before anything is written; `Cancel` keeps the current take, its edit list and its screen, and only `Open` switches to the new import.
14. **Rejected drop.** Given a folder (or two files at once) dragged onto the window, one inline reason appears, no working file is created, and the screen behind it does not change.
