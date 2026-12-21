import React from "react";
import { useTranslation } from "react-i18next";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { useSettings } from "../../hooks/useSettings";

interface SpokenSymbolsProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

export const SpokenSymbols: React.FC<SpokenSymbolsProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const enabled = getSetting("spoken_symbols_enabled") ?? true;

    return (
      <ToggleSwitch
        checked={enabled}
        onChange={(nextEnabled) =>
          updateSetting("spoken_symbols_enabled", nextEnabled)
        }
        isUpdating={isUpdating("spoken_symbols_enabled")}
        label={t("settings.advanced.spokenSymbols.title")}
        description={t("settings.advanced.spokenSymbols.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      />
    );
  },
);
