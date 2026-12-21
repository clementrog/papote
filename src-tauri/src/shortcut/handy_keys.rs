//! Handy-keys based keyboard shortcut implementation
//!
//! This module provides an alternative to Tauri's global-shortcut plugin
//! using the handy-keys library for more control over keyboard events.
//!
//! ## Architecture
//!
//! The implementation uses a dedicated manager thread that owns the `HotkeyManager`:
//!
//! ```text
//! ┌─────────────────┐     commands      ┌──────────────────────┐
//! │   Main Thread   │ ───────────────▶ │   Manager Thread     │
//! │                 │   (via channel)   │                      │
//! │ - register()    │                   │ - owns HotkeyManager │
//! │ - unregister()  │                   │ - polls for events   │
//! └─────────────────┘                   │ - dispatches actions │
//!                                       └──────────────────────┘
//! ```
//!
//! This design ensures thread-safety since `HotkeyManager` is only accessed
//! from a single thread. Commands (register/unregister) are sent via an mpsc
//! channel and responses are synchronously awaited.
//!
//! ## Recording Mode
//!
//! For UI key capture, a separate `KeyboardListener` is created on-demand and
//! polled from a dedicated recording thread. Events are emitted to the frontend
//! via Tauri's event system.

use handy_keys::{Hotkey, HotkeyId, HotkeyManager, HotkeyState, KeyboardListener};
use log::{debug, error, info};
use serde::Serialize;
use specta::Type;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use tauri::{AppHandle, Emitter, Manager};

use crate::settings::{self, get_settings, ShortcutBinding};

use super::handler::handle_shortcut_event;

/// Commands that can be sent to the hotkey manager thread
enum ManagerCommand {
    Register {
        binding_id: String,
        hotkey_string: String,
        response: Sender<Result<(), String>>,
    },
    Unregister {
        binding_id: String,
        response: Sender<Result<(), String>>,
    },
    Shutdown,
}

/// Lifecycle of the manager thread (which owns the macOS event tap).
///
/// The distinction between `Stopped` and `StopTimedOut` is the whole point: a
/// confirmed join means the tap is provably gone, whereas a join timeout means
/// the thread *may still be running and intercepting input*. Collapsing those
/// two into "no handle" would let `restart` happily spawn a second manager on
/// top of a tap we never confirmed dead. So once we time out, we latch
/// `StopTimedOut` and refuse to start/register anything until the app restarts.
enum ManagerStatus {
    /// Manager thread running; owns the live event tap.
    Running(JoinHandle<()>),
    /// Manager thread confirmed stopped (join succeeded) — tap is gone.
    Stopped,
    /// Shutdown join timed out — the tap may still be live. Latched until the
    /// process restarts; no new manager may be spawned over it.
    StopTimedOut,
}

/// Health of the OS keyboard hook, used by callers to decide honestly whether a
/// fallback to Tauri is safe. Mirrors [`ManagerStatus`] but exposes the one
/// distinction that matters externally: is the tap *provably* gone, or only
/// *maybe* gone?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookHealth {
    /// Manager running; hook live and usable.
    Running,
    /// Confirmed stopped — no event tap exists. Safe to fall back to Tauri.
    Stopped,
    /// Hook state unknown — the tap may still be intercepting input. Only an app
    /// restart is safe; callers must NOT claim a clean Tauri backend.
    Unknown,
}

/// Why bringing up the HandyKeys manager failed, carrying whether the OS hook's
/// existence is known. The distinction drives whether a caller may cleanly fall
/// back to Tauri (`Failed`) or must surface "restart required" (`Unknown`).
#[derive(Debug)]
pub enum BringUpError {
    /// Confirmed that no hook/tap was created; safe to fall back.
    Failed(String),
    /// Could not confirm the hook state (readiness/join timed out); a tap may be
    /// live. Requires an app restart.
    Unknown(String),
}

impl BringUpError {
    pub fn message(&self) -> &str {
        match self {
            BringUpError::Failed(m) | BringUpError::Unknown(m) => m,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, BringUpError::Unknown(_))
    }
}

impl std::fmt::Display for BringUpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// The manager thread's command channel and lifecycle, guarded together.
///
/// Sender and status live under a *single* mutex on purpose: `shutdown` and
/// `restart` both touch both fields, and guarding them separately would let the
/// two methods acquire the locks in opposite orders — a latent deadlock around
/// the very code that tears down the system-wide event tap. One lock, no order.
struct ManagerChannel {
    sender: Sender<ManagerCommand>,
    status: ManagerStatus,
    /// Bumped every time a new manager thread is spawned. A register/unregister
    /// call captures the generation it was issued under; a late timeout only
    /// latches `StopTimedOut` if it still matches the *current* generation, so a
    /// stale reply from a superseded manager can't poison a healthy one.
    generation: u64,
}

/// State for the handy-keys shortcut manager
pub struct HandyKeysState {
    /// Command channel + thread handle for the manager thread (which owns the
    /// macOS event tap). See [`ManagerChannel`] for why they share one mutex.
    manager: Mutex<ManagerChannel>,
    /// Recording listener for UI key capture (only active during recording)
    recording_listener: Mutex<Option<KeyboardListener>>,
    /// Handle of the capture loop that polls `recording_listener`, so teardown
    /// can confirm the thread is gone rather than assume it.
    recording_thread: Mutex<Option<JoinHandle<()>>>,
    /// Flag indicating if we're in recording mode
    is_recording: AtomicBool,
    /// The binding ID being recorded (if any)
    recording_binding_id: Mutex<Option<String>>,
    /// Flag to stop recording loop
    recording_running: Arc<AtomicBool>,
    /// Bumped for every capture session. A loop whose generation is stale exits
    /// without touching the listener, so a thread left behind by a timed-out
    /// teardown can never consume events meant for a later session.
    recording_generation: Arc<AtomicU64>,
    /// Latched when a capture loop could not be confirmed stopped. A thread we
    /// never saw die may still hold an input listener, so no later capture may
    /// start until the app is restarted.
    capture_teardown_failed: Arc<AtomicBool>,
}

/// Key event sent to frontend during recording mode
#[derive(Debug, Clone, Serialize, Type)]
pub struct FrontendKeyEvent {
    /// Currently pressed modifier keys
    pub modifiers: Vec<String>,
    /// The key that was pressed (if any)
    pub key: Option<String>,
    /// Whether this is a key down event
    pub is_key_down: bool,
    /// The full hotkey string (e.g., "option+space")
    pub hotkey_string: String,
}

impl HandyKeysState {
    /// Create a new HandyKeysState. Errors if the manager thread fails to create
    /// the OS keyboard hook (so callers never treat a dead manager as usable).
    /// The [`BringUpError`] distinguishes a clean failure from an unknown hook
    /// state so the caller can decide whether a Tauri fallback is safe.
    pub fn new(app: AppHandle) -> Result<Self, BringUpError> {
        let (cmd_tx, thread_handle) = Self::spawn_manager(app)?;

        Ok(Self {
            manager: Mutex::new(ManagerChannel {
                sender: cmd_tx,
                status: ManagerStatus::Running(thread_handle),
                generation: 0,
            }),
            recording_listener: Mutex::new(None),
            recording_thread: Mutex::new(None),
            is_recording: AtomicBool::new(false),
            recording_binding_id: Mutex::new(None),
            recording_running: Arc::new(AtomicBool::new(false)),
            recording_generation: Arc::new(AtomicU64::new(0)),
            capture_teardown_failed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Build a poisoned state whose hook health is permanently `Unknown`.
    ///
    /// Used when a bring-up timed out without confirming the hook is gone: we
    /// still install this as managed state so downstream code reads `Unknown`
    /// (restart required) instead of "no state" — which it would otherwise treat
    /// as a clean, tap-free situation. The sender is dead (its receiver is
    /// dropped immediately), and `StopTimedOut` makes every operation refuse.
    fn new_unknown() -> Self {
        let (dead_tx, _dead_rx) = mpsc::channel::<ManagerCommand>();
        Self {
            manager: Mutex::new(ManagerChannel {
                sender: dead_tx,
                status: ManagerStatus::StopTimedOut,
                generation: 0,
            }),
            recording_listener: Mutex::new(None),
            recording_thread: Mutex::new(None),
            is_recording: AtomicBool::new(false),
            recording_binding_id: Mutex::new(None),
            recording_running: Arc::new(AtomicBool::new(false)),
            recording_generation: Arc::new(AtomicU64::new(0)),
            capture_teardown_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// How long to wait for the manager thread to confirm the OS hook was
    /// created. Hook creation is synchronous and fast on success.
    const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    /// Spawn the manager thread (which owns the `HotkeyManager` and thus the
    /// macOS event tap) and wait for it to confirm the hook was created.
    ///
    /// A spawned thread alone proves nothing — `HotkeyManager::new_with_blocking`
    /// can fail *inside* the thread. So the thread sends a readiness reply and we
    /// only return `Ok` once the hook exists.
    ///
    /// On readiness timeout we must not just abandon the thread: it might create
    /// the hook a moment later and own a tap with no managed state. So we drop
    /// our command sender (which makes a late-finishing thread see a
    /// disconnected channel, exit its loop, and drop the `HotkeyManager` — tearing
    /// the tap down) and bounded-join it. A successful join is a clean `Failed`;
    /// a join that itself times out means the thread is wedged inside hook
    /// creation and the tap state is genuinely `Unknown`.
    fn spawn_manager(
        app: AppHandle,
    ) -> Result<(Sender<ManagerCommand>, JoinHandle<()>), BringUpError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let handle = thread::spawn(move || {
            Self::manager_thread(cmd_rx, ready_tx, app);
        });

        match ready_rx.recv_timeout(Self::READY_TIMEOUT) {
            Ok(Ok(())) => Ok((cmd_tx, handle)),
            Ok(Err(e)) => {
                // Thread reported hook-creation failure and is exiting; reap it.
                let _ = handle.join();
                Err(BringUpError::Failed(e))
            }
            Err(_) => {
                // Drop the sender so a late-finishing thread tears its tap down
                // and exits, then bounded-join to learn whether it actually did.
                drop(cmd_tx);
                if Self::join_with_timeout(handle) {
                    Err(BringUpError::Failed(
                        "handy-keys manager did not become ready in time (no hook created)".into(),
                    ))
                } else {
                    error!(
                        "handy-keys manager neither became ready nor stopped; \
                         hook state unknown — restart required"
                    );
                    Err(BringUpError::Unknown(Self::TIMED_OUT_MSG.into()))
                }
            }
        }
    }

    /// Join a manager thread handle, bounded by a timeout so a wedged thread
    /// can't hang the caller (shutdown is supposed to be near-instant: the
    /// manager loop polls its command channel on a 10ms tick).
    ///
    /// Returns `true` only when the thread actually finished — i.e. the event
    /// tap is confirmed gone. `false` means the join timed out and the tap may
    /// still be live; the caller must not report safety in that case.
    fn join_with_timeout(h: JoinHandle<()>) -> bool {
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = h.join();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_ok()
    }

    /// Stop the manager thread and tear down the event tap. Idempotent: safe to
    /// call when already stopped. Critical when switching away from the
    /// HandyKeys backend at runtime — otherwise the active session-wide tap
    /// stays alive until app exit even though shortcuts were unregistered.
    ///
    /// Returns `Err` if the manager thread did not stop within the timeout: the
    /// session-wide event tap may still be intercepting input, so callers must
    /// surface "restart required" rather than claim the switch was clean. The
    /// `StopTimedOut` state is latched so a later `restart` can't paper over it.
    pub fn shutdown(&self) -> Result<(), String> {
        // A teardown that already timed out stays latched: the capture thread
        // we never saw die may still hold an input listener, so no later
        // shutdown may report a clean teardown either. Checked before
        // `stop_recording`, which would now find no thread handle left and
        // cheerfully return Ok.
        if self.capture_teardown_failed.load(Ordering::SeqCst) {
            error!("handy-keys shutdown refused: capture teardown is latched as failed");
            if let Ok(mut mgr) = self.manager.lock() {
                let _ = mgr.sender.send(ManagerCommand::Shutdown);
                mgr.status = ManagerStatus::StopTimedOut;
            }
            return Err(Self::CAPTURE_TIMED_OUT_MSG.into());
        }

        // Drop any in-flight UI key-capture listener first: it is a second
        // input listener that must not outlive the manager being torn down.
        // Fail closed if that can't be confirmed — we still ask the manager to
        // stop, but we latch the unsafe state so a later restart can't spawn a
        // second manager over an input listener we never saw die, and the
        // caller surfaces "restart required" instead of a clean switch.
        if let Err(e) = self.stop_recording() {
            error!(
                "handy-keys: key capture teardown failed during shutdown: {}",
                e
            );
            if let Ok(mut mgr) = self.manager.lock() {
                let _ = mgr.sender.send(ManagerCommand::Shutdown);
                mgr.status = ManagerStatus::StopTimedOut;
            }
            return Err(e);
        }

        // Signal shutdown and take ownership of the running handle. We replace
        // the status with the *pessimistic* `StopTimedOut` placeholder up front:
        // until the join confirms the thread is dead, the tap might still be
        // live, so any concurrent restart/register must be blocked during the
        // join window rather than seeing a premature `Stopped`.
        let handle = {
            let mut mgr = self.manager.lock().map_err(|_| "Failed to lock manager")?;
            let _ = mgr.sender.send(ManagerCommand::Shutdown);
            match std::mem::replace(&mut mgr.status, ManagerStatus::StopTimedOut) {
                ManagerStatus::Running(h) => h,
                // Already stopped: tap is gone. Restore and report success.
                ManagerStatus::Stopped => {
                    mgr.status = ManagerStatus::Stopped;
                    return Ok(());
                }
                // Previously timed out: still potentially dangerous. Keep
                // reporting the hazard rather than masking it as success.
                ManagerStatus::StopTimedOut => return Err(Self::TIMED_OUT_MSG.into()),
            }
        };

        if Self::join_with_timeout(handle) {
            // Confirmed dead — downgrade the placeholder to a definitive Stopped.
            if let Ok(mut mgr) = self.manager.lock() {
                mgr.status = ManagerStatus::Stopped;
            }
            info!("handy-keys manager stopped (event tap torn down)");
            Ok(())
        } else {
            // Leave the latched StopTimedOut so restart/register stay blocked.
            error!(
                "handy-keys manager thread did not stop within 500ms; the \
                 system-wide event tap may still be active — restart required"
            );
            Err(Self::TIMED_OUT_MSG.into())
        }
    }

    const CAPTURE_TIMED_OUT_MSG: &'static str =
        "handy-keys shortcut-capture listener did not stop; a second input \
         listener may still be active. Restart Handy to remove it.";

    const TIMED_OUT_MSG: &'static str =
        "handy-keys keyboard hook did not stop; the system-wide event tap may \
         still be active. Restart Handy to remove it.";

    /// Ensure the manager thread is running, restarting it if it was previously
    /// stopped. Does NOT register bindings — the caller is responsible for the
    /// (validated) registration pass, so a binding valid for Tauri but invalid
    /// for HandyKeys is caught instead of silently failing to register.
    ///
    /// `HandyKeysState` cannot be removed from Tauri's managed state, so
    /// switching back to HandyKeys reuses this instance rather than constructing
    /// a fresh one. No-op if already running; hard error if a prior shutdown
    /// timed out (we must not spawn a second manager over a tap we never
    /// confirmed dead — the user has to restart the app).
    pub fn restart(&self, app: &AppHandle) -> Result<(), BringUpError> {
        let mut mgr = self
            .manager
            .lock()
            .map_err(|_| BringUpError::Unknown("Failed to lock handy-keys manager".into()))?;
        match mgr.status {
            ManagerStatus::Running(_) => Ok(()), // already running
            // A prior shutdown timed out: the old tap may still be live, so we
            // must not spawn a second manager over it.
            ManagerStatus::StopTimedOut => Err(BringUpError::Unknown(Self::TIMED_OUT_MSG.into())),
            ManagerStatus::Stopped => {
                // spawn_manager waits for the readiness handshake, so this only
                // succeeds if the new hook actually came up.
                match Self::spawn_manager(app.clone()) {
                    Ok((cmd_tx, new_handle)) => {
                        mgr.sender = cmd_tx;
                        mgr.status = ManagerStatus::Running(new_handle);
                        mgr.generation = mgr.generation.wrapping_add(1);
                        info!(
                            "handy-keys manager restarted (generation {})",
                            mgr.generation
                        );
                        Ok(())
                    }
                    // Clean failure: hook confirmed absent, stay Stopped (safe).
                    // Unknown: a thread may be wedged holding a tap — latch
                    // StopTimedOut so health() reports Unknown, not Stopped.
                    Err(e) => {
                        if e.is_unknown() {
                            mgr.status = ManagerStatus::StopTimedOut;
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    /// Current hook health, for callers deciding whether a Tauri fallback is safe.
    pub fn health(&self) -> HookHealth {
        match self.manager.lock() {
            Ok(mgr) => match mgr.status {
                ManagerStatus::Running(_) => HookHealth::Running,
                ManagerStatus::Stopped => HookHealth::Stopped,
                ManagerStatus::StopTimedOut => HookHealth::Unknown,
            },
            // Poisoned lock: we can't reason about the tap — treat as unknown.
            Err(_) => HookHealth::Unknown,
        }
    }

    /// The main manager thread - owns the HotkeyManager and processes commands.
    /// Sends `Ok` on `ready_tx` once the OS hook is created, or `Err` (and exits)
    /// if creation fails, so [`spawn_manager`] can report readiness accurately.
    fn manager_thread(
        cmd_rx: Receiver<ManagerCommand>,
        ready_tx: Sender<Result<(), String>>,
        app: AppHandle,
    ) {
        info!("handy-keys manager thread started");

        // Create the HotkeyManager in this thread, reporting the outcome.
        let manager = match HotkeyManager::new_with_blocking() {
            Ok(m) => {
                let _ = ready_tx.send(Ok(()));
                m
            }
            Err(e) => {
                error!("Failed to create HotkeyManager: {}", e);
                let _ = ready_tx.send(Err(format!("Failed to create HotkeyManager: {}", e)));
                return;
            }
        };

        // Maps binding IDs to HotkeyIds and hotkey strings
        let mut binding_to_hotkey: HashMap<String, HotkeyId> = HashMap::new();
        let mut hotkey_to_binding: HashMap<HotkeyId, (String, String)> = HashMap::new(); // (binding_id, hotkey_string)

        loop {
            // Check for hotkey events (non-blocking)
            while let Some(event) = manager.try_recv() {
                if let Some((binding_id, hotkey_string)) = hotkey_to_binding.get(&event.id) {
                    debug!(
                        "handy-keys event: binding={}, hotkey={}, state={:?}",
                        binding_id, hotkey_string, event.state
                    );
                    let is_pressed = event.state == HotkeyState::Pressed;
                    handle_shortcut_event(&app, binding_id, hotkey_string, is_pressed);
                }
            }

            // Check for commands (non-blocking with timeout)
            match cmd_rx.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(cmd) => match cmd {
                    ManagerCommand::Register {
                        binding_id,
                        hotkey_string,
                        response,
                    } => {
                        let result = Self::do_register(
                            &manager,
                            &mut binding_to_hotkey,
                            &mut hotkey_to_binding,
                            &binding_id,
                            &hotkey_string,
                        );
                        let _ = response.send(result);
                    }
                    ManagerCommand::Unregister {
                        binding_id,
                        response,
                    } => {
                        let result = Self::do_unregister(
                            &manager,
                            &mut binding_to_hotkey,
                            &mut hotkey_to_binding,
                            &binding_id,
                        );
                        let _ = response.send(result);
                    }
                    ManagerCommand::Shutdown => {
                        info!("handy-keys manager thread shutting down");
                        break;
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // No command, continue
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    info!("Command channel disconnected, shutting down");
                    break;
                }
            }
        }

        info!("handy-keys manager thread stopped");
    }

    /// Register a hotkey
    fn do_register(
        manager: &HotkeyManager,
        binding_to_hotkey: &mut HashMap<String, HotkeyId>,
        hotkey_to_binding: &mut HashMap<HotkeyId, (String, String)>,
        binding_id: &str,
        hotkey_string: &str,
    ) -> Result<(), String> {
        let hotkey: Hotkey = hotkey_string
            .parse()
            .map_err(|e| format!("Failed to parse hotkey '{}': {}", hotkey_string, e))?;

        let id = manager
            .register(hotkey)
            .map_err(|e| format!("Failed to register hotkey: {}", e))?;

        binding_to_hotkey.insert(binding_id.to_string(), id);
        hotkey_to_binding.insert(id, (binding_id.to_string(), hotkey_string.to_string()));

        debug!(
            "Registered handy-keys shortcut: {} -> {:?}",
            binding_id, hotkey
        );
        Ok(())
    }

    /// Unregister a hotkey
    fn do_unregister(
        manager: &HotkeyManager,
        binding_to_hotkey: &mut HashMap<String, HotkeyId>,
        hotkey_to_binding: &mut HashMap<HotkeyId, (String, String)>,
        binding_id: &str,
    ) -> Result<(), String> {
        if let Some(id) = binding_to_hotkey.remove(binding_id) {
            manager
                .unregister(id)
                .map_err(|e| format!("Failed to unregister hotkey: {}", e))?;
            hotkey_to_binding.remove(&id);
            debug!("Unregistered handy-keys shortcut: {}", binding_id);
        }
        Ok(())
    }

    /// Clone the command sender out of the manager mutex. Kept separate so the
    /// blocking send/recv round-trip below runs *without* holding the lock.
    ///
    /// Refuses to hand out a sender when a prior shutdown timed out: the manager
    /// thread may be wedged, so a send/recv would block forever. Better to fail
    /// fast with "restart required" than to hang the caller.
    /// Returns the current sender together with the manager generation it
    /// belongs to, so a later timeout can tell whether it's still relevant.
    fn command_sender(&self) -> Result<(Sender<ManagerCommand>, u64), String> {
        let mgr = self.manager.lock().map_err(|_| "Failed to lock manager")?;
        if matches!(mgr.status, ManagerStatus::StopTimedOut) {
            return Err(Self::TIMED_OUT_MSG.into());
        }
        Ok((mgr.sender.clone(), mgr.generation))
    }

    /// Upper bound on how long a register/unregister round-trip may take. The
    /// manager polls its command channel on a 10ms tick and the work is trivial,
    /// so this is generous; exceeding it means the thread is wedged (e.g. stuck
    /// in a shortcut handler), not merely busy.
    const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    /// Latch the manager into the "timed out, maybe still dangerous" state after
    /// an unanswered round-trip — but ONLY if the timeout belongs to the manager
    /// generation that is still running. A stale reply from a manager that has
    /// since been shut down or replaced must not poison a healthy/stopped state.
    fn latch_timed_out(&self, generation: u64) {
        if let Ok(mut mgr) = self.manager.lock() {
            if mgr.generation == generation && matches!(mgr.status, ManagerStatus::Running(_)) {
                mgr.status = ManagerStatus::StopTimedOut;
            } else {
                debug!(
                    "ignoring stale handy-keys timeout for generation {} (current {})",
                    generation, mgr.generation
                );
            }
        }
    }

    /// Mark the manager `Stopped` after a failed `send` — generation-guarded like
    /// [`latch_timed_out`]. A broken command channel means the manager thread has
    /// dropped its receiver, i.e. it has returned/panicked and with it dropped the
    /// `HotkeyManager` (tap gone). So this is a *confirmed* stop, not "unknown":
    /// callers can safely fall back. (A stale sender from a superseded generation
    /// is ignored so it can't clobber a healthy current manager.)
    fn mark_stopped_if_current(&self, generation: u64) {
        if let Ok(mut mgr) = self.manager.lock() {
            if mgr.generation == generation && matches!(mgr.status, ManagerStatus::Running(_)) {
                mgr.status = ManagerStatus::Stopped;
                error!("handy-keys command channel closed; manager marked stopped");
            }
        }
    }

    /// Wait for a manager reply, bounded so a live-but-unresponsive thread can't
    /// hang the caller forever. On timeout, latch `StopTimedOut` for `generation`.
    fn recv_response(
        &self,
        rx: Receiver<Result<(), String>>,
        op: &str,
        generation: u64,
    ) -> Result<(), String> {
        match rx.recv_timeout(Self::RESPONSE_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.latch_timed_out(generation);
                error!(
                    "handy-keys {} did not get a manager reply within {:?}; \
                     thread may be wedged — restart required",
                    op,
                    Self::RESPONSE_TIMEOUT
                );
                Err(Self::TIMED_OUT_MSG.into())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("handy-keys manager thread is gone (during {})", op))
            }
        }
    }

    /// Register a shortcut binding
    pub fn register(&self, binding: &ShortcutBinding) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        let (sender, generation) = self.command_sender()?;
        if sender
            .send(ManagerCommand::Register {
                binding_id: binding.id.clone(),
                hotkey_string: binding.current_binding.clone(),
                response: tx,
            })
            .is_err()
        {
            self.mark_stopped_if_current(generation);
            return Err("handy-keys manager channel closed; manager has stopped".into());
        }

        self.recv_response(rx, "register", generation)
    }

    /// Unregister a shortcut binding
    pub fn unregister(&self, binding: &ShortcutBinding) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        let (sender, generation) = self.command_sender()?;
        if sender
            .send(ManagerCommand::Unregister {
                binding_id: binding.id.clone(),
                response: tx,
            })
            .is_err()
        {
            self.mark_stopped_if_current(generation);
            return Err("handy-keys manager channel closed; manager has stopped".into());
        }

        self.recv_response(rx, "unregister", generation)
    }

    /// Start recording mode for a specific binding
    pub fn start_recording(&self, app: &AppHandle, binding_id: String) -> Result<(), String> {
        if let Some(reason) = capture_start_blocked(
            self.health(),
            self.capture_teardown_failed.load(Ordering::SeqCst),
            self.is_recording.load(Ordering::SeqCst),
        ) {
            return Err(reason.into());
        }

        // Retire the previous session BEFORE anything a leftover loop could
        // read. Bumping the generation first means a thread still winding down
        // sees a stale generation on its next tick and exits without ever
        // reaching the listener published below — publishing first would leave
        // a window in which it could consume this session's key events.
        let generation = self.recording_generation.fetch_add(1, Ordering::SeqCst) + 1;

        // Create a new keyboard listener for recording
        let listener = KeyboardListener::new()
            .map_err(|e| format!("Failed to create keyboard listener: {}", e))?;

        {
            let mut recording = self
                .recording_listener
                .lock()
                .map_err(|_| "Failed to lock recording_listener")?;
            *recording = Some(listener);
        }
        {
            let mut binding = self
                .recording_binding_id
                .lock()
                .map_err(|_| "Failed to lock recording_binding_id")?;
            *binding = Some(binding_id);
        }

        self.is_recording.store(true, Ordering::SeqCst);
        self.recording_running.store(true, Ordering::SeqCst);

        // Start a thread to emit key events to the frontend
        let app_clone = app.clone();
        let recording_running = Arc::clone(&self.recording_running);
        let handle = thread::spawn(move || {
            Self::recording_loop(app_clone, recording_running, generation);
        });
        if let Ok(mut slot) = self.recording_thread.lock() {
            *slot = Some(handle);
        }

        debug!("Started handy-keys recording mode");
        Ok(())
    }

    /// Recording loop - emits key events to frontend during recording
    fn recording_loop(app: AppHandle, running: Arc<AtomicBool>, generation: u64) {
        while running.load(Ordering::SeqCst) {
            let event = {
                let state = match app.try_state::<HandyKeysState>() {
                    Some(s) => s,
                    None => break,
                };
                // Checked before every read: a later session may have installed
                // its own listener while this loop was still winding down, and
                // stealing its events would break shortcut capture.
                if state.recording_generation.load(Ordering::SeqCst) != generation {
                    debug!("Recording loop {generation} retired by a newer session");
                    break;
                }
                let listener = state.recording_listener.lock().ok();
                listener.as_ref().and_then(|l| l.as_ref()?.try_recv())
            };

            if let Some(key_event) = event {
                // Re-check before emitting: a new session may have been claimed
                // while this event was being read, and delivering it now would
                // inject a stale key into that session's capture.
                let retired = app
                    .try_state::<HandyKeysState>()
                    .is_none_or(|s| s.recording_generation.load(Ordering::SeqCst) != generation);
                if retired {
                    debug!("Dropping key event from retired recording loop {generation}");
                    break;
                }
                // Convert to frontend-friendly format
                let frontend_event = FrontendKeyEvent {
                    modifiers: modifiers_to_strings(key_event.modifiers),
                    key: key_event.key.map(|k| k.to_string().to_lowercase()),
                    is_key_down: key_event.is_key_down,
                    hotkey_string: key_event
                        .as_hotkey()
                        .map(|h| h.to_handy_string())
                        .unwrap_or_default(),
                };

                // Emit to frontend
                if let Err(e) = app.emit("handy-keys-event", &frontend_event) {
                    error!("Failed to emit key event: {}", e);
                }
            } else {
                thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        debug!("Recording loop ended");
    }

    /// Stop recording mode.
    ///
    /// Returns `Err` if the capture loop could not be confirmed stopped: it
    /// polls the listener, so a thread still running after the flag is cleared
    /// means a second input listener may still be live. Callers must treat that
    /// as unsafe rather than as a clean stop.
    pub fn stop_recording(&self) -> Result<(), String> {
        self.is_recording.store(false, Ordering::SeqCst);
        self.recording_running.store(false, Ordering::SeqCst);

        {
            let mut recording = self
                .recording_listener
                .lock()
                .map_err(|_| "Failed to lock recording_listener")?;
            *recording = None;
        }
        {
            let mut binding = self
                .recording_binding_id
                .lock()
                .map_err(|_| "Failed to lock recording_binding_id")?;
            *binding = None;
        }

        // Join outside the locks above: the loop takes `recording_listener` on
        // every tick, so waiting for it while holding that lock would deadlock.
        let handle = self
            .recording_thread
            .lock()
            .map_err(|_| "Failed to lock recording_thread")?
            .take();
        if let Some(handle) = handle {
            if !Self::join_with_timeout(handle) {
                // Latch: the thread may still hold an input listener, so no
                // later capture may start until the app restarts.
                self.capture_teardown_failed.store(true, Ordering::SeqCst);
                error!("handy-keys key-capture thread did not stop within 500ms");
                return Err(Self::CAPTURE_TIMED_OUT_MSG.into());
            }
        }

        debug!("Stopped handy-keys recording mode");
        Ok(())
    }
}

impl Drop for HandyKeysState {
    fn drop(&mut self) {
        // Tear down the manager thread + event tap with a bounded join, so a
        // wedged thread can't hang app exit (observed in a prior watchdog/abort
        // during NSApplication terminate). Drop can't propagate, so just log if
        // the tap may have outlived us — process exit will reap it regardless.
        if let Err(e) = self.shutdown() {
            error!("handy-keys shutdown during drop: {}", e);
        }
    }
}

/// Why a shortcut capture may not start, if it may not.
///
/// Fail closed on both counts: a manager that is not confirmed `Running` may
/// still have a live event tap, and a latched teardown failure means a capture
/// thread we never saw die may still hold an input listener. Either way a new
/// listener would be a second one, so the user is told to restart instead.
fn capture_start_blocked(
    health: HookHealth,
    teardown_latched: bool,
    already_recording: bool,
) -> Option<&'static str> {
    if health != HookHealth::Running {
        return Some(
            "handy-keys is not in a healthy state (restart Handy before recording a shortcut)",
        );
    }
    if teardown_latched {
        return Some(HandyKeysState::CAPTURE_TIMED_OUT_MSG);
    }
    if already_recording {
        return Some("Already recording");
    }
    None
}

/// Convert handy-keys Modifiers to a list of strings
fn modifiers_to_strings(modifiers: handy_keys::Modifiers) -> Vec<String> {
    let mut result = Vec::new();

    if modifiers.contains(handy_keys::Modifiers::CTRL) {
        result.push("ctrl".to_string());
    }
    if modifiers.contains(handy_keys::Modifiers::OPT) {
        #[cfg(target_os = "macos")]
        result.push("option".to_string());
        #[cfg(not(target_os = "macos"))]
        result.push("alt".to_string());
    }
    if modifiers.contains(handy_keys::Modifiers::SHIFT) {
        result.push("shift".to_string());
    }
    if modifiers.contains(handy_keys::Modifiers::CMD) {
        #[cfg(target_os = "macos")]
        result.push("command".to_string());
        #[cfg(not(target_os = "macos"))]
        result.push("super".to_string());
    }
    if modifiers.contains(handy_keys::Modifiers::FN) {
        result.push("fn".to_string());
    }

    result
}

/// Validate a shortcut string for the HandyKeys implementation.
/// HandyKeys is more permissive: allows modifier-only combos and the fn key.
pub fn validate_shortcut(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("Shortcut cannot be empty".into());
    }
    // HandyKeys accepts modifier-only, key-only, and modifier+key combos
    // Just verify the string is parseable
    raw.parse::<Hotkey>()
        .map(|_| ())
        .map_err(|e| format!("Invalid shortcut for HandyKeys: {}", e))
}

/// Register all of the user's current (non-cancel, non-empty) bindings against
/// the given state. Shared by first-time init and by [`HandyKeysState::restart`].
fn register_current_bindings(app: &AppHandle, state: &HandyKeysState) -> HookHealth {
    let default_bindings = settings::get_default_settings().bindings;
    let user_settings = settings::load_or_create_app_settings(app);

    // Register all bindings except cancel (which is dynamic)
    for (id, default_binding) in default_bindings {
        if id == "cancel" {
            continue;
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
        // quietly rather than letting the parser reject "" as an error.
        if binding.current_binding.trim().is_empty() {
            debug!("Shortcut '{}' is unbound; skipping registration", id);
            continue;
        }

        if let Err(e) = state.register(&binding) {
            error!("Failed to register handy-keys shortcut {}: {}", id, e);
        }
    }

    // Report the manager's health *after* the registration pass: a register
    // round-trip may have latched StopTimedOut (Unknown) or a send failure may
    // have marked it Stopped. Callers decide whether the backend is usable.
    state.health()
}

/// Initialize handy-keys shortcuts (startup path): create the manager state,
/// register the user's current bindings, and report whether the backend is
/// actually usable. Returns a classified [`BringUpError`] so the caller honors
/// the same invariant as the runtime switch — never persisting Tauri while the
/// HandyKeys hook state is `Unknown`.
pub fn init_shortcuts(app: &AppHandle) -> Result<(), BringUpError> {
    let state = match HandyKeysState::new(app.clone()) {
        Ok(s) => s,
        // Unknown: latch a poison sentinel (see init_state_only) before bubbling.
        Err(BringUpError::Unknown(msg)) => {
            app.manage(HandyKeysState::new_unknown());
            return Err(BringUpError::Unknown(msg));
        }
        Err(e) => return Err(e),
    };

    let health = register_current_bindings(app, &state);
    app.manage(state);

    match health {
        HookHealth::Running => {
            info!("handy-keys shortcuts initialized");
            Ok(())
        }
        HookHealth::Stopped => Err(BringUpError::Failed(
            "HandyKeys manager stopped during startup registration".into(),
        )),
        HookHealth::Unknown => Err(BringUpError::Unknown(
            HandyKeysState::TIMED_OUT_MSG.to_string(),
        )),
    }
}

/// Create and manage the handy-keys state *without* registering any bindings.
/// Used by the runtime backend switch, where the caller registers bindings
/// through the validated path afterwards. Errors if state is already managed
/// (the caller should `restart()` the existing instance instead).
pub fn init_state_only(app: &AppHandle) -> Result<(), BringUpError> {
    if app.try_state::<HandyKeysState>().is_some() {
        return Err(BringUpError::Failed(
            "HandyKeysState already initialized".into(),
        ));
    }
    match HandyKeysState::new(app.clone()) {
        Ok(state) => {
            app.manage(state);
            info!("handy-keys state initialized (bindings registered separately)");
            Ok(())
        }
        // Hook state unknown: install a poison sentinel so health() reports
        // Unknown rather than callers seeing "no managed state" and assuming
        // a clean, tap-free fallback is safe.
        Err(BringUpError::Unknown(msg)) => {
            app.manage(HandyKeysState::new_unknown());
            Err(BringUpError::Unknown(msg))
        }
        // Clean failure: no tap exists, no state needed.
        Err(e) => Err(e),
    }
}

/// Register the cancel shortcut (called when recording starts)
pub fn register_cancel_shortcut(app: &AppHandle) {
    // Disabled on Linux due to instability
    #[cfg(target_os = "linux")]
    {
        let _ = app;
        return;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(cancel_binding) = get_settings(&app_clone).bindings.get("cancel").cloned() {
                // An unbound cancel is valid; skip rather than letting the parser
                // reject "" (the dynamic cancel path bypasses the mod.rs guard).
                if cancel_binding.current_binding.trim().is_empty() {
                    return;
                }
                if let Some(state) = app_clone.try_state::<HandyKeysState>() {
                    if let Err(e) = state.register(&cancel_binding) {
                        error!("Failed to register cancel shortcut: {}", e);
                    }
                }
            }
        });
    }
}

/// Unregister the cancel shortcut (called when recording stops)
pub fn unregister_cancel_shortcut(app: &AppHandle) {
    #[cfg(target_os = "linux")]
    {
        let _ = app;
        return;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(cancel_binding) = get_settings(&app_clone).bindings.get("cancel").cloned() {
                if let Some(state) = app_clone.try_state::<HandyKeysState>() {
                    let _ = state.unregister(&cancel_binding);
                }
            }
        });
    }
}

/// Register a shortcut
pub fn register_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    let state = app
        .try_state::<HandyKeysState>()
        .ok_or("HandyKeysState not initialized")?;
    state.register(&binding)
}

/// Unregister a shortcut
pub fn unregister_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    let state = app
        .try_state::<HandyKeysState>()
        .ok_or("HandyKeysState not initialized")?;
    state.unregister(&binding)
}

/// Start key recording mode
#[tauri::command]
#[specta::specta]
pub fn start_handy_keys_recording(app: AppHandle, binding_id: String) -> Result<(), String> {
    let settings = get_settings(&app);
    if settings.keyboard_implementation != settings::KeyboardImplementation::HandyKeys {
        return Err("handy-keys is not the active keyboard implementation".into());
    }

    // While Secure Input is active the tap receives no KeyDown/KeyUp, so the
    // recorder would silently capture just the modifier and overwrite the
    // binding with it (issue #1578). Refuse instead; the frontend maps this
    // marker to a localized explanation, and the noted impact makes the
    // warning banner appear with the full story.
    if crate::secure_input::is_enabled_now() {
        crate::secure_input::note_recorder_blocked(&app);
        return Err("secure-input-active".into());
    }

    let state = app
        .try_state::<HandyKeysState>()
        .ok_or("HandyKeysState not initialized")?;

    // Suspend every registered shortcut so a combo that overlaps an existing
    // binding can't fire it (or have its keys swallowed) mid-capture.
    super::suspend_all_shortcuts(&app);

    let result = state.start_recording(&app, binding_id);
    if result.is_err() {
        super::resume_all_shortcuts(&app);
    }
    result
}

/// Stop key recording mode
#[tauri::command]
#[specta::specta]
pub fn stop_handy_keys_recording(app: AppHandle) -> Result<(), String> {
    let settings = get_settings(&app);
    if settings.keyboard_implementation != settings::KeyboardImplementation::HandyKeys {
        return Err("handy-keys is not the active keyboard implementation".into());
    }

    let state = app
        .try_state::<HandyKeysState>()
        .ok_or("HandyKeysState not initialized")?;

    // Restore shortcuts from settings regardless of how recording ended.
    // A commit has already registered the new binding via change_binding;
    // re-registering it here fails cleanly and is ignored.
    let result = state.stop_recording();
    super::resume_all_shortcuts(&app);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state whose manager is already stopped, so `shutdown` reaches its
    /// result on the capture-teardown rules alone.
    fn stopped_state() -> HandyKeysState {
        let (tx, _rx) = mpsc::channel::<ManagerCommand>();
        HandyKeysState {
            manager: Mutex::new(ManagerChannel {
                sender: tx,
                status: ManagerStatus::Stopped,
                generation: 0,
            }),
            recording_listener: Mutex::new(None),
            recording_thread: Mutex::new(None),
            is_recording: AtomicBool::new(false),
            recording_binding_id: Mutex::new(None),
            recording_running: Arc::new(AtomicBool::new(false)),
            recording_generation: Arc::new(AtomicU64::new(0)),
            capture_teardown_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn shutdown_is_clean_when_no_capture_teardown_failed() {
        let state = stopped_state();
        assert!(state.shutdown().is_ok());
    }

    /// A capture teardown that timed out earlier latches. Every later shutdown
    /// must keep reporting the hazard rather than find an empty thread slot and
    /// call it clean — the listener we never saw die may still be live.
    #[test]
    fn shutdown_rejects_while_a_capture_teardown_is_latched() {
        let state = stopped_state();
        state.capture_teardown_failed.store(true, Ordering::SeqCst);

        assert_eq!(
            state.shutdown().unwrap_err(),
            HandyKeysState::CAPTURE_TIMED_OUT_MSG,
            "a latched teardown can never be reported clean"
        );
        assert!(
            state.shutdown().is_err(),
            "and it stays latched until the app restarts"
        );
    }

    #[test]
    fn capture_starts_only_on_a_healthy_idle_hook() {
        assert_eq!(
            capture_start_blocked(HookHealth::Running, false, false),
            None
        );
    }

    /// A teardown we could not confirm may have left an input listener alive.
    /// Starting another capture over it is exactly what must not happen, so the
    /// latch holds until the app restarts.
    #[test]
    fn a_latched_teardown_failure_blocks_every_later_capture() {
        assert_eq!(
            capture_start_blocked(HookHealth::Running, true, false),
            Some(HandyKeysState::CAPTURE_TIMED_OUT_MSG),
            "the user must be told to restart, not silently handed a broken capture"
        );
    }

    #[test]
    fn an_unhealthy_hook_blocks_capture_before_anything_else() {
        for latched in [false, true] {
            assert!(capture_start_blocked(HookHealth::Stopped, latched, false).is_some());
            assert!(capture_start_blocked(HookHealth::Unknown, latched, false).is_some());
        }
    }

    #[test]
    fn a_second_capture_is_refused_while_one_is_running() {
        assert_eq!(
            capture_start_blocked(HookHealth::Running, false, true),
            Some("Already recording")
        );
    }
}
