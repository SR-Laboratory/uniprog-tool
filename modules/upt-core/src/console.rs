//! Debug console support (Windows).
//!
//! The main executable is a GUI-subsystem binary, so it normally never
//! allocates a console. When the user enables “调试控制台” in settings,
//! [`attach`] allocates one very early in `main` and routes Rust's standard
//! error output to it; sidecar child processes inherit the same console when
//! `UNIPROG_DEBUG_CONSOLE=1` is set (see `upt-hal`).

/// Allocate a console for the process and set its output code page to UTF-8.
///
/// The standard handles already point at the console once it exists, so there
/// is nothing to redirect.
#[cfg(windows)]
pub fn attach() {
    use windows::Win32::System::Console::{AllocConsole, SetConsoleOutputCP};

    unsafe {
        if AllocConsole().is_err() {
            // A console may already be attached (for example when launched
            // from an existing terminal); still refresh the handles below.
        }
        // UTF-8 so Chinese log lines render correctly on modern consoles.
        let _ = SetConsoleOutputCP(65001);
    }
}

/// No-op on platforms without a Windows console.
#[cfg(not(windows))]
pub fn attach() {}
