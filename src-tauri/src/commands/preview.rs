//! Commands backing the editable pre-paste preview window.
//!
//! Every resolving command carries the token it was shown with; see
//! `preview_panel::resolve_with` for the one-shot contract.

use crate::preview_panel::{
    commit_preview, reopen_preview, resolve_with, PreviewPayload, PreviewSession, Resolution,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_clipboard_manager::ClipboardExt;

/// Run one token-guarded preview command and apply its outcome to the window:
/// a committed preview closes and releases the pipeline, a failed one stays
/// open holding the text.
fn resolve<F>(app: &AppHandle, token: u32, edited_text: Option<String>, act: F) -> Resolution
where
    F: FnOnce(&PreviewPayload) -> Result<(), String>,
{
    let Some(session) = app.try_state::<PreviewSession>() else {
        log::error!("PreviewSession state missing; ignoring preview command");
        return Resolution::Ignored;
    };
    let resolution = resolve_with(&session, token, edited_text, act);
    match resolution {
        Resolution::Committed => commit_preview(app),
        Resolution::Restored => reopen_preview(app),
        Resolution::Ignored => {}
    }
    resolution
}

/// Never lose text: put it on the clipboard (so ⌘V recovers it) and surface
/// the shared paste-error toast.
fn preserve_text(app: &AppHandle, text: String) {
    if let Err(e) = app.clipboard().write_text(text) {
        log::error!("Failed to copy fallback text to clipboard: {}", e);
    }
    let _ = app.emit("paste-error", ());
}

/// Webview-ready handshake: the preview page calls this on mount to pick up a
/// payload whose `show-preview` event may have fired before its listener
/// existed (cold start, or a recreated window).
#[tauri::command]
#[specta::specta]
pub fn preview_pending(app: AppHandle) -> Option<PreviewPayload> {
    app.try_state::<PreviewSession>().and_then(|s| s.pending())
}

/// Copy the (possibly edited) text to the clipboard and close the preview.
/// The most reliable action: the user pastes it wherever they want.
///
/// If the clipboard write fails the preview is reopened rather than closed —
/// it is holding the only copy of the text, so closing it would destroy the
/// result of the whole dictation.
#[tauri::command]
#[specta::specta]
pub fn preview_copy(app: AppHandle, token: u32, text: String) -> Result<(), String> {
    let write = |payload: &PreviewPayload| {
        app.clipboard()
            .write_text(payload.final_text.clone())
            .map_err(|e| format!("Failed to copy to clipboard: {}", e))
    };
    match resolve(&app, token, Some(text), write) {
        Resolution::Restored => Err("Failed to copy to clipboard".to_string()),
        _ => Ok(()),
    }
}

/// Close the preview without inserting anything.
#[tauri::command]
#[specta::specta]
pub fn preview_cancel(app: AppHandle, token: u32) {
    resolve(&app, token, None, |_| Ok(()));
}

/// Insert the (possibly edited) text into the previously active app.
///
/// The preview is a focusable window, so resolving hides it first to return
/// focus to the prior app, then we paste after a short delay. Paste is timing-
/// and OS-dependent, so every failure path — the paste itself, or failing to
/// even schedule it on the main thread — preserves the text via
/// [`preserve_text`], mirroring the auto-paste path's error signalling.
#[tauri::command]
#[specta::specta]
pub fn preview_paste(app: AppHandle, token: u32, text: String) -> Result<(), String> {
    // Pasting needs the preview hidden and focus handed back first, so it
    // commits up front; the delayed paste below keeps the text recoverable on
    // every failure path instead of reopening.
    if resolve(&app, token, Some(text.clone()), |_| Ok(())) != Resolution::Committed {
        return Ok(());
    }

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(160));
        let paste_app = app.clone();
        let fallback_text = text.clone();
        let unscheduled_text = text.clone();
        let scheduled = app.run_on_main_thread(move || {
            if let Err(e) = crate::utils::paste(text, paste_app.clone()) {
                log::error!("Preview paste failed: {}", e);
                preserve_text(&paste_app, fallback_text);
            }
        });
        if let Err(e) = scheduled {
            // The closure never ran, so neither did its fallback: keep the text.
            log::error!("Failed to schedule preview paste on main thread: {:?}", e);
            preserve_text(&app, unscheduled_text);
        }
    });

    Ok(())
}
