# scripts

## `acceptance.ps1`

End-to-end acceptance harness for the ten scenarios in
`docs/aura/03-interaction-spec.md` (lines 141–152).

```powershell
pwsh -NoProfile -File .\scripts\acceptance.ps1            # builds aura-app, then runs all ten
pwsh -NoProfile -File .\scripts\acceptance.ps1 -SkipBuild # reuse target\debug\aura-app.exe
```

Each scenario gets a fresh app process and a fresh folder under
`%TEMP%\opencode\aura-acceptance-<stamp>\<scenario>\`. The harness sets
`AURA_RECORDINGS_DIR` and `AURA_EXPORT_DIR` into that folder, so nothing under
Documents is touched. Every app process is killed when the scenario ends.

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
