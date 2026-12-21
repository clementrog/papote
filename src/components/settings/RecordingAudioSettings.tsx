import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { commands } from "@/bindings";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { SettingContainer } from "../ui/SettingContainer";
import { Button } from "../ui/Button";
import { useSettings } from "../../hooks/useSettings";

interface Props {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

/** With "Mute While Recording" on: lower the output instead of muting it. */
export const LowerVolumeInsteadOfMute: React.FC<Props> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const muteEnabled = getSetting("mute_while_recording") ?? false;

    return (
      <ToggleSwitch
        checked={getSetting("lower_volume_instead_of_mute") ?? true}
        onChange={(enabled) =>
          updateSetting("lower_volume_instead_of_mute", enabled)
        }
        isUpdating={isUpdating("lower_volume_instead_of_mute")}
        disabled={!muteEnabled}
        label={t("settings.sound.lowerVolumeInsteadOfMute.label")}
        description={t("settings.sound.lowerVolumeInsteadOfMute.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      />
    );
  },
);

/** Pause Music, Spotify, VLC and a playing browser while recording. */
export const PauseMediaWhileRecording: React.FC<Props> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const pauseEnabled = getSetting("pause_media_while_recording") ?? true;

    return (
      <>
        <ToggleSwitch
          checked={pauseEnabled}
          onChange={(enabled) =>
            updateSetting("pause_media_while_recording", enabled)
          }
          isUpdating={isUpdating("pause_media_while_recording")}
          label={t("settings.sound.pauseMediaWhileRecording.label")}
          description={t("settings.sound.pauseMediaWhileRecording.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        />
        {pauseEnabled && (
          <BrowserPausePermission
            descriptionMode={descriptionMode}
            grouped={grouped}
          />
        )}
      </>
    );
  },
);

/**
 * Pausing a browser needs the macOS System Audio Recording consent, to hear
 * that the pause worked. Handy never asks for it during a dictation, so the
 * prompt comes only from this button.
 */
const BrowserPausePermission: React.FC<Props> = ({
  descriptionMode = "tooltip",
  grouped = false,
}) => {
  const { t } = useTranslation();
  const [permission, setPermission] = useState<string | null>(null);

  const refresh = useCallback(() => {
    commands
      .getBrowserPausePermission()
      .then(setPermission)
      .catch(() => setPermission(null));
  }, []);

  useEffect(() => {
    refresh();
    // The answer arrives after the macOS prompt closes, or after a change in
    // System Settings: check again when the window regains focus.
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [refresh]);

  if (permission === null || permission === "unsupported") {
    return null;
  }

  const ask = async () => {
    await commands.requestBrowserPausePermission();
    // TCC answers asynchronously; poll briefly in case focus never changes.
    for (const delay of [1000, 3000, 8000]) {
      setTimeout(refresh, delay);
    }
  };

  return (
    <SettingContainer
      title={t("settings.sound.browserPause.title")}
      description={t("settings.sound.browserPause.description")}
      descriptionMode={descriptionMode}
      grouped={grouped}
    >
      {permission === "granted" ? (
        <span className="text-sm text-mid-gray">
          {t("settings.sound.browserPause.granted")}
        </span>
      ) : permission === "not_determined" ? (
        <Button variant="secondary" size="sm" onClick={ask}>
          {t("settings.sound.browserPause.allow")}
        </Button>
      ) : (
        <span className="text-sm text-mid-gray max-w-60 text-right">
          {t("settings.sound.browserPause.denied")}
        </span>
      )}
    </SettingContainer>
  );
};
