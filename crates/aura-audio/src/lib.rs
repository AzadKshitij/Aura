//! Aura audio output: transport, preview cache, and the player the device
//! callback drives.
//!
//! The playback core is device-independent and tested without a device; [`Output`]
//! is the thin backend that drives it through `cpal` (WASAPI shared mode on Windows)
//! and calls [`Player::pull`] from the device callback.
//!
//! - [`Transport`] tracks position and play state over a frame length (EDT-07
//!   playhead, EDT-21 play/pause, EDT-22 stop). Position advances only when
//!   samples are pulled.
//! - [`Preview`] renders a [`aura_doc::Project`] once and caches the interleaved
//!   samples, so the UI and playback never re-run the edit list per frame.
//! - [`Player`] joins the two behind one allocation-free `pull`.
//! - [`Output`] opens the default device through `cpal` and drives a [`Player`]
//!   from the device callback, mapping the take's channels onto the device's.

#![forbid(unsafe_code)]

mod output;
mod player;
mod preview;
mod transport;

pub use output::{Output, OutputDeviceInfo, OutputError, list_output_devices};
pub use player::Player;
pub use preview::Preview;
pub use transport::Transport;
