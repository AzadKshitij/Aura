//! Aura process entry point.

#![forbid(unsafe_code)]
// A shipped Windows GUI build opens no console window; debug builds keep one so `--scene`,
// `--snap` and panic output stay visible.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    aura_ui::run();
}
