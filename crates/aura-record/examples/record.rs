//! Record two seconds from the default microphone to a WAV file.
//!
//! Opens [`Recorder`] on the default input device, creates a mono 16-bit
//! [`WavWriter`] at the negotiated rate, polls the capture in a loop for two
//! seconds, writes every mono frame, stops, finishes the file and prints the
//! device, rate, peak, frame count and file size. Exits non-zero with a clear
//! message when there is no input device or the file cannot be written.
//!
//! A muted microphone still records (silence); the peak then simply reports
//! `0.0`, which is a property of the input, not a failure of capture.

use std::time::{Duration, Instant};

use aura_io::{WavFormat, WavWriter};
use aura_record::Recorder;

/// The requested recording length.
const DURATION: Duration = Duration::from_secs(2);

/// File name of the test take inside the system temp directory.
const OUTPUT_FILE: &str = "aura-record-test.wav";

/// How often the example drains the capture ring.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

fn main() {
    let mut recorder = match Recorder::new() {
        Ok(recorder) => recorder,
        Err(error) => {
            eprintln!("record: cannot open the input device: {error}");
            std::process::exit(1);
        }
    };

    println!("Device: {}", recorder.device_name());
    println!("Sample rate: {} Hz", recorder.sample_rate());
    println!("Input channels: {}", recorder.input_channels());

    let path = std::env::temp_dir().join(OUTPUT_FILE);
    let mut writer = match WavWriter::create(&path, recorder.sample_rate(), 1, WavFormat::Pcm16) {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!("record: cannot create {}: {error}", path.display());
            std::process::exit(1);
        }
    };

    let mut write_error: Option<String> = None;
    let mut peak = 0.0_f32;
    let mut rms = 0.0_f32;
    let deadline = Instant::now() + DURATION;

    while Instant::now() < deadline {
        recorder.poll(&mut |frames| {
            if write_error.is_none()
                && let Err(error) = writer.write(frames)
            {
                write_error = Some(error.to_string());
            }
        });

        let level = recorder.level();
        peak = peak.max(level.peak);
        rms = level.rms;
        std::thread::sleep(POLL_INTERVAL);
    }

    // Drain what the last sleep left in the ring before stopping (REC-07).
    recorder.poll(&mut |frames| {
        if write_error.is_none()
            && let Err(error) = writer.write(frames)
        {
            write_error = Some(error.to_string());
        }
    });

    if let Err(error) = recorder.stop() {
        eprintln!("record: cannot stop the input stream: {error}");
        std::process::exit(1);
    }

    if let Some(error) = write_error {
        eprintln!("record: cannot write {}: {error}", path.display());
        std::process::exit(1);
    }

    let frames = writer.frames_written();
    if let Err(error) = writer.finish() {
        eprintln!("record: cannot finish {}: {error}", path.display());
        std::process::exit(1);
    }

    let size = match std::fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            eprintln!("record: cannot read {}: {error}", path.display());
            std::process::exit(1);
        }
    };

    println!(
        "Frames written: {frames} ({:.3} s)",
        frames as f64 / f64::from(recorder.sample_rate())
    );
    println!("Captured frames: {}", recorder.captured_frames());
    println!("Peak: {peak:.4}  RMS: {rms:.4}");
    println!("Dropped frames: {}", recorder.dropped_frames());
    println!("Wrote {} ({size} bytes)", path.display());
}
