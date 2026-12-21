//! Tauri global-shortcut implementation
//!
//! This module provides shortcut functionality using Tauri's built-in
//! global-shortcut plugin.

use log::{debug, error, warn};
use std::sync::Mutex;
use tauri::AppHandle;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

/// Tracks the cancel binding Tauri actually registered for the current
/// recording, plus a generation token that serializes against teardown.
///
/// Cancel is registered on recording start (asynchronously) and removed on stop
/// or when switching backend. Two hazards this guards:
///  - The user changes the cancel binding mid-recording: we remember exactly
///    what we registered so stop removes *that*, not the current setting.
///  - Registration is async, so a backend switch can land *between* spawning the
///    register task and it storing `active`. The `generation` counter closes
///    that race: any teardown bumps it, and a register task that finishes under
///    a stale generation unregisters its own orphaned shortcut instead of
///    storing it. All transitions happen under the single mutex.
struct CancelState {
    generation: u64,
    active: Option<ShortcutBinding>,
    /// Bindings whose unregister failed and which are therefore still installed
    /// but no longer the `active` one (a newer registration took that slot). We
    /// keep ownership here so a later cleanup can retry their removal instead of
    /// leaking them untracked.
    orphans: Vec<ShortcutBinding>,
}

static CANCEL_STATE: Mutex<CancelState> = Mutex::new(CancelState {
    generation: 0,
    active: None,
    orphans: Vec::new(),
});

#[cfg(not(target_os = "linux"))]
use crate::settings::get_settings;
use crate::settings::{self, ShortcutBinding};

use super::handler::handle_shortcut_event;

/// Initialize shortcuts using Tauri's global-shortcut plugin
pub fn init_shortcuts(app: &AppHandle) {
    let default_bindings = settings::get_default_settings().bindings;
    let user_settings = settings::load_or_create_app_settings(app);

    // Register all default shortcuts, applying user customizations
    for (id, default_binding) in default_bindings {
        if id == "cancel" {
            continue; // Skip cancel shortcut, it will be registered dynamically
        }
        // Skip post-processing shortcut when the feature is disabled
        if id == "transcribe_with_post_process" && !user_settings.post_process_enabled {
            continue;
        }
        let binding = user_settings
            .bindings
            .get(&id)
            .cloned()
            .unwrap_or(default_binding);

        // An empty binding is a valid "intentionally unbound" state (e.g. the
        // user drives this action via the CLI instead of a hotkey). Skip it
        // quietly rather than treating it as a registration failure.
        if binding.current_binding.trim().is_empty() {
            log::debug!("Shortcut '{}' is unbound; skipping registration", id);
            continue;
        }

        if let Err(e) = register_shortcut(app, binding) {
            error!("Failed to register shortcut {} during init: {}", id, e);
        }
    }
}

/// Validate a shortcut string for the Tauri global-shortcut implementation.
/// Tauri requires at least one non-modifier key and doesn't support the fn key.
pub fn validate_shortcut(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("Shortcut cannot be empty".into());
    }

    let modifiers = [
        "ctrl", "control", "shift", "alt", "option", "meta", "command", "cmd", "super", "win",
        "windows",
    ];

    // Check for fn key which Tauri doesn't support
    let parts: Vec<String> = raw.split('+').map(|p| p.trim().to_lowercase()).collect();
    for part in &parts {
        if part == "fn" || part == "function" {
            return Err("The 'fn' key is not supported by Tauri global shortcuts".into());
        }
    }

    // Check for at least one non-modifier key
    let has_non_modifier = parts.iter().any(|part| !modifiers.contains(&part.as_str()));

    if !has_non_modifier {
        return Err("Tauri shortcuts must include a main key (letter, number, F-key, etc.) in addition to modifiers".into());
    }

    // The name check above passes side-specific modifiers such as
    // `option_left`, which the handy-keys recorder saves but the accelerator
    // parser rejects. Parse here so a binding carried over from handy-keys is
    // reset to the default instead of failing to register.
    raw.parse::<Shortcut>()
        .map(|_| ())
        .map_err(|e| format!("Failed to parse shortcut '{}': {}", raw, e))
}

/// Register a shortcut using Tauri's global-shortcut plugin
pub fn register_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    // Validate for Tauri requirements
    if let Err(e) = validate_shortcut(&binding.current_binding) {
        warn!(
            "register_tauri_shortcut validation error for binding '{}': {}",
            binding.current_binding, e
        );
        return Err(e);
    }

    // Parse shortcut and return error if it fails
    let shortcut = match binding.current_binding.parse::<Shortcut>() {
        Ok(s) => s,
        Err(e) => {
            let error_msg = format!(
                "Failed to parse shortcut '{}': {}",
                binding.current_binding, e
            );
            error!("register_tauri_shortcut parse error: {}", error_msg);
            return Err(error_msg);
        }
    };

    // Prevent duplicate registrations that would silently shadow one another
    if app.global_shortcut().is_registered(shortcut) {
        let error_msg = format!("Shortcut '{}' is already in use", binding.current_binding);
        warn!("register_tauri_shortcut duplicate error: {}", error_msg);
        return Err(error_msg);
    }

    // Clone binding.id for use in the closure
    let binding_id_for_closure = binding.id.clone();

    app.global_shortcut()
        .on_shortcut(shortcut, move |app_handle, scut, event| {
            if scut == &shortcut {
                let shortcut_string = scut.into_string();
                let is_pressed = event.state == ShortcutState::Pressed;
                // Mirrors the handy-keys event log line; the distinct prefix
                // makes it possible to tell which backend fired a shortcut
                // (e.g. when diagnosing the Secure Input fallback)
                debug!(
                    "tauri global-shortcut event: binding={}, shortcut={}, state={:?}",
                    binding_id_for_closure, shortcut_string, event.state
                );
                handle_shortcut_event(
                    app_handle,
                    &binding_id_for_closure,
                    &shortcut_string,
                    is_pressed,
                );
            }
        })
        .map_err(|e| {
            let error_msg = format!(
                "Couldn't register shortcut '{}': {}",
                binding.current_binding, e
            );
            error!("register_tauri_shortcut registration error: {}", error_msg);
            error_msg
        })?;

    Ok(())
}

/// Unregister a shortcut from Tauri's global-shortcut plugin
pub fn unregister_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    let shortcut = match binding.current_binding.parse::<Shortcut>() {
        Ok(s) => s,
        Err(e) => {
            let error_msg = format!(
                "Failed to parse shortcut '{}' for unregistration: {}",
                binding.current_binding, e
            );
            error!("unregister_tauri_shortcut parse error: {}", error_msg);
            return Err(error_msg);
        }
    };

    app.global_shortcut().unregister(shortcut).map_err(|e| {
        let error_msg = format!(
            "Failed to unregister shortcut '{}': {}",
            binding.current_binding, e
        );
        error!("unregister_tauri_shortcut error: {}", error_msg);
        error_msg
    })?;

    Ok(())
}

/// Synchronously unregister whatever cancel shortcut is currently active, if
/// any. Used when switching the keyboard backend away from Tauri: the dynamic
/// cancel binding lives in `ACTIVE_CANCEL` (not in the normal binding set that
/// `unregister_all_shortcuts` iterates), so without this an in-progress
/// recording's cancel shortcut would stay registered after the switch, since
/// `stop` would then dispatch to the new backend.
/// Bump the cancel generation and take ALL tracked cancel bindings (the active
/// one plus any previously-orphaned ones) under the lock. The generation bump
/// makes any in-flight register task that captured the old generation find a
/// mismatch and remove its own shortcut. Returns every binding to unregister.
fn take_all_cancel_and_invalidate() -> Vec<ShortcutBinding> {
    match CANCEL_STATE.lock() {
        Ok(mut state) => {
            state.generation = state.generation.wrapping_add(1);
            let mut all: Vec<ShortcutBinding> = state.active.take().into_iter().collect();
            all.append(&mut state.orphans);
            all
        }
        Err(_) => Vec::new(),
    }
}

/// Synchronously remove every tracked cancel shortcut and invalidate any
/// in-flight registration. Used when switching the keyboard backend away from
/// Tauri: the dynamic cancel binding lives in `CANCEL_STATE` (not in the normal
/// binding set that `unregister_all_shortcuts` iterates), so without this an
/// in-progress recording's cancel could stay registered after the switch —
/// `stop` would then dispatch to the new backend and never remove it.
///
/// Any binding whose unregister fails is re-tracked as an orphan so a later
/// cleanup retries it (rather than leaking it untracked). Returns `Err` if any
/// removal failed; callers decide whether that is benign (e.g. already gone) or
/// worth surfacing.
pub fn cleanup_active_cancel(app: &AppHandle) -> Result<(), String> {
    let mut failed: Vec<ShortcutBinding> = Vec::new();
    let mut last_err: Option<String> = None;

    for binding in take_all_cancel_and_invalidate() {
        if let Err(e) = unregister_shortcut(app, binding.clone()) {
            last_err = Some(e);
            failed.push(binding);
        }
    }

    if failed.is_empty() {
        return Ok(());
    }

    // Re-track the failures so the next cleanup/restart can retry them. They are
    // still installed; never drop ownership just because removal failed.
    if let Ok(mut state) = CANCEL_STATE.lock() {
        state.orphans.extend(failed);
    }
    Err(last_err.unwrap_or_else(|| "cancel shortcut cleanup failed".into()))
}

/// Register the cancel shortcut (called when recording starts)
pub fn register_cancel_shortcut(app: &AppHandle) {
    // Cancel shortcut is disabled on Linux due to instability with dynamic shortcut registration
    #[cfg(target_os = "linux")]
    {
        let _ = app;
        return;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            let Some(cancel_binding) = get_settings(&app_clone).bindings.get("cancel").cloned()
            else {
                return;
            };
            // An unbound cancel is valid; skip rather than letting the validator
            // reject "" (this path bypasses the mod.rs guard).
            if cancel_binding.current_binding.trim().is_empty() {
                return;
            }

            // Snapshot the generation this attempt belongs to, before the
            // (async) registration. A teardown that runs while we register will
            // bump it, letting us detect that our registration is orphaned.
            let generation = match CANCEL_STATE.lock() {
                Ok(state) => state.generation,
                Err(_) => return,
            };

            if let Err(e) = register_shortcut(&app_clone, cancel_binding.clone()) {
                error!("Failed to register cancel shortcut: {}", e);
                return;
            }

            // Store only if still the current generation; otherwise a teardown
            // happened mid-registration and this shortcut is orphaned.
            let orphaned = match CANCEL_STATE.lock() {
                Ok(mut state) => {
                    if state.generation == generation {
                        state.active = Some(cancel_binding.clone());
                        false
                    } else {
                        true
                    }
                }
                Err(_) => true,
            };

            if orphaned {
                warn!("Cancel shortcut registered after backend teardown; removing orphan");
                if let Err(e) = unregister_shortcut(&app_clone, cancel_binding.clone()) {
                    // Still installed but not the active one — track it in the
                    // orphans list (NOT `active`, which a newer registration may
                    // own) so a later cleanup retries its removal.
                    error!(
                        "Failed to remove orphaned cancel shortcut; tracking for later cleanup: {}",
                        e
                    );
                    if let Ok(mut state) = CANCEL_STATE.lock() {
                        state.orphans.push(cancel_binding);
                    }
                }
            }
        });
    }
}

/// Unregister the cancel shortcut (called when recording stops)
pub fn unregister_cancel_shortcut(app: &AppHandle) {
    // Cancel shortcut is disabled on Linux due to instability with dynamic shortcut registration
    #[cfg(target_os = "linux")]
    {
        let _ = app;
        return;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            // Remove exactly what start registered (and invalidate any in-flight
            // register), not whatever the cancel setting happens to be now — the
            // user may have changed it mid-recording. Already-gone is benign.
            let _ = cleanup_active_cancel(&app_clone);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::validate_shortcut;

    #[test]
    fn rejects_side_specific_modifiers_the_parser_cannot_register() {
        for raw in ["option_left+space", "ctrl_right+space"] {
            assert!(validate_shortcut(raw).is_err(), "{raw} should be rejected");
        }
    }

    #[test]
    fn accepts_the_default_shortcuts() {
        for raw in [
            "option+space",
            "option+shift+space",
            "ctrl+space",
            "ctrl+shift+space",
            "ctrl+alt+space",
            "ctrl+alt+shift+space",
            "alt+space",
            "escape",
        ] {
            assert_eq!(validate_shortcut(raw), Ok(()), "{raw} should be accepted");
        }
    }
}
