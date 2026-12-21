//! Editable pre-paste preview window.
//!
//! For long/structured rewrites the user wants to review and edit the text
//! before it lands in another app (Claude Code, Slack, …) instead of it being
//! auto-pasted blind. Unlike the recording overlay (a non-activating NSPanel),
//! this is a normal focusable window so the textarea can be edited.
//!
//! Lifecycle: [`show_preview`] opens exactly one pending [`PreviewSession`]
//! and hands its token to the webview with the payload. Paste/copy/cancel must
//! echo that token back through [`resolve_with`], which releases the pipeline
//! once — a double ⌘↵ or a click racing a key can't paste twice or emit two
//! `ProcessingFinished` events, and a command that fails hands the preview back
//! rather than destroying the only copy of the text. The webview pulls the pending payload on mount
//! (`preview_pending`), so an emit that raced the page load is not lost.

use serde::Serialize;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

// The panel fills the window edge to edge: blur and drop shadow come from the
// window itself (native vibrancy and window shadow), so nothing is drawn
// outside the panel and nothing can be cropped by the window bounds.
const PREVIEW_WIDTH: f64 = 560.0;
const PREVIEW_HEIGHT: f64 = 320.0;

/// Are we currently executing on the AppKit main thread?
#[cfg(target_os = "macos")]
fn on_main_thread() -> bool {
    objc2::MainThreadMarker::new().is_some()
}

/// Run `f` on the main thread and return its result.
///
/// AppKit (`NSWorkspace`, `NSRunningApplication`) must be touched from the main
/// thread. Callers here run on worker threads (the async transcription pipeline
/// for show, command handlers for hide), so by default we hop to the main
/// thread and wait briefly for the result. If we are *already* on the main
/// thread we run inline — dispatching-and-waiting there would deadlock, so this
/// fast path makes the helper safe regardless of caller thread.
#[cfg(target_os = "macos")]
fn run_on_main_sync<T, F>(app_handle: &AppHandle, f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if on_main_thread() {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    if app_handle
        .run_on_main_thread(move || {
            let _ = tx.send(f());
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(std::time::Duration::from_millis(500)).ok()
}

/// Capture the frontmost-app PID on the main thread (see [`run_on_main_sync`]).
fn capture_frontmost_pid_main(app_handle: &AppHandle) -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        run_on_main_sync(app_handle, crate::preview_focus::capture_frontmost_pid).flatten()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_handle;
        crate::preview_focus::capture_frontmost_pid()
    }
}

/// Activate the app with the given PID on the main thread (best-effort).
fn activate_pid_main(app_handle: &AppHandle, pid: i32) {
    #[cfg(target_os = "macos")]
    {
        let _ = run_on_main_sync(app_handle, move || {
            crate::preview_focus::activate_pid(pid);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app_handle, pid);
    }
}

/// What the preview webview shows. `token` identifies this particular preview
/// and must be echoed back by the resolving command.
#[derive(Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PreviewPayload {
    pub token: u32,
    pub final_text: String,
    pub raw_transcript: String,
    pub mode_label: String,
}

/// The single preview that may be pending at a time (managed Tauri state).
#[derive(Default)]
pub struct PreviewSession {
    pending: Mutex<Option<PreviewPayload>>,
    next_token: AtomicU32,
}

impl PreviewSession {
    /// Register `payload` as the pending preview, stamping a fresh token.
    /// Any previously pending preview becomes stale.
    fn open(&self, mut payload: PreviewPayload) -> Option<PreviewPayload> {
        // Tokens start at 1 so the webview's initial 0 never matches.
        payload.token = self
            .next_token
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        *self.pending.lock().ok()? = Some(payload.clone());
        Some(payload)
    }

    /// Take the pending preview if `token` matches it. `None` for a stale,
    /// duplicate or unknown token — the caller must then do nothing. Claiming
    /// is atomic, so of two racing commands exactly one gets the payload.
    fn claim(&self, token: u32) -> Option<PreviewPayload> {
        let mut pending = self.pending.lock().ok()?;
        match pending.as_ref() {
            Some(p) if p.token == token => pending.take(),
            _ => None,
        }
    }

    /// Put a claimed payload back, keeping its token valid: used when the
    /// command that claimed it could not complete (e.g. the clipboard write
    /// failed), so the user keeps a live preview holding the only copy.
    fn restore(&self, payload: PreviewPayload) {
        if let Ok(mut pending) = self.pending.lock() {
            *pending = Some(payload);
        }
    }

    /// Claim whatever preview is pending, whichever token it carries. Used by
    /// global cancellation, which resolves the preview on the user's behalf.
    /// Atomic against [`PreviewSession::claim`], so a cancel racing the user's
    /// own paste/copy/cancel resolves the preview exactly once between them.
    fn claim_any(&self) -> Option<PreviewPayload> {
        self.pending.lock().ok()?.take()
    }

    /// The pending preview, if any (for the webview's ready handshake).
    pub fn pending(&self) -> Option<PreviewPayload> {
        self.pending.lock().ok()?.clone()
    }
}

/// Create the preview window once at startup, hidden, so its `show-preview`
/// event listener is registered before we ever emit to it.
pub fn create_preview_panel(app_handle: &AppHandle) {
    if app_handle.get_webview_window("preview_panel").is_some() {
        return;
    }

    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        "preview_panel",
        WebviewUrl::App("src/preview/index.html".into()),
    )
    .title("Review transcription")
    // Borderless transparent window: the frontend draws only the panel's
    // content and edge; the native shadow follows the rounded vibrancy shape.
    // Transparency relies on `macOSPrivateApi` (already enabled in
    // tauri.conf.json) and mirrors the recording overlay's setup.
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .inner_size(PREVIEW_WIDTH, PREVIEW_HEIGHT)
    .min_inner_size(420.0, 240.0)
    .resizable(true)
    .maximizable(false)
    // Non-closable so the macOS red button can't destroy the window and lose
    // the registered `show-preview` listener; dismissal is via Cancel/Esc,
    // which only hides it. (The global CloseRequested handler also prevents
    // close, but disabling the button avoids that path's dock-policy side
    // effect.)
    .closable(false)
    .always_on_top(true)
    .center()
    .visible(false);

    // Native glass: a light popover material behind the (transparent) webview,
    // clipped to the panel's corner radius.
    #[cfg(target_os = "macos")]
    {
        use tauri::window::{Effect, EffectsBuilder};
        builder = builder.effects(
            EffectsBuilder::new()
                .effect(Effect::Popover)
                .radius(12.0)
                .build(),
        );
    }

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    match builder.build() {
        Ok(window) => pin_light_appearance(&window),
        Err(e) => log::error!("Failed to create preview panel window: {}", e),
    }
}

/// The panel's design is light-only. On macOS the builder's `theme` would pin
/// the whole app, settings window included, so only this window is pinned.
#[cfg(target_os = "macos")]
fn pin_light_appearance(window: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSWindow};

    let panel = window.clone();
    let pinned = window.run_on_main_thread(move || {
        let Ok(ptr) = panel.ns_window() else {
            return;
        };
        // SAFETY: `ns_window` is the live NSWindow behind `panel`, and this runs
        // on the main thread.
        let ns_window = unsafe { &*(ptr as *const NSWindow) };
        let light = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua });
        ns_window.setAppearance(light.as_deref());
    });
    if let Err(e) = pinned {
        log::warn!("Failed to pin the preview panel's light look: {}", e);
    }
}

#[cfg(not(target_os = "macos"))]
fn pin_light_appearance(window: &tauri::WebviewWindow) {
    if let Err(e) = window.set_theme(Some(tauri::Theme::Light)) {
        log::warn!("Failed to pin the preview panel's light look: {}", e);
    }
}

/// Show the preview window and hand it the text to review.
///
/// Returns `true` if the preview is pending: the window was shown and the
/// payload delivered (by event, or pulled by the webview once it mounts). The
/// caller uses this to decide whether to keep the transcription coordinator
/// busy (preview pending) or let it return to idle (preview unavailable).
pub fn show_preview(
    app_handle: &AppHandle,
    final_text: String,
    raw_transcript: String,
    mode_label: String,
) -> bool {
    if app_handle.get_webview_window("preview_panel").is_none() {
        create_preview_panel(app_handle);
    }

    // Record the app the user was dictating into, before showing the preview
    // steals focus, so paste/cancel can return focus to it. Capture here (not
    // at window creation) because the target app is frontmost at this point —
    // the overlay is non-activating and Handy itself runs in the tray.
    if let Some(state) = app_handle.try_state::<crate::preview_focus::PreviewFocus>() {
        let pid = capture_frontmost_pid_main(app_handle);
        if let Ok(mut guard) = state.0.lock() {
            *guard = pid;
        }
    }

    let Some(session) = app_handle.try_state::<PreviewSession>() else {
        log::error!("PreviewSession state missing; cannot show preview");
        return false;
    };
    let Some(payload) = session.open(PreviewPayload {
        token: 0,
        final_text,
        raw_transcript,
        mode_label,
    }) else {
        log::error!("PreviewSession lock poisoned; cannot show preview");
        return false;
    };

    let Some(window) = app_handle.get_webview_window("preview_panel") else {
        log::error!("Preview window unavailable; cannot show preview");
        session.claim(payload.token);
        return false;
    };
    // The emit is best-effort: a webview that is still loading pulls the
    // pending payload via `preview_pending` when it mounts. Failing to make the
    // window visible is fatal — nobody could resolve an invisible preview — so
    // that path releases the session and lets the caller fall back to the
    // clipboard instead of wedging the coordinator.
    if let Err(e) = window.emit("show-preview", payload.clone()) {
        log::warn!(
            "Failed to emit show-preview payload (webview will pull it): {}",
            e
        );
    }
    if let Err(e) = window.show() {
        log::error!("Failed to show preview window: {}", e);
        session.claim(payload.token);
        return false;
    }
    if let Err(e) = window.set_focus() {
        log::error!("Failed to focus preview window: {}", e);
    }
    true
}

/// What a token-guarded preview command did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// Stale, duplicate or unknown token: nothing happened.
    Ignored,
    /// The action succeeded and the preview is finished.
    Committed,
    /// The action failed; the preview is pending again under the same token.
    Restored,
}

/// Claim `token`, adopt the user's `edited_text`, run `act`, and either commit
/// the preview or hand it back.
///
/// This is the whole one-shot contract in one place: the claim is atomic, so
/// only the first of two racing commands runs `act` at all, and a failing `act`
/// leaves the preview pending instead of destroying the only copy of the text.
/// Only [`Resolution::Committed`] releases the pipeline, so the coordinator is
/// notified exactly once per preview.
pub(crate) fn resolve_with<F>(
    session: &PreviewSession,
    token: u32,
    edited_text: Option<String>,
    act: F,
) -> Resolution
where
    F: FnOnce(&PreviewPayload) -> Result<(), String>,
{
    let Some(mut payload) = session.claim(token) else {
        log::debug!("Ignoring preview command with stale or duplicate token {token}");
        return Resolution::Ignored;
    };
    // Adopt the text the user actually has in front of them, so a restore after
    // a failed command hands back their edits rather than the original draft.
    if let Some(text) = edited_text {
        payload.final_text = text;
    }
    match act(&payload) {
        Ok(()) => Resolution::Committed,
        Err(e) => {
            log::error!("Preview command failed, keeping the preview open: {}", e);
            session.restore(payload);
            Resolution::Restored
        }
    }
}

/// Finish a committed preview: hide the window, hand focus back to the app the
/// user was dictating into, and release the transcription pipeline that
/// [`show_preview`] kept busy.
pub fn commit_preview(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("preview_panel") {
        let _ = window.hide();
    }
    // Return key focus to the app that was frontmost before the preview opened,
    // so a follow-up paste lands there (and dismissal leaves the user back in
    // their app). Single-use: `take()` clears it for the next preview.
    if let Some(state) = app_handle.try_state::<crate::preview_focus::PreviewFocus>() {
        if let Some(pid) = state.0.lock().ok().and_then(|mut g| g.take()) {
            // AppKit activation must run on the main thread; best-effort.
            activate_pid_main(app_handle, pid);
        }
    }
    if let Some(c) = app_handle.try_state::<crate::TranscriptionCoordinator>() {
        c.notify_processing_finished();
    }
}

/// Resolve a pending preview because the whole operation was cancelled.
///
/// Cancelling has to leave nothing behind: an unresolved preview would sit on
/// screen holding text nobody can deliver, with the pipeline still marked busy
/// waiting for it. The claim is atomic, so if the user's own paste/copy/cancel
/// wins the race this does nothing and that command does the single release.
/// Returns whether this call was the one that resolved it.
pub fn cancel_pending(app_handle: &AppHandle) -> bool {
    let Some(session) = app_handle.try_state::<PreviewSession>() else {
        return false;
    };
    if session.claim_any().is_none() {
        return false;
    }
    log::debug!("Cancelling a preview that was still pending");
    commit_preview(app_handle);
    true
}

/// Re-show a preview whose command failed, so the text stays recoverable.
pub fn reopen_preview(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("preview_panel") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> PreviewPayload {
        PreviewPayload {
            token: 0,
            final_text: "final".into(),
            raw_transcript: "raw".into(),
            mode_label: "mode".into(),
        }
    }

    /// Stands in for the app-side effect of a commit. Only `Committed`
    /// resolutions run it, so its count is the number of times the
    /// transcription coordinator would be told the pipeline finished.
    fn commits(
        session: &PreviewSession,
        token: u32,
        act: impl FnOnce(&PreviewPayload) -> Result<(), String>,
        count: &mut u32,
    ) -> Resolution {
        let r = resolve_with(session, token, None, act);
        if r == Resolution::Committed {
            *count += 1;
        }
        r
    }

    fn ok(_: &PreviewPayload) -> Result<(), String> {
        Ok(())
    }

    fn fail(_: &PreviewPayload) -> Result<(), String> {
        Err("clipboard unavailable".into())
    }

    #[test]
    fn preview_resolves_exactly_once() {
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");
        assert_eq!(s.pending().map(|p| p.token), Some(p.token));
        let mut notified = 0;
        assert_eq!(
            commits(&s, p.token, ok, &mut notified),
            Resolution::Committed
        );
        assert_eq!(
            commits(&s, p.token, ok, &mut notified),
            Resolution::Ignored,
            "a duplicate command must be ignored"
        );
        assert_eq!(notified, 1, "the coordinator is notified exactly once");
        assert!(s.pending().is_none());
    }

    #[test]
    fn stale_token_cannot_resolve_a_newer_preview() {
        let s = PreviewSession::default();
        let old = s.open(payload()).expect("open");
        let new = s.open(payload()).expect("open");
        assert_ne!(old.token, new.token);
        assert_eq!(resolve_with(&s, old.token, None, ok), Resolution::Ignored);
        assert_eq!(resolve_with(&s, new.token, None, ok), Resolution::Committed);
    }

    #[test]
    fn unknown_token_never_resolves() {
        let s = PreviewSession::default();
        assert_eq!(resolve_with(&s, 0, None, ok), Resolution::Ignored);
        assert_eq!(resolve_with(&s, 1, None, ok), Resolution::Ignored);
    }

    /// A failed clipboard write must not consume the preview: the panel still
    /// holds the only copy of the text, and the pipeline must stay busy.
    #[test]
    fn failed_action_keeps_the_preview_pending_and_notifies_nobody() {
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");
        let mut notified = 0;

        assert_eq!(
            commits(&s, p.token, fail, &mut notified),
            Resolution::Restored
        );
        assert_eq!(
            notified, 0,
            "a failed command must not release the pipeline"
        );
        let still_pending = s.pending().expect("preview stays pending after a failure");
        assert_eq!(still_pending.token, p.token, "the token stays valid");
        assert_eq!(still_pending.final_text, "final");

        // Retrying with the same token now succeeds, and only then does the
        // pipeline get its single notification.
        assert_eq!(
            commits(&s, p.token, ok, &mut notified),
            Resolution::Committed
        );
        assert_eq!(notified, 1);
        assert!(s.pending().is_none());
    }

    /// The user edits the text, then Copy fails. What comes back must be their
    /// edit — the draft they replaced is not what they asked to keep.
    #[test]
    fn a_failed_command_restores_the_edited_text_not_the_original() {
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");

        let resolution = resolve_with(&s, p.token, Some("edited by hand".into()), fail);

        assert_eq!(resolution, Resolution::Restored);
        let pending = s.pending().expect("still pending");
        assert_eq!(pending.final_text, "edited by hand");
        assert_eq!(pending.token, p.token);
    }

    /// Global cancellation and the user's own command race for one preview.
    /// Whichever lands first resolves it; the loser must do nothing, so the
    /// pipeline is released exactly once no matter the order.
    #[test]
    fn cancellation_racing_a_user_command_resolves_the_preview_once() {
        // Cancel first: the user's later click finds nothing to resolve.
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");
        let mut notified = 0;

        assert!(s.claim_any().is_some(), "cancel claims the pending preview");
        notified += 1; // cancel commits, releasing the pipeline
        assert_eq!(
            commits(&s, p.token, ok, &mut notified),
            Resolution::Ignored,
            "the user's command must not release it a second time"
        );
        assert_eq!(notified, 1);

        // User first: cancel then has nothing to claim.
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");
        let mut notified = 0;
        assert_eq!(
            commits(&s, p.token, ok, &mut notified),
            Resolution::Committed
        );
        assert!(s.claim_any().is_none(), "cancel finds it already resolved");
        assert_eq!(notified, 1);
    }

    /// A cancel that lands while a failed command has handed the preview back
    /// still resolves it — the reopened preview must not survive cancellation.
    #[test]
    fn cancellation_claims_a_preview_restored_after_a_failure() {
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");

        assert_eq!(
            resolve_with(&s, p.token, Some("edited".into()), fail),
            Resolution::Restored
        );

        let claimed = s.claim_any().expect("cancel claims the restored preview");
        assert_eq!(claimed.final_text, "edited");
        assert!(s.pending().is_none());
    }

    /// The action sees the edited text too, so Copy writes what is on screen.
    #[test]
    fn the_action_receives_the_edited_text() {
        let s = PreviewSession::default();
        let p = s.open(payload()).expect("open");
        let mut seen = String::new();

        resolve_with(&s, p.token, Some("edited by hand".into()), |payload| {
            seen = payload.final_text.clone();
            Ok(())
        });

        assert_eq!(seen, "edited by hand");
    }
}
