//! Live draft subtitles.
//!
//! While the user is recording, this module forwards the live microphone audio
//! to an on-device transcriber and emits partial guesses to the recording
//! overlay as a `live-subtitle` event. It is a **trust signal only**: the text
//! is never pasted and never feeds the final `tm.transcribe(samples)` pipeline.
//!
//! The feature is gated behind the experimental setting *and* runtime
//! availability of the platform transcriber. On any unsupported platform, or
//! when the engine is missing/unavailable, every entry point is a cheap no-op
//! and normal dictation is completely unaffected.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod backend {
    use crate::settings::get_settings;
    use log::debug;
    use std::ffi::{c_char, CStr, CString};
    use std::os::raw::c_float;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use tauri::{AppHandle, Emitter, Manager};

    type SubtitleCallback = extern "C" fn(*const c_char, bool);

    extern "C" {
        fn handy_live_stt_available(locale: *const c_char, allow_download: bool) -> bool;
        fn handy_live_stt_start(locale: *const c_char, callback: SubtitleCallback) -> bool;
        fn handy_live_stt_feed(samples: *const c_float, len: usize);
        fn handy_live_stt_stop();
    }

    /// Set once at startup so the C callback (which has no user context) can
    /// reach the app to emit events.
    static APP: OnceLock<AppHandle> = OnceLock::new();
    /// True only while a live session is running, so `feed` stays free when idle.
    static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

    #[derive(Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct LiveSubtitlePayload {
        text: String,
        is_final: bool,
    }

    /// What the draft showed during one recording, kept the way the overlay
    /// builds it (finalized spans accumulate, the volatile tail is replaced),
    /// so the dictation timing line can say how late and how right it was.
    static PREVIEW: Mutex<super::PreviewLog> = Mutex::new(super::PreviewLog::new());

    fn preview() -> std::sync::MutexGuard<'static, super::PreviewLog> {
        PREVIEW
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The language the previous dictation was spoken in, as the transcription
    /// model identified it, and in how many dictations in a row. The on-device
    /// recogniser handles one language per session and cannot detect it, so
    /// with the language setting on "auto" the next draft runs in this one
    /// rather than in the system language.
    struct Detected {
        language: String,
        heard: u32,
    }
    static LAST_LANGUAGE: Mutex<Option<Detected>> = Mutex::new(None);

    /// Heard this many dictations in a row, a language is taken to be one the
    /// user speaks rather than a misdetection: it is kept across launches and
    /// its on-device assets may be downloaded. Before that it only gets a
    /// draft if those assets are already on the machine.
    const HEARD_TO_TRUST: u32 = 2;

    fn detected() -> std::sync::MutexGuard<'static, Option<Detected>> {
        LAST_LANGUAGE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn last_language() -> Option<String> {
        detected().as_ref().map(|d| d.language.clone())
    }

    pub(super) fn last_language_is_trusted() -> bool {
        detected()
            .as_ref()
            .is_some_and(|d| d.heard >= HEARD_TO_TRUST)
    }

    /// A plain language tag such as "fr" or "zh-Hant": what the model reports
    /// and the only thing accepted back from the saved file.
    pub(super) fn is_language_tag(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 16
            && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    /// Where the last trusted language is kept between launches, so the first
    /// dictation after a restart does not fall back to the system language.
    fn language_file(app: &AppHandle) -> Option<std::path::PathBuf> {
        app.path()
            .app_data_dir()
            .ok()
            .map(|dir| dir.join("live_draft_language"))
    }

    /// Called with the language a dictation turned out to be in.
    pub fn remember_language(language: &str) {
        let language = language.trim();
        if !is_language_tag(language) {
            return;
        }
        let heard = {
            let mut last = detected();
            match last.as_mut() {
                Some(d) if d.language == language => {
                    d.heard = d.heard.saturating_add(1);
                    d.heard
                }
                _ => {
                    *last = Some(Detected {
                        language: language.to_string(),
                        heard: 1,
                    });
                    1
                }
            }
        };
        // Only the first sighting and the one that earns trust change what a
        // draft may do; later ones need nothing.
        if heard > HEARD_TO_TRUST {
            return;
        }
        if let Some(app) = APP.get() {
            if heard == HEARD_TO_TRUST {
                if let Some(path) = language_file(app) {
                    if let Err(e) = std::fs::write(&path, language) {
                        debug!("Could not save the draft language: {e}");
                    }
                }
            }
            // Ask now whether a draft can run in this language (locale
            // support, on-device assets), so the answer is cached by the next
            // recording instead of costing it the Live panel.
            let _ = is_enabled(app);
        }
    }

    /// Invoked by the Swift bridge on the recognizer's queue with each partial
    /// or finalized span. Must not panic across the FFI boundary.
    extern "C" fn on_subtitle(text: *const c_char, is_final: bool) {
        if text.is_null() {
            return;
        }
        if !SESSION_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        let text = unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
        if !text.trim().is_empty() {
            crate::dictation_timing::mark("first_preview");
            crate::dictation_timing::mark_latest("last_preview");
        }
        preview().record(&text, is_final, crate::dictation_timing::elapsed_ms());
        if let Some(app) = APP.get() {
            if let Some(overlay) = app.get_webview_window("recording_overlay") {
                let _ = overlay.emit("live-subtitle", LiveSubtitlePayload { text, is_final });
            }
        }
    }

    pub fn init(app: &AppHandle) {
        let _ = APP.set(app.clone());
        // Pick up the language of the last dictation before this launch. Only
        // a plain language tag is accepted: the file is read back as a locale.
        if let Some(saved) = language_file(app)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|saved| saved.trim().to_string())
            .filter(|saved| is_language_tag(saved))
        {
            // Only a trusted language is ever saved.
            *detected() = Some(Detected {
                language: saved,
                heard: HEARD_TO_TRUST,
            });
        }
        // Availability is resolved asynchronously on the Swift side (locale
        // support, on-device assets). Ask once at startup so the answer is
        // already cached by the first recording instead of costing it the
        // fallback.
        let _ = is_enabled(app);
    }

    /// Maps the app's transcription language setting to a locale string the
    /// platform transcriber understands, and says whether missing on-device
    /// assets may be downloaded for it. On "auto" the locale is the language
    /// of the previous dictation (downloads only once that language is
    /// trusted), and the system locale until there has been one.
    fn locale_for(app: &AppHandle) -> (String, bool) {
        let lang = get_settings(app).selected_language;
        if lang.trim().is_empty() || lang == "auto" {
            match last_language() {
                Some(language) => (language, last_language_is_trusted()),
                None => ("auto".to_string(), true),
            }
        } else {
            (lang, true)
        }
    }

    /// The locale a draft can run in right now, if any: experimental features
    /// on, and the platform reports an on-device transcriber ready for it.
    ///
    /// The language is resolved once here and handed back, so the caller
    /// starts its session in the very locale that was checked. Resolving it a
    /// second time could pick up a language detected in between, one that was
    /// never checked and whose assets the session would then fetch.
    fn ready_locale(app: &AppHandle) -> Option<CString> {
        if !get_settings(app).experimental_enabled {
            return None;
        }
        let (language, allow_download) = locale_for(app);
        let locale = CString::new(language).ok()?;
        unsafe { handy_live_stt_available(locale.as_ptr(), allow_download) }.then_some(locale)
    }

    /// Whether live subtitles should run: experimental features on, and the
    /// platform reports an on-device transcriber for the current locale.
    pub fn is_enabled(app: &AppHandle) -> bool {
        ready_locale(app).is_some()
    }

    /// Begin a draft-subtitle session, reporting whether it actually started.
    ///
    /// The caller decides whether subtitles own the overlay's live text for
    /// this recording (see `actions::live_text_source`) and must not call this
    /// for a recording that streams natively. A `false` return means the
    /// caller has to fall back: showing the Live panel for a session that
    /// never starts leaves an empty card up for the whole dictation.
    pub fn start_session(app: &AppHandle) -> bool {
        let Some(locale) = ready_locale(app) else {
            return false;
        };
        // Tear down any prior session first.
        if SESSION_ACTIVE.swap(true, Ordering::SeqCst) {
            unsafe { handy_live_stt_stop() };
        }
        crate::dictation_timing::note("preview_lang", locale.to_string_lossy());
        *preview() = super::PreviewLog::new();
        let started = unsafe { handy_live_stt_start(locale.as_ptr(), on_subtitle) };
        if !started {
            SESSION_ACTIVE.store(false, Ordering::SeqCst);
            debug!("Live subtitle session failed to start");
        } else {
            debug!("Live subtitle session started");
        }
        started
    }

    pub fn feed(samples: &[f32]) {
        if !SESSION_ACTIVE.load(Ordering::Relaxed) || samples.is_empty() {
            return;
        }
        unsafe { handy_live_stt_feed(samples.as_ptr(), samples.len()) };
    }

    pub fn stop_session() {
        if SESSION_ACTIVE.swap(false, Ordering::SeqCst) {
            unsafe { handy_live_stt_stop() };
            debug!("Live subtitle session stopped");
        }
    }

    /// How well the draft on screen agrees with each of two candidate
    /// transcripts, without ending the draft.
    pub fn draft_agreements(first: &str, second: &str) -> Option<(f32, f32)> {
        let log = preview();
        if log.updates == 0 {
            return None;
        }
        Some((log.agreement_with(first)?, log.agreement_with(second)?))
    }

    /// The draft shown during the recording that just ended, if one ran.
    pub fn take_preview() -> Option<super::PreviewLog> {
        let log = std::mem::replace(&mut *preview(), super::PreviewLog::new());
        (log.updates > 0).then_some(log)
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod backend {
    use tauri::AppHandle;

    pub fn init(_app: &AppHandle) {}
    pub fn is_enabled(_app: &AppHandle) -> bool {
        false
    }
    pub fn start_session(_app: &AppHandle) -> bool {
        false
    }
    pub fn feed(_samples: &[f32]) {}
    pub fn stop_session() {}
    pub fn remember_language(_language: &str) {}
    pub fn draft_agreements(_first: &str, _second: &str) -> Option<(f32, f32)> {
        None
    }
    pub fn take_preview() -> Option<super::PreviewLog> {
        None
    }
}

pub use backend::*;

/// The draft text of one recording and how it moved, for the timing line.
pub struct PreviewLog {
    committed: String,
    tentative: String,
    pub updates: u32,
    /// Updates that rewrote the unfinished tail instead of extending it.
    pub tail_rewrites: u32,
    /// (milliseconds since the trigger, words on screen) at each update.
    curve: Vec<(u128, usize)>,
}

impl PreviewLog {
    const MAX_CURVE_POINTS: usize = 400;

    pub const fn new() -> Self {
        Self {
            committed: String::new(),
            tentative: String::new(),
            updates: 0,
            tail_rewrites: 0,
            curve: Vec::new(),
        }
    }

    pub fn record(&mut self, text: &str, is_final: bool, elapsed_ms: Option<u128>) {
        self.updates += 1;
        if is_final {
            if !self.committed.is_empty() {
                self.committed.push(' ');
            }
            self.committed.push_str(text);
            self.tentative.clear();
        } else {
            if !self.tentative.is_empty() && !text.starts_with(self.tentative.as_str()) {
                self.tail_rewrites += 1;
            }
            self.tentative = text.to_string();
        }
        if let Some(ms) = elapsed_ms {
            if self.curve.len() < Self::MAX_CURVE_POINTS {
                self.curve
                    .push((ms, self.text().split_whitespace().count()));
            }
        }
    }

    /// The whole draft as the overlay shows it.
    pub fn text(&self) -> String {
        match (self.committed.is_empty(), self.tentative.is_empty()) {
            (false, false) => format!("{} {}", self.committed, self.tentative),
            (false, true) => self.committed.clone(),
            _ => self.tentative.clone(),
        }
    }

    /// `ms:words` pairs, one per update, for reading the lag off the log.
    pub fn curve(&self) -> String {
        self.curve
            .iter()
            .map(|(ms, words)| format!("{ms}:{words}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Share of the final transcript's words that the draft also had, in the
    /// same order (longest common subsequence over lowercased words without
    /// punctuation). 1.0 means every final word was on screen.
    pub fn agreement_with(&self, final_text: &str) -> Option<f32> {
        fn words(text: &str) -> Vec<String> {
            text.split_whitespace()
                .map(|w| {
                    w.chars()
                        .filter(|c| c.is_alphanumeric())
                        .flat_map(char::to_lowercase)
                        .collect::<String>()
                })
                .filter(|w| !w.is_empty())
                .collect()
        }
        let draft = words(&self.text());
        let wanted = words(final_text);
        if wanted.is_empty() {
            return None;
        }
        let mut previous = vec![0usize; draft.len() + 1];
        for word in &wanted {
            let mut current = vec![0usize; draft.len() + 1];
            for (i, shown) in draft.iter().enumerate() {
                current[i + 1] = if shown == word {
                    previous[i] + 1
                } else {
                    current[i].max(previous[i + 1])
                };
            }
            previous = current;
        }
        Some(previous[draft.len()] as f32 / wanted.len() as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::PreviewLog;

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn the_next_draft_runs_in_the_language_of_the_last_dictation() {
        use super::backend::{is_language_tag, last_language, last_language_is_trusted};

        assert!(is_language_tag("fr"));
        assert!(is_language_tag("zh-Hant"));
        assert!(!is_language_tag(""));
        assert!(!is_language_tag("fr FR"));
        assert!(!is_language_tag("../../etc/passwd"));
        assert!(!is_language_tag("a-very-long-tag-indeed"));

        // Heard once: the next draft follows, but nothing may be downloaded
        // or saved for it yet.
        super::remember_language("fr");
        assert_eq!(last_language().as_deref(), Some("fr"));
        assert!(!last_language_is_trusted());
        // Anything that is not a language tag is ignored, never stored.
        super::remember_language("not a tag");
        assert_eq!(last_language().as_deref(), Some("fr"));
        assert!(!last_language_is_trusted());
        // Heard again in a row: trusted.
        super::remember_language("fr");
        assert!(last_language_is_trusted());
        // A different language starts over.
        super::remember_language("en");
        assert_eq!(last_language().as_deref(), Some("en"));
        assert!(!last_language_is_trusted());
    }

    #[test]
    fn the_draft_is_built_the_way_the_overlay_builds_it() {
        let mut log = PreviewLog::new();
        log.record("bon", false, Some(900));
        log.record("bonjour", false, Some(1100));
        log.record("Bonjour tout le monde.", true, Some(1500));
        log.record("on", false, Some(1900));
        log.record("un test", false, Some(2200));
        assert_eq!(log.text(), "Bonjour tout le monde. un test");
        assert_eq!(log.updates, 5);
        // "bon" -> "bonjour" extends the tail; "on" -> "un test" rewrites it.
        assert_eq!(log.tail_rewrites, 1);
        assert_eq!(log.curve(), "900:1,1100:1,1500:4,1900:5,2200:6");
    }

    #[test]
    fn agreement_counts_final_words_the_draft_had_in_order() {
        let mut log = PreviewLog::new();
        log.record("Bonjour tout le monde", true, None);
        assert_eq!(log.agreement_with("bonjour, tout le monde !"), Some(1.0));
        assert_eq!(log.agreement_with("Bonjour à tout le monde"), Some(0.8));
        assert_eq!(log.agreement_with("   "), None);
    }
}
