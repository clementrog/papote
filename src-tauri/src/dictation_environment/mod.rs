//! What Handy changes around a recording and puts back afterwards: the
//! output muted or lowered, and media players and the browser paused.
//!
//! One worker thread owns every change, so the recording path only sends a
//! message: lowering, pausing (AppleScript, a tap that listens to the
//! browser for up to about a second) and restoring never delay the
//! microphone or the UI.
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.

use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

#[cfg(target_os = "macos")]
mod browser_media;
#[cfg(target_os = "macos")]
pub(crate) mod coreaudio;
#[cfg(target_os = "macos")]
mod media_players;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod output_ducking;

/// The share of the output's volume kept while lowered (Hex's default).
pub const LOWERED_VOLUME: f32 = 0.2;

/// How the output is quietened while recording.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputEffect {
    Mute,
    /// Lower to this share of each channel's volume.
    Lower(f32),
}

/// What one recording asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Effects {
    pub output: Option<OutputEffect>,
    pub pause_media: bool,
}

impl Effects {
    pub fn is_empty(&self) -> bool {
        self.output.is_none() && !self.pause_media
    }
}

/// One change the worker holds until the recording ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Effect {
    Output(OutputEffect),
    Pause,
}

type Callback = Box<dyn FnOnce() + Send>;

enum Command {
    Start(Effects),
    /// Restores, then runs the callback, if any, once the output is audible
    /// again and before media resumes.
    Stop(Option<Callback>),
    Barrier(Sender<()>),
}

/// The handle the audio manager keeps. Cloning shares the same worker.
#[derive(Clone)]
pub struct RecordingEnvironment {
    commands: Sender<Command>,
}

impl RecordingEnvironment {
    pub fn start_worker() -> Self {
        Self::with_environment(hold_native)
    }

    /// The thread that owns every held effect. `hold` makes one change;
    /// dropping what it returns puts it back.
    fn with_environment<H: 'static>(hold: impl Fn(Effect) -> H + Send + 'static) -> Self {
        let (commands, receiver) = mpsc::channel::<Command>();
        thread::Builder::new()
            .name("dictation-environment".into())
            .spawn(move || {
                // Restoration order: output first, then the callback (the
                // stop chime must be audible), then media.
                let mut output: Option<H> = None;
                let mut paused: Option<H> = None;
                let mut active = false;
                while let Ok(command) = receiver.recv() {
                    match command {
                        // A second start for the same recording (a late or
                        // duplicate apply) keeps what is held: holding again
                        // would take our own lowered volume as the original.
                        Command::Start(_) if active => {}
                        Command::Start(effects) => {
                            active = true;
                            output = effects.output.map(|o| hold(Effect::Output(o)));
                            paused = effects.pause_media.then(|| hold(Effect::Pause));
                        }
                        Command::Stop(then) => {
                            active = false;
                            drop(output.take());
                            if let Some(then) = then {
                                then();
                            }
                            drop(paused.take());
                        }
                        Command::Barrier(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            })
            .expect("failed to spawn the recording environment thread");
        Self { commands }
    }

    /// Quietens the output and pauses media as `effects` asks. Returns at once.
    pub fn start(&self, effects: Effects) {
        if !effects.is_empty() {
            let _ = self.commands.send(Command::Start(effects));
        }
    }

    /// Puts everything back. Returns at once.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop(None));
    }

    /// Puts everything back and returns once the output is audible again
    /// (media may still be resuming), or after `deadline`.
    pub fn stop_and_wait_audible(&self, deadline: Duration) -> bool {
        let (done, audible) = mpsc::channel();
        let then: Callback = Box::new(move || {
            let _ = done.send(());
        });
        if self.commands.send(Command::Stop(Some(then))).is_err() {
            return true;
        }
        audible.recv_timeout(deadline).is_ok()
    }

    /// Puts everything back and waits, up to `deadline`, until media has
    /// resumed too. For quitting: exiting first would strand the output
    /// lowered.
    pub fn restore_before_exit(&self, deadline: Duration) -> bool {
        let (reply, restored) = mpsc::channel();
        if self.commands.send(Command::Stop(None)).is_err()
            || self.commands.send(Command::Barrier(reply)).is_err()
        {
            return true;
        }
        restored.recv_timeout(deadline).is_ok()
    }
}

/* ---------- the native changes ------------------------------------------- */

/// The system's mute flag, put back as it was (a system already muted stays
/// muted).
struct Muted {
    prev_muted: Option<bool>,
}

impl Muted {
    fn hold() -> Self {
        let prev_muted = crate::managers::audio::get_mute();
        crate::managers::audio::set_mute(true);
        log::debug!("Mute applied (prev_muted={prev_muted:?})");
        Self { prev_muted }
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        crate::managers::audio::restore_mute(self.prev_muted);
        log::debug!("Mute removed (restored prev_muted={:?})", self.prev_muted);
    }
}

#[allow(dead_code)] // Variants are only built on macOS.
enum Held {
    Muted(Muted),
    #[cfg(target_os = "macos")]
    Lowered(output_ducking::Guard),
    #[cfg(target_os = "macos")]
    Paused {
        players: Vec<media_players::MediaPlayer>,
        browser: Option<browser_media::PausedBrowser>,
    },
    Nothing,
}

impl Drop for Held {
    fn drop(&mut self) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Lowered(guard) => {
                guard.restore();
                log::debug!("Output volume restored after recording");
            }
            #[cfg(target_os = "macos")]
            Self::Paused { players, browser } => {
                // The browser first: its play goes to whatever macOS treats as
                // playing, which a player resumed just before could become.
                if let Some(paused) = browser.take() {
                    browser_media::resume(
                        &mut browser_media::NativeBrowserAudio::for_resume(),
                        paused,
                    );
                }
                media_players::resume(players);
            }
            // Muted restores in its own Drop.
            _ => {}
        }
    }
}

fn hold_native(effect: Effect) -> Held {
    match effect {
        Effect::Output(OutputEffect::Mute) => Held::Muted(Muted::hold()),
        Effect::Output(OutputEffect::Lower(factor)) => lower_output(factor),
        Effect::Pause => pause_media(),
    }
}

#[cfg(target_os = "macos")]
fn lower_output(factor: f32) -> Held {
    // An output without a volume Handy can set and read back (HDMI, AirPlay,
    // some interfaces) cannot be lowered: mute it instead, as before.
    match coreaudio::DuckOutput::current()
        .and_then(|output| output_ducking::Guard::start(factor, output))
    {
        Some(guard) => {
            log::debug!("Lowering output to {factor} while recording");
            Held::Lowered(guard)
        }
        None => {
            log::info!("The output cannot be lowered; muting it instead");
            Held::Muted(Muted::hold())
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn lower_output(_factor: f32) -> Held {
    Held::Muted(Muted::hold())
}

#[cfg(target_os = "macos")]
fn pause_media() -> Held {
    let players = media_players::pause();
    // A tap without the System Audio Recording consent opens the macOS
    // dialog, and a dialog must never open while you dictate.
    let browser = if coreaudio::system_audio_authorization()
        == coreaudio::SystemAudioAuthorization::Granted
    {
        browser_media::pause(&mut browser_media::NativeBrowserAudio::for_pause())
    } else {
        None
    };
    if players.is_empty() && browser.is_none() {
        Held::Nothing
    } else {
        Held::Paused { players, browser }
    }
}

#[cfg(not(target_os = "macos"))]
fn pause_media() -> Held {
    Held::Nothing
}

/// Whether the browser can be paused: "granted", "denied", "not_determined",
/// "unknown" (the consent cannot be read) or "unsupported" (not macOS).
pub fn browser_pause_permission() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        coreaudio::system_audio_authorization().as_str()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "unsupported"
    }
}

/// Asks macOS for the System Audio Recording consent the browser pause needs.
/// Returns whether the prompt was shown.
pub fn request_browser_pause_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        coreaudio::request_system_audio_access()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Keeps the worker reachable from the exit handler without going through
/// Tauri state, which may already be torn down.
static EXIT_HANDLE: Mutex<Option<RecordingEnvironment>> = Mutex::new(None);

pub fn register_for_exit(environment: &RecordingEnvironment) {
    *EXIT_HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(environment.clone());
}

/// Called on quit: restores output and media before the process ends.
pub fn restore_before_exit() {
    let environment = EXIT_HANDLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(environment) = environment {
        if !environment.restore_before_exit(Duration::from_secs(3)) {
            log::warn!("Quit before restoring output or media after recording");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    #[derive(Debug, PartialEq)]
    enum Event {
        Held(Effect),
        Restored(Effect),
        Then,
    }

    struct Observed(Effect, Sender<Event>);

    impl Drop for Observed {
        fn drop(&mut self) {
            let _ = self.1.send(Event::Restored(self.0));
        }
    }

    fn observed() -> (RecordingEnvironment, Sender<Event>, Receiver<Event>) {
        let (events, receiver) = mpsc::channel();
        let sender = events.clone();
        let environment = RecordingEnvironment::with_environment(move |effect| {
            let _ = events.send(Event::Held(effect));
            Observed(effect, events.clone())
        });
        (environment, sender, receiver)
    }

    fn settled(environment: &RecordingEnvironment, events: &Receiver<Event>) -> Vec<Event> {
        let (reply, response) = mpsc::channel();
        environment.commands.send(Command::Barrier(reply)).unwrap();
        response.recv_timeout(Duration::from_secs(2)).unwrap();
        events.try_iter().collect()
    }

    const LOWER: Effect = Effect::Output(OutputEffect::Lower(LOWERED_VOLUME));
    const BOTH: Effects = Effects {
        output: Some(OutputEffect::Lower(LOWERED_VOLUME)),
        pause_media: true,
    };

    #[test]
    fn restores_output_then_runs_the_callback_then_resumes_media() {
        let (environment, sender, events) = observed();
        environment.start(BOTH);
        assert_eq!(
            settled(&environment, &events),
            [Event::Held(LOWER), Event::Held(Effect::Pause)]
        );
        let then: Callback = Box::new(move || sender.send(Event::Then).unwrap());
        environment
            .commands
            .send(Command::Stop(Some(then)))
            .unwrap();
        assert_eq!(
            settled(&environment, &events),
            [
                Event::Restored(LOWER),
                Event::Then,
                Event::Restored(Effect::Pause)
            ]
        );
    }

    #[test]
    fn a_second_start_keeps_what_the_first_holds() {
        let (environment, _sender, events) = observed();
        environment.start(BOTH);
        environment.start(Effects {
            output: Some(OutputEffect::Mute),
            pause_media: false,
        });
        assert_eq!(
            settled(&environment, &events),
            [Event::Held(LOWER), Event::Held(Effect::Pause)]
        );
        environment.stop();
        assert_eq!(
            settled(&environment, &events),
            [Event::Restored(LOWER), Event::Restored(Effect::Pause)]
        );
    }

    #[test]
    fn a_stop_without_a_start_still_runs_the_callback() {
        let (environment, _sender, events) = observed();
        assert!(environment.stop_and_wait_audible(Duration::from_secs(2)));
        environment.stop();
        assert_eq!(settled(&environment, &events), []);
    }

    #[test]
    fn nothing_to_change_holds_nothing() {
        let (environment, _sender, events) = observed();
        environment.start(Effects::default());
        environment.stop();
        assert_eq!(settled(&environment, &events), []);
    }

    #[test]
    fn a_new_recording_holds_again_after_a_stop() {
        let (environment, _sender, events) = observed();
        for _ in 0..2 {
            environment.start(Effects {
                output: Some(OutputEffect::Mute),
                pause_media: false,
            });
            environment.stop();
            assert_eq!(
                settled(&environment, &events),
                [
                    Event::Held(Effect::Output(OutputEffect::Mute)),
                    Event::Restored(Effect::Output(OutputEffect::Mute))
                ]
            );
        }
    }

    #[test]
    fn quitting_waits_for_media_to_resume() {
        let (environment, _sender, events) = observed();
        environment.start(BOTH);
        assert!(environment.restore_before_exit(Duration::from_secs(2)));
        let seen: Vec<_> = events.try_iter().collect();
        assert!(seen.contains(&Event::Restored(Effect::Pause)), "{seen:?}");
    }
}
