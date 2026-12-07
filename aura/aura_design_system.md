---
name: "Aura — Quiet Instrument"
description: "Light paper-and-ink desktop design system for Aura, a calm, Teenage Engineering-inspired local voice recorder and cleanup editor."
---

## Overview

Aura is a quiet instrument for voice recording and cleanup—crafted for podcasters, interviewers, teachers, and developers recording demos. It feels like a precision field recorder on warm paper rather than a crowded DAW. The interface relies on generous breathing room, crisp 1px hairlines, near-black ink typography, and a single vermilion signal color reserved for recording and primary actions.

## Colors

The palette is anchored in warm paper (`#F6F4EF`), pure white elevated sheets (`#FFFFFF`), and near-black ink (`#171614`). Vermilion (`#FF4D2E`) is the sole signal color for record and primary actions, paired with near-black ink (`#171614`) for crisp 5.8:1 contrast. Moss (`#4F7A5B`) indicates local, on-device readiness.

```yaml
colors:
  canvas: "#F6F4EF"
  surface: "#FFFFFF"
  surface-subtle: "#EFECE4"
  ink: "#171614"
  secondary-text: "#6F6A61"
  hairline: "#E3DED4"
  signal: "#FF4D2E"
  on-signal: "#171614"
  signal-hover: "#E63E20"
  selection-tint: "#FBE9E3"
  ready: "#4F7A5B"
  on-ready: "#FFFFFF"
  ready-tint: "#EAF1EC"
  waveform: "#24211D"
  waveform-ghost: "#C4BEB4"
  neutral-90: "#E6E2DE"
  neutral-95: "#F5F0EC"
```

## Typography

**Instrument Sans** provides a geometric grotesk voice with clean personality and tight headline tracking. **JetBrains Mono** renders all timecodes, dB levels, frequencies, and file sizes with tabular precision (`tabular-nums`). UI text stays at a minimum of 14px, reserving 12px strictly for metadata and time ruler ticks.

```yaml
typography:
  timecode-display:
    fontFamily: "JetBrains Mono"
    fontSize: 64px
    fontWeight: 500
    lineHeight: 72px
    letterSpacing: -1.5px
  timecode-display-mobile:
    fontFamily: "JetBrains Mono"
    fontSize: 32px
    fontWeight: 500
    lineHeight: 40px
    letterSpacing: -0.5px
  timecode-lg:
    fontFamily: "JetBrains Mono"
    fontSize: 22px
    fontWeight: 500
    lineHeight: 28px
    letterSpacing: -0.4px
  headline-lg:
    fontFamily: "Instrument Sans"
    fontSize: 22px
    fontWeight: 600
    lineHeight: 28px
    letterSpacing: -0.4px
  title-md:
    fontFamily: "Instrument Sans"
    fontSize: 16px
    fontWeight: 600
    lineHeight: 22px
    letterSpacing: -0.2px
  body-md:
    fontFamily: "Instrument Sans"
    fontSize: 14px
    fontWeight: 400
    lineHeight: 20px
    letterSpacing: 0px
  label-md:
    fontFamily: "Instrument Sans"
    fontSize: 14px
    fontWeight: 500
    lineHeight: 20px
    letterSpacing: 0px
  meta-sm:
    fontFamily: "Instrument Sans"
    fontSize: 12px
    fontWeight: 500
    lineHeight: 16px
    letterSpacing: 0.2px
  mono-sm:
    fontFamily: "JetBrains Mono"
    fontSize: 14px
    fontWeight: 500
    lineHeight: 20px
    letterSpacing: 0px
  mono-meta:
    fontFamily: "JetBrains Mono"
    fontSize: 12px
    fontWeight: 500
    lineHeight: 16px
    letterSpacing: 0px
```

## Layout & Spacing

Aura is a native Windows desktop window (`1440 × 900`) built on a 12-column grid with `24px` outer margins and an `8px` spacing rhythm. The top bar is `56px` tall, the bottom transport bar is `72px` tall, and the central canvas fills the remaining height (`>= 420px`) with the waveform as the single permanent hero.

```yaml
spacing:
  gutter-xs: 4px
  gutter-sm: 8px
  gutter-md: 16px
  gutter-lg: 24px
  gutter-xl: 32px
  section: 48px
  page-margin: 24px
```

## Elevation & Depth

Hierarchy is flat and tactile, relying on paper-to-white surface contrast and crisp `1px` `#E3DED4` hairlines rather than heavy drop shadows. Only transient sheets (the right-hand Cleanup sheet and centered Export sheet) lift above a softly dimmed canvas with a restrained ambient shadow (`0 12px 32px rgba(23, 22, 20, 0.10)`). No glassmorphism, backdrop blur, gradients, or 3D bevels.

## Shapes

Corners are soft and machined—never sharp brutalist rectangles and never overly bubbly pills except for compact status chips and the circular record trigger.

```yaml
rounded:
  sm: 6px
  DEFAULT: 8px
  md: 12px
  lg: 16px
  full: 9999px
```

## Motion & Micro-interaction

Interactions feel immediate and mechanical, like a well-damped hardware switch. Hover and focus rings (`2px` `#171614` outline, zero glow) snap into place cleanly, while sheets enter with a calm deceleration curve.

```yaml
motion:
  state-change:
    duration: 120ms
    delay: 0ms
    timingFunction: ease-out
  surface-enter:
    duration: 220ms
    delay: 0ms
    timingFunction: cubic-bezier(0.2, 0, 0, 1)
  surface-exit:
    duration: 150ms
    delay: 0ms
    timingFunction: cubic-bezier(0.3, 0, 1, 1)
```

## Voice & Content Strategy

Copy is calm, plain-spoken, and technical without jargon. Use sentence case for headings, buttons, and labels. Actions name their outcome (`Clean up audio →`, `Apply cleanup`, `Export audio`), never generic labels (`OK`, `Submit`). Status copy reassures local privacy (`On device`, `Nothing is uploaded.`). Timecodes always use `HH:MM:SS.d` or `M:SS.d` with `tabular-nums`, and audio measurements use exact units (`-18 dB`, `4.5 kHz`, `-16 LUFS`, `18.4 MB`).

## Components

Component implementations live as individual HTML sticker sheet files in
`components/`. Each file contains the canonical, styled HTML components with
`<!-- COMPONENT: name -->` comment markers. Read each file before use.

- **Button** → `@components/button.html` — `button-primary`, `button-icon`, `button-with-icon`
- **Chip** → `@components/chip.html` — `chip-action`, `chip-input`, `chip-with-icon`
- **Input Field** → `@components/input-field.html` — `input-field-text`, `input-field-icon`
- **Toggle** → `@components/toggle.html` — `toggle-standard`, `toggle-label`, `toggle-description`
- **Typography** → `@components/typography.html` — `typography-display`, `typography-body`, `typography-label`

## Do's and Don'ts

- **Do:** Keep at most three controls competing for attention in any view.
- **Do:** Use crisp `1px` hairlines (`#E3DED4`), `2px` ink focus rings, and `14px` minimum UI text (`12px` metadata only).
- **Don't:** Use DAW/rack skeuomorphism, knobs, faders, VU meters, glassmorphism, backdrop blur, gradients, neon, or 3D shadows.
- **Don't:** Use tiny uppercase micro-labels (9–10px), tab strips, or File/Edit/View menu bars.
