//! Where the out-of-process denoise backends live, and which one is selected.
//!
//! The embedded RNNoise model needs no configuration: it is compiled in. An
//! external backend does, so its locations are read here, from the environment
//! and from defaults, in one place that the app, the tests and the release
//! notes can point at (D-19, D-20).
//!
//! Production derives every tool path from the directory of the running
//! executable: the tools live in a `tools/` subdirectory beside it, so the
//! installed app carries its own copies and no machine-specific absolute path
//! is a default. Environment variables override that layout for development and
//! for the real-tool smoke tests (D-20).
//!
//! Every variable is optional. Unset means "the default", and an unknown value
//! never fails a take: it falls back to the embedded model.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Name of the subdirectory, beside the app executable, that holds the tools.
pub const TOOLS_DIR_NAME: &str = "tools";

/// File name of the `deep-filter` CLI under the tools directory.
pub const DEEP_FILTER_EXE_NAME: &str = "deep-filter.exe";

/// File name of the DeepFilterNet LADSPA plugin under the tools directory.
pub const DEEP_FILTER_LADSPA_DLL_NAME: &str = "deep_filter_ladspa.dll";

/// File name of the helper that loads the LADSPA plugin.
pub const LADSPA_HOST_EXE_NAME: &str = "aura-ladspa-host.exe";

/// Environment variable that selects the backend.
pub const BACKEND_ENV: &str = "AURA_DENOISE_BACKEND";
/// Environment variable that overrides the tools directory.
pub const TOOLS_DIR_ENV: &str = "AURA_TOOLS_DIR";
/// Environment variable that overrides the `deep-filter.exe` location.
pub const DEEP_FILTER_EXE_ENV: &str = "AURA_DEEP_FILTER_EXE";
/// Environment variable that overrides the LADSPA plugin location.
pub const DEEP_FILTER_LADSPA_DLL_ENV: &str = "AURA_DEEP_FILTER_LADSPA_DLL";
/// Environment variable that overrides the LADSPA helper's location.
pub const LADSPA_HOST_EXE_ENV: &str = "AURA_LADSPA_HOST_EXE";

/// Environment variable that overrides the folder the app keeps its settings in.
pub const SETTINGS_DIR_ENV: &str = "AURA_SETTINGS_DIR";

/// File, inside the settings folder, that remembers the chosen denoise backend.
pub const SELECTION_FILE_NAME: &str = "denoise-backend.txt";

/// Which denoise backend the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSelection {
    /// The embedded RNNoise model, compiled in and always available.
    Embedded,
    /// DeepFilterNet run as a separate executable.
    DeepFilterExe,
    /// DeepFilterNet loaded as a LADSPA plugin by a helper host.
    DeepFilterLadspa,
}

/// The backend selected by [`BACKEND_ENV`].
///
/// Unknown or unset values select [`BackendSelection::Embedded`], so a typo
/// never costs a take.
pub fn selected_backend() -> BackendSelection {
    backend_from_env().unwrap_or(BackendSelection::Embedded)
}

/// The backend [`BACKEND_ENV`] names, or `None` when the variable is unset or
/// empty.
///
/// Unlike [`selected_backend`] this keeps "nobody set an override" apart from
/// "the embedded model", so the app can let a saved choice win while a
/// development override still takes precedence.
pub fn backend_from_env() -> Option<BackendSelection> {
    std::env::var(BACKEND_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| parse_backend(&value))
}

/// Parse a [`BACKEND_ENV`] value: `embedded`, `deepfilter-exe` or
/// `deepfilter-ladspa`, case-insensitive; anything else is `embedded`.
pub fn parse_backend(value: &str) -> BackendSelection {
    match value.trim().to_ascii_lowercase().as_str() {
        "deepfilter-exe" => BackendSelection::DeepFilterExe,
        "deepfilter-ladspa" => BackendSelection::DeepFilterLadspa,
        _ => BackendSelection::Embedded,
    }
}

impl BackendSelection {
    /// The stable token written to the settings file and accepted by
    /// [`BACKEND_ENV`]. It round-trips through [`parse_backend`].
    pub fn key(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::DeepFilterExe => "deepfilter-exe",
            Self::DeepFilterLadspa => "deepfilter-ladspa",
        }
    }

    /// The name the Cleanup sheet's model list shows.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Embedded => "RNNoise",
            Self::DeepFilterExe => "DeepFilterNet 3 (CLI)",
            Self::DeepFilterLadspa => "DeepFilterNet 3 (LADSPA)",
        }
    }

    /// Every selection, in the order the Cleanup sheet lists them: the embedded
    /// model first, because it is always available.
    pub fn all() -> [Self; 3] {
        [Self::Embedded, Self::DeepFilterExe, Self::DeepFilterLadspa]
    }
}

/// The folder the app keeps its settings in: [`SETTINGS_DIR_ENV`], else
/// `%APPDATA%\Aura` on Windows, else `$XDG_CONFIG_HOME/aura` (or
/// `~/.config/aura`).
pub fn settings_dir() -> PathBuf {
    if let Some(path) = env_path(SETTINGS_DIR_ENV) {
        return path;
    }
    settings_dir_from(
        std::env::var_os("APPDATA").map(PathBuf::from),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from),
    )
}

/// The settings folder implied by the platform variables, so the fallback order
/// is pure and unit-testable.
fn settings_dir_from(
    appdata: Option<PathBuf>,
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    if let Some(appdata) = appdata.filter(|path| !path.as_os_str().is_empty()) {
        return appdata.join("Aura");
    }
    if let Some(xdg) = xdg.filter(|path| !path.as_os_str().is_empty()) {
        return xdg.join("aura");
    }
    if let Some(home) = home.filter(|path| !path.as_os_str().is_empty()) {
        return home.join(".config").join("aura");
    }
    PathBuf::from(".aura")
}

/// The file [`save_selection`] writes and [`load_saved_selection`] reads.
pub fn selection_file() -> PathBuf {
    settings_dir().join(SELECTION_FILE_NAME)
}

/// The backend the person chose in an earlier run, from [`selection_file`].
///
/// A missing, unreadable or unknown file means [`BackendSelection::Embedded`],
/// so a damaged setting never costs a take. [`BACKEND_ENV`] is **not** consulted
/// here; callers decide whether an environment override wins (the app lets it,
/// tests rely on the absence of a file).
pub fn load_saved_selection() -> BackendSelection {
    load_selection_from(&selection_file())
}

/// Read a selection from `path`; see [`load_saved_selection`].
pub fn load_selection_from(path: &Path) -> BackendSelection {
    match fs::read_to_string(path) {
        Ok(text) => parse_backend(&text),
        Err(_) => BackendSelection::Embedded,
    }
}

/// Remember `selection` for the next launch, in [`selection_file`].
pub fn save_selection(selection: BackendSelection) -> io::Result<()> {
    save_selection_to(&selection_file(), selection)
}

/// Write `selection` to `path`, creating its parent folder if needed.
pub fn save_selection_to(path: &Path, selection: BackendSelection) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, selection.key())
}

/// The directory the external tools live in: [`TOOLS_DIR_ENV`], else a `tools`
/// directory beside the running executable.
pub fn tools_dir() -> PathBuf {
    if let Some(path) = env_path(TOOLS_DIR_ENV) {
        return path;
    }
    tools_dir_from(std::env::current_exe().ok().as_deref())
}

/// The `tools` directory implied by `exe`: its parent joined with `tools`.
///
/// A missing or parentless executable yields the relative `tools` directory, so
/// this is pure and unit-testable.
pub fn tools_dir_from(exe: Option<&Path>) -> PathBuf {
    match exe.and_then(Path::parent) {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(TOOLS_DIR_NAME),
        _ => PathBuf::from(TOOLS_DIR_NAME),
    }
}

/// Path of the `deep-filter.exe` to run: [`DEEP_FILTER_EXE_ENV`], else
/// [`DEEP_FILTER_EXE_NAME`] in [`tools_dir`].
pub fn deep_filter_exe_path() -> PathBuf {
    tool_path(DEEP_FILTER_EXE_ENV, DEEP_FILTER_EXE_NAME)
}

/// Path of the LADSPA plugin to load: [`DEEP_FILTER_LADSPA_DLL_ENV`], else
/// [`DEEP_FILTER_LADSPA_DLL_NAME`] in [`tools_dir`].
pub fn deep_filter_ladspa_dll_path() -> PathBuf {
    tool_path(DEEP_FILTER_LADSPA_DLL_ENV, DEEP_FILTER_LADSPA_DLL_NAME)
}

/// Path of the helper that hosts the LADSPA plugin: [`LADSPA_HOST_EXE_ENV`],
/// else [`LADSPA_HOST_EXE_NAME`] beside the running executable when it is there
/// (a workspace build puts it in `target/debug` next to `aura-app.exe`), else
/// [`LADSPA_HOST_EXE_NAME`] in [`tools_dir`].
pub fn ladspa_host_exe_path() -> PathBuf {
    if let Some(path) = env_path(LADSPA_HOST_EXE_ENV) {
        return path;
    }
    if let Some(sibling) = sibling_host_exe(std::env::current_exe().ok().as_deref())
        && sibling.is_file()
    {
        return sibling;
    }
    tools_dir().join(LADSPA_HOST_EXE_NAME)
}

/// The host executable that would sit beside `exe`, or `None` when `exe` has no
/// parent folder.
fn sibling_host_exe(exe: Option<&Path>) -> Option<PathBuf> {
    let parent = exe.and_then(Path::parent)?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(parent.join(LADSPA_HOST_EXE_NAME))
}

/// `env` when it points at a path, else `name` under [`tools_dir`].
fn tool_path(env: &str, name: &str) -> PathBuf {
    env_path(env).unwrap_or_else(|| tools_dir().join(name))
}

/// The value of `name` as a path, or `None` when it is unset or empty.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_names_parse_case_insensitively() {
        assert_eq!(parse_backend("embedded"), BackendSelection::Embedded);
        assert_eq!(
            parse_backend("DeepFilter-Exe"),
            BackendSelection::DeepFilterExe
        );
        assert_eq!(
            parse_backend("DEEPFILTER-LADSPA"),
            BackendSelection::DeepFilterLadspa
        );
        assert_eq!(
            parse_backend("  deepfilter-exe "),
            BackendSelection::DeepFilterExe,
            "surrounding whitespace is ignored"
        );
    }

    #[test]
    fn an_unknown_or_empty_backend_name_falls_back_to_embedded() {
        for value in ["", "  ", "deepfilternet", "onnx", "deepfilter"] {
            assert_eq!(
                parse_backend(value),
                BackendSelection::Embedded,
                "`{value}` keeps the embedded model"
            );
        }
    }

    #[test]
    fn the_tools_directory_sits_beside_the_app_executable() {
        let exe = PathBuf::from("C:")
            .join("Apps")
            .join("Aura")
            .join("aura-app.exe");
        let tools = tools_dir_from(Some(&exe));
        let expected = PathBuf::from("C:")
            .join("Apps")
            .join("Aura")
            .join(TOOLS_DIR_NAME);
        assert_eq!(tools, expected);
        assert!(
            tools.ends_with(Path::new("Aura").join(TOOLS_DIR_NAME)),
            "got {}",
            tools.display()
        );
    }

    #[test]
    fn no_executable_falls_back_to_a_relative_tools_directory() {
        assert_eq!(tools_dir_from(None), PathBuf::from(TOOLS_DIR_NAME));
    }

    #[test]
    fn the_default_tool_paths_live_under_the_tools_directory() {
        let exe = PathBuf::from("C:")
            .join("Apps")
            .join("Aura")
            .join("aura-app.exe");
        let tools = tools_dir_from(Some(&exe));
        for (path, name) in [
            (tools.join(DEEP_FILTER_EXE_NAME), DEEP_FILTER_EXE_NAME),
            (
                tools.join(DEEP_FILTER_LADSPA_DLL_NAME),
                DEEP_FILTER_LADSPA_DLL_NAME,
            ),
            (tools.join(LADSPA_HOST_EXE_NAME), LADSPA_HOST_EXE_NAME),
        ] {
            let expected = Path::new(TOOLS_DIR_NAME).join(name);
            assert!(
                path.ends_with(&expected),
                "{} does not end with {}",
                path.display(),
                expected.display()
            );
        }
        assert_eq!(DEEP_FILTER_EXE_NAME, "deep-filter.exe");
        assert_eq!(DEEP_FILTER_LADSPA_DLL_NAME, "deep_filter_ladspa.dll");
        assert_eq!(LADSPA_HOST_EXE_NAME, "aura-ladspa-host.exe");
    }

    #[test]
    fn an_empty_segment_leaves_the_relative_tools_directory() {
        let exe = PathBuf::from("aura-app.exe");
        assert_eq!(
            tools_dir_from(Some(&exe)),
            PathBuf::from(TOOLS_DIR_NAME),
            "an executable with no parent still implies a relative `tools`"
        );
    }

    #[test]
    fn the_ladspa_host_is_looked_for_beside_the_app() {
        let exe = PathBuf::from("C:")
            .join("Apps")
            .join("Aura")
            .join("aura-app.exe");
        assert_eq!(
            sibling_host_exe(Some(&exe)),
            Some(
                PathBuf::from("C:")
                    .join("Apps")
                    .join("Aura")
                    .join(LADSPA_HOST_EXE_NAME)
            ),
            "a workspace build puts the helper next to the app"
        );
        assert_eq!(sibling_host_exe(Some(Path::new("aura-app.exe"))), None);
        assert_eq!(sibling_host_exe(None), None);
    }

    #[test]
    fn the_selection_tokens_round_trip_through_the_parser() {
        for selection in BackendSelection::all() {
            assert_eq!(
                parse_backend(selection.key()),
                selection,
                "`{}` must parse back to itself",
                selection.key()
            );
            assert!(
                !selection.display_name().is_empty(),
                "every selection needs a name for the model list"
            );
        }
        assert_eq!(BackendSelection::all()[0], BackendSelection::Embedded);
    }

    #[test]
    fn a_saved_selection_is_read_back_and_a_missing_file_means_embedded() {
        let dir = tempfile::tempdir().expect("a temporary settings folder");
        let file = dir.path().join(SELECTION_FILE_NAME);
        assert_eq!(
            load_selection_from(&file),
            BackendSelection::Embedded,
            "no file yet"
        );
        save_selection_to(&file, BackendSelection::DeepFilterExe).expect("save");
        assert_eq!(load_selection_from(&file), BackendSelection::DeepFilterExe);
        fs::write(&file, "deepfilter-ladspa\n").expect("write");
        assert_eq!(
            load_selection_from(&file),
            BackendSelection::DeepFilterLadspa,
            "surrounding whitespace is fine"
        );
        fs::write(&file, "not-a-backend").expect("write");
        assert_eq!(
            load_selection_from(&file),
            BackendSelection::Embedded,
            "an unknown value never costs a take"
        );
    }

    #[test]
    fn the_settings_folder_prefers_appdata_then_xdg_then_home() {
        let appdata = PathBuf::from(r"C:\Users\ana\AppData\Roaming");
        let xdg = PathBuf::from("/home/ana/.config");
        let home = PathBuf::from("/home/ana");
        assert_eq!(
            settings_dir_from(Some(appdata.clone()), Some(xdg.clone()), Some(home.clone())),
            appdata.join("Aura")
        );
        assert_eq!(
            settings_dir_from(None, Some(xdg.clone()), Some(home.clone())),
            xdg.join("aura")
        );
        assert_eq!(
            settings_dir_from(None, None, Some(home)),
            PathBuf::from("/home/ana/.config/aura")
        );
        assert_eq!(
            settings_dir_from(None, None, None),
            PathBuf::from(".aura"),
            "no platform variable still yields a relative folder"
        );
    }
}
