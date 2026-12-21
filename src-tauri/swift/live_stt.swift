import AVFoundation
import Foundation
import Speech

// Live draft-subtitle transcriber built on the macOS 26 SpeechAnalyzer /
// SpeechTranscriber on-device API.
//
// This is intentionally best-effort: anything that fails (unsupported OS,
// missing locale assets, denied permission, conversion errors) results in the
// session producing no subtitles rather than crashing. The Rust side treats a
// silent session as "feature unavailable" and normal dictation is unaffected.

private typealias SubtitleCallback = @convention(c) (UnsafePointer<CChar>?, Bool) -> Void

private let sessionLock = NSLock()
// Held as AnyObject so the global itself does not need an @available annotation.
private var activeSession: AnyObject?

private func logLive(_ message: String) {
    FileHandle.standardError.write("[live-stt] \(message)\n".data(using: .utf8)!)
}

/// The on-device recogniser a draft runs on.
///
/// SpeechTranscriber with `fastResults` comes first because its draft is the
/// steadiest and the one closest to the pasted text. Replaying 13 saved
/// dictations at real speed (7 French, 6 English), the draft on
/// screen at stop held 0.92 of Whisper's words against 0.86 for the
/// dictation recogniser, and 0.92 of the words it showed agreed with
/// Whisper's against 0.87. The dictation recogniser rewrote the end of the
/// line 366 times over those clips (133 in one), SpeechTranscriber 19; those
/// rewrites are what made the draft look unreliable. The price is lag: a word showed a median of 0.59 s after it was spoken in
/// French and 0.71 s in English, against 0.40 s and 0.48 s. Without
/// `fastResults` SpeechTranscriber reports in bursts seconds apart. To prefer
/// the faster draft, swap the two branches of `make`. The dictation
/// recogniser also covers locales SpeechTranscriber lacks.
/// Draft only: the pasted text never comes from either.
@available(macOS 26.0, *)
private enum DraftRecogniser {
    case dictation(DictationTranscriber)
    case speech(SpeechTranscriber)

    var module: any SpeechModule {
        switch self {
        case .dictation(let transcriber): return transcriber
        case .speech(let transcriber): return transcriber
        }
    }

    var name: String {
        switch self {
        case .dictation: return "dictation"
        case .speech: return "speech"
        }
    }

    static func make(for requested: Locale) async -> (recogniser: DraftRecogniser, locale: Locale)? {
        if let locale = LiveSTTSession.matchedLocale(
            for: requested, in: await SpeechTranscriber.supportedLocales)
        {
            let transcriber = SpeechTranscriber(
                locale: locale,
                transcriptionOptions: [],
                reportingOptions: [.volatileResults, .fastResults],
                attributeOptions: []
            )
            return (.speech(transcriber), locale)
        }
        if let locale = LiveSTTSession.matchedLocale(
            for: requested, in: await DictationTranscriber.supportedLocales)
        {
            let transcriber = DictationTranscriber(
                locale: locale,
                contentHints: [],
                transcriptionOptions: [.punctuation],
                reportingOptions: [.volatileResults],
                attributeOptions: []
            )
            return (.dictation(transcriber), locale)
        }
        return nil
    }
}

@available(macOS 26.0, *)
private final class LiveSTTSession {
    private let callback: SubtitleCallback
    private let requestedLocale: Locale
    private let inputFormat: AVAudioFormat
    private var recogniser: DraftRecogniser?
    private var analyzer: SpeechAnalyzer?
    private var analyzerFormat: AVAudioFormat?
    private var converter: AVAudioConverter?
    private var continuation: AsyncStream<AnalyzerInput>.Continuation?
    private var resultsTask: Task<Void, Never>?
    private var setupTask: Task<Void, Never>?
    private var finished = false
    // Guards `continuation`, `pendingSamples`, `liveFeedReady` and `finished`:
    // audio is fed from the capture thread while setup completes on a Task.
    private let stateLock = NSLock()
    // Serialises conversion + yield. AVAudioConverter is not thread-safe and
    // the pre-roll flush (setup Task) can overlap a live feed (capture thread).
    private let submitLock = NSLock()
    // Live audio goes straight through only once the pre-roll has been fully
    // handed over. Until then feeds keep buffering, so nothing captured later
    // can reach the analyzer ahead of audio captured earlier.
    private var liveFeedReady = false
    // Audio captured before the analyzer was ready. Setup is asynchronous
    // (locale resolution, asset checks, format negotiation), so dropping it
    // would cost the user the first word of every dictation.
    private var pendingSamples: [Float] = []
    // ~5s at 16 kHz. Enough to cover setup; past that the oldest audio goes,
    // since a draft that far behind is no longer useful.
    private static let maxPendingSamples = 16_000 * 5
    // One-shot diagnostics so the log shows where the feed path stalls.
    private var loggedFirstFeed = false
    private var loggedBufferedBeforeReady = false

    init?(locale: Locale, callback: @escaping SubtitleCallback) {
        guard
            let inputFormat = AVAudioFormat(
                commonFormat: .pcmFormatFloat32,
                sampleRate: 16_000,
                channels: 1,
                interleaved: false
            )
        else {
            return nil
        }
        self.callback = callback
        self.requestedLocale = locale
        self.inputFormat = inputFormat
    }

    /// SpeechTranscriber rejects bare language codes (e.g. "en") with an
    /// "unsupported locale" error — it only accepts region-qualified locales it
    /// actually supports. Resolve the requested language to a supported locale.
    ///
    /// Region candidates are tried best-first. The *language's own* region wins
    /// over the locale's, because a region override (`en_US@rg=frzzzz` — US
    /// English with French formats) otherwise asks for "en-FR", finds nothing,
    /// and drops through to whatever supported English happened to be listed
    /// first — which is how a US English user ended up on "en-ZA".
    fileprivate static func matchedLocale(for requested: Locale, in supported: [Locale]) -> Locale? {
        func find(_ identifier: String) -> Locale? {
            supported.first {
                $0.identifier(.bcp47).caseInsensitiveCompare(identifier) == .orderedSame
            }
        }
        // 1. Exact match on the requested locale (e.g. the user picked "en-GB").
        if let exact = find(requested.identifier(.bcp47)) {
            return exact
        }
        guard let language = requested.language.languageCode?.identifier else {
            return nil
        }

        // Maximizing keeps the requested script, so "zh-Hant" resolves through
        // zh-Hant-TW rather than through bare "zh", whose likely region is CN
        // (Simplified). Writing system is not a preference we may silently swap.
        let maximal = Locale.Language(identifier: requested.language.maximalIdentifier)
        let script = requested.language.script?.identifier ?? maximal.script?.identifier

        /// Whether a supported locale is written in the requested script.
        /// Supported locales name a region but rarely a script ("zh-TW"), so
        /// theirs is maximized too ("zh-Hant-TW" → Hant).
        func matchesScript(_ locale: Locale) -> Bool {
            guard let script else { return true }
            let candidate =
                locale.language.script?.identifier
                ?? Locale.Language(identifier: locale.language.maximalIdentifier).script?
                    .identifier
            return candidate == nil || candidate == script
        }

        var regions: [String] = []
        func consider(_ region: String?) {
            guard let region, !regions.contains(region) else { return }
            regions.append(region)
        }
        // 2. The region carried by the language itself ("en_US" → US), which a
        //    formats-only region override does not touch.
        consider(requested.language.region?.identifier)
        // 3. CLDR's likely region for the requested language and script
        //    ("en" → US, "fr" → FR, "zh-Hant" → TW), so "auto" lands on the
        //    expected variant.
        consider(maximal.region?.identifier)
        // 4. Only then the locale's own region, and the system's.
        consider(requested.region?.identifier)
        consider(Locale.current.region?.identifier)

        for region in regions {
            if let regional = find("\(language)-\(region)"), matchesScript(regional) {
                return regional
            }
        }

        // 5. Last resort: same language and script, sorted, so the choice is at
        //    least deterministic rather than dependent on the order the OS
        //    listed its locales.
        let sameLanguage = supported
            .filter { $0.language.languageCode?.identifier == language && matchesScript($0) }
            .sorted { $0.identifier(.bcp47) < $1.identifier(.bcp47) }
        if let fallback = sameLanguage.first {
            logLive(
                "no regional match for \(language) (tried \(regions)); "
                    + "falling back to \(fallback.identifier(.bcp47))")
            return fallback
        }
        return nil
    }

    func start() {
        setupTask = Task { [weak self] in
            guard let self else { return }
            do {
                guard let (recogniser, locale) = await DraftRecogniser.make(for: self.requestedLocale)
                else {
                    logLive("no supported locale for \(self.requestedLocale.identifier)")
                    return
                }
                let analyzer = SpeechAnalyzer(modules: [recogniser.module])
                self.recogniser = recogniser
                self.analyzer = analyzer

                // Ensure on-device assets for the resolved locale are present.
                if let request = try await AssetInventory.assetInstallationRequest(
                    supporting: [recogniser.module]
                ) {
                    try await request.downloadAndInstall()
                }

                let format = await SpeechAnalyzer.bestAvailableAudioFormat(
                    compatibleWith: [recogniser.module]
                )
                self.analyzerFormat = format
                if let format {
                    self.converter = AVAudioConverter(from: self.inputFormat, to: format)
                }

                let (stream, continuation) = AsyncStream<AnalyzerInput>.makeStream()
                self.stateLock.lock()
                // stop() may have run while this setup was awaiting; Task
                // cancellation is cooperative, so check explicitly rather than
                // installing a continuation nobody will ever finish.
                if self.finished {
                    self.stateLock.unlock()
                    continuation.finish()
                    logLive("setup finished after the session was stopped; discarding it")
                    return
                }
                self.continuation = continuation
                self.stateLock.unlock()
                // Hand over everything captured while this setup was running,
                // oldest first, before any live frame.
                self.flushPending()

                // The flush converts and yields audio, so stop() can land
                // during it — it returns early, but everything below would
                // still spin up a results task and start an analyzer that
                // nothing is left to finalize.
                self.stateLock.lock()
                let stopped = self.finished
                self.stateLock.unlock()
                if stopped || Task.isCancelled {
                    continuation.finish()
                    logLive("session stopped during flush; not starting the analyzer")
                    return
                }

                // Consume results and forward them to the C callback.
                self.resultsTask = Task { [weak self] in
                    guard let self else { return }
                    do {
                        switch recogniser {
                        case .dictation(let transcriber):
                            for try await result in transcriber.results {
                                self.forward(String(result.text.characters), result.isFinal)
                            }
                        case .speech(let transcriber):
                            for try await result in transcriber.results {
                                self.forward(String(result.text.characters), result.isFinal)
                            }
                        }
                        logLive("results stream finished normally")
                    } catch {
                        logLive("results stream ended: \(error)")
                    }
                }

                try await analyzer.start(inputSequence: stream)
                logLive(
                    "session running for locale \(locale.identifier(.bcp47)) "
                        + "(\(recogniser.name) recogniser)")
            } catch {
                logLive("setup failed: \(error)")
                self.continuation?.finish()
            }
        }
    }

    /// Hand one draft span to the app.
    private func forward(_ text: String, _ isFinal: Bool) {
        logLive("result(final=\(isFinal)): \"\(text)\"")
        if text.isEmpty { return }
        text.withCString { self.callback($0, isFinal) }
    }

    func feed(_ samples: UnsafePointer<Float>, _ len: Int) {
        guard len > 0 else { return }

        stateLock.lock()
        if !liveFeedReady {
            pendingSamples.append(contentsOf: UnsafeBufferPointer(start: samples, count: len))
            let overflow = pendingSamples.count - LiveSTTSession.maxPendingSamples
            if overflow > 0 {
                pendingSamples.removeFirst(overflow)
            }
            if !loggedBufferedBeforeReady {
                loggedBufferedBeforeReady = true
                logLive("feed: buffering audio until the analyzer is ready")
            }
            stateLock.unlock()
            return
        }
        stateLock.unlock()

        if !loggedFirstFeed {
            loggedFirstFeed = true
            logLive("feed: first audio chunk received (\(len) samples)")
        }
        submit(Array(UnsafeBufferPointer(start: samples, count: len)))
    }

    /// Hand the audio buffered during setup to the analyzer, oldest first, and
    /// only then open the live path.
    ///
    /// Feeds arriving mid-flush keep buffering (`liveFeedReady` is still false)
    /// and are picked up by the next turn of this loop, so a frame captured
    /// during the handover can never overtake the pre-roll in front of it. The
    /// flag flips under the same lock acquisition that finds the buffer empty,
    /// leaving no gap.
    private func flushPending() {
        var flushed = 0
        while true {
            stateLock.lock()
            if finished {
                stateLock.unlock()
                return
            }
            if pendingSamples.isEmpty {
                liveFeedReady = true
                stateLock.unlock()
                if flushed > 0 {
                    logLive("flushed \(flushed) samples captured before the analyzer was ready")
                }
                return
            }
            let chunk = pendingSamples
            pendingSamples = []
            stateLock.unlock()

            flushed += chunk.count
            submit(chunk)
        }
    }

    /// Convert one chunk to the analyzer's format and yield it.
    ///
    /// Serialised: the converter is shared mutable state, and the pre-roll
    /// flush runs on the setup Task while live audio arrives on the capture
    /// thread. Takes `submitLock` before `stateLock` and never the reverse, so
    /// the two locks cannot deadlock.
    private func submit(_ samples: [Float]) {
        guard !samples.isEmpty else { return }
        submitLock.lock()
        defer { submitLock.unlock() }

        stateLock.lock()
        let continuation = self.continuation
        stateLock.unlock()
        guard let continuation else { return }

        let len = samples.count
        let frames = AVAudioFrameCount(len)
        guard let inBuf = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frames),
            let channel = inBuf.floatChannelData
        else { return }
        inBuf.frameLength = frames
        samples.withUnsafeBufferPointer { src in
            guard let base = src.baseAddress else { return }
            memcpy(channel[0], base, len * MemoryLayout<Float>.size)
        }

        let buffer: AVAudioPCMBuffer
        if let converter, let analyzerFormat {
            let ratio = analyzerFormat.sampleRate / inputFormat.sampleRate
            let capacity = AVAudioFrameCount(Double(len) * ratio) + 1_024
            guard let outBuf = AVAudioPCMBuffer(pcmFormat: analyzerFormat, frameCapacity: capacity)
            else { return }
            var error: NSError?
            var provided = false
            converter.convert(to: outBuf, error: &error) { _, status in
                if provided {
                    status.pointee = .noDataNow
                    return nil
                }
                provided = true
                status.pointee = .haveData
                return inBuf
            }
            if let error {
                logLive("feed: conversion error: \(error)")
                return
            }
            buffer = outBuf
        } else {
            buffer = inBuf
        }

        continuation.yield(AnalyzerInput(buffer: buffer))
    }

    func stop() {
        stateLock.lock()
        if finished {
            stateLock.unlock()
            return
        }
        finished = true
        liveFeedReady = false
        continuation?.finish()
        continuation = nil
        pendingSamples = []
        stateLock.unlock()
        let analyzer = self.analyzer
        let resultsTask = self.resultsTask
        Task {
            try? await analyzer?.finalizeAndFinishThroughEndOfInput()
            resultsTask?.cancel()
        }
        setupTask?.cancel()
    }
}

private func resolveLocale(_ locale: UnsafePointer<CChar>?) -> Locale {
    guard let locale else { return Locale.current }
    let identifier = String(cString: locale)
    if identifier.isEmpty || identifier == "auto" {
        return Locale.current
    }
    return Locale(identifier: identifier)
}

// Whether a locale can actually produce subtitles right now — it is supported
// *and* its on-device assets are installed. Answering that needs async Speech
// APIs, so it is probed in the background and cached: callers get a cheap
// synchronous answer and simply fall back until the answer is yes. Reporting a
// blind `true` (the previous behaviour) meant an unsupported locale or a
// pending asset download left an empty Live panel up for the whole dictation.
private let readinessLock = NSLock()
private var readinessCache: [String: Bool] = [:]
private var readinessProbes: Set<String> = []

@available(macOS 26.0, *)
private func probeReadiness(_ requested: Locale, allowDownload: Bool) {
    let key = requested.identifier
    readinessLock.lock()
    let alreadyProbing = readinessProbes.contains(key)
    if !alreadyProbing {
        readinessProbes.insert(key)
    }
    readinessLock.unlock()
    guard !alreadyProbing else { return }

    Task {
        var ready = false
        do {
            if let (recogniser, locale) = await DraftRecogniser.make(for: requested) {
                // Installing can take a while on a metered or slow link, which
                // is exactly why this runs in the background: drafts stay
                // unavailable until it lands, then switch on by themselves.
                var installed = true
                if allowDownload {
                    if let request = try await AssetInventory.assetInstallationRequest(
                        supporting: [recogniser.module]
                    ) {
                        logLive("installing on-device assets for \(locale.identifier(.bcp47))")
                        try await request.downloadAndInstall()
                    }
                } else {
                    // The caller is not sure this language is one the user
                    // speaks (the model heard it once), so nothing is asked
                    // of the asset system beyond its current state: no
                    // installation request, no download, and no draft until
                    // the language is confirmed.
                    let status = await AssetInventory.status(forModules: [recogniser.module])
                    if status != .installed {
                        installed = false
                        logLive(
                            "on-device assets for \(locale.identifier(.bcp47)) are not installed; "
                                + "not downloading them for a language heard once")
                    }
                }
                if installed {
                    ready = true
                    logLive("draft subtitles ready for \(locale.identifier(.bcp47))")
                }
            } else {
                logLive(
                    "no supported locale for \(requested.identifier); draft subtitles unavailable")
            }
        } catch {
            logLive("readiness probe failed: \(error)")
        }
        readinessLock.lock()
        readinessCache[key] = ready
        readinessProbes.remove(key)
        readinessLock.unlock()
    }
}

@_cdecl("handy_live_stt_available")
public func handy_live_stt_available(_ locale: UnsafePointer<CChar>?, _ allowDownload: Bool) -> Bool {
    guard #available(macOS 26.0, *) else { return false }

    let requested = resolveLocale(locale)
    readinessLock.lock()
    let cached = readinessCache[requested.identifier]
    readinessLock.unlock()

    if cached == true { return true }
    // Unknown, or known-unready: (re)probe, since assets may have landed since
    // the last answer, and report unavailable for now so the caller falls back
    // instead of opening a Live panel that would stay blank.
    probeReadiness(requested, allowDownload: allowDownload)
    return false
}

@_cdecl("handy_live_stt_start")
public func handy_live_stt_start(
    _ locale: UnsafePointer<CChar>?,
    _ callback: (@convention(c) (UnsafePointer<CChar>?, Bool) -> Void)?
) -> Bool {
    guard let callback else { return false }
    if #available(macOS 26.0, *) {
        let resolved = resolveLocale(locale)
        guard let session = LiveSTTSession(locale: resolved, callback: callback) else {
            return false
        }
        sessionLock.lock()
        (activeSession as? LiveSTTSession)?.stop()
        activeSession = session
        sessionLock.unlock()
        session.start()
        return true
    }
    return false
}

@_cdecl("handy_live_stt_feed")
public func handy_live_stt_feed(_ samples: UnsafePointer<Float>?, _ len: Int) {
    guard let samples else { return }
    if #available(macOS 26.0, *) {
        sessionLock.lock()
        let session = activeSession as? LiveSTTSession
        sessionLock.unlock()
        session?.feed(samples, len)
    }
}

@_cdecl("handy_live_stt_stop")
public func handy_live_stt_stop() {
    if #available(macOS 26.0, *) {
        sessionLock.lock()
        let session = activeSession as? LiveSTTSession
        activeSession = nil
        sessionLock.unlock()
        session?.stop()
    }
}
