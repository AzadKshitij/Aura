//! The explicit model downloader against the pinned release asset (D-20).
//!
//! A plain `cargo test --workspace` never touches the network: the real fetch
//! runs only when `AURA_DOWNLOAD_SMOKE` is set and `AURA_TOOLS_DIR` names a
//! scratch folder. That exercises the same [`aura_ai::models::download`] the
//! Cleanup sheet's `Download` button runs, including the pinned SHA-256, so a
//! moved or replaced release asset fails here instead of in the app.

use std::sync::atomic::AtomicBool;

use aura_ai::models;

#[test]
fn the_pinned_cli_downloads_and_verifies() {
    if std::env::var_os("AURA_DOWNLOAD_SMOKE").is_none() {
        eprintln!("SKIP: set AURA_DOWNLOAD_SMOKE=1 and AURA_TOOLS_DIR to run the real download");
        return;
    }
    let model = &models::DEEP_FILTER_EXE;
    let mut downloaded = 0u64;
    models::download(model, &AtomicBool::new(false), |progress| {
        downloaded = downloaded.max(progress.downloaded);
    })
    .expect("the pinned asset downloads and matches its SHA-256");

    assert!(model.installed(), "the file lands at its tools path");
    assert!(
        downloaded > 0,
        "progress was reported while the bytes arrived"
    );
    let size = std::fs::metadata(model.destination())
        .expect("the installed file has metadata")
        .len();
    assert_eq!(size, model.size_bytes, "the pinned size is exact");

    let _ = std::fs::remove_file(model.destination());
}
