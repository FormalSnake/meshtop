//! `meshtop desktop stream` on Linux. The wire format and the behaviour are those of the macOS
//! helper in `desktop-helper/`; docs/desktop-stream.md describes both.

#[cfg(any(target_os = "linux", test))]
mod choice;
pub mod protocol;
pub mod rate;

#[cfg(target_os = "linux")]
mod linux;

/// Whether this account has a desktop session here that `stream` can serve.
#[cfg(target_os = "linux")]
pub use linux::available;
/// Serves the desktop on stdin and stdout until the viewer leaves.
#[cfg(target_os = "linux")]
pub use linux::stream;
