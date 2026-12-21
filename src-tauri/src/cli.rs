use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone, Default)]
#[command(about = concat!(env!("APP_NAME"), " - Speech to Text"))]
pub struct CliArgs {
    /// Start with the main window hidden
    #[arg(long)]
    pub start_hidden: bool,

    /// Disable the system tray icon
    #[arg(long)]
    pub no_tray: bool,

    /// Toggle transcription on/off (sent to the running instance, or starts
    /// recording once Handy has launched)
    #[arg(long)]
    pub toggle_transcription: bool,

    /// Toggle transcription with post-processing on/off (sent to the running
    /// instance, or starts recording once Handy has launched)
    #[arg(long)]
    pub toggle_post_process: bool,

    /// Cancel the current operation (sent to the running instance; does
    /// nothing if Handy isn't running yet)
    #[arg(long)]
    pub cancel: bool,

    /// Route this --toggle-post-process action to a specific prompt id.
    /// Runtime-only: it applies to the dictation this invocation starts and
    /// never changes the saved prompt selection.
    #[arg(long)]
    pub prompt_id: Option<String>,

    /// Route this --toggle-post-process action to a post-process provider id
    /// (e.g. anthropic) instead of the selected one. Runtime-only, like
    /// --prompt-id; --model then names that provider's model.
    #[arg(long, value_name = "ID")]
    pub provider: Option<String>,

    /// Enable debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// When the hotkey was pressed, in milliseconds since the Unix epoch, as
    /// stamped by the script that relays it. Used only to add the relay's own
    /// delay to the dictation timing line
    #[arg(long, value_name = "EPOCH_MS", hide = true)]
    pub pressed_at: Option<u64>,

    /// Transcribe this WAV (16 kHz mono) headlessly and exit. Runs the same
    /// batch transcription path as the app — no mic, no silence removal, no
    /// download (the model must already be installed). Long audio is still
    /// chunked at pauses, as in the app.
    #[arg(short = 'f', long, value_name = "WAV")]
    pub transcribe_file: Option<PathBuf>,

    /// Model id to load for --transcribe-file (default: the selected model).
    /// With --toggle-post-process it instead selects the post-process model for
    /// the active provider — runtime-only, applying to the dictation this
    /// invocation starts without changing saved settings.
    #[arg(long)]
    pub model: Option<String>,

    /// Hard-select the compute device for --transcribe-file by its registry
    /// index (see --list-devices). Omit to use the persisted accelerator
    /// setting. transcribe-cpp (whisper-family) models only.
    #[arg(long, value_name = "N")]
    pub device_index: Option<usize>,

    /// List the transcribe-cpp compute devices (with indices) and exit.
    #[arg(long)]
    pub list_devices: bool,

    /// List the available models (with ids) and exit. Pass an id to --model.
    /// Honors --json for machine-readable output.
    #[arg(long)]
    pub list_models: bool,

    /// Repeat the transcription N times (best_ms reports the fastest run).
    #[arg(long, value_name = "N")]
    pub repeat: Option<usize>,

    /// Print which apps hold the microphone and which play sound right now,
    /// and the output device, then exit. Read-only (macOS): run it before a
    /// test recording to see whether a call or music would be muted or
    /// paused. Honors --json.
    #[arg(long)]
    pub microphone_apps: bool,

    /// Emit --transcribe-file (or --list-models, --microphone-apps) results as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Value for `flag` in raw forwarded argv, accepting both `--flag value` and
/// `--flag=value`. The single-instance handler sees the second instance's
/// args verbatim (not a parsed `CliArgs`), so it needs its own lookup.
pub fn cli_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().filter(|v| !v.starts_with("--")).cloned();
        }
        if let Some(v) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::cli_value;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cli_value_accepts_space_and_equals_forms() {
        let a = args(&["--prompt-id", "x", "--toggle-post-process"]);
        assert_eq!(cli_value(&a, "--prompt-id").as_deref(), Some("x"));
        assert_eq!(
            cli_value(&args(&["--prompt-id=x"]), "--prompt-id").as_deref(),
            Some("x")
        );
        let a = args(&["--model=gpt-4o", "--prompt-id", "y"]);
        assert_eq!(cli_value(&a, "--model").as_deref(), Some("gpt-4o"));
        assert_eq!(cli_value(&a, "--prompt-id").as_deref(), Some("y"));
    }

    #[test]
    fn cli_value_ignores_missing_or_flag_shaped_values() {
        let a = args(&["--prompt-id", "--toggle-post-process"]);
        assert_eq!(cli_value(&a, "--prompt-id"), None);
        assert_eq!(
            cli_value(&args(&["--prompt-identity=x"]), "--prompt-id"),
            None
        );
        assert_eq!(cli_value(&args(&[]), "--model"), None);
    }
}
