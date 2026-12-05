//! Shared timecode and rate formatting for the Record and Edit screens.
//!
//! Every screen draws the same clock and unit strings, so they come from one place. Tenths are
//! truncated, never rounded, so a display can never run ahead of the audio it names.

/// `HH:MM:SS.d`, tenths truncated so the display never runs ahead of the audio.
pub fn format_timecode(seconds: f64) -> String {
    let tenths = seconds_to_tenths(seconds);
    let hours = tenths / 36_000;
    let minutes = (tenths / 600) % 60;
    let secs = (tenths / 10) % 60;
    let tenth = tenths % 10;
    format!("{hours:02}:{minutes:02}:{secs:02}.{tenth}")
}

/// Whole tenths of a second, truncating non-positive and non-finite values to zero.
pub fn seconds_to_tenths(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * 10.0).floor() as u64
}

/// `48 kHz` or `44.1 kHz`.
pub fn format_khz(sample_rate: u32) -> String {
    let khz = f64::from(sample_rate) / 1000.0;
    if (khz - khz.round()).abs() < 1e-9 {
        format!("{khz:.0} kHz")
    } else {
        format!("{khz:.1} kHz")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecode_shows_hours_minutes_seconds_and_tenths() {
        assert_eq!(format_timecode(0.0), "00:00:00.0");
        assert_eq!(format_timecode(2.0), "00:00:02.0");
        assert_eq!(format_timecode(61.29), "00:01:01.2");
        assert_eq!(format_timecode(3661.0), "01:01:01.0");
    }

    #[test]
    fn negative_and_non_finite_times_stay_at_zero() {
        assert_eq!(format_timecode(-1.0), "00:00:00.0");
        assert_eq!(format_timecode(f64::NAN), "00:00:00.0");
        assert_eq!(seconds_to_tenths(f64::INFINITY), 0);
    }

    #[test]
    fn format_reads_khz() {
        assert_eq!(format_khz(48_000), "48 kHz");
        assert_eq!(format_khz(44_100), "44.1 kHz");
    }
}
