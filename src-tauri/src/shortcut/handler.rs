//! Shared shortcut event handling logic
//!
//! This module contains the common logic for handling shortcut events,
//! used by both the Tauri and handy-keys implementations.

use log::warn;
use std::sync::Arc;
use tauri::{AppHandle, Manager};

use crate::actions::ACTION_MAP;
use crate::managers::audio::AudioRecordingManager;
use crate::settings::get_settings;
use crate::transcription_coordinator::is_transcribe_binding;
use crate::TranscriptionCoordinator;

/// Handle a shortcut event from either implementation.
///
/// This function contains the shared logic for:
/// - Looking up the action in ACTION_MAP
/// - Handling the cancel binding (only fires while recording, or while a
///   stopped dictation is still being transcribed or rewritten)
/// - Routing transcribe bindings to the coordinator, which applies the
///   configured activation mode (toggle / push-to-talk / hold-or-toggle)
///
/// # Arguments
/// * `app` - The Tauri app handle
/// * `binding_id` - The ID of the binding (e.g., "transcribe", "cancel")
/// * `hotkey_string` - The string representation of the hotkey
/// * `is_pressed` - Whether this is a key press (true) or release (false)
pub fn handle_shortcut_event(
    app: &AppHandle,
    binding_id: &str,
    hotkey_string: &str,
    is_pressed: bool,
) {
    let settings = get_settings(app);

    // Transcribe bindings are handled by the coordinator.
    if is_transcribe_binding(binding_id) {
        if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
            coordinator.send_input(
                binding_id,
                hotkey_string,
                is_pressed,
                settings.shortcut_activation,
                std::time::Duration::from_millis(settings.hold_threshold_ms),
            );
        } else {
            warn!("TranscriptionCoordinator is not initialized");
        }
        return;
    }

    let Some(action) = ACTION_MAP.get(binding_id) else {
        warn!(
            "No action defined in ACTION_MAP for shortcut ID '{}'. Shortcut: '{}', Pressed: {}",
            binding_id, hotkey_string, is_pressed
        );
        return;
    };

    // Cancel binding: fires on press while recording, and after the stop
    // until the result is delivered, so Escape still drops a dictation that is
    // being transcribed or rewritten (nothing is pasted or saved).
    if binding_id == "cancel" {
        let audio_manager = app.state::<Arc<AudioRecordingManager>>();
        if cancel_fires(
            is_pressed,
            audio_manager.is_recording(),
            crate::actions::pipeline_cancellable(),
        ) {
            action.start(app, binding_id, hotkey_string);
        }
        return;
    }

    // Remaining bindings (e.g. "test") use simple start/stop on press/release.
    if is_pressed {
        action.start(app, binding_id, hotkey_string);
    } else {
        action.stop(app, binding_id, hotkey_string);
    }
}

/// Whether a cancel key event cancels: on press, while recording or while a
/// stopped dictation is still being transcribed or rewritten.
fn cancel_fires(is_pressed: bool, recording: bool, pipeline_cancellable: bool) -> bool {
    is_pressed && (recording || pipeline_cancellable)
}

#[cfg(test)]
mod tests {
    use super::cancel_fires;

    #[test]
    fn cancel_fires_while_recording_and_while_transcribing() {
        assert!(cancel_fires(true, true, false), "while recording");
        assert!(
            cancel_fires(true, false, true),
            "after the key is released, while the dictation is transcribed"
        );
        assert!(
            !cancel_fires(true, false, false),
            "idle: Escape is left alone"
        );
        assert!(
            !cancel_fires(false, true, true),
            "a key release never cancels"
        );
    }
}
