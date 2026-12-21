//! Focus capture/restore for the editable preview window.
//!
//! Unlike the recording overlay (a non-activating panel that never takes
//! focus), the preview is a normal focusable window so its textarea can be
//! edited. Showing it therefore steals key focus from whatever app the user was
//! dictating into, and hiding it does not reliably hand focus back — so a
//! subsequent paste would land in the wrong place (often Handy itself).
//!
//! To fix this we record the frontmost application right before showing the
//! preview and reactivate it right before pasting / on dismissal.

use std::sync::Mutex;

/// Managed state: PID of the app that was frontmost when the preview opened.
#[derive(Default)]
pub struct PreviewFocus(pub Mutex<Option<i32>>);

/// Capture the PID of the currently frontmost application, if any.
#[cfg(target_os = "macos")]
pub fn capture_frontmost_pid() -> Option<i32> {
    use objc2_app_kit::NSWorkspace;
    let workspace = NSWorkspace::sharedWorkspace();
    let app = workspace.frontmostApplication()?;
    Some(app.processIdentifier())
}

#[cfg(not(target_os = "macos"))]
pub fn capture_frontmost_pid() -> Option<i32> {
    None
}

/// Bring the application with the given PID back to the foreground.
/// Returns whether activation was requested successfully.
#[cfg(target_os = "macos")]
pub fn activate_pid(pid: i32) -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    match NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        Some(app) => {
            // Default activation: bring the target app forward. We hide the
            // preview window first, so no "ignore other apps" override is
            // needed (that option is also deprecated/no-op on macOS 14+).
            let opts = NSApplicationActivationOptions::empty();
            #[allow(deprecated)]
            app.activateWithOptions(opts)
        }
        None => false,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn activate_pid(_pid: i32) -> bool {
    false
}
