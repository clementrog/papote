#ifndef live_stt_bridge_h
#define live_stt_bridge_h

#include <stdbool.h>
#include <stddef.h>

// C-compatible bridge for the live draft-subtitle transcriber (macOS only).
//
// The Swift side exports the functions below via @_cdecl. Partial/final
// transcription updates are delivered through a C callback supplied to
// `handy_live_stt_start`. The callback receives a UTF-8, NUL-terminated string
// that is only valid for the duration of the call (the Rust side copies it).

#ifdef __cplusplus
extern "C" {
#endif

// Partial subtitle callback. `text` is a UTF-8 NUL-terminated string valid only
// during the call. `is_final` is true once the engine has finalized that span.
typedef void (*HandyLiveSubtitleCallback)(const char *text, bool is_final);

// Returns true when an on-device live transcriber is usable on this OS build
// for `locale`. Missing on-device assets are fetched in the background only
// when `allow_download` is true; otherwise the locale stays unavailable.
bool handy_live_stt_available(const char *locale, bool allow_download);

// Starts a live transcription session for `locale` (e.g. "en-US", "fr-FR", or
// "auto"/NULL for the current system locale). Returns true if a session was
// started. Setup continues asynchronously; feeding audio before setup completes
// is safe (early audio is dropped).
bool handy_live_stt_start(const char *locale, HandyLiveSubtitleCallback callback);

// Feeds mono 16 kHz Float32 PCM into the active session. No-op when idle.
void handy_live_stt_feed(const float *samples, size_t len);

// Stops and tears down the active session. No-op when idle.
void handy_live_stt_stop(void);

#ifdef __cplusplus
}
#endif

#endif /* live_stt_bridge_h */
