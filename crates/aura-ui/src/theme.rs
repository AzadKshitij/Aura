//! Aura's semantic design tokens.
//!
//! Every colour a component paints comes from this struct; components never name a hex value.
//! The light palette is the canonical "Quiet Instrument" paper-and-ink set, and the dark palette
//! is its warm-charcoal counterpart.

use std::path::Path;

use rune::color::{Color, hex};
use rune::tok::{Family, TextStyle};

/// The 8 pt spacing rhythm.
pub mod space {
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 16.0;
    pub const LG: f32 = 24.0;
    pub const XL: f32 = 32.0;
    pub const SECTION: f32 = 48.0;
}

/// Corner radii from the design system.
pub mod radius {
    pub const SM: f32 = 6.0;
    pub const MD: f32 = 8.0;
    pub const LG: f32 = 16.0;
    pub const FULL: f32 = 999.0;
}

/// State changes settle in 120 ms, ease-out. Rune's spring carries the same duration and no
/// overshoot, which reads as the design's mechanical, well-damped switch.
pub const MOTION: rune::Spring = rune::Spring::new(0.12, 0.0);

/// Semantic colour and type tokens for one appearance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub dark: bool,
    pub canvas: Color,
    pub surface: Color,
    pub surface_subtle: Color,
    pub text: Color,
    pub text_muted: Color,
    pub hairline: Color,
    pub signal: Color,
    pub signal_hover: Color,
    pub on_signal: Color,
    pub selection_tint: Color,
    pub ready: Color,
    pub ready_tint: Color,
    pub waveform: Color,
    pub waveform_ghost: Color,
    pub neutral_90: Color,
    pub neutral_95: Color,
    pub error: Color,
    pub error_tint: Color,
    /// Amber for the REC-09 input-loss banner; a status colour, not a second accent.
    pub warning: Color,
    pub warning_tint: Color,
    /// Ambient sheet/popover shadow, already carrying its alpha.
    pub shadow: Color,
    /// Windows' close-caption hover, a system affordance rather than a second accent.
    pub caption_close: Color,
    pub on_caption_close: Color,
    /// The record/stop glyph on the vermilion button; white reads on signal in both themes.
    pub record_glyph: Color,
}

fn token(value: &str) -> Color {
    hex(value).expect("Aura token is a valid #rrggbb colour")
}

impl Theme {
    pub fn light() -> Self {
        Self {
            dark: false,
            canvas: token("#F6F4EF"),
            surface: token("#FFFFFF"),
            surface_subtle: token("#EFECE4"),
            text: token("#171614"),
            text_muted: token("#6F6A61"),
            hairline: token("#E3DED4"),
            signal: token("#FF4D2E"),
            signal_hover: token("#E63E20"),
            on_signal: Color::WHITE,
            selection_tint: token("#FBE9E3"),
            ready: token("#4F7A5B"),
            ready_tint: token("#EAF1EC"),
            waveform: token("#24211D"),
            waveform_ghost: token("#C4BEB4"),
            neutral_90: token("#E6E2DE"),
            neutral_95: token("#F5F0EC"),
            error: token("#B23A1E"),
            error_tint: token("#FFF3EF"),
            warning: token("#8A5A00"),
            warning_tint: token("#FBF1DC"),
            shadow: token("#171614").alpha(0.10),
            caption_close: token("#C42B1C"),
            on_caption_close: Color::WHITE,
            record_glyph: Color::WHITE,
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            canvas: token("#141310"),
            surface: token("#1C1A17"),
            surface_subtle: token("#25221D"),
            text: token("#F2EFE8"),
            text_muted: token("#A39D93"),
            hairline: token("#332F28"),
            signal: token("#FF5A3D"),
            signal_hover: token("#FF7356"),
            on_signal: Color::WHITE,
            selection_tint: token("#3B241D"),
            ready: token("#7FA98A"),
            ready_tint: token("#1E2A22"),
            waveform: token("#EDE9E0"),
            waveform_ghost: token("#4A453D"),
            neutral_90: token("#2B2822"),
            neutral_95: token("#201E1A"),
            error: token("#E2644A"),
            error_tint: token("#2A1814"),
            warning: token("#E0AF5C"),
            warning_tint: token("#2A2114"),
            shadow: Color::BLACK.alpha(0.45),
            caption_close: token("#C42B1C"),
            on_caption_close: Color::WHITE,
            record_glyph: Color::WHITE,
        }
    }

    pub fn of(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    /// Instrument Sans at `size`/`weight` (the bundled variable face carries 400–700).
    pub fn ui(&self, size: f32, weight: f32) -> TextStyle {
        TextStyle::new(size, weight).family(Family::Sans)
    }

    /// JetBrains Mono with tabular figures, for timecodes, values and dB.
    pub fn mono(&self, size: f32, weight: f32) -> TextStyle {
        TextStyle::new(size, weight)
            .family(Family::Mono)
            .features("'tnum' 1")
    }

    /// A fully transparent paint derived from a themed surface, so nothing hardcodes
    /// `Color::TRANSPARENT`.
    pub fn clear(&self) -> Color {
        self.surface.alpha(0.0)
    }
}

/// The `--theme dark|light` choice, or `None` to follow the system.
///
/// The command line wins (snapshots and tests pass it explicitly); otherwise, in a live
/// window, the appearance chosen last time is read from [`THEME_FILE_NAME`] beside the other
/// settings (Slice 10).
pub fn initial_dark() -> Option<bool> {
    if let Some(choice) = cli_theme_choice() {
        return Some(choice);
    }
    if rune::is_headless() {
        return None;
    }
    load_saved_theme_from(&aura_ai::config::settings_dir().join(THEME_FILE_NAME))
}

/// The appearance a `--theme dark|light` argument selects, in either the `--theme value` or
/// `--theme=value` form. `None` when no valid appearance is named, so the saved choice applies.
fn cli_theme_choice() -> Option<bool> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--theme=") {
            if let Some(choice) = parse_theme(value) {
                return Some(choice);
            }
        } else if arg == "--theme"
            && let Some(choice) = args.next().as_deref().and_then(parse_theme)
        {
            return Some(choice);
        }
    }
    None
}

/// `dark` and `light` as the two explicit appearances; anything else is not a choice.
fn parse_theme(value: &str) -> Option<bool> {
    match value {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// The file the appearance choice is persisted in, beside `input-device.txt` (Slice 10).
pub const THEME_FILE_NAME: &str = "theme.txt";

/// Load the persisted appearance: `Some(true)` = Dark, `Some(false)` = Light, `None` = System.
pub fn load_saved_theme_from(path: &Path) -> Option<bool> {
    match std::fs::read_to_string(path).ok()?.trim() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// Persist the appearance choice; `None` writes `system`, so following the OS stays explicit.
pub fn save_theme_to(path: &Path, dark: Option<bool>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let value = match dark {
        Some(true) => "dark",
        Some(false) => "light",
        None => "system",
    };
    std::fs::write(path, value)
}

/// The `Appearance` switch's index for a choice: `System`, `Light`, `Dark` (Slice 10).
pub fn appearance_index(dark: Option<bool>) -> usize {
    match dark {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_theme_round_trips_dark_light_and_system() {
        let dir = std::env::temp_dir().join(format!("aura-ui-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(THEME_FILE_NAME);

        assert_eq!(
            load_saved_theme_from(&path),
            None,
            "no file yet means follow the system"
        );

        save_theme_to(&path, Some(true)).expect("save dark");
        assert_eq!(load_saved_theme_from(&path), Some(true));

        save_theme_to(&path, Some(false)).expect("save light");
        assert_eq!(load_saved_theme_from(&path), Some(false));

        save_theme_to(&path, None).expect("save system");
        assert_eq!(load_saved_theme_from(&path), None);

        // A hand-edited file with trailing whitespace is still the appearance it names.
        std::fs::write(&path, " dark \r\n").expect("write a padded choice");
        assert_eq!(load_saved_theme_from(&path), Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
