import Foundation

// Stub implementation used when the build SDK does not provide the
// SpeechAnalyzer / SpeechTranscriber API (macOS < 26) or when live subtitles
// are force-disabled at build time via HANDY_NO_LIVE_STT=1.
//
// Every entry point is a no-op so the Rust side links cleanly and the feature
// reports itself as unavailable, leaving normal dictation untouched.

@_cdecl("handy_live_stt_available")
public func handy_live_stt_available(_ locale: UnsafePointer<CChar>?, _ allowDownload: Bool) -> Bool {
    return false
}

@_cdecl("handy_live_stt_start")
public func handy_live_stt_start(
    _ locale: UnsafePointer<CChar>?,
    _ callback: (@convention(c) (UnsafePointer<CChar>?, Bool) -> Void)?
) -> Bool {
    return false
}

@_cdecl("handy_live_stt_feed")
public func handy_live_stt_feed(_ samples: UnsafePointer<Float>?, _ len: Int) {
    // no-op
}

@_cdecl("handy_live_stt_stop")
public func handy_live_stt_stop() {
    // no-op
}
