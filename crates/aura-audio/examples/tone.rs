//! Play a one-second 440 Hz sine through the real output device.
//!
//! Builds a mono 48 kHz [`Project`], opens [`Output`], plays the take to the
//! end, and prints the device, negotiated rate and frames played. Exits 0 on
//! success; exits non-zero with a clear message when there is no device or no
//! configuration at the take's rate.

use std::f64::consts::TAU;
use std::time::{Duration, Instant};

use aura_audio::{Output, Player};
use aura_doc::Project;
use aura_io::Wav;

/// The take's sample rate; the output must match it (resampling is later).
const SAMPLE_RATE: u32 = 48_000;
const FREQ_HZ: f64 = 440.0;
const AMPLITUDE: f64 = 0.2;
const DURATION_SECS: f64 = 1.0;

fn main() {
    let frames = (f64::from(SAMPLE_RATE) * DURATION_SECS) as usize;
    let samples: Vec<f32> = (0..frames)
        .map(|index| {
            let t = index as f64 / f64::from(SAMPLE_RATE);
            (AMPLITUDE * (TAU * FREQ_HZ * t).sin()) as f32
        })
        .collect();

    let project = Project::new(Wav {
        sample_rate: SAMPLE_RATE,
        channels: 1,
        samples,
    });
    let player = Player::new(&project);

    let output = match Output::new(player) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("tone: cannot start playback: {error}");
            std::process::exit(1);
        }
    };

    println!("Device: {}", output.device_name());
    println!("Sample rate: {} Hz", output.sample_rate());
    println!("Channels: {}", output.channels());
    match output.buffer_size() {
        Some(frames) if output.buffer_is_fixed() => {
            println!("Buffer: {frames} frames (fixed, 10 ms target)")
        }
        Some(frames) => println!("Buffer: {frames} frames (device default)"),
        None => println!("Buffer: unknown"),
    }

    output.play();

    // Keep the shared player current while the example runs. `sync` re-renders
    // only when the project changed, so this is cheap.
    let deadline = Instant::now() + Duration::from_secs(5);
    while output.is_playing() && Instant::now() < deadline {
        output.sync(&project);
        std::thread::sleep(Duration::from_millis(10));
    }

    let played = output.position_frames();
    println!("Frames played: {played}");

    if played < frames {
        eprintln!("tone: playback ended early ({played} of {frames} frames)");
        std::process::exit(1);
    }
}
