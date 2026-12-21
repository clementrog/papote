#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::VadPolicy;
use crate::managers::audio::{recording_notice_code, AudioRecordingManager, ReadinessWait};
use crate::managers::history::HistoryManager;
use crate::managers::model::ModelManager;
use crate::managers::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::managers::transcription::StreamWorkKind;
use crate::managers::transcription::{Transcription, TranscriptionManager};
use crate::notices::{self, Notice, NoticeCode, NoticeSource};
use crate::settings::{
    get_settings, AppSettings, ClipboardHandling, OverlayStyle, APPLE_INTELLIGENCE_PROVIDER_ID,
};
use crate::shortcut;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::vocabulary::VocabularySnapshot;
use crate::TranscriptionCoordinator;
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

/// How a dictation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptionOutcome {
    /// The text was typed.
    Typed,
    /// Nothing was heard, so nothing was typed.
    Empty,
    /// The microphone sent only digital silence (e.g. muted).
    Silent,
    /// Transcribing or pasting failed.
    Failed,
}

/// Emitted when a dictation finishes (not on cancel); onboarding uses it to measure speed.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct TranscriptionCompleteEvent {
    pub outcome: TranscriptionOutcome,
    pub audio_seconds: f64,
    pub wait_seconds: f64,
}

fn emit_transcription_complete(
    app: &AppHandle,
    outcome: TranscriptionOutcome,
    sample_count: usize,
    stop_time: Instant,
) {
    let event = TranscriptionCompleteEvent {
        outcome,
        audio_seconds: sample_count as f64
            / crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as f64,
        wait_seconds: stop_time.elapsed().as_secs_f64(),
    };
    if let Err(e) = event.emit(app) {
        warn!("Failed to emit transcription complete: {e}");
    }
}

/// Nothing to type: `Silent` if the microphone sent only zeros, else `Empty`.
fn empty_outcome(input_silent: bool) -> TranscriptionOutcome {
    if input_silent {
        TranscriptionOutcome::Silent
    } else {
        TranscriptionOutcome::Empty
    }
}

/// Ends a dictation that has nothing to type. A microphone that sent only
/// digital silence (muted, or the wrong default device) gets a notice, so it
/// doesn't look like the model missed the speech (#1899).
fn finish_without_text(
    app: &AppHandle,
    input_silent: bool,
    sample_count: usize,
    stop_time: Instant,
) {
    if input_silent {
        warn!("The microphone sent only digital silence; nothing was transcribed");
        // The notch says it in one sentence; the notice is for the tray and
        // the main window.
        notices::raise_without_overlay(
            app,
            Notice::new(NoticeCode::MicrophoneSilent, NoticeSource::Dictation),
        );
        utils::finish_overlay_with_problem(app, utils::OverlayProblem::NoSound);
    } else {
        utils::hide_recording_overlay(app);
    }
    set_tray_state(app, TrayIconState::Idle);
    emit_transcription_complete(app, empty_outcome(input_silent), sample_count, stop_time);
}

// What the microphone has delivered in the current recording, as reported by
// the readiness worker. Read when a recording ends empty, to tell a dead input
// (only zeros, ever) from a user who simply said nothing.
const INPUT_UNKNOWN: u8 = 0;
const INPUT_SILENT: u8 = 1;
const INPUT_LIVE: u8 = 2;
static RECORDING_INPUT: AtomicU8 = AtomicU8::new(INPUT_UNKNOWN);
use tauri_plugin_clipboard_manager::ClipboardExt;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Where the post-processing rewrite of the dictation in flight stands. From
/// the moment such a dictation stops until its text is handed to the paste,
/// the user can ask for the transcript as it is instead of waiting, and a
/// server too cold to wait for is given up on the same way.
const REWRITE_IDLE: u8 = 0;
const REWRITE_PENDING: u8 = 1;
const REWRITE_SKIPPED: u8 = 2;
const REWRITE_GAVE_UP: u8 = 3;
static REWRITE: AtomicU8 = AtomicU8::new(REWRITE_IDLE);

/// The plain-transcription input arrived. When a rewrite is pending, that is
/// the user saying "paste what you have": the rewrite is abandoned (or never
/// started) and the transcript is pasted unchanged. Returns whether the input
/// was used that way. Once the rewrite has been given up on, the transcript is
/// already on its way, so the input is used up too rather than starting a
/// recording.
pub(crate) fn skip_rewrite_if_pending() -> bool {
    match REWRITE.compare_exchange(
        REWRITE_PENDING,
        REWRITE_SKIPPED,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => true,
        Err(state) => state == REWRITE_GAVE_UP,
    }
}

/// Abandon a pending rewrite because the server is too cold to wait for.
/// Returns whether this call did it.
fn give_up_rewrite_if_pending() -> bool {
    REWRITE
        .compare_exchange(
            REWRITE_PENDING,
            REWRITE_GAVE_UP,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

fn rewrite_skipped() -> bool {
    matches!(
        REWRITE.load(Ordering::Acquire),
        REWRITE_SKIPPED | REWRITE_GAVE_UP
    )
}

fn rewrite_given_up() -> bool {
    REWRITE.load(Ordering::Acquire) == REWRITE_GAVE_UP
}

/// How long after the stop a rewrite may wait on a local server that has not
/// yet answered the dictation's warm-up. Such a server is starting cold (after
/// a model swap or days idle that took a minute once), so past this the
/// transcript is used as it is, as the fast key would. A server that has
/// answered its warm-up is warm, and its rewrite keeps all the time it needs.
const COLD_SERVER_WAIT: Duration = Duration::from_secs(5);

/// Warm-ups are numbered from 1. `WARM_UP_SENT` holds the number of the one
/// sent for the latest dictation, or 0 when none was; `WARM_UP_ANSWERED` the
/// highest number the server answered, whatever the status. A refused or
/// broken connection is no answer: the server may be (re)starting.
static WARM_UP_COUNT: AtomicU64 = AtomicU64::new(0);
static WARM_UP_SENT: AtomicU64 = AtomicU64::new(0);
static WARM_UP_ANSWERED: AtomicU64 = AtomicU64::new(0);

/// Whether a rewrite has waited long enough on a server that has not answered
/// warm-up `warm_up` (0: none was sent). A later warm-up answered counts too:
/// the server has answered since.
fn server_still_cold(since_stop: Duration, warm_up: u64, answered: u64) -> bool {
    since_stop >= COLD_SERVER_WAIT && answered < warm_up
}

/// Whether a stopped dictation is still being transcribed or rewritten, so the
/// cancel shortcut can still drop it before anything is pasted or saved.
static PIPELINE_CANCELLABLE: AtomicBool = AtomicBool::new(false);

pub(crate) fn pipeline_cancellable() -> bool {
    PIPELINE_CANCELLABLE.load(Ordering::Acquire)
}

/// Keeps the cancel shortcut live from the stop until the result is about to
/// be delivered (or the pipeline ends), so Escape pressed after the key is
/// released still drops the dictation being transcribed or rewritten.
///
/// Closed before the pipeline reports finished: the coordinator may start the
/// next recording at once, and that recording registers cancel again, so the
/// removal here is done before returning rather than in a task that could land
/// after the new registration.
struct CancelWindow {
    app: Option<AppHandle>,
}
impl CancelWindow {
    fn open(app: &AppHandle) -> Self {
        PIPELINE_CANCELLABLE.store(true, Ordering::Release);
        Self {
            app: Some(app.clone()),
        }
    }

    fn close(&mut self) {
        if let Some(app) = self.app.take() {
            PIPELINE_CANCELLABLE.store(false, Ordering::Release);
            shortcut::unregister_cancel_shortcut_now(&app);
        }
    }
}
impl Drop for CancelWindow {
    fn drop(&mut self) {
        self.close();
    }
}

/// A cancelled dictation keeps no audio: without a history row nothing would
/// ever clean its WAV up.
fn discard_cancelled_wav(path: &std::path::Path, saved: bool) {
    if saved {
        if let Err(e) = std::fs::remove_file(path) {
            warn!("Could not remove the cancelled recording {:?}: {}", path, e);
        }
    }
}

/// Opens the window in which a rewrite can be skipped, and closes it when the
/// pipeline task ends, whichever way it ends.
struct RewriteWindow;
impl RewriteWindow {
    fn open() -> Self {
        REWRITE.store(REWRITE_PENDING, Ordering::Release);
        Self
    }
}
impl Drop for RewriteWindow {
    fn drop(&mut self) {
        REWRITE.store(REWRITE_IDLE, Ordering::Release);
    }
}

/// Deadline for the whole post-processing step, retries included. The HTTP
/// client only bounds connecting, so an endpoint that accepts the request and
/// never answers would otherwise hold the dictation until a proxy gives up.
const POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Bumped per recording session, so a late paste from an earlier session
/// doesn't reset the tray or hide the overlay of a newer one.
static RECORDING_SESSION: AtomicU64 = AtomicU64::new(0);

/// Drop guard that notifies the [`TranscriptionCoordinator`] when the
/// transcription pipeline finishes — whether it completes normally or panics.
///
/// When the result is handed off to the editable preview window, the guard is
/// [`disarm`](FinishGuard::disarm)ed so the coordinator stays in `Processing`
/// until the user resolves the preview (paste/copy/cancel). Those commands —
/// via [`crate::preview_panel::hide_preview`] — then notify it finished. This
/// prevents a second dictation from starting and overwriting the open preview.
struct FinishGuard {
    app: AppHandle,
    armed: bool,
}
impl FinishGuard {
    fn new(app: AppHandle) -> Self {
        Self { app, armed: true }
    }
    /// Hand off responsibility for notifying the coordinator to someone else
    /// (the preview window). After this, dropping the guard is a no-op.
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for FinishGuard {
    fn drop(&mut self) {
        crate::dictation_timing::finish("ended");
        // Early exits included: a model set to unload right away goes now.
        if let Some(tm) = self.app.try_state::<Arc<TranscriptionManager>>() {
            tm.maybe_unload_immediately("transcription session");
        }
        if !self.armed {
            return;
        }
        if let Some(c) = self.app.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished();
        }
        // The pipeline just freed its large transient buffers (captured PCM,
        // WAV copy, engine scratch); hand the cached pages back to the OS so
        // they don't sit in malloc arenas until they get swapped out (#1792).
        crate::memory::trim_freed_memory();
    }
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
}

/// Field name for structured output JSON schema
const TRANSCRIPTION_FIELD: &str = "transcription";

/// Strip invisible Unicode characters that some LLMs may insert
fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Strip a leading `<think>...</think>` block. Some endpoints can't disable
/// reasoning, and some local servers put the reasoning text into `content`
/// instead of a separate field — without this the user would get the model's
/// chain of thought pasted along with the cleaned transcription.
fn strip_think_block(s: &str) -> &str {
    if let Some(rest) = s.trim_start().strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            return rest[end + "</think>".len()..].trim_start();
        }
    }
    s
}

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

/// Returns `true` when a transcription has no meaningful content to
/// post-process (empty or whitespace-only). Used to skip the post-processing
/// LLM call when nothing was actually transcribed, which would otherwise make
/// the model reply with an error message such as "you need to provide the
/// transcription".
fn is_blank_transcription(transcription: &str) -> bool {
    transcription.trim().is_empty()
}

/// Whether `transcript` holds something a prompt with these `triggers` is set
/// to fix: one of them (whole words, any case), or a word said twice in a row.
/// A prompt without triggers always has work to do.
fn rewrite_needed(transcript: &str, triggers: &[String]) -> bool {
    if triggers.is_empty() {
        return true;
    }
    let words = words_of(transcript);
    if words.windows(2).any(|pair| pair[0] == pair[1]) {
        return true;
    }
    triggers.iter().any(|trigger| {
        let phrase = words_of(trigger);
        !phrase.is_empty()
            && words
                .windows(phrase.len())
                .any(|run| run == phrase.as_slice())
    })
}

/// Lowercase words, keeping apostrophes and hyphens inside them, so "Point,"
/// matches "point" and "d’accord" matches "d'accord", but "genre" does not
/// match "sous-genre".
fn words_of(text: &str) -> Vec<String> {
    let joiner = |c: char| matches!(c, '\'' | '’' | '-');
    text.split(|c: char| !(c.is_alphanumeric() || joiner(c)))
        .map(|word| word.trim_matches(joiner).replace('’', "'").to_lowercase())
        .filter(|word| !word.is_empty())
        .collect()
}

fn non_blank_post_processed_text(text: String) -> Option<String> {
    if is_blank_transcription(&text) {
        warn!(
            "Post-processing returned an empty response. Falling back to original transcription."
        );
        None
    } else {
        Some(text)
    }
}

async fn complete_unless_cancelled<F, C>(operation: F, is_cancelled: C) -> Option<F::Output>
where
    F: Future,
    C: Fn() -> bool,
{
    tokio::pin!(operation);

    loop {
        if is_cancelled() {
            return None;
        }

        if let Ok(result) =
            tokio::time::timeout(CANCELLATION_POLL_INTERVAL, operation.as_mut()).await
        {
            return Some(result);
        }
    }
}

fn should_use_streaming_overlay(style: OverlayStyle, is_streaming: bool) -> bool {
    style == OverlayStyle::Live && is_streaming
}

/// Which producer owns the overlay's live text for one recording. Exactly one,
/// so partial text from two sources can never interleave in the Live panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveTextSource {
    /// The model transcribes incrementally and emits into the Live panel.
    NativeStream,
    /// Experimental macOS draft subtitles stand in for a model that can't stream.
    DraftSubtitles,
    /// No live text: the compact pill, or the overlay is off.
    None,
}

/// Arbitrate the live-text producer from the *planned* streaming capability —
/// the same advertised capability that picks the VAD policy — decided once
/// before any audio flows.
///
/// Only the Live overlay renders live text, so any other style has no producer
/// at all: running the on-device recogniser to feed a card nobody is showing
/// would spend battery for nothing.
///
/// Deliberately not a function of [`TranscriptionManager::is_streaming`]:
/// `start_stream()` clears that flag and its worker only raises it after the
/// model has loaded and the stream has actually begun. At recording-start time
/// it therefore still reads `false` for a streaming model, and arbitrating on
/// it starts draft subtitles as a second producer.
fn live_text_source(
    style: OverlayStyle,
    streaming_planned: bool,
    subtitles_available: bool,
) -> LiveTextSource {
    if style != OverlayStyle::Live {
        LiveTextSource::None
    } else if streaming_planned {
        LiveTextSource::NativeStream
    } else if subtitles_available {
        LiveTextSource::DraftSubtitles
    } else {
        LiveTextSource::None
    }
}

/// Whether a post-processing endpoint runs on this machine. Only those are
/// warmed up: there the request is free, and a warm-up must never add a
/// request to a remote or paid API.
fn is_local_endpoint(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The settings this dictation's rewrite will run with: the persisted ones
/// with the routing bound to the recording applied, without consuming it.
fn settings_with_bound_routing(app: &AppHandle) -> AppSettings {
    let mut settings = get_settings(app);
    if let Some(route) = app
        .try_state::<crate::settings::PostProcessOverrides>()
        .and_then(|overrides| overrides.peek_bound())
    {
        crate::settings::apply_post_process_override(&mut settings, &route);
    }
    settings
}

/// While the user is still speaking, have a local post-processing server load
/// the model and read the prompt this dictation is routed to. The request
/// carries the prompt only, never audio or transcript, and nothing waits on
/// it: when it has not finished by the time the dictation stops, the real
/// request simply queues behind it and pays what is left of the cost, up to
/// `COLD_SERVER_WAIT`.
fn warm_up_post_processing(app: &AppHandle, vocabulary: &VocabularySnapshot) {
    WARM_UP_SENT.store(0, Ordering::Release);
    let settings = settings_with_bound_routing(app);

    let Some(provider) = settings.active_post_process_provider().cloned() else {
        return;
    };
    if !is_local_endpoint(&provider.base_url) {
        return;
    }
    let Some(model) = settings
        .post_process_models
        .get(&provider.id)
        .filter(|model| !model.trim().is_empty())
        .cloned()
    else {
        return;
    };
    let Some(prompt) = settings
        .post_process_selected_prompt_id
        .as_ref()
        .and_then(|id| settings.post_process_prompts.iter().find(|p| &p.id == id))
        .map(|p| vocabulary.fill_prompt(&p.prompt, &provider.id, &provider.base_url))
        .filter(|prompt| !prompt.trim().is_empty())
    else {
        return;
    };
    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // The same message shape as the real request, minus the transcript, so the
    // server's prompt cache covers everything up to where the transcript goes.
    let (system_prompt, user_content) = if provider.supports_structured_output {
        (Some(build_system_prompt(&prompt)), String::new())
    } else {
        (None, prompt.replace("${output}", ""))
    };

    let dictation = crate::dictation_timing::current();
    let warm_up = WARM_UP_COUNT.fetch_add(1, Ordering::AcqRel) + 1;
    WARM_UP_SENT.store(warm_up, Ordering::Release);
    tauri::async_runtime::spawn(async move {
        let started = Instant::now();
        let result =
            crate::llm_client::warm_up(&provider, api_key, &model, system_prompt, user_content)
                .await;
        if result.is_ok() {
            WARM_UP_ANSWERED.fetch_max(warm_up, Ordering::AcqRel);
        }
        match result {
            Ok(status) if status.is_success() => {
                crate::dictation_timing::mark_for(dictation, "warmup_done");
                debug!(
                    "Post-processing warm-up for '{}' took {:?}",
                    model,
                    started.elapsed()
                );
            }
            Ok(status) => debug!("Post-processing warm-up answered with status {}", status),
            Err(e) => debug!("Post-processing warm-up did not complete: {}", e),
        }
    });
}

/// The built-in Anthropic provider, which is called through the native
/// Messages API rather than its OpenAI-compatible endpoint: only the native API
/// caches the prompt and lets the request turn thinking off.
const ANTHROPIC_PROVIDER_ID: &str = "anthropic";

/// How long a dictation waits on the Anthropic API before it is used as
/// transcribed. Over 14 dictations, Claude Sonnet 5.5 answered in 2.9 s at the
/// median and 4.4 s at worst, so this is more than three times the slowest.
const ANTHROPIC_REWRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Split a prompt template at its first `${output}`: the text before it is the
/// same on every dictation, so a provider can cache it; the transcript and the
/// rest of the template (any later `${output}` filled in too) follow. A
/// template without the placeholder gets the transcript after it.
fn split_prompt_at_output(prompt: &str, transcription: &str) -> (String, String) {
    match prompt.split_once("${output}") {
        Some((fixed, rest)) => (
            fixed.to_string(),
            format!(
                "{}{}",
                transcription,
                rest.replace("${output}", transcription)
            ),
        ),
        None => (prompt.to_string(), transcription.to_string()),
    }
}

/// Rewrite through the Anthropic Messages API. Any failure (no key, network,
/// timeout, an error status, a refusal, a reply cut short or empty) returns
/// None, and the caller uses the transcript as it is: the dictation is never
/// lost to the API.
async fn rewrite_with_anthropic(
    provider: &crate::settings::PostProcessProvider,
    settings_key: String,
    key_file: Option<&crate::settings::KeyFile>,
    model: &str,
    prompt: &str,
    transcription: &str,
) -> Option<String> {
    let api_key = Some(settings_key)
        .filter(|key| !key.trim().is_empty())
        .or_else(|| key_file.and_then(crate::llm_client::key_from_file));
    let Some(api_key) = api_key else {
        warn!("No Anthropic API key in settings or the key file; using the transcript as it is");
        crate::dictation_timing::note("rewrite", "no_api_key");
        return None;
    };

    let (fixed_prompt, dictation) = split_prompt_at_output(prompt, transcription);
    match crate::llm_client::send_anthropic_message(
        provider,
        &api_key,
        model,
        &fixed_prompt,
        &dictation,
        ANTHROPIC_REWRITE_TIMEOUT,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(&content);
            if content.trim().is_empty() {
                error!(
                    "Anthropic returned only invisible characters; using the transcript as it is"
                );
                crate::dictation_timing::note("rewrite", "api_empty");
                return None;
            }
            debug!(
                "Anthropic post-processing succeeded (model: {}). Output length: {} chars",
                model,
                content.len()
            );
            Some(content)
        }
        Ok(None) => {
            error!("Anthropic response has no text; using the transcript as it is");
            crate::dictation_timing::note("rewrite", "api_empty");
            None
        }
        Err(e) => {
            error!(
                "Anthropic post-processing failed (model: {}): {}. Using the transcript as it is",
                model, e
            );
            crate::dictation_timing::note("rewrite", "api_failed");
            None
        }
    }
}

/// A prompt with `rewrite_triggers` only fixes words, so its output is never
/// much longer than the input. A longer one means the model appended notes
/// ("Fixes applied: ...") that must not be pasted.
fn cleanup_added_commentary(transcript: &str, output: &str) -> bool {
    output.chars().count() > transcript.chars().count() * 5 / 4 + 40
}

async fn post_process_transcription(settings: &AppSettings, transcription: &str) -> Option<String> {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return None;
    }

    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return None;
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return None;
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return None;
        }
    };

    let only_fixes_words;
    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => {
            only_fixes_words = !prompt.rewrite_triggers.is_empty();
            prompt.prompt.clone()
        }
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return None;
        }
    };

    if prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return None;
    }

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if provider.id == ANTHROPIC_PROVIDER_ID {
        return rewrite_with_anthropic(
            &provider,
            api_key,
            settings.anthropic_key_file.as_ref(),
            &model,
            &prompt,
            transcription,
        )
        .await;
    }

    // Ask these providers to skip reasoning/thinking — post-processing rarely
    // benefits from it and it adds seconds of latency. llm_client picks the
    // field the endpoint understands and retries without it if rejected.
    let disable_reasoning = matches!(provider.id.as_str(), "custom" | "openrouter");

    if provider.supports_structured_output {
        debug!("Using structured outputs for provider '{}'", provider.id);

        let system_prompt = build_system_prompt(&prompt);
        let user_content = transcription.to_string();

        // Handle Apple Intelligence separately since it uses native Swift APIs
        if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                if !apple_intelligence::check_apple_intelligence_availability() {
                    debug!(
                        "Apple Intelligence selected but not currently available on this device"
                    );
                    return None;
                }

                let token_limit = model.trim().parse::<i32>().unwrap_or(0);
                return match apple_intelligence::process_text_with_system_prompt(
                    &system_prompt,
                    &user_content,
                    token_limit,
                ) {
                    Ok(result) => {
                        if result.trim().is_empty() {
                            debug!("Apple Intelligence returned an empty response");
                            None
                        } else {
                            let result = strip_invisible_chars(&result);
                            debug!(
                                "Apple Intelligence post-processing succeeded. Output length: {} chars",
                                result.len()
                            );
                            Some(result)
                        }
                    }
                    Err(err) => {
                        error!("Apple Intelligence post-processing failed: {}", err);
                        None
                    }
                };
            }

            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                debug!("Apple Intelligence provider selected on unsupported platform");
                return None;
            }
        }

        // Define JSON schema for transcription output
        let json_schema = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });

        match crate::llm_client::send_chat_completion_with_schema(
            &provider,
            api_key.clone(),
            &model,
            user_content,
            Some(system_prompt),
            Some(json_schema),
            disable_reasoning,
        )
        .await
        {
            Ok(Some(content)) => {
                // Parse the JSON response to extract the transcription field
                let content = strip_think_block(&content);
                match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(json) => {
                        if let Some(transcription_value) =
                            json.get(TRANSCRIPTION_FIELD).and_then(|t| t.as_str())
                        {
                            let result = strip_invisible_chars(transcription_value);
                            debug!(
                                "Structured output post-processing succeeded for provider '{}'. Output length: {} chars",
                                provider.id,
                                result.len()
                            );
                            return Some(result);
                        } else {
                            error!("Structured output response missing 'transcription' field");
                            return Some(strip_invisible_chars(content));
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse structured output JSON: {}. Returning raw content.",
                            e
                        );
                        return Some(strip_invisible_chars(content));
                    }
                }
            }
            Ok(None) => {
                error!("LLM API response has no content");
                return None;
            }
            Err(e) => {
                warn!(
                    "Structured output failed for provider '{}': {}. Falling back to legacy mode.",
                    provider.id, e
                );
                // Fall through to legacy mode below
            }
        }
    }

    // Legacy mode: Replace ${output} variable in the prompt with the actual text
    let processed_prompt = prompt.replace("${output}", transcription);
    debug!("Processed prompt length: {} chars", processed_prompt.len());

    match crate::llm_client::send_chat_completion(
        &provider,
        api_key,
        &model,
        processed_prompt,
        disable_reasoning,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(strip_think_block(&content));
            if only_fixes_words && cleanup_added_commentary(transcription, &content) {
                warn!(
                    "Cleanup output is {} chars for a {} char transcript; the model added commentary. Using the transcript.",
                    content.len(),
                    transcription.len()
                );
                return None;
            }
            debug!(
                "LLM post-processing succeeded for provider '{}'. Output length: {} chars",
                provider.id,
                content.len()
            );
            Some(content)
        }
        Ok(None) => {
            error!("LLM API response has no content");
            None
        }
        Err(e) => {
            error!(
                "LLM post-processing failed for provider '{}': {}. Falling back to original transcription.",
                provider.id,
                e
            );
            None
        }
    }
}

/// Which pipeline is asking for post-processing. Only the live dictation may
/// consume the routing bound to the recording in flight — a history retry runs
/// on the persisted settings, so it can never steal another dictation's
/// `--prompt-id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverrideScope {
    LiveDictation,
    HistoryRetry,
}

fn consumes_bound_routing(scope: OverrideScope, post_process: bool) -> bool {
    post_process && matches!(scope, OverrideScope::LiveDictation)
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    /// Set when the effective prompt asked to be reviewed before pasting; the
    /// value is the label shown in the preview window. Resolved here so it
    /// reflects the same (possibly CLI-overridden) prompt the text ran through.
    pub preview_label: Option<String>,
    /// `final_text` is the bare transcript because post-processing failed.
    pub post_process_failed: bool,
}

/// If the result should open the editable preview window instead of being
/// auto-pasted, returns the label to show there (the prompt's name). Driven by
/// the prompt's explicit `preview_before_paste` setting, so any post-process
/// prompt can opt in from the settings UI or via `--prompt-id` routing.
fn preview_prompt_name(settings: &AppSettings, post_process: bool) -> Option<String> {
    if !post_process {
        return None;
    }
    let id = settings.post_process_selected_prompt_id.as_deref()?;
    settings
        .post_process_prompts
        .iter()
        .find(|p| p.id == id && p.preview_before_paste)
        .map(|p| p.name.clone())
}

pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    transcription: &str,
    post_process: bool,
    scope: OverrideScope,
    vocabulary: &crate::vocabulary::VocabularySnapshot,
) -> ProcessedTranscription {
    let mut settings = get_settings(app);
    // Runtime-only routing bound to this recording by the CLI invocation that
    // started it. Applied to this local copy only — never written to the store.
    if consumes_bound_routing(scope, post_process) {
        if let Some(route) = app
            .try_state::<crate::settings::PostProcessOverrides>()
            .and_then(|s| s.take_bound())
        {
            debug!("Applying routing bound to this recording: {:?}", route);
            if let Some(prompt_id) = &route.prompt_id {
                crate::dictation_timing::note("prompt", prompt_id);
            }
            crate::settings::apply_post_process_override(&mut settings, &route);
        }
    }
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_failed = false;

    if post_process {
        if let (Some(provider), Some(prompt_id)) = (
            settings.active_post_process_provider().cloned(),
            settings.post_process_selected_prompt_id.clone(),
        ) {
            if let Some(prompt) = settings
                .post_process_prompts
                .iter_mut()
                .find(|p| p.id == prompt_id)
            {
                prompt.prompt =
                    vocabulary.fill_prompt(&prompt.prompt, &provider.id, &provider.base_url);
            }
        }
        let triggers = settings
            .post_process_selected_prompt_id
            .as_ref()
            .and_then(|id| settings.post_process_prompts.iter().find(|p| &p.id == id))
            .map(|p| p.rewrite_triggers.as_slice())
            .unwrap_or_default();
        // A history retry is an explicit request for the model: never skipped.
        if scope == OverrideScope::LiveDictation && !rewrite_needed(&final_text, triggers) {
            debug!("Nothing in the transcript for the prompt to fix; using it as it is");
            crate::dictation_timing::note("rewrite", "not_needed");
        } else {
            // A reply that's blank once cleaned is no better than none.
            let outcome = match tokio::time::timeout(
                POST_PROCESS_TIMEOUT,
                post_process_transcription(&settings, &final_text),
            )
            .await
            {
                Ok(Some(text)) => non_blank_post_processed_text(text),
                Ok(None) => None,
                Err(_) => {
                    warn!(
                        "Post-processing timed out after {:?}; pasting the original transcription",
                        POST_PROCESS_TIMEOUT
                    );
                    crate::dictation_timing::note("rewrite", "timed_out");
                    post_process_failed = true;
                    None
                }
            };
            if let Some(processed_text) = outcome {
                post_processed_text = Some(processed_text.clone());
                final_text = processed_text;

                if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                    if let Some(prompt) = settings
                        .post_process_prompts
                        .iter()
                        .find(|prompt| &prompt.id == prompt_id)
                    {
                        post_process_prompt = Some(prompt.prompt.clone());
                    }
                }
            }
        }
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        preview_label: preview_prompt_name(&settings, post_process),
        post_process_failed,
    }
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        crate::dictation_timing::begin();
        crate::dictation_timing::note("mode", binding_id);
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // Load model in the background
        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        // Load ASR model and VAD model in parallel
        let kickoff_started = Instant::now();
        // An empty selection has nothing to load; the check below says so.
        let selected_model = get_settings(app).selected_model;
        let load_started = !selected_model.is_empty() && tm.initiate_model_load(true);
        let rm_clone = Arc::clone(&rm);
        std::thread::spawn(move || {
            if let Err(e) = rm_clone.preload_vad() {
                debug!("VAD pre-load failed: {}", e);
            }
        });
        let kickoff_elapsed = kickoff_started.elapsed();

        // Don't open the mic if nothing can transcribe the recording. A load
        // started above reports its own failure; one already running doesn't.
        if !tm.is_model_loaded() {
            if selected_model.is_empty() {
                warn!("Not starting recording: no model is selected");
                tm.raise_no_model_selected();
                return;
            }
            if let Err(e) = app
                .state::<Arc<ModelManager>>()
                .get_model_path(&selected_model)
            {
                warn!("Not starting recording: no model can transcribe it ({})", e);
                if !load_started {
                    tm.raise_model_load_failed(&selected_model, &e);
                }
                return;
            }
        }

        let binding_id = binding_id.to_string();
        RECORDING_SESSION.fetch_add(1, Ordering::SeqCst);
        let tray_started = Instant::now();
        set_tray_state(app, TrayIconState::Recording);
        let tray_elapsed = tray_started.elapsed();

        // Get the microphone mode to determine audio feedback timing
        let plan_started = Instant::now();
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;
        let vocabulary = tm.begin_recording_vocabulary(&settings);

        let selected_model_info = app
            .state::<Arc<ModelManager>>()
            .get_model_info(&settings.selected_model);

        // Use the app-facing model capability as the single pre-recording source
        // for live streaming decisions. Unknown support is represented as false
        // until the model registry is updated by discovery or runtime load.
        let model_supports_streaming = selected_model_info
            .as_ref()
            .map(|m| m.supports_streaming)
            .unwrap_or(false);
        let vad_policy = if !settings.vad_enabled {
            VadPolicy::Disabled
        } else if model_supports_streaming {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        // Before the model loads, whether it keeps its accuracy on long audio
        // is unknown, so assume not: the worker decides again with the loaded
        // model, and a wrong guess costs only an idle worker.
        let expected_model = ModelTraits {
            streaming: model_supports_streaming,
            long_form: false,
        };
        if live_decode(expected_model, settings.long_form_chunking) != LiveDecode::None {
            tm.start_stream();
        }
        let plan_elapsed = plan_started.elapsed();

        // Sizing the overlay follows the same advertised capability. A model that
        // doesn't stream (or whose capability is not known yet) gets the compact
        // pill instead of an oversized transparent live window.
        let overlay_started = Instant::now();
        // Live draft subtitles (experimental, macOS) reuse the Live panel, so a
        // non-streaming model still gets one when subtitles are available.
        let mut live_text = live_text_source(
            settings.overlay_style,
            model_supports_streaming,
            crate::live_transcription::is_enabled(app),
        );
        // Start the draft-subtitle session before committing to the Live panel.
        // A session that cannot start must fall back to the compact pill rather
        // than leave an empty Live card on screen for the whole dictation, and
        // starting it ahead of capture gives the recogniser its setup time
        // before the first words arrive.
        if live_text == LiveTextSource::DraftSubtitles
            && !crate::live_transcription::start_session(app)
        {
            debug!("Live draft subtitles unavailable for this recording; using the compact pill");
            live_text = LiveTextSource::None;
        }
        match settings.overlay_style {
            OverlayStyle::Live if live_text != LiveTextSource::None => {
                utils::show_streaming_overlay(app)
            }
            OverlayStyle::Live | OverlayStyle::Minimal => show_recording_overlay(app),
            OverlayStyle::None => {} // show_overlay_state no-ops on None anyway
        }
        // Everything above runs before capture can begin, so each span here is
        // added keypress->capture latency.
        debug!(
            "start-path pre-recording steps: model_kickoff={:?} tray={:?} settings+stream_plan={:?} overlay={:?}",
            kickoff_elapsed,
            tray_elapsed,
            plan_elapsed,
            overlay_started.elapsed()
        );
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<anyhow::Error> = None;
        let recording_start_time = Instant::now();
        RECORDING_INPUT.store(INPUT_UNKNOWN, Ordering::Release);
        match rm.try_start_recording(&binding_id, vad_policy) {
            Ok(readiness) => {
                crate::dictation_timing::mark("mic_open");
                // Only once the microphone is opening, so the warm-up can never
                // sit ahead of capture.
                if self.post_process {
                    warm_up_post_processing(app, &vocabulary);
                }
                debug!(
                    "Recording request accepted in {:?}; waiting for first microphone samples",
                    recording_start_time.elapsed()
                );
                let app_clone = app.clone();
                let rm_clone = Arc::clone(&rm);
                std::thread::spawn(move || {
                    // Longer than the recorder's all-zero fallback, so a slow
                    // but live headset is never mistaken for a dead stream.
                    const STALL_TIMEOUT: Duration = Duration::from_millis(2500);
                    const MAX_STALL_RESTARTS: u32 = 2;
                    let mut readiness = readiness;
                    let mut restarts = 0;
                    let live = loop {
                        match readiness.wait_timeout(STALL_TIMEOUT) {
                            ReadinessWait::Ready { live } => break live,
                            ReadinessWait::Cancelled => {
                                debug!("Microphone readiness wait ended without receiving samples");
                                return;
                            }
                            ReadinessWait::TimedOut if restarts < MAX_STALL_RESTARTS => {
                                restarts += 1;
                                match rm_clone
                                    .restart_stalled_capture(readiness.generation(), vad_policy)
                                {
                                    Some(next) => readiness = next,
                                    None => return,
                                }
                            }
                            // Out of restarts: keep waiting rather than giving up
                            // on a recording the user may still be making.
                            ReadinessWait::TimedOut => {
                                match readiness.wait_timeout(Duration::from_secs(3600)) {
                                    ReadinessWait::Ready { live } => break live,
                                    _ => return,
                                }
                            }
                        }
                    };
                    let generation = readiness.generation();

                    // Development-only preview hook for evaluating the brief
                    // arming animation on hardware that normally starts too fast
                    // to make it visible.
                    #[cfg(debug_assertions)]
                    if let Ok(delay_ms) = std::env::var("HANDY_DEBUG_MIC_READY_DELAY_MS")
                        .unwrap_or_default()
                        .parse::<u64>()
                    {
                        let delay_ms = delay_ms.min(10_000);
                        if delay_ms > 0 {
                            debug!("Delaying microphone-ready cue by {delay_ms}ms for UI preview");
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }

                    if !rm_clone.is_recording_readiness_current(generation) {
                        debug!("Microphone became ready for an inactive recording");
                        return;
                    }

                    if live {
                        crate::dictation_timing::mark("capture_live");
                        debug!("Microphone is receiving samples; recording is ready");
                    } else {
                        crate::dictation_timing::mark("capture_silent");
                        debug!("Microphone stream is open but silent; recording is marked ready");
                    }
                    RECORDING_INPUT.store(
                        if live { INPUT_LIVE } else { INPUT_SILENT },
                        Ordering::Release,
                    );
                    utils::emit_recording_ready(&app_clone, live);

                    // The start chime is a readiness cue, so it must follow the
                    // first real input callback rather than Stream::play() or a
                    // fixed delay. The helper returns immediately when feedback
                    // is disabled; mute still follows the same readiness point.
                    if rm_clone.is_recording_readiness_current(generation) {
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                    }
                    if rm_clone.is_recording_readiness_current(generation) {
                        rm_clone.apply_mute();
                    }

                    // Only zeros so far. The recorder keeps the channel open and
                    // reports once more if real input arrives (a headset that
                    // took longer than the fallback to switch profile), so the
                    // overlay can stop saying there is no sound. The wait ends
                    // when the recording stops and the sender is dropped.
                    if !live {
                        if let ReadinessWait::Ready { live: true } =
                            readiness.wait_timeout(Duration::from_secs(3600))
                        {
                            if rm_clone.is_recording_readiness_current(generation) {
                                crate::dictation_timing::mark("capture_live");
                                debug!("Microphone input became live after a silent start");
                                RECORDING_INPUT.store(INPUT_LIVE, Ordering::Release);
                                utils::emit_recording_ready(&app_clone, true);
                            }
                        }
                    }
                });
            }
            Err(e) => {
                debug!("Failed to start recording: {}", e);
                recording_error = Some(e);
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
            // Keep the Mac awake until this dictation is pasted or cancelled.
            crate::idle_sleep::hold_for_recording();
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            crate::dictation_timing::finish("start_failed");
            tm.cancel_stream();
            // No audio will ever reach the draft session started above.
            crate::live_transcription::stop_session();
            set_tray_state(app, TrayIconState::Idle);
            if let Some(err) = recording_error {
                let code = recording_notice_code(&err);
                let problem = match code {
                    NoticeCode::MicPermissionDenied => utils::OverlayProblem::MicrophoneDenied,
                    NoticeCode::NoMicrophone => utils::OverlayProblem::NoMicrophone,
                    _ => utils::OverlayProblem::RecordingFailed,
                };
                // The notch says it; the notice keeps the detail for the
                // main window without opening a second overlay.
                utils::finish_overlay_with_problem(app, problem);
                notices::raise_without_overlay(
                    app,
                    Notice::new(code, NoticeSource::Dictation).with_detail(format!("{err:#}")),
                );
            } else {
                utils::hide_recording_overlay(app);
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        crate::dictation_timing::stop_requested();
        // Prevent a slow microphone from emitting a ready event or start chime
        // after the user has already requested stop.
        app.state::<Arc<AudioRecordingManager>>()
            .invalidate_recording_readiness();

        // The cancel shortcut stays registered while the dictation is
        // transcribed and rewritten (see `CancelWindow`), so Escape still drops
        // it after the key is released.
        let cancel_window = CancelWindow::open(app);
        let sleep_hold = crate::idle_sleep::take_recording_hold();

        let stop_time = Instant::now();
        debug!("TranscribeAction::stop called for binding: {}", binding_id);

        let ah = app.clone();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());

        set_tray_state(app, TrayIconState::Transcribing);
        // Stop should give immediate visual feedback. Live streaming can keep
        // the larger panel, but it still switches from listening to a working
        // spinner while the stream finalizes. Non-streaming paths use the
        // compact transcribing pill (None no-ops in show_*).
        let style = get_settings(app).overlay_style;
        // Capture this before finalizing the stream so every later working state
        // targets the same overlay that was shown for this transcription.
        let use_streaming_overlay = should_use_streaming_overlay(style, tm.is_streaming());
        if use_streaming_overlay {
            tm.emit_stream_working(StreamWorkKind::Transcribing);
        } else {
            show_transcribing_overlay(app);
        }

        // Unmute, then play the stop sound (in that order, so the sound is
        // audible), off this thread: restoring the system mute runs an
        // AppleScript on macOS (about 100 ms), and nothing in the transcription
        // below waits on it. The mute lock keeps a later apply/restore ordered.
        let rm_for_unmute = Arc::clone(&rm);
        let app_for_sound = app.clone();
        std::thread::spawn(move || {
            rm_for_unmute.remove_mute();
            play_feedback_sound(&app_for_sound, SoundType::Stop);
        });

        let binding_id = binding_id.to_string(); // Clone binding_id for the async task
        let post_process = self.post_process;
        let cancel_generation = rm.cancel_generation();
        let vocabulary = tm.take_recording_vocabulary();

        tauri::async_runtime::spawn(async move {
            let mut finish_guard = FinishGuard::new(ah.clone());
            // Declared after the finish guard, so it closes before the
            // coordinator learns the pipeline is free for the next dictation.
            let _rewrite_window = post_process.then(RewriteWindow::open);
            // Rebound here, after the finish guard, for the same reason: as
            // captures they would drop only after it, when the next recording
            // may already own the cancel shortcut and its own sleep hold.
            let mut cancel_window = cancel_window;
            let _sleep_hold = sleep_hold;
            let warm_up = WARM_UP_SENT.load(Ordering::Acquire);
            debug!(
                "Starting async transcription task for binding: {}",
                binding_id
            );

            let stop_recording_time = Instant::now();
            if let Some(samples) = rm.stop_recording(&binding_id, cancel_generation) {
                crate::dictation_timing::mark("samples");
                crate::dictation_timing::note(
                    "audio_s",
                    format!("{:.2}", samples.len() as f32 / 16_000.0),
                );
                // Read now: by the time transcribing ends, another take may
                // have replaced it.
                let input_silent = rm.last_input_silent();
                debug!(
                    "Recording stopped and samples retrieved in {:?}, sample count: {}",
                    stop_recording_time.elapsed(),
                    samples.len()
                );

                if rm.was_cancelled_since(cancel_generation) {
                    debug!("Transcription operation cancelled after recording stop");
                    tm.cancel_stream();
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                    return;
                }

                if samples.is_empty() {
                    debug!("Recording produced no audio samples; skipping persistence");
                    // Tear down any streaming worker so its channel doesn't leak
                    // and block the next start_stream.
                    tm.cancel_stream();
                    // A recording that was reported ready but never delivered a
                    // single non-zero sample is a dead input, not a quiet user:
                    // say so instead of closing as if nothing had happened.
                    let input_silent =
                        input_silent || RECORDING_INPUT.load(Ordering::Acquire) == INPUT_SILENT;
                    finish_without_text(&ah, input_silent, 0, stop_time);
                } else {
                    // Save WAV concurrently with transcription
                    let sample_count = samples.len();
                    let file_name = format!("handy-{}.wav", chrono::Utc::now().timestamp());
                    let wav_path = hm.recordings_dir().join(&file_name);
                    let wav_path_for_verify = wav_path.clone();
                    let samples_for_wav = samples.clone();
                    let wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
                    });

                    // Transcribe concurrently with WAV save: the live decode's
                    // result when it has one (all audio was already fed to it),
                    // otherwise a batch run of the samples. A cancel is surfaced
                    // as an error, so it never starts a batch run.
                    let transcription_time = Instant::now();
                    let transcription_result = tm.transcribe_recording(samples, &vocabulary);

                    // Await WAV save and verify
                    let wav_saved = match wav_handle.await {
                        Ok(Ok(())) => {
                            match crate::audio_toolkit::verify_wav_file(
                                &wav_path_for_verify,
                                sample_count,
                            ) {
                                Ok(()) => true,
                                Err(e) => {
                                    error!("WAV verification failed: {}", e);
                                    false
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save WAV file: {}", e);
                            false
                        }
                        Err(e) => {
                            error!("WAV save task panicked: {}", e);
                            false
                        }
                    };

                    if rm.was_cancelled_since(cancel_generation) {
                        debug!("Transcription operation cancelled before output handling");
                        discard_cancelled_wav(&wav_path_for_verify, wav_saved);
                        utils::hide_recording_overlay(&ah);
                        set_tray_state(&ah, TrayIconState::Idle);
                        return;
                    }

                    match transcription_result {
                        Ok(Transcription {
                            text: transcription,
                            language,
                        }) => {
                            crate::dictation_timing::mark("asr");
                            crate::dictation_timing::note(
                                "asr_words",
                                transcription.split_whitespace().count(),
                            );
                            if let Some(draft) = crate::live_transcription::take_preview() {
                                crate::dictation_timing::note("preview_updates", draft.updates);
                                crate::dictation_timing::note(
                                    "preview_tail_rewrites",
                                    draft.tail_rewrites,
                                );
                                crate::dictation_timing::note(
                                    "preview_words",
                                    draft.text().split_whitespace().count(),
                                );
                                if let Some(agreement) = draft.agreement_with(&transcription) {
                                    crate::dictation_timing::note(
                                        "preview_agreement",
                                        format!("{agreement:.2}"),
                                    );
                                }
                                crate::dictation_timing::note("preview_curve", draft.curve());
                            }
                            debug!(
                                "Transcription completed in {:?}: '{}'",
                                transcription_time.elapsed(),
                                utils::redact_text(&transcription)
                            );

                            if post_process {
                                if use_streaming_overlay {
                                    tm.emit_stream_working(StreamWorkKind::Polishing);
                                } else {
                                    show_processing_overlay(&ah);
                                }
                            }
                            // Read before the rewrite consumes the routing: a
                            // prompt reviewed before pasting still is when its
                            // server was too cold to wait for.
                            let preview_if_given_up = post_process
                                .then(|| {
                                    preview_prompt_name(&settings_with_bound_routing(&ah), true)
                                })
                                .flatten();
                            // Asked for before the rewrite began (while the
                            // audio was being transcribed): do not start it.
                            let outcome = if rewrite_skipped() {
                                None
                            } else {
                                complete_unless_cancelled(
                                    process_transcription_output(
                                        &ah,
                                        &transcription,
                                        post_process,
                                        OverrideScope::LiveDictation,
                                        &vocabulary,
                                    ),
                                    || {
                                        if rm.was_cancelled_since(cancel_generation)
                                            || rewrite_skipped()
                                        {
                                            return true;
                                        }
                                        server_still_cold(
                                            stop_recording_time.elapsed(),
                                            warm_up,
                                            WARM_UP_ANSWERED.load(Ordering::Acquire),
                                        ) && give_up_rewrite_if_pending()
                                    },
                                )
                                .await
                            };
                            let rewrite_skipped = outcome.is_none() && rewrite_skipped();
                            let processed = match outcome {
                                Some(processed) => processed,
                                None if rewrite_skipped
                                    && !rm.was_cancelled_since(cancel_generation) =>
                                {
                                    // The user asked for the transcript as it
                                    // is, or the server was too cold to wait
                                    // for. The abandoned rewrite may not have
                                    // consumed its routing yet.
                                    let given_up = rewrite_given_up();
                                    if given_up {
                                        info!(
                                            "Post-processing server had not answered its warm-up {:?} after stop; using the transcript as it is",
                                            COLD_SERVER_WAIT
                                        );
                                        crate::dictation_timing::note("rewrite", "cold_server");
                                    } else {
                                        debug!(
                                            "Rewrite skipped on request; using the transcript as it is"
                                        );
                                        crate::dictation_timing::note("rewrite", "skipped");
                                    }
                                    if let Some(overrides) =
                                        ah.try_state::<crate::settings::PostProcessOverrides>()
                                    {
                                        overrides.clear();
                                    }
                                    let mut processed = process_transcription_output(
                                        &ah,
                                        &transcription,
                                        false,
                                        OverrideScope::LiveDictation,
                                        &vocabulary,
                                    )
                                    .await;
                                    if given_up {
                                        processed.preview_label = preview_if_given_up;
                                    }
                                    processed
                                }
                                None => {
                                    crate::dictation_timing::finish("cancelled");
                                    debug!(
                                        "Transcription operation cancelled during output handling"
                                    );
                                    discard_cancelled_wav(&wav_path_for_verify, wav_saved);
                                    utils::hide_recording_overlay(&ah);
                                    set_tray_state(&ah, TrayIconState::Idle);
                                    return;
                                }
                            };

                            if rm.was_cancelled_since(cancel_generation) {
                                debug!("Transcription operation cancelled before paste");
                                discard_cancelled_wav(&wav_path_for_verify, wav_saved);
                                utils::hide_recording_overlay(&ah);
                                set_tray_state(&ah, TrayIconState::Idle);
                                return;
                            }
                            // The text is about to be delivered: from here on
                            // Escape belongs to the app the user is in again.
                            cancel_window.close();

                            if post_process && !rewrite_skipped {
                                crate::dictation_timing::mark("cleanup");
                            }
                            crate::dictation_timing::note(
                                "final_words",
                                processed.final_text.split_whitespace().count(),
                            );

                            // Keep the raw transcript for the preview before
                            // `transcription` is moved into the history entry.
                            let raw_transcript = transcription.clone();

                            // Save to history if WAV was saved. Only a save that
                            // succeeded counts as "in History": otherwise the text
                            // is kept in memory, so "Copy Last Transcript" can
                            // still hand back this dictation and never an older one.
                            let mut saved_to_history = false;
                            if wav_saved {
                                match hm.save_entry(
                                    file_name,
                                    transcription,
                                    post_process,
                                    processed.post_processed_text.clone(),
                                    processed.post_process_prompt.clone(),
                                    language,
                                ) {
                                    Ok(_) => saved_to_history = true,
                                    Err(err) => error!("Failed to save history entry: {}", err),
                                }
                            }
                            utils::remember_last_transcript(
                                &processed.final_text,
                                saved_to_history,
                            );

                            // The user's hook only changes what gets pasted;
                            // history above keeps the text as produced.
                            let Some(final_text) = complete_unless_cancelled(
                                crate::transcription_hook::apply(&ah, processed.final_text),
                                || rm.was_cancelled_since(cancel_generation),
                            )
                            .await
                            else {
                                debug!("Transcription operation cancelled during hook");
                                utils::hide_recording_overlay(&ah);
                                set_tray_state(&ah, TrayIconState::Idle);
                                return;
                            };

                            if final_text.is_empty() {
                                finish_without_text(&ah, input_silent, sample_count, stop_time);
                            } else if let Some(mode_label) = processed.preview_label.clone() {
                                // Preview-first: hand the text to the editable
                                // preview window instead of auto-pasting.
                                utils::hide_recording_overlay(&ah);
                                set_tray_state(&ah, TrayIconState::Idle);
                                let shown = crate::preview_panel::show_preview(
                                    &ah,
                                    final_text.clone(),
                                    raw_transcript,
                                    mode_label,
                                );
                                if shown {
                                    crate::dictation_timing::finish("preview");
                                    // Keep the coordinator in `Processing` until
                                    // the user resolves the preview; the
                                    // preview commands notify it finished.
                                    finish_guard.disarm();
                                } else {
                                    // Preview couldn't be shown. The text is not
                                    // dropped: it is kept for "Copy Last
                                    // Transcript" above. It only goes to the
                                    // clipboard when the user's setting leaves
                                    // transcripts there, and the notch names
                                    // whichever way back was confirmed. The guard
                                    // stays armed, so the pipeline returns to idle.
                                    if get_settings(&ah).clipboard_handling
                                        == ClipboardHandling::CopyToClipboard
                                    {
                                        if let Err(e) =
                                            ah.clipboard().write_text(final_text.clone())
                                        {
                                            error!(
                                                "Failed to copy preview fallback text to clipboard: {}",
                                                e
                                            );
                                        }
                                    }
                                    notices::raise_without_overlay(
                                        &ah,
                                        Notice::new(
                                            NoticeCode::PasteFailed,
                                            NoticeSource::Dictation,
                                        ),
                                    );
                                    utils::finish_overlay_with_problem(
                                        &ah,
                                        utils::paste_failure_problem(&ah, &final_text),
                                    );
                                    emit_transcription_complete(
                                        &ah,
                                        TranscriptionOutcome::Failed,
                                        sample_count,
                                        stop_time,
                                    );
                                }
                            } else {
                                let ah_clone = ah.clone();
                                let paste_time = Instant::now();
                                let post_process_failed = processed.post_process_failed;
                                let rm_for_paste = Arc::clone(&rm);
                                crate::dictation_timing::pasting();
                                // Taken before the paste thread exists, and so
                                // before the next session can start.
                                let session = RECORDING_SESSION.load(Ordering::SeqCst);
                                // Off the main thread: paste sleeps between steps, and a
                                // paste into Handy's own windows needs the main thread free.
                                std::thread::Builder::new()
                                    .name("paste".into())
                                    .spawn(move || {
                                        if rm_for_paste.was_cancelled_since(cancel_generation) {
                                            crate::dictation_timing::paste_finish("cancelled");
                                            debug!(
                                                "Transcription operation cancelled before paste"
                                            );
                                            utils::hide_recording_overlay(&ah_clone);
                                            set_tray_state(&ah_clone, TrayIconState::Idle);
                                            return;
                                        }

                                        // A new session may have taken over the
                                        // UI while this paste ran.
                                        let owns_ui =
                                            || RECORDING_SESSION.load(Ordering::SeqCst) == session;
                                        let (outcome, notice) = match utils::paste(
                                            final_text.clone(),
                                            ah_clone.clone(),
                                        ) {
                                            Ok(utils::PasteOutcome::Pasted) => {
                                                crate::dictation_timing::paste_mark("paste_done");
                                                crate::dictation_timing::paste_finish("pasted");
                                                debug!(
                                                    "Text pasted successfully in {:?}",
                                                    paste_time.elapsed()
                                                );
                                                // Leave a newer session's notice alone.
                                                if owns_ui() {
                                                    notices::clear(
                                                        &ah_clone,
                                                        NoticeSource::Dictation,
                                                    );
                                                }
                                                let notice = post_process_failed.then(|| {
                                                    Notice::new(
                                                        NoticeCode::PostProcessFailed,
                                                        NoticeSource::Dictation,
                                                    )
                                                });
                                                (TranscriptionOutcome::Typed, notice)
                                            }
                                            Ok(utils::PasteOutcome::Blocked) => {
                                                crate::dictation_timing::paste_finish(
                                                    "paste_blocked",
                                                );
                                                (
                                                    TranscriptionOutcome::Failed,
                                                    Some(Notice::new(
                                                        NoticeCode::PasteBlockedElevated,
                                                        NoticeSource::Dictation,
                                                    )),
                                                )
                                            }
                                            Err(e) => {
                                                crate::dictation_timing::paste_finish(
                                                    "paste_failed",
                                                );
                                                error!("Failed to paste transcription: {}", e);
                                                (
                                                    TranscriptionOutcome::Failed,
                                                    Some(Notice::new(
                                                        NoticeCode::PasteFailed,
                                                        NoticeSource::Dictation,
                                                    )),
                                                )
                                            }
                                        };
                                        // The notch says what failed in one
                                        // sentence; the notice keeps it for the
                                        // tray and the main window.
                                        if let Some(notice) = notice {
                                            notices::raise_without_overlay(&ah_clone, notice);
                                        }
                                        if owns_ui() {
                                            if outcome == TranscriptionOutcome::Failed {
                                                utils::finish_overlay_with_problem(
                                                    &ah_clone,
                                                    utils::paste_failure_problem(
                                                        &ah_clone,
                                                        &final_text,
                                                    ),
                                                );
                                            } else {
                                                utils::hide_recording_overlay(&ah_clone);
                                            }
                                            set_tray_state(&ah_clone, TrayIconState::Idle);
                                        }
                                        emit_transcription_complete(
                                            &ah_clone,
                                            outcome,
                                            sample_count,
                                            stop_time,
                                        );
                                    })
                                    .map(|_| ())
                                    .unwrap_or_else(|e| {
                                        crate::dictation_timing::paste_finish("paste_failed");
                                        error!("Failed to start the paste thread: {:?}", e);
                                        utils::hide_recording_overlay(&ah);
                                        set_tray_state(&ah, TrayIconState::Idle);
                                        emit_transcription_complete(
                                            &ah,
                                            TranscriptionOutcome::Failed,
                                            sample_count,
                                            stop_time,
                                        );
                                    });
                            }
                        }
                        Err(err) => {
                            if rm.was_cancelled_since(cancel_generation) {
                                debug!(
                                    "Transcription operation cancelled after transcription error"
                                );
                                discard_cancelled_wav(&wav_path_for_verify, wav_saved);
                                utils::hide_recording_overlay(&ah);
                                set_tray_state(&ah, TrayIconState::Idle);
                                return;
                            }

                            error!("Transcription failed: {}", err);
                            notices::raise_without_overlay(
                                &ah,
                                Notice::new(
                                    NoticeCode::TranscriptionFailed,
                                    NoticeSource::Dictation,
                                )
                                .with_detail(err.to_string()),
                            );
                            // Save entry with empty text so user can retry. The
                            // notch only says the recording is in History when
                            // that save went through.
                            let mut recording_kept = false;
                            if wav_saved {
                                match hm.save_entry(
                                    file_name,
                                    String::new(),
                                    post_process,
                                    None,
                                    None,
                                    None,
                                ) {
                                    Ok(_) => recording_kept = true,
                                    Err(save_err) => {
                                        error!("Failed to save failed history entry: {}", save_err)
                                    }
                                }
                            }
                            utils::finish_overlay_with_problem(
                                &ah,
                                if recording_kept {
                                    utils::OverlayProblem::TranscriptionFailedKept
                                } else {
                                    utils::OverlayProblem::TranscriptionFailedLost
                                },
                            );
                            set_tray_state(&ah, TrayIconState::Idle);
                            emit_transcription_complete(
                                &ah,
                                TranscriptionOutcome::Failed,
                                sample_count,
                                stop_time,
                            );
                        }
                    }
                }
            } else {
                debug!("No samples retrieved from recording stop");
                // Tear down any streaming worker so its channel doesn't leak.
                tm.cancel_stream();
                utils::hide_recording_overlay(&ah);
                set_tray_state(&ah, TrayIconState::Idle);
                if !rm.was_cancelled_since(cancel_generation) {
                    emit_transcription_complete(&ah, TranscriptionOutcome::Empty, 0, stop_time);
                }
            }
        });

        debug!(
            "TranscribeAction::stop completed in {:?}",
            stop_time.elapsed()
        );
    }
}

// Cancel Action
struct CancelAction;

impl ShortcutAction for CancelAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        utils::cancel_current_operation(app);
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for cancel
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    map.insert(
        "transcribe".to_string(),
        Arc::new(TranscribeAction {
            post_process: false,
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "transcribe_with_post_process".to_string(),
        Arc::new(TranscribeAction { post_process: true }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "cancel".to_string(),
        Arc::new(CancelAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});

#[cfg(test)]
mod tests {
    use super::{
        cleanup_added_commentary, complete_unless_cancelled, consumes_bound_routing,
        give_up_rewrite_if_pending, is_blank_transcription, is_local_endpoint, live_text_source,
        non_blank_post_processed_text, post_process_transcription, preview_prompt_name,
        rewrite_given_up, rewrite_needed, rewrite_skipped, server_still_cold,
        should_use_streaming_overlay, skip_rewrite_if_pending, strip_invisible_chars,
        strip_think_block, LiveTextSource, OverrideScope, RewriteWindow, COLD_SERVER_WAIT,
    };
    use crate::settings::{get_default_settings, AppSettings, OverlayStyle};
    use std::future;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// Settings that run unstructured post-processing against `base_url`.
    fn post_process_settings(base_url: &str) -> AppSettings {
        let mut settings = get_default_settings();
        let provider = settings
            .post_process_providers
            .iter_mut()
            .find(|provider| provider.id == settings.post_process_provider_id)
            .expect("the default provider exists");
        provider.base_url = base_url.to_string();
        provider.supports_structured_output = false;
        let provider_id = provider.id.clone();
        settings
            .post_process_models
            .insert(provider_id, "model".to_string());
        settings.post_process_selected_prompt_id =
            settings.post_process_prompts.first().map(|p| p.id.clone());
        settings
    }

    /// Answers one chat completion request with `body`, and returns its URL.
    fn serve_once(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://{address}")
    }

    fn run_post_process(settings: &AppSettings, transcription: &str) -> Option<String> {
        tauri::async_runtime::block_on(post_process_transcription(settings, transcription))
    }

    #[test]
    fn blank_speech_is_skipped_but_missing_setup_failed() {
        let settings = post_process_settings("http://127.0.0.1:1");
        assert_eq!(run_post_process(&settings, "  "), None);

        let mut settings = post_process_settings("http://127.0.0.1:1");
        settings.post_process_models.clear();
        assert_eq!(run_post_process(&settings, "hello"), None);
    }

    #[test]
    fn a_post_processing_reply_is_done() {
        let url = serve_once(r#"{"choices":[{"message":{"content":"polished"}}]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            Some("polished".to_string())
        );
    }

    #[test]
    fn a_post_processing_reply_with_no_content_failed() {
        let url = serve_once(r#"{"choices":[]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            None
        );
    }

    #[test]
    fn cleanup_output_with_appended_notes_is_rejected() {
        let transcript = "Bonjour, euh, je voulais dire que ça marche.";
        assert!(!cleanup_added_commentary(
            transcript,
            "Bonjour, je voulais dire que ça marche."
        ));
        let with_notes = format!(
            "{transcript}\n\nFixes applied:\n- Removed fillers and self-corrections.\n- Fixed stutters.\n\nNote: nothing else changed."
        );
        assert!(cleanup_added_commentary(transcript, &with_notes));
    }

    #[test]
    fn a_pending_rewrite_can_be_skipped_once_and_only_while_pending() {
        assert!(!skip_rewrite_if_pending(), "nothing is pending");
        {
            let _window = RewriteWindow::open();
            assert!(!rewrite_skipped());
            assert!(skip_rewrite_if_pending());
            assert!(rewrite_skipped());
            assert!(!skip_rewrite_if_pending(), "a second press is not used up");
        }
        assert!(!rewrite_skipped(), "the window closes with the pipeline");
        assert!(!skip_rewrite_if_pending());

        // Shares the one rewrite state, so it runs in this test, not alongside.
        assert!(!give_up_rewrite_if_pending(), "nothing is pending");
        {
            let _window = RewriteWindow::open();
            assert!(give_up_rewrite_if_pending());
            assert!(rewrite_skipped() && rewrite_given_up());
            assert!(!give_up_rewrite_if_pending(), "only once");
            assert!(
                skip_rewrite_if_pending(),
                "a press asking for the transcript is used up, not a new recording"
            );
            assert!(rewrite_given_up(), "and the reason is kept");
        }
        assert!(!rewrite_skipped() && !rewrite_given_up());
        assert!(!skip_rewrite_if_pending());
    }

    #[test]
    fn only_a_server_still_on_its_warm_up_is_given_up_on_and_only_after_the_wait() {
        let before = COLD_SERVER_WAIT - Duration::from_millis(1);
        assert!(!server_still_cold(before, 3, 2), "still within the wait");
        assert!(server_still_cold(COLD_SERVER_WAIT, 3, 2));
        assert!(!server_still_cold(COLD_SERVER_WAIT, 3, 3), "it answered");
        assert!(
            !server_still_cold(COLD_SERVER_WAIT, 3, 4),
            "a later warm-up answered"
        );
        assert!(
            !server_still_cold(Duration::from_secs(600), 0, 0),
            "no warm-up was sent, as for a remote endpoint"
        );
    }

    #[test]
    fn a_rewrite_is_needed_only_when_a_trigger_or_a_repeat_is_there() {
        let triggers: Vec<String> = [
            "du coup",
            "scratch that",
            "point",
            "point d'interrogation",
            "non",
            "like",
        ]
        .iter()
        .map(|t| t.to_string())
        .collect();
        assert!(
            rewrite_needed("Anything at all.", &[]),
            "no triggers: always runs"
        );
        assert!(!rewrite_needed(
            "Est-ce que tu peux regarder le PR sur Handy avant ce soir ?",
            &triggers
        ));
        assert!(rewrite_needed("Alors, Du Coup, j'ai testé.", &triggers));
        assert!(rewrite_needed("ok wait scratch that, send it", &triggers));
        assert!(rewrite_needed("C'est fini point.", &triggers));
        assert!(rewrite_needed("Tu viens point d’interrogation", &triggers));
        assert!(rewrite_needed("je je voulais dire", &triggers), "a stutter");
        assert!(
            !rewrite_needed("Likely anonyme, sous-pointé.", &triggers),
            "only whole words"
        );
        assert!(!rewrite_needed("", &triggers));
    }

    #[test]
    fn only_endpoints_on_this_machine_are_warmed_up() {
        assert!(is_local_endpoint("http://localhost:8080/v1"));
        assert!(is_local_endpoint("http://127.0.0.1:1234/v1"));
        assert!(is_local_endpoint("http://[::1]:11434/v1"));
        assert!(!is_local_endpoint("https://api.openai.com/v1"));
        assert!(!is_local_endpoint("http://192.168.1.20:8080/v1"));
        assert!(!is_local_endpoint("http://localhost.example.com/v1"));
        assert!(!is_local_endpoint("apple-intelligence://local"));
        assert!(!is_local_endpoint("not a url"));
    }

    #[test]
    fn blank_transcription_is_detected() {
        assert!(is_blank_transcription(""));
        assert!(is_blank_transcription("   "));
        assert!(is_blank_transcription("\t\n  \r\n"));
    }

    #[test]
    fn non_blank_transcription_is_kept() {
        assert!(!is_blank_transcription("hello"));
        assert!(!is_blank_transcription("  hello  "));
    }

    #[test]
    fn blank_post_processed_text_is_rejected() {
        for text in ["", "   ", "\t\n\r\n", "\u{00A0}\u{2003}"] {
            assert_eq!(non_blank_post_processed_text(text.to_string()), None);
        }
    }

    #[test]
    fn cleaned_empty_post_processed_text_is_rejected() {
        for text in [
            "\u{200B}\u{200C}\u{200D}\u{FEFF}",
            "<think>reasoning only</think>",
            "<think>reasoning only</think>\n\u{200B} ",
        ] {
            let text = strip_invisible_chars(strip_think_block(text));
            assert_eq!(non_blank_post_processed_text(text), None);
        }
    }

    #[test]
    fn non_blank_post_processed_text_is_preserved() {
        for text in ["Cleaned text.", "  정리된 문장입니다.\n", "0"] {
            assert_eq!(
                non_blank_post_processed_text(text.to_string()),
                Some(text.to_string())
            );
        }
    }

    #[test]
    fn completed_operation_returns_its_output() {
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::ready("done"),
            || false,
        ));

        assert_eq!(result, Some("done"));
    }

    #[test]
    fn pending_operation_stops_after_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<()>(),
            || cancelled.load(Ordering::Acquire),
        ));

        cancel_thread.join().unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
    }

    #[test]
    fn content_without_think_block_is_unchanged() {
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_think_block("Mentions <think> mid-sentence."),
            "Mentions <think> mid-sentence."
        );
        // Unclosed block: leave untouched rather than guess
        assert_eq!(
            strip_think_block("<think>never closed"),
            "<think>never closed"
        );
    }

    #[test]
    fn live_overlay_uses_streaming_states_only_for_streaming_models() {
        assert!(should_use_streaming_overlay(OverlayStyle::Live, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::Live, false));
        assert!(!should_use_streaming_overlay(OverlayStyle::Minimal, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::None, true));
    }

    /// Regression: draft subtitles used to be gated on
    /// `TranscriptionManager::is_streaming()`, read at recording start. But
    /// `start_stream()` clears that flag and its worker only raises it once the
    /// model has loaded and the stream began, so for a streaming model it still
    /// read `false` there and subtitles started as a second producer, racing
    /// the real stream for the Live panel's text. Arbitration is now a pure
    /// function of the planned capability, decided before any audio flows.
    #[test]
    fn streaming_model_never_also_starts_draft_subtitles() {
        assert_eq!(
            live_text_source(OverlayStyle::Live, true, true),
            LiveTextSource::NativeStream
        );
        assert_eq!(
            live_text_source(OverlayStyle::Live, true, false),
            LiveTextSource::NativeStream
        );
    }

    #[test]
    fn draft_subtitles_fill_in_only_when_the_model_cannot_stream() {
        assert_eq!(
            live_text_source(OverlayStyle::Live, false, true),
            LiveTextSource::DraftSubtitles
        );
        assert_eq!(
            live_text_source(OverlayStyle::Live, false, false),
            LiveTextSource::None
        );
    }

    /// Only the Live overlay shows live text. With any other style there is no
    /// producer, so the on-device recogniser never runs for an invisible card.
    #[test]
    fn no_live_text_producer_unless_the_live_overlay_is_showing() {
        for style in [OverlayStyle::Minimal, OverlayStyle::None] {
            assert_eq!(live_text_source(style, false, true), LiveTextSource::None);
            assert_eq!(live_text_source(style, true, true), LiveTextSource::None);
        }
    }

    /// Re-running post-processing on a stored history entry must never consume
    /// the routing bound to a dictation that is in flight.
    #[test]
    fn only_the_live_dictation_consumes_bound_routing() {
        assert!(consumes_bound_routing(OverrideScope::LiveDictation, true));
        assert!(!consumes_bound_routing(OverrideScope::HistoryRetry, true));
        assert!(!consumes_bound_routing(OverrideScope::LiveDictation, false));
        assert!(!consumes_bound_routing(OverrideScope::HistoryRetry, false));
    }

    fn settings_with_preview_prompt(preview: bool) -> AppSettings {
        let mut settings = crate::settings::get_default_settings();
        settings.post_process_prompts = vec![
            crate::settings::LLMPrompt {
                id: "structured".into(),
                name: "Structured output".into(),
                prompt: "p".into(),
                preview_before_paste: preview,
                rewrite_triggers: Vec::new(),
            },
            crate::settings::LLMPrompt {
                id: "cleanup".into(),
                name: "Cleanup".into(),
                prompt: "p".into(),
                preview_before_paste: false,
                rewrite_triggers: Vec::new(),
            },
        ];
        settings.post_process_selected_prompt_id = Some("structured".into());
        settings
    }

    #[test]
    fn preview_is_driven_by_the_prompts_own_flag_not_its_id() {
        let opted_in = settings_with_preview_prompt(true);
        assert_eq!(
            preview_prompt_name(&opted_in, true).as_deref(),
            Some("Structured output")
        );

        // Same prompt id, flag off: no preview.
        assert_eq!(
            preview_prompt_name(&settings_with_preview_prompt(false), true),
            None
        );
        // A raw (non post-processed) dictation never previews.
        assert_eq!(preview_prompt_name(&opted_in, false), None);

        // Selecting a different prompt drops the preview with it.
        let mut other = settings_with_preview_prompt(true);
        other.post_process_selected_prompt_id = Some("cleanup".into());
        assert_eq!(preview_prompt_name(&other, true), None);
    }
}

#[cfg(test)]
mod anthropic_rewrite_tests {
    use super::{post_process_transcription, split_prompt_at_output, ANTHROPIC_PROVIDER_ID};
    use crate::settings::{
        apply_post_process_override, get_default_settings, AppSettings, LLMPrompt,
        PostProcessOverride,
    };
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PROMPT: &str = "Rewrite this voice transcript.\n\nTranscript:\n${output}";

    /// Answer one request with `status` and `body`, returning the request's
    /// JSON body through the handle.
    async fn serve_one(
        status: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0_u8; 8192];
            let body_start = loop {
                let n = stream.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let length = text[..head_end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + length {
                        break head_end + 4;
                    }
                }
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            serde_json::from_slice(&request[body_start..]).unwrap()
        });
        (format!("http://{address}"), handle)
    }

    /// A local server selected for every dictation, with a command-line
    /// routing to Claude applied on top.
    fn claude_settings(anthropic_base_url: &str, settings_key: &str, prompt: &str) -> AppSettings {
        let mut settings = get_default_settings();
        settings.post_process_provider_id = "custom".into();
        settings.post_process_models.insert(
            "custom".into(),
            "mlx-community/Qwen2.5-32B-Instruct-4bit".into(),
        );
        settings.post_process_prompts = vec![LLMPrompt {
            id: "structured".into(),
            name: "Structured".into(),
            prompt: prompt.into(),
            preview_before_paste: true,
            rewrite_triggers: Vec::new(),
        }];
        for provider in settings.post_process_providers.iter_mut() {
            if provider.id == ANTHROPIC_PROVIDER_ID {
                provider.base_url = anthropic_base_url.into();
            }
        }
        settings
            .post_process_api_keys
            .insert(ANTHROPIC_PROVIDER_ID.into(), settings_key.into());
        apply_post_process_override(
            &mut settings,
            &PostProcessOverride {
                prompt_id: Some("structured".into()),
                provider_id: Some(ANTHROPIC_PROVIDER_ID.into()),
                model: Some(
                    std::env::var("HANDY_LIVE_MODEL")
                        .unwrap_or_else(|_| "claude-sonnet-5-5".into()),
                ),
            },
        );
        settings
    }

    #[test]
    fn the_prompt_splits_at_the_transcript_so_its_fixed_part_can_be_cached() {
        assert_eq!(
            split_prompt_at_output(PROMPT, "bonjour"),
            (
                "Rewrite this voice transcript.\n\nTranscript:\n".to_string(),
                "bonjour".to_string()
            )
        );
        assert_eq!(
            split_prompt_at_output("Before ${output} after ${output}.", "x"),
            ("Before ".to_string(), "x after x.".to_string())
        );
        assert_eq!(
            split_prompt_at_output("No placeholder", "x"),
            ("No placeholder".to_string(), "x".to_string())
        );
    }

    #[tokio::test]
    async fn claude_routing_reaches_the_messages_api_and_returns_its_rewrite() {
        let answer = serde_json::json!({
            "content": [{ "type": "text", "text": "- Point un\n- Point deux" }],
            "stop_reason": "end_turn"
        });
        let (base_url, request) = serve_one("200 OK", answer.to_string()).await;
        let settings = claude_settings(&base_url, "test-key", PROMPT);

        let result = post_process_transcription(&settings, "point un et point deux").await;

        assert_eq!(result.as_deref(), Some("- Point un\n- Point deux"));
        let body = request.await.unwrap();
        assert_eq!(body["model"], "claude-sonnet-5-5");
        let content = &body["messages"][0]["content"];
        assert_eq!(
            content[0]["text"],
            "Rewrite this voice transcript.\n\nTranscript:\n"
        );
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(content[1]["text"], "point un et point deux");
    }

    /// The caller keeps the transcript whenever the rewrite returns None.
    #[tokio::test]
    async fn an_api_error_leaves_the_transcript_to_be_used_as_it_is() {
        let (base_url, _request) = serve_one(
            "529 Overloaded",
            r#"{"type":"error","error":{"type":"overloaded_error"}}"#.into(),
        )
        .await;
        let settings = claude_settings(&base_url, "test-key", PROMPT);
        assert_eq!(
            post_process_transcription(&settings, "point un").await,
            None
        );
    }

    #[tokio::test]
    async fn a_reply_cut_short_is_never_pasted() {
        let answer = serde_json::json!({
            "content": [{ "type": "text", "text": "- Point un" }],
            "stop_reason": "max_tokens"
        });
        let (base_url, _request) = serve_one("200 OK", answer.to_string()).await;
        let settings = claude_settings(&base_url, "test-key", PROMPT);
        assert_eq!(
            post_process_transcription(&settings, "point un et point deux").await,
            None
        );
    }

    /// A routing that names only a model keeps the selected local provider:
    /// the Anthropic branch is never taken for it.
    #[test]
    fn a_model_only_routing_stays_on_the_local_provider() {
        let mut settings = get_default_settings();
        settings.post_process_provider_id = "custom".into();
        apply_post_process_override(
            &mut settings,
            &PostProcessOverride {
                prompt_id: None,
                provider_id: None,
                model: Some("mlx-community/Qwen2.5-14B-Instruct-4bit".into()),
            },
        );
        assert_eq!(settings.post_process_provider_id, "custom");
        let provider = settings.active_post_process_provider().unwrap();
        assert_ne!(provider.id, ANTHROPIC_PROVIDER_ID);
        assert!(super::is_local_endpoint(&provider.base_url));
    }

    #[tokio::test]
    async fn the_key_comes_from_the_named_file_when_the_settings_hold_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys");
        std::fs::write(&path, "OTHER=x\nMY_KEY=test-key\n").unwrap();
        let answer = serde_json::json!({
            "content": [{ "type": "text", "text": "- Point un" }],
            "stop_reason": "end_turn"
        });
        let (base_url, _request) = serve_one("200 OK", answer.to_string()).await;
        let mut settings = claude_settings(&base_url, "", PROMPT);
        assert_eq!(
            post_process_transcription(&settings, "point un").await,
            None,
            "no key anywhere: the transcript is used"
        );
        settings.anthropic_key_file = Some(crate::settings::KeyFile {
            path: path.to_string_lossy().into(),
            name: "MY_KEY".into(),
        });
        assert_eq!(
            post_process_transcription(&settings, "point un")
                .await
                .as_deref(),
            Some("- Point un")
        );
    }

    /// Notes a model adds after the text are dropped for a prompt that only
    /// fixes words, and kept for one that may write at any length.
    #[tokio::test]
    async fn added_notes_are_dropped_only_for_a_prompt_with_triggers() {
        let long = format!("Point un. Fixes applied: {}", "a comma, ".repeat(20));
        let reply = serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": long } }]
        });
        for (triggers, kept) in [(vec!["euh".to_string()], false), (Vec::new(), true)] {
            let (base_url, _request) = serve_one("200 OK", reply.to_string()).await;
            let mut settings = get_default_settings();
            settings.post_process_provider_id = "custom".into();
            settings
                .post_process_models
                .insert("custom".into(), "local".into());
            settings.post_process_prompts = vec![LLMPrompt {
                id: "cleanup".into(),
                name: "Cleanup".into(),
                prompt: PROMPT.into(),
                preview_before_paste: false,
                rewrite_triggers: triggers,
            }];
            settings.post_process_selected_prompt_id = Some("cleanup".into());
            settings
                .post_process_providers
                .iter_mut()
                .find(|p| p.id == "custom")
                .unwrap()
                .base_url = base_url;
            let result = post_process_transcription(&settings, "euh point un").await;
            assert_eq!(result.is_some(), kept);
        }
    }

    /// The real 15 s bound, against an address that never answers.
    #[tokio::test]
    #[ignore = "slow: waits out the real timeout"]
    async fn an_unreachable_api_costs_at_most_the_timeout() {
        let settings = claude_settings("http://10.255.255.1/v1", "test-key", PROMPT);
        let started = Instant::now();
        assert_eq!(
            post_process_transcription(&settings, "point un").await,
            None
        );
        let waited = started.elapsed();
        println!("gave up after {:?}", waited);
        assert!(waited < super::ANTHROPIC_REWRITE_TIMEOUT + Duration::from_secs(1));
    }

    /// The real path: the built-in provider's URL, and a key read from the
    /// file named in `HANDY_LIVE_KEY_FILE` (`path:NAME`), never the settings.
    #[tokio::test]
    #[ignore = "calls the Anthropic API with the key from HANDY_LIVE_KEY_FILE"]
    async fn live_claude_keeps_french_in_french() {
        let key_file = std::env::var("HANDY_LIVE_KEY_FILE").expect("set HANDY_LIVE_KEY_FILE");
        let (path, name) = key_file.rsplit_once(':').expect("path:NAME");
        let mut settings = claude_settings("https://api.anthropic.com/v1", "", PROMPT);
        settings.anthropic_key_file = Some(crate::settings::KeyFile {
            path: path.into(),
            name: name.into(),
        });
        let transcript = "Alors euh deux trucs. Le bouton il est bien mais euh le nom il est pas clair, j'aimerais un nom plus simple. Et est-ce que tu peux checker si Paul Martin a bien reçu l'invitation pour le call de jeudi ?";
        let started = Instant::now();
        let result = post_process_transcription(&settings, transcript).await;
        println!("{:?} -> {:?}", started.elapsed(), result);
        let result = result.expect("a rewrite");
        let lower = format!(" {} ", result.to_lowercase());
        let french = [" le ", " la ", " est ", " pas ", " un ", " si ", " de "]
            .iter()
            .filter(|w| lower.contains(*w))
            .count();
        let english = [" the ", " is ", " not ", " if ", " of ", " and "]
            .iter()
            .filter(|w| lower.contains(*w))
            .count();
        assert!(french >= 3 && english == 0, "not French: {result}");
        assert!(result.contains("Martin"));
    }

    #[tokio::test]
    #[ignore = "calls the Anthropic API"]
    async fn live_a_rejected_key_leaves_the_transcript() {
        let settings = claude_settings(
            "https://api.anthropic.com/v1",
            "sk-ant-api03-invalid",
            PROMPT,
        );
        let started = Instant::now();
        assert_eq!(
            post_process_transcription(&settings, "point un et point deux").await,
            None
        );
        println!("fell back after {:?}", started.elapsed());
    }
}
