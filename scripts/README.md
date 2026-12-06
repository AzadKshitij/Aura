# scripts

## `acceptance.ps1`

End-to-end acceptance harness for the scenarios behind
`docs/aura/03-interaction-spec.md` (lines 141–152), plus the file-import scenarios.
It prints fifteen results: twelve that drive the app and three SKIPs.

```powershell
pwsh -NoProfile -File .\scripts\acceptance.ps1            # builds aura-app, then runs every scenario
pwsh -NoProfile -File .\scripts\acceptance.ps1 -SkipBuild # reuse target\debug\aura-app.exe
```

Each scenario gets a fresh app process and a fresh folder under
`%TEMP%\opencode\aura-acceptance-<stamp>\<scenario>\` with `recordings\`,
`export\` and `imports\` in it. The harness sets `AURA_RECORDINGS_DIR`,
`AURA_EXPORT_DIR` and `AURA_IMPORTS_DIR` into that folder for every app
process, so nothing under Documents and nothing under `%APPDATA%\Aura` is
touched. Every app process is killed when the scenario ends.

The transport is real OS input: `WScript.Shell.AppActivate(<pid>)` followed by
`SendKeys`. Reading and clicking use Windows UI Automation
(`System.Windows.Automation`): element names, toggle states, selection readout
and ruler labels are read from the accessibility tree; buttons are clicked by
name through `InvokePattern`/`TogglePattern`. Pixels are never used.

Observations:

- **Rune's scripted physical keys do not reach `AppSpec::on_key`.** The
  `--script`/`--window-script` path cannot drive the app. Use real OS input:
  `WScript.Shell` `AppActivate` + `SendKeys`, exactly as this harness does.
  Activate by **process id**, not by title: `AppActivate('Aura')` also matches
  unrelated windows whose title contains "Aura" (an "OpenChamber Aura" window on
  this machine), and keystrokes then land in the wrong app.
- **`SendKeys("?")` is not delivered.** Send `+{/}` for `?` (Shift and the slash
  key). The harness does not use `?`, but the shortcuts sheet must be driven that
  way.
- The first synthetic keystroke after activation is routinely eaten by the
  window transition. The harness spends one harmless `Esc` on it before each
  scenario.
- `SendKeys("+{RIGHT}")` arrives as an unmodified `Right` (10 ms nudge), not
  Shift+Right (1 s). The harness therefore builds selections with `Home`, then
  repeated `{RIGHT}` presses (100 = 1.0 s), then `I`/`O`.
- The ruler labels the **visible view window**, not the whole take: `Delete`
  keeps the view, and undo deliberately leaves zoom/scroll alone (MOD-05). The
  harness presses `0` (fit) before measuring a take length, so a trim, delete or
  undo is compared against the whole take rather than whatever was last in view.
- Cleanup switches are clicked through their `TogglePattern`, with a bounded
  retry: the accessibility tree can lag a click by a frame while the sheet
  settles.

A table is printed and the same data is written to
`%TEMP%\opencode\aura-acceptance.json`. Exit code is non-zero when any scenario
fails.

The seed is a generated 12 s, 48 kHz mono 16-bit WAV of tone bursts at
`%TEMP%\opencode\aura-accept-seed.wav`; the mic is never used for seeding.

Scenario 6 (input loss) is **SKIPPED**: unplugging the capture device would
disturb the host audio stack and other running apps. The behaviour lives in
`crates/aura-ui/src/record.rs` (amber "Input disconnected — recording silence"
banner) and the 5 s silence window in REC-09.

## Import scenarios

`--open <wav|flac|mp3>` decodes the file, averages its channels to mono,
resamples to 48 kHz and writes a 32-bit-float working WAV plus its `.aura`
into the imports folder, then shows that working file on Edit. The original
file is never written.

- **12. Import FLAC onto Edit** — ffmpeg generates a 2 s, 44.1 kHz **stereo**
  `tone.flac` in the scenario root (stereo on purpose, so the downmix is
  exercised), the harness records its length and SHA-256, launches the app with
  `--open tone.flac`, and asserts: the source is byte-identical afterwards; the
  imports folder holds one `.wav` and one `.aura` whose stem is `tone`; the
  working WAV header (first 44 bytes: tag at 20, channels at 22, rate at 24,
  bits at 34) is IEEE float (format tag 3), 32-bit, 1 channel, 48 000 Hz; and
  the `.aura` JSON has an `origin` naming the opened file. The app is then
  killed and relaunched with **no arguments**: a bare launch must reopen the
  newest project across recordings and imports, so Edit shows the `tone` take
  again.
- **13. Import MP3 onto Edit** — the same flow with
  `-c:a libmp3lame -b:a 128k`; the original MP3 is checked unchanged by length
  (not by SHA-256), everything else is identical.

Both import scenarios **SKIP** with `ffmpeg not found` when ffmpeg is not on
`PATH`; nothing else about them changes.

## More SKIPs

- **14. File drop import** — **SKIPPED**: a drop is an OLE drag-and-drop from
  Explorer into the Aura window, and neither `SendKeys` nor UI Automation can
  start a real Explorer drag. The decode/import path itself is covered by
  scenarios 12 and 13.
- **15. Drop replace confirmation** — **SKIPPED**: it only appears for a drop
  that collides with the take on screen, which needs that same real drag.

No PASS is claimed for either drop behaviour from this harness.

