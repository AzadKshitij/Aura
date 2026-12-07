//! Embeds the Windows icon and version resource into `aura-app.exe`.
//!
//! The installer and the Explorer entry read the same metadata, so the
//! executable, the shortcut and Add/Remove Programs show one name and version.
//!
//! Resource embedding needs a Windows host (the `winres` toolchain) and a
//! Windows target. `#[cfg(windows)]` tests the host, which is what gates the
//! `winres` dependency, so on a Linux build the whole block below disappears
//! and nothing references the crate.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    {
        // Cross-compiling from a Windows host to a non-Windows target keeps
        // the resource out, matching the host-and-target condition above.
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            println!("cargo:rerun-if-changed=assets/aura.ico");

            let mut resource = winres::WindowsResource::new();
            resource.set_icon("assets/aura.ico");
            resource.set("ProductName", "Aura");
            resource.set(
                "FileDescription",
                "Aura — voice recorder and cleanup editor",
            );
            resource.set("LegalCopyright", "MIT License");
            resource.set("OriginalFilename", "Aura.exe");
            resource.set("InternalName", "Aura");
            resource
                .compile()
                .expect("embed the Windows icon and version resource");
        }
    }
}
