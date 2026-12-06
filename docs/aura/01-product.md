---
title: Aura — product and scope
status: v1
---

# Product

Aura records a voice take and makes it sound finished without a DAW. It is a precision field recorder on warm paper: one canvas, one primary action, local processing.

## Users

- Podcaster recording a solo intro or an interview.
- Interviewer capturing a call or a room conversation.
- Teacher recording a lesson or feedback.
- Developer recording a demo or walkthrough.

They are not mixing engineers. They want to press record, remove the room, and export a file that sounds right.

## Core loop

Record → Edit → Clean → Export.

1. Record from a microphone or system audio.
2. Trim, fade and normalize on the waveform.
3. Remove noise, hum and sibilance; set loudness.
4. Export WAV, MP3 or FLAC.

## v1 scope

In:

- Windows 10/11. WASAPI microphone and system-audio loopback, as exclusive sources.
- One track, one take per window, mono (proposed, see D-10).
- Trim, ripple delete, silence, fade, normalize, clip gain, undo/redo.
- Cleanup: noise removal (on-device model), de-hum, de-ess, loudness.
- Export WAV, MP3, FLAC at 44.1/48/96 kHz where the format allows.
- Open an existing WAV, FLAC or MP3 file or a saved `.aura` project by drag-and-drop, `Ctrl+O` or the Record overflow. The import becomes a mono 48 kHz working copy beside its project and the original is never modified (D-24).
- `Recent` for the last 5 projects across recordings and imports, and a launch with no arguments reopens the newest.
- Autosave and crash recovery.
- Keyboard-first editing with a complete shortcut map.

Out:

- Multitrack, overdub, punch-in, comping.
- Plugin hosting (VST/AU), MIDI, spectral editing.
- Cloud sync, accounts, telemetry, collaboration.
- macOS and Linux (next, not v1).
- Mobile.

## Constraints

- UI: Rune by Anomaly, pinned to a `dev` revision. Rune types stay inside `aura-ui`.
- Audio: Aura owns capture, playback, WAV writing and export. Rune's recorder is macOS-only and its output is Linux-only.
- AI: local models only. No network at runtime after the model install.
- Visual: the Stitch export at `C:\Projects\Aura\aura_desktop_audio_recorder`; the design system is `aura_design_system.md`.

## Success criteria

- A new user records and exports without opening a menu.
- Click to sound under 50 ms; zoom under 16 ms; preview under 300 ms.
- Export at least 20× realtime for WAV, 5× for MP3.
- No take is lost to a crash, a cable pull or a closed window.
- Every destructive action is reversible until export.

## Principles

1. One primary action per state.
2. The waveform is the only permanent object.
3. Show the next step, not every option.
4. Local by default; say so plainly.
5. Fast is a feature; measure it.
