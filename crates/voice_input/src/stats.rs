//! Session counters for dictation.
//!
//! Dictation quality depends on how fast a model runs on the machine it runs
//! on, and the only honest measure of that is audio seconds processed per wall
//! second. The counters below are cheap to update, in-memory only, and drive the
//! stats shown in the microphone menu: how much was dictated, how long it took,
//! and which local model cannot keep up with real time here.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Running totals for one model (or engine) across the session.
#[derive(Clone, Debug, Default)]
pub struct ModelTiming {
    pub runs: u64,
    pub audio: Duration,
    pub wall: Duration,
    pub last_audio: Duration,
    pub last_wall: Duration,
    pub failures: u64,
}

impl ModelTiming {
    /// Audio seconds per wall second over the session; `1.0` is real time.
    pub fn realtime_factor(&self) -> Option<f64> {
        realtime_factor(self.audio, self.wall)
    }

    pub fn last_realtime_factor(&self) -> Option<f64> {
        realtime_factor(self.last_audio, self.last_wall)
    }
}

/// An immutable view of the counters, so the UI never holds the lock while rendering.
#[derive(Clone, Debug, Default)]
pub struct VoiceStats {
    pub takes: u64,
    pub takes_failed: u64,
    pub takes_discarded: u64,
    pub audio: Duration,
    pub wall: Duration,
    pub chunks_ok: u64,
    pub chunks_failed: u64,
    pub corrections_ok: u64,
    pub corrections_failed: u64,
    pub last_audio: Duration,
    pub last_wall: Duration,
    pub models: BTreeMap<String, ModelTiming>,
}

impl VoiceStats {
    /// Audio seconds per wall second over all takes of the session.
    pub fn realtime_factor(&self) -> Option<f64> {
        realtime_factor(self.audio, self.wall)
    }

    pub fn last_realtime_factor(&self) -> Option<f64> {
        realtime_factor(self.last_audio, self.last_wall)
    }

    pub fn model(&self, model: &str) -> Option<&ModelTiming> {
        self.models.get(model)
    }
}

/// Audio seconds per wall second. `None` until there is something to divide.
pub fn realtime_factor(audio: Duration, wall: Duration) -> Option<f64> {
    let wall = wall.as_secs_f64();
    (audio > Duration::ZERO && wall > 0.0).then(|| audio.as_secs_f64() / wall)
}

/// Whether the model keeps up with real time on this machine.
///
/// Below `1.0` a dictation takes longer to transcribe than it took to speak,
/// which is the case where switching to a smaller model is worth suggesting.
pub fn is_slower_than_realtime(factor: Option<f64>) -> bool {
    factor.is_some_and(|factor| factor < 1.0)
}

fn shared() -> &'static Mutex<VoiceStats> {
    static STATS: OnceLock<Mutex<VoiceStats>> = OnceLock::new();
    STATS.get_or_init(|| Mutex::new(VoiceStats::default()))
}

fn with_stats(update: impl FnOnce(&mut VoiceStats)) {
    let mut stats = shared()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(&mut stats);
}

pub fn snapshot() -> VoiceStats {
    shared()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

pub fn reset() {
    with_stats(|stats| *stats = VoiceStats::default());
}

pub fn record_take(audio: Duration, wall: Duration) {
    with_stats(|stats| {
        stats.takes += 1;
        stats.audio += audio;
        stats.wall += wall;
        stats.last_audio = audio;
        stats.last_wall = wall;
    });
}

pub fn record_take_failure() {
    with_stats(|stats| stats.takes_failed += 1);
}

pub fn record_take_discarded() {
    with_stats(|stats| stats.takes_discarded += 1);
}

/// Records one transcribed chunk and the time its request took.
pub fn record_chunk(model: &str, audio: Duration, wall: Duration, ok: bool) {
    with_stats(|stats| {
        if ok {
            stats.chunks_ok += 1;
        } else {
            stats.chunks_failed += 1;
        }
        let entry = stats.models.entry(model.to_string()).or_default();
        entry.runs += 1;
        entry.audio += audio;
        entry.wall += wall;
        entry.last_audio = audio;
        entry.last_wall = wall;
        if !ok {
            entry.failures += 1;
        }
    });
}

pub fn record_correction(ok: bool) {
    with_stats(|stats| {
        if ok {
            stats.corrections_ok += 1;
        } else {
            stats.corrections_failed += 1;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_factor_needs_both_sides() {
        assert_eq!(
            realtime_factor(Duration::ZERO, Duration::from_secs(2)),
            None
        );
        assert_eq!(
            realtime_factor(Duration::from_secs(2), Duration::ZERO),
            None
        );
        let factor = realtime_factor(Duration::from_secs(4), Duration::from_secs(2));
        assert_eq!(factor, Some(2.0));
    }

    #[test]
    fn counters_accumulate_per_model() {
        reset();
        record_take(Duration::from_secs(10), Duration::from_secs(4));
        record_chunk(
            "whisper-tiny",
            Duration::from_secs(6),
            Duration::from_secs(1),
            true,
        );
        record_chunk(
            "whisper-tiny",
            Duration::from_secs(4),
            Duration::from_secs(3),
            false,
        );
        record_correction(true);

        let stats = snapshot();
        assert_eq!(stats.takes, 1);
        assert_eq!(stats.chunks_ok, 1);
        assert_eq!(stats.chunks_failed, 1);
        assert_eq!(stats.corrections_ok, 1);
        assert_eq!(stats.realtime_factor(), Some(2.5));

        let tiny = stats.model("whisper-tiny").expect("model timing");
        assert_eq!(tiny.runs, 2);
        assert_eq!(tiny.failures, 1);
        assert_eq!(tiny.last_realtime_factor(), Some(4.0 / 3.0));
        assert!(is_slower_than_realtime(Some(0.5)));
        assert!(!is_slower_than_realtime(Some(1.2)));
        reset();
    }
}
