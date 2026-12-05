//! Aura's own stroke icons, drawn on a 16 × 16 grid.
//!
//! The set is ours: paths are built from [`Shape`] strokes, fills and rects, so there is no icon
//! font and no new dependency. Geometry sits on whole or half points, which keeps a 16 pt icon
//! aligned to whole device pixels at 2× DPI; strokes are 1.5 pt with round caps and joints.
//!
//! An icon is decorative: buttons keep their text label (or their tooltip and accessible label
//! when icon-only). The colour always comes from the theme at the call site — `text`,
//! `on_signal`, `canvas` or `signal` — never a literal. `record_glyph` is the one documented
//! exception (design contract § Tokens).

use rune::color::Color;
use rune::{El, Shape, canvas};

/// The icon grid, in points.
pub const GRID: f32 = 16.0;
/// The stroke width every outline icon shares.
pub const STROKE: f32 = 1.5;

/// One icon in Aura's set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Record,
    Stop,
    Play,
    Pause,
    Mic,
    Speaker,
    SpeakerMuted,
    Trim,
    FadeIn,
    FadeOut,
    Normalize,
    Delete,
    Silence,
    Undo,
    Redo,
    ZoomIn,
    ZoomOut,
    Cleanup,
    Export,
    Folder,
    Check,
    Retry,
    Plus,
    ChevronDown,
    Close,
    File,
    /// The toolbar overflow control.
    More,
}

impl Icon {
    /// Every icon, in the order the gallery shows them.
    pub const ALL: &'static [Icon] = &[
        Icon::Record,
        Icon::Stop,
        Icon::Play,
        Icon::Pause,
        Icon::Mic,
        Icon::Speaker,
        Icon::SpeakerMuted,
        Icon::Trim,
        Icon::FadeIn,
        Icon::FadeOut,
        Icon::Normalize,
        Icon::Delete,
        Icon::Silence,
        Icon::Undo,
        Icon::Redo,
        Icon::ZoomIn,
        Icon::ZoomOut,
        Icon::Cleanup,
        Icon::Export,
        Icon::Folder,
        Icon::Check,
        Icon::Retry,
        Icon::Plus,
        Icon::ChevronDown,
        Icon::Close,
        Icon::File,
        Icon::More,
    ];

    /// The stable name used by the gallery and the geometry test.
    pub fn name(self) -> &'static str {
        match self {
            Icon::Record => "record",
            Icon::Stop => "stop",
            Icon::Play => "play",
            Icon::Pause => "pause",
            Icon::Mic => "mic",
            Icon::Speaker => "speaker",
            Icon::SpeakerMuted => "speaker-muted",
            Icon::Trim => "trim",
            Icon::FadeIn => "fade-in",
            Icon::FadeOut => "fade-out",
            Icon::Normalize => "normalize",
            Icon::Delete => "delete",
            Icon::Silence => "silence",
            Icon::Undo => "undo",
            Icon::Redo => "redo",
            Icon::ZoomIn => "zoom-in",
            Icon::ZoomOut => "zoom-out",
            Icon::Cleanup => "cleanup",
            Icon::Export => "export",
            Icon::Folder => "folder",
            Icon::Check => "check",
            Icon::Retry => "retry",
            Icon::Plus => "plus",
            Icon::ChevronDown => "chevron-down",
            Icon::Close => "close",
            Icon::File => "file",
            Icon::More => "more",
        }
    }

    /// The icon as a centred square canvas in the theme colour the caller picked. It is
    /// decorative: the button keeps the label a screen reader reads.
    pub fn el(self, color: Color, size: f32) -> El {
        canvas(self.shape(color)).size(size, size).a11y_hidden()
    }

    /// The drawing itself. `color` is a theme token; nothing here names a hex value.
    ///
    /// The shape carries the grid as its view box, so the same drawing stretches when it is used
    /// at a larger size (the record dot, the stop square).
    pub fn shape(self, color: Color) -> Shape {
        let mut shape = match self {
            Icon::Record => Shape::new().fill(circle(8.0, 8.0, 5.0), color),
            Icon::Stop => Shape::new().rounded_rect([3.0, 3.0, 10.0, 10.0], 1.5, color),
            Icon::Play => Shape::new().fill(pts(&[(3.0, 2.5), (14.0, 8.0), (3.0, 13.5)]), color),
            Icon::Pause => Shape::new()
                .rect([3.5, 2.5, 3.0, 11.0], color)
                .rect([9.5, 2.5, 3.0, 11.0], color),
            Icon::Mic => Shape::new()
                .rounded_rect([6.0, 2.0, 4.0, 7.0], 2.0, color)
                .stroke(arc(8.0, 8.5, 4.5, 0.0, 180.0, 16), STROKE, color)
                .line(p(8.0, 13.0), p(8.0, 14.5), STROKE, round(), color)
                .line(p(5.5, 14.5), p(10.5, 14.5), STROKE, round(), color),
            Icon::Speaker => Shape::new()
                .fill(
                    pts(&[
                        (2.0, 5.5),
                        (4.5, 5.5),
                        (8.0, 2.5),
                        (8.0, 13.5),
                        (4.5, 10.5),
                        (2.0, 10.5),
                    ]),
                    color,
                )
                .stroke(
                    pts(&[(10.5, 5.5), (12.0, 8.0), (10.5, 10.5)]),
                    STROKE,
                    color,
                )
                .stroke(
                    pts(&[(12.5, 3.5), (14.5, 8.0), (12.5, 12.5)]),
                    STROKE,
                    color,
                ),
            Icon::SpeakerMuted => Shape::new()
                .fill(
                    pts(&[
                        (2.0, 5.5),
                        (4.5, 5.5),
                        (8.0, 2.5),
                        (8.0, 13.5),
                        (4.5, 10.5),
                        (2.0, 10.5),
                    ]),
                    color,
                )
                .line(p(10.0, 4.5), p(15.0, 11.5), STROKE, round(), color),
            Icon::Trim => Shape::new()
                .stroke_with(circle(4.0, 4.5, 2.25), true, STROKE, round(), color)
                .stroke_with(circle(4.0, 11.5, 2.25), true, STROKE, round(), color)
                .line(p(5.8, 5.8), p(13.5, 13.0), STROKE, round(), color)
                .line(p(5.8, 10.2), p(13.5, 3.0), STROKE, round(), color),
            Icon::FadeIn => {
                Shape::new().fill(pts(&[(2.5, 13.5), (13.5, 2.5), (13.5, 13.5)]), color)
            }
            Icon::FadeOut => {
                Shape::new().fill(pts(&[(2.5, 2.5), (13.5, 13.5), (2.5, 13.5)]), color)
            }
            Icon::Normalize => Shape::new()
                .line(p(2.5, 2.0), p(13.5, 2.0), STROKE, round(), color)
                .line(p(3.0, 4.5), p(3.0, 11.5), STROKE, round(), color)
                .line(p(5.5, 2.5), p(5.5, 13.5), STROKE, round(), color)
                .line(p(8.0, 3.5), p(8.0, 12.5), STROKE, round(), color)
                .line(p(10.5, 5.0), p(10.5, 11.0), STROKE, round(), color)
                .line(p(13.0, 6.0), p(13.0, 10.0), STROKE, round(), color),
            Icon::Delete => Shape::new()
                .stroke(
                    pts(&[(6.0, 2.5), (6.0, 1.5), (10.0, 1.5), (10.0, 2.5)]),
                    STROKE,
                    color,
                )
                .line(p(2.5, 4.0), p(13.5, 4.0), STROKE, round(), color)
                .stroke_with(
                    pts(&[(4.0, 4.5), (12.0, 4.5), (11.0, 14.0), (5.0, 14.0)]),
                    true,
                    STROKE,
                    round(),
                    color,
                )
                .line(p(6.5, 6.5), p(7.0, 11.5), STROKE, round(), color)
                .line(p(9.5, 6.5), p(9.0, 11.5), STROKE, round(), color),
            Icon::Silence => Shape::new().line(p(2.0, 8.0), p(14.0, 8.0), STROKE, round(), color),
            Icon::Undo => Shape::new()
                .stroke(arc(8.0, 8.0, 5.0, 180.0, 420.0, 20), STROKE, color)
                .stroke(pts(&[(6.0, 5.5), (3.0, 8.0), (6.0, 10.5)]), STROKE, color),
            Icon::Redo => Shape::new()
                .stroke(arc(8.0, 8.0, 5.0, 0.0, -240.0, 20), STROKE, color)
                .stroke(
                    pts(&[(10.0, 5.5), (13.0, 8.0), (10.0, 10.5)]),
                    STROKE,
                    color,
                ),
            Icon::ZoomIn => Shape::new()
                .stroke_with(circle(7.0, 7.0, 4.5), true, STROKE, round(), color)
                .line(p(10.2, 10.2), p(14.0, 14.0), STROKE, round(), color)
                .line(p(4.5, 7.0), p(9.5, 7.0), STROKE, round(), color)
                .line(p(7.0, 4.5), p(7.0, 9.5), STROKE, round(), color),
            Icon::ZoomOut => Shape::new()
                .stroke_with(circle(7.0, 7.0, 4.5), true, STROKE, round(), color)
                .line(p(10.2, 10.2), p(14.0, 14.0), STROKE, round(), color)
                .line(p(4.5, 7.0), p(9.5, 7.0), STROKE, round(), color),
            Icon::Cleanup => Shape::new()
                .fill(star(7.0, 9.5, 5.5, 2.2), color)
                .fill(star(12.5, 3.5, 2.2, 0.9), color),
            Icon::Export => Shape::new()
                .line(p(8.0, 2.0), p(8.0, 10.0), STROKE, round(), color)
                .stroke(pts(&[(4.5, 7.0), (8.0, 10.5), (11.5, 7.0)]), STROKE, color)
                .stroke(
                    pts(&[(2.5, 10.5), (2.5, 14.0), (13.5, 14.0), (13.5, 10.5)]),
                    STROKE,
                    color,
                ),
            Icon::Folder => Shape::new().stroke_with(
                pts(&[
                    (2.0, 4.5),
                    (6.5, 4.5),
                    (8.0, 6.0),
                    (14.0, 6.0),
                    (14.0, 13.0),
                    (2.0, 13.0),
                ]),
                true,
                STROKE,
                round(),
                color,
            ),
            Icon::Check => {
                Shape::new().stroke(pts(&[(2.5, 8.5), (6.5, 12.5), (13.5, 3.5)]), STROKE, color)
            }
            Icon::Retry => Shape::new()
                .stroke(arc(8.0, 8.0, 5.0, 240.0, 590.0, 20), STROKE, color)
                .fill(pts(&[(10.5, 0.5), (13.5, 5.0), (8.5, 5.0)]), color),
            Icon::Plus => Shape::new()
                .line(p(8.0, 3.0), p(8.0, 13.0), STROKE, round(), color)
                .line(p(3.0, 8.0), p(13.0, 8.0), STROKE, round(), color),
            Icon::ChevronDown => {
                Shape::new().stroke(pts(&[(4.0, 6.0), (8.0, 10.0), (12.0, 6.0)]), STROKE, color)
            }
            Icon::Close => Shape::new()
                .line(p(3.5, 3.5), p(12.5, 12.5), STROKE, round(), color)
                .line(p(12.5, 3.5), p(3.5, 12.5), STROKE, round(), color),
            Icon::File => Shape::new()
                .stroke_with(
                    pts(&[
                        (3.5, 1.5),
                        (9.5, 1.5),
                        (12.5, 4.5),
                        (12.5, 14.5),
                        (3.5, 14.5),
                    ]),
                    true,
                    STROKE,
                    round(),
                    color,
                )
                .stroke(pts(&[(9.5, 1.5), (9.5, 4.5), (12.5, 4.5)]), STROKE, color)
                .line(p(6.0, 8.0), p(10.0, 8.0), STROKE, round(), color)
                .line(p(6.0, 11.0), p(10.0, 11.0), STROKE, round(), color),
            Icon::More => Shape::new()
                .rounded_rect([2.0, 7.0, 2.0, 2.0], 1.0, color)
                .rounded_rect([7.0, 7.0, 2.0, 2.0], 1.0, color)
                .rounded_rect([12.0, 7.0, 2.0, 2.0], 1.0, color),
        };
        shape.view_box = Some([GRID, GRID]);
        shape
    }
}

fn round() -> rune::LineCap {
    rune::LineCap::Round
}

/// Snap a coordinate to the half-point grid so it lands on whole device pixels at 2×.
fn snap(value: f32) -> f32 {
    (value * 2.0).round() / 2.0
}

fn p(x: f32, y: f32) -> [f32; 2] {
    [snap(x), snap(y)]
}

fn pts(points: &[(f32, f32)]) -> Vec<[f32; 2]> {
    points.iter().map(|&(x, y)| p(x, y)).collect()
}

/// A circle approximated by a closed polygon; every vertex is snapped.
fn circle(cx: f32, cy: f32, radius: f32) -> Vec<[f32; 2]> {
    let steps = 32;
    (0..steps)
        .map(|i| {
            let angle = i as f32 / steps as f32 * std::f32::consts::TAU;
            p(cx + radius * angle.cos(), cy + radius * angle.sin())
        })
        .collect()
}

/// An arc from `start` to `end` degrees, with screen-space angles (0° right, 90° down).
fn arc(cx: f32, cy: f32, radius: f32, start: f32, end: f32, steps: usize) -> Vec<[f32; 2]> {
    (0..=steps)
        .map(|i| {
            let angle = (start + (end - start) * i as f32 / steps as f32).to_radians();
            p(cx + radius * angle.cos(), cy + radius * angle.sin())
        })
        .collect()
}

/// An eight-point star; `outer` points up.
fn star(cx: f32, cy: f32, outer: f32, inner: f32) -> Vec<[f32; 2]> {
    (0..8)
        .map(|i| {
            let radius = if i % 2 == 0 { outer } else { inner };
            let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::FRAC_PI_4;
            p(cx + radius * angle.cos(), cy + radius * angle.sin())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::shape::Op;

    /// The stable op count per icon. A change here is a change to the drawn set, so the table is
    /// the contract the gallery and the screens rely on.
    const EXPECTED: &[(Icon, &str, usize)] = &[
        (Icon::Record, "record", 1),
        (Icon::Stop, "stop", 1),
        (Icon::Play, "play", 1),
        (Icon::Pause, "pause", 2),
        (Icon::Mic, "mic", 4),
        (Icon::Speaker, "speaker", 3),
        (Icon::SpeakerMuted, "speaker-muted", 2),
        (Icon::Trim, "trim", 4),
        (Icon::FadeIn, "fade-in", 1),
        (Icon::FadeOut, "fade-out", 1),
        (Icon::Normalize, "normalize", 6),
        (Icon::Delete, "delete", 5),
        (Icon::Silence, "silence", 1),
        (Icon::Undo, "undo", 2),
        (Icon::Redo, "redo", 2),
        (Icon::ZoomIn, "zoom-in", 4),
        (Icon::ZoomOut, "zoom-out", 3),
        (Icon::Cleanup, "cleanup", 2),
        (Icon::Export, "export", 3),
        (Icon::Folder, "folder", 1),
        (Icon::Check, "check", 1),
        (Icon::Retry, "retry", 2),
        (Icon::Plus, "plus", 2),
        (Icon::ChevronDown, "chevron-down", 1),
        (Icon::Close, "close", 2),
        (Icon::File, "file", 4),
        (Icon::More, "more", 3),
    ];

    #[test]
    fn the_name_to_geometry_mapping_is_stable() {
        assert_eq!(Icon::ALL.len(), EXPECTED.len());
        for &(icon, name, ops) in EXPECTED {
            assert_eq!(icon.name(), name, "name for {icon:?}");
            let shape = icon.shape(Color::BLACK);
            assert_eq!(shape.ops.len(), ops, "op count for {name}");
            assert_eq!(
                shape.view_box,
                Some([GRID, GRID]),
                "{name} keeps the 16 pt grid"
            );
        }
    }

    #[test]
    fn every_icon_has_a_unique_name() {
        let mut names: Vec<&str> = Icon::ALL.iter().map(|icon| icon.name()).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before, "icon names are unique");
    }

    #[test]
    fn every_icon_fits_the_grid_on_half_points() {
        for icon in Icon::ALL {
            let shape = icon.shape(Color::BLACK);
            let mut points: Vec<[f32; 2]> = Vec::new();
            for op in &shape.ops {
                match op {
                    Op::Stroke { points: p, .. } | Op::Fill { points: p, .. } => {
                        points.extend_from_slice(p)
                    }
                    Op::Rect { rect, .. } => {
                        points.push([rect[0], rect[1]]);
                        points.push([rect[0] + rect[2], rect[1] + rect[3]]);
                    }
                    Op::FillCompound { contours, .. } => {
                        points.extend(contours.iter().flatten().copied())
                    }
                    _ => {}
                }
            }
            assert!(!points.is_empty(), "{} has geometry", icon.name());
            for [x, y] in points {
                for value in [x, y] {
                    assert!(
                        (-0.01..=16.01).contains(&value),
                        "{} leaves the grid at {value}",
                        icon.name()
                    );
                    assert_eq!(
                        value * 2.0,
                        (value * 2.0).round(),
                        "{} is on a half point at {value}",
                        icon.name()
                    );
                }
            }
        }
    }
}
