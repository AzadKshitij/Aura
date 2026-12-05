//! Aura audio output: transport, preview cache, and the player the device
//! callback drives.
//!
//! This crate holds the device-independent playback core. It knows nothing about
//! WASAPI; the next slice owns the output stream and calls [`Player::pull`] from
//! its callback.
//!
//! - [`Transport`] tracks position and play state over a frame length (EDT-07
//!   playhead, EDT-21 play/pause, EDT-22 stop). Position advances only when
//!   samples are pulled.
//! - [`Preview`] renders a [`aura_doc::Project`] once and caches the interleaved
//!   samples, so the UI and playback never re-run the edit list per frame.
//! - [`Player`] joins the two behind one allocation-free `pull`.

#![forbid(unsafe_code)]

mod player;
mod preview;
mod transport;

pub use player::Player;
pub use preview::Preview;
pub use transport::Transport;
