/**
 * What makes this build its own app rather than Handy, all set in
 * `src-tauri/tauri.conf.json` and passed in by `vite.config.ts`.
 */
export const APP_NAME: string = __APP_NAME__;

/** False while the app has no update channel of its own (no endpoint). */
export const HAS_UPDATE_CHANNEL: boolean = __HAS_UPDATE_CHANNEL__;

/** The project this app is built on, named only where it is credited. */
export const UPSTREAM = {
  name: "Handy",
  url: "https://github.com/cjpais/Handy",
  donateUrl: "https://handy.computer/donate",
} as const;

/** Upstream's texts, with this app's name in place of its own. */
export function withAppName<T>(texts: T): T {
  if (typeof texts === "string") {
    return texts.split(UPSTREAM.name).join(APP_NAME) as T;
  }
  if (texts && typeof texts === "object") {
    return Object.fromEntries(
      Object.entries(texts).map(([key, value]) => [key, withAppName(value)]),
    ) as T;
  }
  return texts;
}
