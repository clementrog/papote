//! One `[timing]` line per dictation: where the time went between the trigger
//! and the paste.
//!
//! Every mark is the number of milliseconds since the dictation was triggered,
//! so the spans the user feels (trigger to overlay, overlay to live capture,
//! stop to paste) are plain subtractions. The line carries no transcript text.
//!
//! The line goes to the app log and to `timing.log` next to it. The app log is
//! small and rotates within a handful of dictations at debug level, so on its
//! own it loses the lines before anyone reads them.

use log::{info, warn};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct Trace {
    started: Instant,
    /// Wall clock at the trigger, to line the trace up with timestamps taken
    /// outside the app (a hotkey tool that starts the dictation).
    epoch_ms: u128,
    marks: Vec<(&'static str, u128)>,
    notes: Vec<(&'static str, String)>,
}

impl Trace {
    fn mark(&mut self, name: &'static str) {
        if self.marks.iter().all(|(existing, _)| *existing != name) {
            let ms = self.started.elapsed().as_millis();
            self.marks.push((name, ms));
        }
    }
}

/// The dictation being recorded or processed.
static TRACE: Mutex<Option<Trace>> = Mutex::new(None);
/// The dictation whose text is being pasted. It has its own slot because the
/// paste runs on the main thread after the pipeline has let go: a recording
/// queued during processing starts, and opens its own trace, while the previous
/// paste is still sleeping through its delays.
static PASTING: Mutex<Option<Trace>> = Mutex::new(None);
static TIMING_FILE: OnceLock<PathBuf> = OnceLock::new();
/// The latest hotkey press reported by the relay script (milliseconds since
/// the epoch), waiting for the start or stop it triggers.
static KEY_PRESS: Mutex<Option<u128>> = Mutex::new(None);

/// A press older than this is not the one behind the event being traced.
const KEY_PRESS_MAX_AGE_MS: u128 = 2_000;

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// The relay script reports when the hotkey was pressed.
pub fn key_pressed_at(pressed_epoch_ms: u64) {
    *KEY_PRESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pressed_epoch_ms as u128);
}

/// How long ago the reported press was, when it is recent enough to be the one
/// behind the start or stop being traced now. Consumes the report either way.
fn key_press_age() -> Option<u128> {
    let pressed = KEY_PRESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()?;
    let age = epoch_ms().checked_sub(pressed)?;
    (age < KEY_PRESS_MAX_AGE_MS).then_some(age)
}

/// Past this size the timing file is cut back to its newest half at startup.
const TIMING_FILE_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn slot(slot: &'static Mutex<Option<Trace>>) -> MutexGuard<'static, Option<Trace>> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keep timing lines in `path` as well as in the app log. Called once at
/// startup; an oversized file from earlier runs is cut back first.
pub fn set_file(path: PathBuf) {
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > TIMING_FILE_MAX_BYTES {
            if let Ok(content) = std::fs::read_to_string(&path) {
                let lines: Vec<&str> = content.lines().collect();
                let newest = lines[lines.len() / 2..].join("\n") + "\n";
                if let Err(e) = std::fs::write(&path, newest) {
                    warn!("Could not trim the timing file: {e}");
                }
            }
        }
    }
    let _ = TIMING_FILE.set(path);
}

fn log_line(trace: &Trace, outcome: &str) {
    let marks: Vec<String> = trace
        .marks
        .iter()
        .map(|(name, ms)| format!("{name}={ms}"))
        .collect();
    let notes: Vec<String> = trace
        .notes
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let line = format!(
        "[timing] outcome={} epoch_ms={} | {} | {}",
        outcome,
        trace.epoch_ms,
        marks.join(" "),
        notes.join(" ")
    );
    info!("{line}");
    if let Some(path) = TIMING_FILE.get() {
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{line}"));
        if let Err(e) = appended {
            warn!("Could not write the timing line to {}: {e}", path.display());
        }
    }
}

/// Start the trace for a new dictation. A trace still open from the previous
/// one (a preview left unresolved, say) is logged first so it is never lost.
pub fn begin() {
    let mut guard = slot(&TRACE);
    if let Some(previous) = guard.take() {
        log_line(&previous, "superseded");
    }
    let mut trace = Trace {
        started: Instant::now(),
        epoch_ms: epoch_ms(),
        marks: Vec::new(),
        notes: Vec::new(),
    };
    if let Some(age) = key_press_age() {
        trace.notes.push(("key_to_app_ms", age.to_string()));
    }
    *guard = Some(trace);
}

/// The user asked to stop: mark it, with the relay's delay when it is known.
pub fn stop_requested() {
    let age = key_press_age();
    if let Some(trace) = slot(&TRACE).as_mut() {
        trace.mark("stop");
        if let Some(age) = age {
            trace.notes.push(("stop_key_to_app_ms", age.to_string()));
        }
    }
}

/// Record a moment. Only the first occurrence of a name counts, so a mark can
/// sit on a path that runs many times per dictation (every voiced frame, every
/// preview update).
pub fn mark(name: &'static str) {
    if let Some(trace) = slot(&TRACE).as_mut() {
        trace.mark(name);
    }
}

/// Identifies the dictation being traced, for work that may outlive it.
pub fn current() -> Option<u128> {
    slot(&TRACE).as_ref().map(|trace| trace.epoch_ms)
}

/// Record a moment for the dictation `id` names, and only for that one: a
/// background job that finishes late must not mark the next dictation.
pub fn mark_for(id: Option<u128>, name: &'static str) {
    if let Some(trace) = slot(&TRACE).as_mut() {
        if Some(trace.epoch_ms) == id {
            trace.mark(name);
        }
    }
}

/// Record a moment that recurs, keeping the latest occurrence.
pub fn mark_latest(name: &'static str) {
    if let Some(trace) = slot(&TRACE).as_mut() {
        let ms = trace.started.elapsed().as_millis();
        match trace
            .marks
            .iter_mut()
            .find(|(existing, _)| *existing == name)
        {
            Some(entry) => entry.1 = ms,
            None => trace.marks.push((name, ms)),
        }
    }
}

/// Milliseconds since the trigger, when a dictation is being traced.
pub fn elapsed_ms() -> Option<u128> {
    slot(&TRACE)
        .as_ref()
        .map(|trace| trace.started.elapsed().as_millis())
}

/// Attach a fact about this dictation (mode, device, counts). Later values for
/// the same key replace earlier ones.
pub fn note(key: &'static str, value: impl ToString) {
    if let Some(trace) = slot(&TRACE).as_mut() {
        let value = value.to_string().replace(' ', "_");
        match trace
            .notes
            .iter_mut()
            .find(|(existing, _)| *existing == key)
        {
            Some(entry) => entry.1 = value,
            None => trace.notes.push((key, value)),
        }
    }
}

/// Log the line and close the trace of the dictation in flight. Does nothing
/// once the trace has been handed to the paste.
pub fn finish(outcome: &str) {
    if let Some(trace) = slot(&TRACE).take() {
        log_line(&trace, outcome);
    }
}

/// The result is on its way to the main thread for pasting: move its trace out
/// of the way of the next dictation. From here only [`paste_mark`] and
/// [`paste_finish`] touch it.
pub fn pasting() {
    let Some(trace) = slot(&TRACE).take() else {
        return;
    };
    if let Some(stranded) = slot(&PASTING).replace(trace) {
        log_line(&stranded, "superseded");
    }
}

/// Record a moment of the paste in flight.
pub fn paste_mark(name: &'static str) {
    if let Some(trace) = slot(&PASTING).as_mut() {
        trace.mark(name);
    }
}

/// Log the line of the paste in flight and close its trace.
pub fn paste_finish(outcome: &str) {
    if let Some(trace) = slot(&PASTING).take() {
        log_line(&trace, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(slot: &'static Mutex<Option<Trace>>) -> Vec<&'static str> {
        super::slot(slot)
            .as_ref()
            .map(|trace| trace.marks.iter().map(|(name, _)| *name).collect())
            .unwrap_or_default()
    }

    // The traces are process-wide slots, so the cases run in a single test.
    #[test]
    fn a_paste_keeps_its_own_trace_while_the_next_dictation_starts() {
        begin();
        mark("stop");
        mark("stop");
        note("mode", "raw");
        note("mode", "post process");
        {
            let guard = slot(&TRACE);
            let open = guard.as_ref().expect("trace is open");
            // Other tests drive code that marks into the same slot, so only
            // this test's own names are checked.
            assert_eq!(open.marks.iter().filter(|(n, _)| *n == "stop").count(), 1);
            let mode: Vec<_> = open.notes.iter().filter(|(k, _)| *k == "mode").collect();
            assert_eq!(mode, vec![&("mode", "post_process".to_string())]);
        }

        // Dictation A is handed to the paste; dictation B starts before A's
        // paste has run.
        pasting();
        assert!(slot(&TRACE).is_none());
        finish("ended");
        assert!(
            slot(&PASTING).is_some(),
            "the pipeline's end must not close a paste in flight"
        );
        begin();
        mark("b_only");

        // A's paste marks go to A, never to B.
        paste_mark("paste_key");
        assert!(names(&PASTING).contains(&"paste_key"));
        assert!(names(&PASTING).contains(&"stop"));
        assert!(!names(&TRACE).contains(&"paste_key"));
        assert!(!names(&PASTING).contains(&"b_only"));

        // Closing A leaves B open with its own marks.
        paste_finish("pasted");
        assert!(slot(&PASTING).is_none());
        assert!(names(&TRACE).contains(&"b_only"));
        finish("cancelled");
        assert!(slot(&TRACE).is_none());

        // A reported key press is attached to the start it triggers, once.
        key_pressed_at(epoch_ms() as u64);
        begin();
        begin();
        {
            let guard = slot(&TRACE);
            let open = guard.as_ref().expect("trace is open");
            assert!(
                open.notes.iter().all(|(k, _)| *k != "key_to_app_ms"),
                "the second start had no press of its own"
            );
        }
        // A stale report is dropped rather than attached to a later event.
        key_pressed_at((epoch_ms() - 10_000) as u64);
        stop_requested();
        {
            let guard = slot(&TRACE);
            let open = guard.as_ref().expect("trace is open");
            assert!(open.notes.iter().all(|(k, _)| *k != "stop_key_to_app_ms"));
            assert_eq!(open.marks.iter().filter(|(n, _)| *n == "stop").count(), 1);
        }
        finish("cancelled");

        // Nothing is open: marks and notes are dropped, never panic.
        mark("late");
        paste_mark("late");
        note("late", 1);
        finish("again");
        paste_finish("again");
        assert!(slot(&TRACE).is_none() && slot(&PASTING).is_none());
    }
}
