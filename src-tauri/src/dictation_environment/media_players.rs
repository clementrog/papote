//! Music, Spotify and VLC: paused while you dictate when they are playing,
//! and played again afterwards only if Handy paused them.
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.
use std::collections::HashSet;
use std::process::Command;

use log::{info, warn};
use objc2_app_kit::NSWorkspace;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum MediaPlayer {
    Music,
    Spotify,
    Vlc,
}

impl MediaPlayer {
    const ALL: [Self; 3] = [Self::Music, Self::Spotify, Self::Vlc];

    fn name(self) -> &'static str {
        match self {
            Self::Music => "Music",
            Self::Spotify => "Spotify",
            Self::Vlc => "VLC",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|player| player.name() == name)
    }

    fn from_bundle_id(bundle_id: &str) -> Option<Self> {
        match bundle_id {
            "com.apple.Music" => Some(Self::Music),
            "com.spotify.client" => Some(Self::Spotify),
            "org.videolan.vlc" => Some(Self::Vlc),
            _ => None,
        }
    }

    /// The AppleScript condition that is true while the player is playing.
    fn playing_clause(self) -> &'static str {
        match self {
            Self::Music | Self::Spotify => "player state is playing",
            Self::Vlc => "playing",
        }
    }

    fn pause_fragment(self) -> String {
        let name = self.name();
        let playing = self.playing_clause();
        format!(
            "\ntry\n  if application \"{name}\" is running then\n    tell application \"{name}\"\n      if {playing} then\n        pause\n        set end of pausedPlayers to \"{name}\"\n      end if\n    end tell\n  end if\nend try\n"
        )
    }

    fn resume_fragment(self) -> String {
        let name = self.name();
        format!(
            "try\n  if application \"{name}\" is running then tell application \"{name}\" to play\nend try"
        )
    }
}

/// Pauses the running players that are playing; returns those it paused.
pub(crate) fn pause() -> Vec<MediaPlayer> {
    let running = running_players();
    if running.is_empty() {
        return Vec::new();
    }
    let script = pause_script(&running);
    let Ok(output) = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        warn!(
            "Could not pause media while recording: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Vec::new();
    }
    let paused: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .split(',')
        .map(str::trim)
        .filter_map(MediaPlayer::from_name)
        .collect();
    if !paused.is_empty() {
        info!("Paused media while recording: {paused:?}");
    }
    paused
}

/// Plays again the players `pause` returned that still run.
pub(crate) fn resume(players: &[MediaPlayer]) {
    let running = running_players();
    let script = players
        .iter()
        .filter(|player| running.contains(player))
        .map(|player| player.resume_fragment())
        .collect::<Vec<_>>()
        .join("\n");
    if script.is_empty() {
        return;
    }
    match Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
    {
        Ok(output) if output.status.success() => {
            info!("Resumed media after recording: {players:?}")
        }
        Ok(output) => warn!(
            "Could not resume media after recording: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => warn!("Could not resume media after recording: {error}"),
    }
}

fn running_players() -> HashSet<MediaPlayer> {
    objc2::rc::autoreleasepool(|_| {
        NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .filter_map(|application| {
                MediaPlayer::from_bundle_id(&application.bundleIdentifier()?.to_string())
            })
            .collect()
    })
}

/// Only players already running are named: naming one in a `tell` would
/// launch it.
fn pause_script(players: &HashSet<MediaPlayer>) -> String {
    let mut script = String::from("set pausedPlayers to {}\n");
    for player in MediaPlayer::ALL {
        if players.contains(&player) {
            script.push_str(&player.pause_fragment());
        }
    }
    script.push_str("return pausedPlayers\n");
    script
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_script_never_resolves_players_that_are_not_running() {
        let players = HashSet::from([MediaPlayer::Music, MediaPlayer::Spotify]);

        let script = pause_script(&players);

        assert!(script.contains("application \"Music\""));
        assert!(script.contains("application \"Spotify\""));
        assert!(!script.contains("application \"VLC\""));

        let script = pause_script(&HashSet::from([MediaPlayer::Vlc]));

        assert_eq!(
            script,
            r#"set pausedPlayers to {}

try
  if application "VLC" is running then
    tell application "VLC"
      if playing then
        pause
        set end of pausedPlayers to "VLC"
      end if
    end tell
  end if
end try
return pausedPlayers
"#
        );
        assert!(!script.contains("player state is playing"));
        assert!(pause_script(&HashSet::from([MediaPlayer::Music]))
            .contains("if player state is playing then"));
    }
}
