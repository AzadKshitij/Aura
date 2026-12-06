---
title: Aura — design contract
status: v1, derived from the Stitch export
visual_source: C:\Projects\Aura\aura_desktop_audio_recorder
---

# Design contract

The Stitch export is the visual reference. This document records the parts an implementer must not reinterpret, plus the deltas the behavior spec requires.

## Artboard and layout

- Reference artboard: **1440 × 1024** (the exported HTML). The design system text says 1440 × 900; treat 900 as the minimum height and 1024 as the current artboard.
- Window: fluid, minimum **1024 × 640**, default 1280 × 800.
- Top bar **56 px**, transport **72 px**, canvas fills the rest, outer margin **24 px**, spacing rhythm **8 px**, 12-column grid.
- The waveform is the only permanent object. No permanent inspector.

## Tokens

| Token | Value | Use |
|---|---|---|
| `canvas` | `#F6F4EF` | Window background |
| `surface` | `#FFFFFF` | Sheets, fields, cards |
| `surface-subtle` | `#EFECE4` | Hover, tracks, slider rails |
| `ink` | `#171614` | Text, primary ink buttons |
| `secondary-text` | `#6F6A61` | Metadata, descriptions |
| `hairline` | `#E3DED4` | 1 px rules and borders |
| `signal` | `#FF4D2E` | Record, playhead, primary action, selection edge |
| `signal-hover` | `#E63E20` | Primary hover |
| `on-signal` | `#FFFFFF` | Primary button label (D-23) |
| `selection-tint` | `#FBE9E3` | Selected range |
| `ready` | `#4F7A5B` | On-device, meters |
| `ready-tint` | `#EAF1EC` | On-device chip |
| `waveform` | `#24211D` | Waveform ink |
| `waveform-ghost` | `#C4BEB4` | Original before/after |
| `neutral-90` | `#E6E2DE` | Disabled fills |
| `neutral-95` | `#F5F0EC` | Subtle fills |
| `error` | `#B23A1E` | **Proposed.** Error text and borders only |
| `error-tint` | `#FFF3EF` | **Proposed.** Error row background |

No other colors. No gradients, glass, blur, neon or 3D.

**Primary button labels are white.** D-23 supersedes D-14: every signal-filled button carries white text in both themes (about 3.3:1 on the light signal), matching the record glyph. The ink-on-vermilion rule is dropped.

## Typography

| Style | Font | Size / line | Weight | Use |
|---|---|---|---|---|
| Timecode display | JetBrains Mono | 64 / 72 | 500 | Record screen |
| Timecode large | JetBrains Mono | 22 / 28 | 500 | Transport |
| Headline large | Instrument Sans | 22 / 28 | 600 | Sheet titles |
| Title medium | Instrument Sans | 16 / 22 | 600 | Section titles |
| Body medium | Instrument Sans | 14 / 20 | 400 | Body |
| Label medium | Instrument Sans | 14 / 20 | 500 | Buttons, labels |
| Meta small | Instrument Sans | 12 / 16 | 500 | Metadata only |
| Mono small | JetBrains Mono | 14 / 20 | 500 | Values |
| Mono meta | JetBrains Mono | 12 / 16 | 500 | Ruler, dB, sizes |

Minimum 14 px for UI text; 12 px only for metadata, ruler ticks and values. All timecodes and measurements use `tabular-nums`.

## Components

- **Primary button**: signal fill, white label, 40 px tall (32 pt inside the Edit toolbar), 8 px radius (6 pt in the toolbar); hover `signal-hover`; disabled 40%; focus 2 px ink ring.
- **Secondary button**: surface, 1 px hairline, ink label; hover `surface-subtle`.
- **Icon button**: 28 × 28, 6 px radius, hairline; always has a tooltip and an accessible label.
- **Input**: 40 px, surface, hairline, 8 px radius; focus 2 px ink ring, no glow.
- **Segmented control**: `surface-subtle` track, 3 px padding; active segment ink with paper label.
- **Toggle**: 32 × 18, ink when on, `surface-subtle` + hairline when off, white 14 px knob.
- **Slider**: 4 px rail, 14 px knob, 1 px ink border; value in mono to the right.
- **Chip**: 999 px radius; on-device uses `ready-tint`, 6 px moss dot, ink text.
- **Sheet**: Cleanup 360 px, Export 440 px, 16 px radius, ambient shadow `0 12px 32px rgba(23,22,20,.10)`.
- **Toast**: ink surface, paper text, 6 s, bottom-left, one action (`Undo`).
- **Tooltip**: ink surface, paper text, 12 px, 500 ms delay, shortcut on the right.
- **Popover**: surface, 8 px radius, hairline, same shadow as sheets; anchored to its trigger.

## States

- Hover: `surface-subtle`, 120 ms.
- Focus: 2 px ink outline, 2 px offset, zero glow. Never remove it.
- Active: ink at 90% or signal-hover.
- Disabled: 40% opacity, no hover, tooltip explains why.
- Empty: a quiet hint plus the next action; never a blank gray box.
- Error: inline row with `error-tint`, `error` text, one recovery action. No modal for recoverable errors.

## Motion

- State change: 120 ms ease-out.
- Sheet enter: 220 ms `cubic-bezier(0.2, 0, 0, 1)`; exit 150 ms.
- Reduced motion: 0 ms, opacity only.

## Deltas from the Stitch export

These are required by the behavior spec and must be reflected in any new visual:

1. **Cleanup sheet close control.** Add an X in the header, plus Esc and click-outside.
2. **Export entry point.** Add `Export…` to the overflow menu, `Ctrl+E`, and the post-cleanup primary action.
3. **Remove ARMED and S.** One track is always armed and cannot solo. Replace the track header badge with `MONO · 48 kHz`.
4. **Replace the debug card.** “Before / After · Drag divider” becomes a one-time coach mark on the divider, dismissed after the first drag.
5. **~~Move the primary cleanup action.~~** Superseded by D-22: cleanup stays in the top toolbar as
   its own button, beside `Export audio →`.
6. **Format-dependent export fields.** WAV, MP3 and FLAC expose different second-row options.
7. **~~Primary label color.~~** Superseded by D-23: primary labels are white on signal, in both themes.
8. **First-run model sheet.** Missing from the export; specified in `03` § First run.
9. **Component sticker sheets.** The design system references `components/*.html`, but they were not exported. Build from the four screens until they exist; do not invent a second component style.
10. **Whole-window drop overlay.** While a file is dragged over the window, an ink scrim at 24% covers everything and a centered `Drop to open` label sits in a 999 px chip on `surface`. The accept state uses ink text and the signal hairline; the reject state swaps the label for the one inline reason row in `error-tint` / `error`, the same row as the recoverable-error state, and nothing else moves. No dashed border, no drop zone card, no second accent color. The overlay is the only state that covers the whole window and it ends when the drag leaves or drops.
11. **Replace confirmation sheet.** A drop onto a loaded take opens a sheet at the Export sheet's 440 px and radius, with the same ambient shadow and tokens: title `Open this file?` (`Headline large`), one body sentence stating what is kept (“Your current take stays saved and can be reopened from `Recent`.”), `Cancel` as a secondary button and `Open` as the primary. No third action, no icon, no danger styling; `Esc` cancels. This is the third GLB-04 confirmation and it reuses the Export sheet rather than adding a component.

## Do and don't

- Do keep at most three controls competing for attention.
- Do use hairlines, paper surfaces and whitespace for hierarchy.
- Do keep one signal color for record, playhead and primary action.
- Don't add a menu bar, tab strip, knobs, faders, VU meters or dense grids.
- Don't use uppercase micro-labels below 12 px.
- Don't introduce a second accent color for errors or success beyond the tokens above.
