//! Keeps the Mac from idle-sleeping while a dictation is recorded,
//! transcribed and pasted: an IOKit no-idle-sleep assertion, held until its
//! guard drops. Other platforms keep today's behavior (no-op).
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.

use std::sync::Mutex;

/// Prevents idle system sleep until dropped. `None` inside when the OS
/// refused (logged): the dictation goes on, only without the assertion.
pub struct PreventSleep {
    _platform: Option<platform::PreventSleep>,
}

/// Starts preventing idle sleep.
pub fn prevent_sleep() -> PreventSleep {
    let platform = match platform::PreventSleep::start() {
        Ok(prevention) => Some(prevention),
        Err(error) => {
            log::warn!("Could not prevent idle system sleep: {error}");
            None
        }
    };
    PreventSleep {
        _platform: platform,
    }
}

/// The guard of the recording in progress, taken by its pipeline at stop (or
/// dropped by a cancel), so each dictation owns and releases exactly its own.
static RECORDING: Mutex<Option<PreventSleep>> = Mutex::new(None);

/// Holds idle sleep off for the recording that just started.
pub fn hold_for_recording() {
    if let Ok(mut slot) = RECORDING.lock() {
        if slot.is_none() {
            *slot = Some(prevent_sleep());
        }
    }
}

/// Hands the recording's guard to whoever finishes the dictation (the
/// transcription pipeline), or drops it when the caller discards the result.
pub fn take_recording_hold() -> Option<PreventSleep> {
    RECORDING.lock().ok().and_then(|mut slot| slot.take())
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;

    use objc2_foundation::NSString;

    const POWER_ASSERTION_LEVEL_ON: u32 = 255;

    pub struct PreventSleep {
        assertion_id: u32,
    }

    // SAFETY: an IOPM assertion id is a plain number IOKit accepts from any
    // thread; this guard is its sole owner.
    unsafe impl Send for PreventSleep {}

    impl PreventSleep {
        pub(super) fn start() -> std::io::Result<Self> {
            // NSString is toll-free bridged to CFString.
            let assertion_type = NSString::from_str("NoIdleSleepAssertion");
            let assertion_name = NSString::from_str(concat!(env!("APP_NAME"), " dictation"));
            let mut assertion_id = 0;
            // SAFETY: both strings stay alive for the call and assertion_id
            // points to writable, correctly sized storage. IOKit retains the
            // assertion independently until IOPMAssertionRelease.
            let status = unsafe {
                IOPMAssertionCreateWithName(
                    (&*assertion_type as *const NSString).cast(),
                    POWER_ASSERTION_LEVEL_ON,
                    (&*assertion_name as *const NSString).cast(),
                    &mut assertion_id,
                )
            };
            if status != 0 {
                return Err(std::io::Error::other(format!(
                    "IOPMAssertionCreateWithName failed with IOReturn 0x{:08x}",
                    status as u32
                )));
            }
            Ok(Self { assertion_id })
        }
    }

    impl Drop for PreventSleep {
        fn drop(&mut self) {
            // SAFETY: assertion_id came from a successful create call and this
            // guard is its sole owner, so it is released exactly once.
            let status = unsafe { IOPMAssertionRelease(self.assertion_id) };
            if status != 0 {
                log::warn!(
                    "Could not release idle-sleep assertion: IOReturn 0x{:08x}",
                    status as u32
                );
            }
        }
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: *const c_void,
            assertion_level: u32,
            assertion_name: *const c_void,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub struct PreventSleep;

    impl PreventSleep {
        pub(super) fn start() -> std::io::Result<Self> {
            Ok(Self)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recording_hold_is_taken_once() {
        super::hold_for_recording();
        assert!(super::take_recording_hold().is_some());
        assert!(super::take_recording_hold().is_none());
    }

    /// Takes a real assertion and checks macOS lists it, then that it goes.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "takes a real IOKit power assertion"]
    fn native_idle_sleep_assertion_shows_and_goes() {
        fn listed() -> bool {
            let out = std::process::Command::new("pmset")
                .args(["-g", "assertions"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(concat!(env!("APP_NAME"), " dictation"))
        }
        let guard = super::platform::PreventSleep::start().unwrap();
        assert!(listed(), "assertion should be listed while held");
        drop(guard);
        assert!(!listed(), "assertion should be gone once released");
    }
}
