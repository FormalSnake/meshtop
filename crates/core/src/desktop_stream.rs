//! Whether this machine can stream its screen, and where the macOS helper lives.
//! Capture and input injection are macOS privacy grants, and macOS ties a grant
//! to the app that uses it: there the work is done by the signed "Meshtop
//! Desktop" app, not by this binary. On Linux it is `meshtop-desktop`.

use std::path::PathBuf;

pub const LABEL: &str = "dev.formalsnake.meshtop.desktop";
pub const APP: &str = "Meshtop Desktop.app";

/// Whether `meshtop desktop stream` has a screen to show here.
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    return meshtop_desktop::available();
    #[cfg(not(target_os = "linux"))]
    helper().is_some()
}

/// The helper app, or `None` on a machine that cannot stream its screen.
#[cfg(target_os = "macos")]
pub fn helper() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|exe| Some(exe.canonicalize().ok()?.parent()?.to_path_buf()));
    std::env::var_os("MESHTOP_DESKTOP_HELPER")
        .map(PathBuf::from)
        .into_iter()
        .chain(beside.iter().map(|dir| dir.join(APP)))
        // A package that ships `bin/meshtop` with the app next to `bin`.
        .chain(beside.iter().filter_map(|dir| Some(dir.parent()?.join(APP))))
        .chain([crate::paths::home().join("Applications").join(APP), PathBuf::from("/Applications").join(APP)])
        .find(|app| executable(app).is_file())
}

#[cfg(not(target_os = "macos"))]
pub fn helper() -> Option<PathBuf> {
    None
}

pub fn executable(app: &std::path::Path) -> PathBuf {
    app.join("Contents/MacOS/MeshtopDesktop")
}
