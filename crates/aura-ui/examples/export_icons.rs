//! Exports every glyph of the 16 pt icon set as SVG and PNG, for review outside the app.
//!
//! ```text
//! cargo run -p aura-ui --example export_icons -- target/icon-review [size]
//! ```
//!
//! Writes `<out>/svg/<Glyph>.svg`, `<out>/png/<Glyph>.png` (transparent, ink `#171614`, `size`
//! px square, 256 by default) and `<out>/contact-sheet.png` (every glyph on the app's paper
//! colour, large, with a row at the true 16 px size below). The art is the set's own geometry
//! from `icons::drawing`, so what you review is exactly what the app paints. The rasteriser is
//! a small supersampling one, written here so the export needs no extra dependency.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use aura_ui::icons::{self, BOX, Glyph, STROKE};

const ALL: [Glyph; 32] = [
    Glyph::Trim,
    Glyph::FadeIn,
    Glyph::FadeOut,
    Glyph::FadeLevel,
    Glyph::Normalize,
    Glyph::Delete,
    Glyph::Silence,
    Glyph::Undo,
    Glyph::Redo,
    Glyph::Export,
    Glyph::ZoomIn,
    Glyph::ZoomOut,
    Glyph::Fit,
    Glyph::ZoomSelection,
    Glyph::More,
    Glyph::Mic,
    Glyph::Help,
    Glyph::Plus,
    Glyph::Close,
    Glyph::Record,
    Glyph::Stop,
    Glyph::Play,
    Glyph::Pause,
    Glyph::Speaker,
    Glyph::SpeakerMuted,
    Glyph::Cleanup,
    Glyph::Folder,
    Glyph::File,
    Glyph::Check,
    Glyph::Retry,
    Glyph::ChevronDown,
    Glyph::Marker,
];

const INK: [u8; 3] = [0x17, 0x16, 0x14];
const PAPER: [u8; 3] = [0xF6, 0xF4, 0xEF];
/// Samples per pixel along each axis.
const SUPER: usize = 4;

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let out: PathBuf = args
        .next()
        .map_or_else(|| PathBuf::from("target/icon-review"), PathBuf::from);
    let size: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(256);
    std::fs::create_dir_all(out.join("svg"))?;
    std::fs::create_dir_all(out.join("png"))?;

    let mut coverage = Vec::new();
    for glyph in ALL {
        let parts = icons::drawing(glyph).parts();
        std::fs::write(out.join(format!("svg/{glyph:?}.svg")), svg(&parts))?;
        let alpha = rasterise(&parts, size);
        let rgba: Vec<u8> = alpha
            .iter()
            .flat_map(|&a| [INK[0], INK[1], INK[2], a])
            .collect();
        write_png(&out.join(format!("png/{glyph:?}.png")), size, size, &rgba)?;
        coverage.push((glyph, parts));
    }

    // Contact sheet: 8 columns of big glyphs on paper, then the true 16 px row beneath.
    let big = 128;
    let (cols, pad) = (8, 16);
    let rows = ALL.len().div_ceil(cols);
    let width = cols * (big + pad) + pad;
    let small_row = 16 + pad * 2;
    let height = rows * (big + pad) + pad + small_row;
    let mut sheet = vec![0u8; width * height * 3];
    for px in sheet.as_chunks_mut::<3>().0 {
        *px = PAPER;
    }
    for (index, (_, parts)) in coverage.iter().enumerate() {
        let (cx, cy) = (index % cols, index / cols);
        blit(
            &mut sheet,
            width,
            pad + cx * (big + pad),
            pad + cy * (big + pad),
            &rasterise(parts, big),
            big,
        );
        let x = pad + index * (16 + 8);
        let y = rows * (big + pad) + pad * 2;
        if x + 16 <= width {
            blit(&mut sheet, width, x, y, &rasterise(parts, 16), 16);
        }
    }
    let rgba: Vec<u8> = sheet
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2], 255])
        .collect();
    write_png(&out.join("contact-sheet.png"), width, height, &rgba)?;

    let mut legend = String::new();
    for (index, glyph) in ALL.iter().enumerate() {
        let _ = writeln!(
            legend,
            "row {} col {}: {glyph:?}",
            index / cols + 1,
            index % cols + 1
        );
    }
    std::fs::write(out.join("contact-sheet.txt"), legend)?;
    println!("wrote {} icons to {}", ALL.len(), out.display());
    Ok(())
}

fn svg(parts: &[(bool, Vec<[f32; 2]>)]) -> String {
    let mut body = String::new();
    for (filled, points) in parts {
        let path: Vec<String> = points
            .iter()
            .map(|p| format!("{:.3},{:.3}", p[0], p[1]))
            .collect();
        let path = path.join(" ");
        if *filled {
            let _ = writeln!(body, r##"  <polygon points="{path}" fill="#171614"/>"##);
        } else {
            let _ = writeln!(
                body,
                r##"  <polyline points="{path}" fill="none" stroke="#171614" stroke-width="{STROKE}" stroke-linecap="round" stroke-linejoin="round"/>"##
            );
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\" width=\"16\" height=\"16\">\n{body}</svg>\n"
    )
}

/// Coverage (0..=255) of the glyph on a `size` × `size` grid, `SUPER`² samples per pixel.
fn rasterise(parts: &[(bool, Vec<[f32; 2]>)], size: usize) -> Vec<u8> {
    let scale = size as f32 / BOX;
    let half = STROKE * 0.5;
    let mut out = vec![0u8; size * size];
    for y in 0..size {
        for x in 0..size {
            let mut hits = 0;
            for sy in 0..SUPER {
                for sx in 0..SUPER {
                    let px = (x as f32 + (sx as f32 + 0.5) / SUPER as f32) / scale;
                    let py = (y as f32 + (sy as f32 + 0.5) / SUPER as f32) / scale;
                    if parts.iter().any(|(filled, points)| {
                        if *filled {
                            inside(points, px, py)
                        } else {
                            points
                                .windows(2)
                                .any(|seg| distance(seg[0], seg[1], px, py) <= half)
                        }
                    }) {
                        hits += 1;
                    }
                }
            }
            out[y * size + x] = (hits * 255 / (SUPER * SUPER)) as u8;
        }
    }
    out
}

/// Distance from `(px, py)` to the segment `a`–`b`; round caps and joins fall out of this.
fn distance(a: [f32; 2], b: [f32; 2], px: f32, py: f32) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((px - a[0]) * dx + (py - a[1]) * dy) / len2).clamp(0.0, 1.0)
    };
    let (cx, cy) = (a[0] + t * dx, a[1] + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Even-odd point-in-polygon.
fn inside(points: &[[f32; 2]], px: f32, py: f32) -> bool {
    let mut inside = false;
    let mut j = points.len().wrapping_sub(1);
    for i in 0..points.len() {
        let (a, b) = (points[i], points[j]);
        if (a[1] > py) != (b[1] > py) && px < (b[0] - a[0]) * (py - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Composite `alpha` (ink) onto an RGB sheet at `(x0, y0)`.
fn blit(sheet: &mut [u8], width: usize, x0: usize, y0: usize, alpha: &[u8], size: usize) {
    for y in 0..size {
        for x in 0..size {
            let a = u32::from(alpha[y * size + x]);
            let at = ((y0 + y) * width + x0 + x) * 3;
            for c in 0..3 {
                let base = u32::from(sheet[at + c]);
                sheet[at + c] = ((u32::from(INK[c]) * a + base * (255 - a)) / 255) as u8;
            }
        }
    }
}

/// A minimal RGBA PNG writer (stored deflate blocks; the files are small).
fn write_png(path: &Path, width: usize, height: usize, rgba: &[u8]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity((width * 4 + 1) * height);
    for row in rgba.chunks_exact(width * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(block) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        z.extend_from_slice(&(block.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        z.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&(width as u32).to_be_bytes());
    header.extend_from_slice(&(height as u32).to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &z);
    chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in &png[start..] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    png.extend_from_slice(&(!crc).to_be_bytes());
}
