use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use handy_recorder::{AudioChunk, Sink};

use crate::audio_toolkit::{
    audio::AudioVisualiser,
    constants,
    vad::{VadFrame, VoiceActivityDetector},
};

/// How 16 kHz mono frames should be filtered for one recording session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadPolicy {
    /// Bypass VAD and forward every frame.
    Disabled,
    /// Current offline-tuned VAD profile.
    Offline,
    /// VAD profile with a longer post-speech tail for streaming-capable models.
    Streaming,
}

/// A single VAD engine plus the two hangover-tail lengths its smoothing wrapper
/// should use. The offline and streaming policies are never active
/// concurrently, so one detector is reconfigured per recording rather than
/// kept as two resident engines.
pub struct CaptureVad {
    detector: Box<dyn VoiceActivityDetector>,
    offline_hangover_frames: usize,
    streaming_hangover_frames: usize,
}

impl CaptureVad {
    pub fn new(
        detector: Box<dyn VoiceActivityDetector>,
        offline_hangover_frames: usize,
        streaming_hangover_frames: usize,
    ) -> Self {
        assert!(
            detector.frame_samples() > 0,
            "VAD frame size must be non-zero"
        );
        Self {
            detector,
            offline_hangover_frames,
            streaming_hangover_frames,
        }
    }

    /// Samples per detector frame; the recorder delivers chunks of this size.
    pub fn frame_samples(&self) -> usize {
        self.detector.frame_samples()
    }

    /// Post-speech hangover tail (in detector frames) for the given policy.
    /// `Disabled` never reaches the detector, so it maps to the offline value.
    fn hangover_for(&self, policy: VadPolicy) -> usize {
        match policy {
            VadPolicy::Streaming => self.streaming_hangover_frames,
            VadPolicy::Offline | VadPolicy::Disabled => self.offline_hangover_frames,
        }
    }
}

/// Receives spectrum levels for the recording overlay.
pub type LevelCallback = Arc<dyn Fn(Vec<f32>) + Send + Sync + 'static>;
/// Receives each 16 kHz mono frame that passes the recording's VAD policy, in
/// order. Used to feed live streaming transcription as audio arrives.
pub type AudioFrameCallback = Arc<dyn Fn(&[f32]) + Send + Sync + 'static>;

/// What a finished recording hands back.
pub struct CapturedAudio {
    /// 16 kHz mono samples that passed the VAD policy.
    pub samples: Vec<f32>,
    /// Every sample received (pre-VAD) was exactly zero, e.g. a muted mic.
    /// False when no audio arrived at all.
    pub input_silent: bool,
    /// The detector the recording borrowed, for the next one.
    pub vad: CaptureVad,
}

/// One recording's consumer of 16 kHz mono audio from handy-recorder. Runs on
/// the recorder's delivery thread, never the real-time audio thread, so it
/// can run VAD inline. Chunks are exactly one VAD frame long.
pub struct CaptureSink {
    vad: CaptureVad,
    policy: VadPolicy,
    visualizer: AudioVisualiser,
    on_levels: LevelCallback,
    on_audio: AudioFrameCallback,
    /// Receives every raw 16 kHz mono frame, before VAD (live draft
    /// subtitles). Purely observational.
    raw_tap: Option<AudioFrameCallback>,
    /// Readiness: carries `true` on the first non-zero sample. If the input
    /// stays at exact zero past [`READY_ZERO_FALLBACK`] it carries `false`
    /// first, then `true` if real input arrives later in the same recording.
    /// Readiness is not speech: VAD is not consulted.
    ready: Option<mpsc::Sender<bool>>,
    /// When the first chunk arrived.
    ready_wait_started: Option<Instant>,
    /// `false` was already sent; only the `true` that follows remains.
    silent_reported: bool,
    /// Some chunk arrived at all.
    got_audio: bool,
    samples: Vec<f32>,
    heard_sound: bool,
}

/// Bluetooth headsets (AirPods) deliver exact-zero chunks for a few hundred
/// ms while the link switches to the call profile. Readiness waits for the
/// first non-zero sample, but never longer than this, so a mic that is
/// genuinely silent (a closed MacBook lid) can't suppress the ready cue.
#[cfg(not(test))]
const READY_ZERO_FALLBACK: Duration = Duration::from_millis(1500);
#[cfg(test)]
const READY_ZERO_FALLBACK: Duration = Duration::from_millis(40);

/// Spectrum window at 16 kHz: 32 ms, near the overlay's ~30 Hz refresh.
const VISUALIZER_WINDOW: usize = 512;
const VISUALIZER_BUCKETS: usize = 16;

impl CaptureSink {
    /// A sink for one recording. Resets the detector and applies the policy's
    /// hangover tail, so no state carries over from the previous recording.
    pub fn new(
        mut vad: CaptureVad,
        policy: VadPolicy,
        on_levels: LevelCallback,
        on_audio: AudioFrameCallback,
        ready: mpsc::Sender<bool>,
    ) -> Self {
        if policy != VadPolicy::Disabled {
            let hangover = vad.hangover_for(policy);
            vad.detector.set_hangover_frames(hangover);
            vad.detector.reset();
        }
        Self {
            vad,
            policy,
            visualizer: AudioVisualiser::new(
                constants::WHISPER_SAMPLE_RATE,
                VISUALIZER_WINDOW,
                VISUALIZER_BUCKETS,
                400.0,
                4000.0,
            ),
            on_levels,
            on_audio,
            raw_tap: None,
            ready: Some(ready),
            ready_wait_started: None,
            silent_reported: false,
            got_audio: false,
            samples: Vec::new(),
            heard_sound: false,
        }
    }

    /// Also hand every raw frame (pre-VAD) to `tap`.
    pub fn with_raw_tap(mut self, tap: AudioFrameCallback) -> Self {
        self.raw_tap = Some(tap);
        self
    }

    /// The detector, from a sink that never recorded (its start failed).
    pub fn into_vad(self) -> CaptureVad {
        self.vad
    }

    /// Hands back the recording and the detector. Logs what VAD still held
    /// back when the recording stopped.
    pub fn finish(self) -> CapturedAudio {
        // Diagnostic for audio still withheld when capture stopped; it is not
        // conclusive in either direction.
        if self.policy != VadPolicy::Disabled {
            if let Some(report) = self.vad.detector.tail_report() {
                log::debug!(
                    "VAD at stop: withheld tail {} frames (~{}ms, {} voiced), in_speech={}, onset_counter={}, hangover_counter={}",
                    report.withheld_frames,
                    report.withheld_frames * self.vad.frame_samples() * 1000
                        / constants::WHISPER_SAMPLE_RATE as usize,
                    report.withheld_voiced_frames,
                    report.in_speech,
                    report.onset_counter,
                    report.hangover_counter
                );
            }
        }
        CapturedAudio {
            samples: self.samples,
            input_silent: self.got_audio && !self.heard_sound,
            vad: self.vad,
        }
    }

    fn emit(samples: &mut Vec<f32>, on_audio: &AudioFrameCallback, frame: &[f32]) {
        // First audio kept for transcription: with VAD on, the first speech.
        crate::dictation_timing::mark("first_voice");
        samples.extend_from_slice(frame);
        on_audio(frame);
    }
}

impl CaptureSink {
    fn report_readiness(&mut self, live: bool) {
        let Some(ready) = &self.ready else {
            return;
        };
        let started = *self.ready_wait_started.get_or_insert_with(Instant::now);
        if live {
            log::debug!(
                "capture ready {:?} after the first chunk",
                started.elapsed()
            );
            let _ = ready.send(true);
            self.ready = None;
        } else if !self.silent_reported && started.elapsed() >= READY_ZERO_FALLBACK {
            // Only zeros so far (a muted input, or a MacBook microphone with
            // the lid closed). Report readiness as silent and keep the sender:
            // the first non-zero sample is then reported as live.
            log::debug!("capture ready but silent after {:?}", started.elapsed());
            let _ = ready.send(false);
            self.silent_reported = true;
        }
    }
}

impl Sink for CaptureSink {
    fn process_chunk(&mut self, chunk: AudioChunk<'_>) {
        self.got_audio = true;
        let live = !chunk.is_digital_silence();
        if live {
            self.heard_sound = true;
        }
        self.report_readiness(live);

        // Mono by construction: the recorder mixes down or picks one channel.
        let real = &chunk.samples[..chunk.valid_frames];
        if let Some(tap) = &self.raw_tap {
            tap(real);
        }
        if let Some(levels) = self.visualizer.feed(real) {
            (self.on_levels)(levels);
        }

        if self.policy == VadPolicy::Disabled {
            Self::emit(&mut self.samples, &self.on_audio, real);
            return;
        }

        // The detector needs whole frames, so the final chunk goes in with its
        // zero padding; at most one frame of silence reaches the recording.
        match self
            .vad
            .detector
            .push_frame(chunk.samples)
            .unwrap_or(VadFrame::Speech(chunk.samples))
        {
            VadFrame::Speech(frame) => Self::emit(&mut self.samples, &self.on_audio, frame),
            VadFrame::Noise => {}
        }
    }
}

#[cfg(test)]
mod tests;
