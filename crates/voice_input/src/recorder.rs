//! Microphone capture for voice input.
//!
//! The stream is opened on the device chosen in `voice_input.device`, falling
//! back to the device the user configured for audio calls (`audio` settings), so
//! a headset selected for calls is used for dictation too.
//!
//! Recording length and silence limits are configurable; [`auto_stop_reason`]
//! turns the current elapsed and silence times into an optional stop reason so
//! the UI can stop and transcribe without duplicating the policy.

use std::{
    str::FromStr as _,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use cpal::{
    DeviceId, SampleFormat, SupportedStreamConfig,
    traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _},
};
use settings::Settings as _;

use crate::VoiceInputSettingsContent;
use crate::settings::VoiceInputSettings;

/// Why a recording stopped on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoStopReason {
    /// The `voice_input.max_duration_secs` limit was reached.
    MaxDuration,
    /// No audio above the silence threshold arrived for
    /// `voice_input.silence_timeout_secs`.
    Silence,
}

/// Decides whether an in-progress recording should stop automatically.
///
/// Both limits are opt-in: `max_duration_secs == 0` and
/// `silence_timeout_secs == 0` disable the corresponding check.
pub fn auto_stop_reason(
    elapsed: Duration,
    silence: Duration,
    content: &VoiceInputSettingsContent,
) -> Option<AutoStopReason> {
    let max_duration = content.max_duration_secs();
    if max_duration > 0 && elapsed >= Duration::from_secs(max_duration) {
        return Some(AutoStopReason::MaxDuration);
    }

    let silence_timeout = content.silence_timeout_secs();
    if silence_timeout > 0 && silence >= Duration::from_secs(silence_timeout) {
        return Some(AutoStopReason::Silence);
    }

    None
}

/// Whether a finished recording is too short to bother transcribing.
pub fn is_too_short(elapsed: Duration, content: &VoiceInputSettingsContent) -> bool {
    elapsed < Duration::from_millis(content.min_duration_ms())
}

/// An in-progress microphone recording.
pub struct Recorder {
    config: SupportedStreamConfig,
    name: String,
    samples: Arc<Mutex<Vec<f32>>>,
    last_loud: Arc<Mutex<Instant>>,
    peak: Arc<Mutex<f32>>,
    stream_error: Arc<Mutex<Option<String>>>,
    threshold: f32,
    stream: cpal::Stream,
    started_at: Instant,
}

impl Recorder {
    /// Starts capturing from the configured microphone.
    ///
    /// The device chosen in `voice_input.device` wins, then the one selected for
    /// audio calls, and if neither can be opened the remaining input devices are
    /// tried in turn. A stale or busy device therefore degrades to any working
    /// microphone instead of failing the whole dictation.
    pub fn start_from_settings(cx: &gpui::App) -> Result<Self> {
        let content = VoiceInputSettings::get_global(cx).content();
        let from_voice_settings = content
            .device()
            .and_then(|device| DeviceId::from_str(device).ok());
        let from_audio_settings = audio::AudioSettings::get_global(cx)
            .input_audio_device
            .clone();

        let preferred: Vec<DeviceId> = [from_voice_settings, from_audio_settings]
            .into_iter()
            .flatten()
            .collect();
        Self::start(&preferred, content.silence_threshold())
    }

    /// Opens the input stream and starts capturing mono samples.
    ///
    /// `silence_threshold` is the peak amplitude below which a frame counts as
    /// silence; it is only used to report [`Self::silence_duration`].
    pub fn start(preferred: &[DeviceId], silence_threshold: f32) -> Result<Self> {
        let mut failures = Vec::new();
        let mut attempted = 0usize;
        for (name, device) in candidate_devices(preferred) {
            attempted += 1;
            match Self::start_on(&name, &device, silence_threshold) {
                Ok(recorder) => {
                    log::info!("voice input: recording from microphone {name}");
                    return Ok(recorder);
                }
                Err(error) => failures.push(format!("{name}: {error:#}")),
            }
        }

        match failures.len() {
            0 => anyhow::bail!(
                "no audio input device is available; connect a microphone or check your system sound settings"
            ),
            1 => anyhow::bail!("could not open the microphone ({})", failures[0]),
            _ => anyhow::bail!(
                "none of the {attempted} microphones could be opened; first error: {}",
                failures[0]
            ),
        }
    }

    /// Opens the device with its default configuration, then with the other
    /// configurations it advertises. Some host backends report a default that
    /// they then refuse to start (stale PipeWire/PulseAudio nodes, busy HDMI
    /// inputs), so one rejected format should not fail the whole dictation.
    fn start_on(name: &str, device: &cpal::Device, silence_threshold: f32) -> Result<Self> {
        let mut first_error = None;
        for config in input_config_candidates(device) {
            match Self::open_stream(name, device, &config, silence_threshold) {
                Ok(recorder) => return Ok(recorder),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => anyhow::bail!("the microphone advertises no usable input format"),
        }
    }

    fn open_stream(
        name: &str,
        device: &cpal::Device,
        config: &SupportedStreamConfig,
        silence_threshold: f32,
    ) -> Result<Self> {
        let samples = Arc::new(Mutex::new(Vec::new()));
        let last_loud = Arc::new(Mutex::new(Instant::now()));
        let peak = Arc::new(Mutex::new(0.0_f32));
        let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let stream_error_for_stream = stream_error.clone();
        let channels = config.channels() as usize;
        let sample_format = config.sample_format();

        let stream = device
            .build_input_stream_raw(
                config.config(),
                sample_format,
                {
                    let samples = samples.clone();
                    let last_loud = last_loud.clone();
                    let peak = peak.clone();
                    move |data, _: &_| {
                        let Some(mono) = to_mono_f32(sample_format, data, channels) else {
                            return;
                        };
                        let frame_peak = peak_of(&mono);
                        if frame_peak > silence_threshold {
                            *last_loud
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
                        }
                        let mut recording_peak =
                            peak.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        *recording_peak = recording_peak.max(frame_peak);
                        let mut samples = samples
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        samples.extend_from_slice(&mono);
                    }
                },
                move |error| {
                    log::error!("voice input: audio capture error: {error}");
                    // The device vanishing (a USB headset unplugged, a Bluetooth
                    // profile switch) used to leave the recording running against
                    // a dead stream, so the take ended with no audio and no
                    // explanation. Keep the error so the UI can say what happened.
                    *stream_error_for_stream
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
                },
                Some(Duration::from_millis(100)),
            )
            .context("failed to build the microphone input stream")?;

        stream.play().context("failed to start the microphone")?;

        Ok(Self {
            config: *config,
            name: name.to_string(),
            samples,
            last_loud,
            peak,
            stream_error,
            threshold: silence_threshold,
            stream,
            started_at: Instant::now(),
        })
    }

    /// How long the microphone has been recording.
    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// How long it has been since audio above the silence threshold was heard.
    pub fn silence_duration(&self) -> Duration {
        self.last_loud
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed()
    }

    pub fn silence_threshold(&self) -> f32 {
        self.threshold
    }

    /// The loudest sample heard so far, which is `0.0` for a device that only
    /// ever returns silence.
    pub fn peak(&self) -> f32 {
        *self
            .peak
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Name of the device being recorded from, as it appeared in the system
    /// audio device list.
    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// The last error reported by the capture stream, if any.
    ///
    /// A non-empty value means the device stopped delivering audio mid-take.
    pub fn stream_error(&self) -> Option<String> {
        self.stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether the recording should stop automatically, per the current
    /// settings.
    pub fn auto_stop_reason(&self, content: &VoiceInputSettingsContent) -> Option<AutoStopReason> {
        auto_stop_reason(self.elapsed(), self.silence_duration(), content)
    }

    /// Stops the stream and returns the captured mono samples and the device
    /// sample rate, so callers can split a long recording into chunks.
    pub fn finish_samples(self) -> Result<(Vec<f32>, u32)> {
        let Self {
            config,
            name,
            samples,
            peak,
            stream_error,
            stream,
            ..
        } = self;
        drop(stream);

        let peak = *peak.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let stream_error = stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let samples = std::mem::take(
            &mut *samples
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        if let Some(error) = stream_error {
            anyhow::bail!(
                "the microphone \"{name}\" stopped working during the recording ({error}); if the \
                 device was disconnected or switched, pick another input device and record again"
            );
        }
        if samples.is_empty() {
            anyhow::bail!("no audio was captured from the microphone");
        }
        if peak == 0.0 {
            anyhow::bail!(
                "\"{name}\" returned only digital silence, which usually means the selected \
                 device is an output or a monitor rather than a microphone; pick another \
                 input device in the voice input settings"
            );
        }

        Ok((samples, config.sample_rate()))
    }

    /// Number of samples captured so far.
    ///
    /// Cheaper than [`Self::snapshot_samples`] and enough to decide whether a
    /// live transcription pass has enough new audio to be worth running.
    pub fn sample_count(&self) -> usize {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Copies the samples captured so far without disturbing the recording.
    ///
    /// Live dictation uses this to transcribe audio while the user is still
    /// speaking, so the first words appear long before the microphone is
    /// stopped instead of after the whole take is processed.
    pub fn snapshot_samples(&self) -> Vec<f32> {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Sample rate of the captured stream.
    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate()
    }

    /// Stops the stream and returns a 16 kHz mono WAV of the recording.
    pub fn finish(self) -> Result<Vec<u8>> {
        let (samples, sample_rate) = self.finish_samples()?;
        Ok(crate::wav::to_transcription_wav(&samples, 1, sample_rate))
    }
}

/// Stream formats to try on one device: the default first, then the
/// standard-rate / highest-rate variants it advertises.
fn input_config_candidates(device: &cpal::Device) -> Vec<SupportedStreamConfig> {
    let mut configs = Vec::new();
    if let Ok(default) = device.default_input_config() {
        configs.push(default);
    }

    if let Ok(supported) = device.supported_input_configs() {
        for range in supported.take(16) {
            let candidates = [
                range.try_with_standard_sample_rate(),
                Some(range.with_max_sample_rate()),
            ];
            for candidate in candidates.into_iter().flatten() {
                let already_known = configs.iter().any(|existing| {
                    existing.sample_format() == candidate.sample_format()
                        && existing.channels() == candidate.channels()
                        && existing.sample_rate() == candidate.sample_rate()
                });
                if !already_known {
                    configs.push(candidate);
                }
            }
        }
    }

    // Opening a stream can block for the timeout each time a format is
    // rejected, so keep the list short; dictation has no use for exotic formats.
    configs.truncate(6);
    configs
}

/// An audio input device the host reports, for the settings UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// Stable id to store in `voice_input.device` / `audio.input_audio_device`.
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Every input device the host reports, with the system default first.
///
/// The settings page lists these so a user whose microphone fails to open can
/// pick another one instead of editing JSON.
pub fn input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());

    let mut devices: Vec<InputDeviceInfo> = Vec::new();
    match host.input_devices() {
        Ok(input_devices) => {
            for device in input_devices {
                let id = match device.id() {
                    Ok(id) => id.to_string(),
                    Err(error) => {
                        log::warn!("voice input: could not identify a microphone: {error}");
                        continue;
                    }
                };
                if devices.iter().any(|existing| existing.id == id) {
                    continue;
                }
                let name = device
                    .description()
                    .map(|description| description.name().to_string())
                    .unwrap_or_else(|_| "unknown microphone".to_string());
                devices.push(InputDeviceInfo {
                    is_default: default_id.as_deref() == Some(id.as_str()),
                    id,
                    name,
                });
            }
        }
        Err(error) => log::warn!("voice input: could not enumerate microphones: {error}"),
    }

    devices.sort_by(|left, right| {
        device_rank(&left.name)
            .cmp(&device_rank(&right.name))
            .then_with(|| right.is_default.cmp(&left.is_default))
            .then_with(|| left.name.cmp(&right.name))
    });
    devices
}

/// Score used to order candidate devices, lowest first.
///
/// ALSA exposes a single `default` PCM that PipeWire wires to the default
/// *sink*, so its name contains "Output" while it is still reported as an
/// input device. Capturing from it records the monitor of whatever is playing
/// — usually silence — which made dictation look broken. The PipeWire/Pulse
/// server PCM is the real capture path, so it must win over that default.
fn device_rank(name: &str) -> u8 {
    let name = name.to_ascii_lowercase();
    let is_output_like = ["output", "monitor", "speaker", "playback", "sink", "hdmi"]
        .iter()
        .any(|hint| name.contains(hint));
    if name.contains("null") || name.contains("discard") {
        4
    } else if is_output_like {
        3
    } else if name.contains("pipewire") || name.contains("pulse") {
        0
    } else {
        1
    }
}

/// Input devices to try, in the order they should be attempted: the preferred
/// ids first, then every other input device the host enumerates, with
/// output-like and null devices last.
///
/// Duplicates are dropped by name so a device that is both the default and
/// explicitly selected is only tried once.
fn candidate_devices(preferred: &[DeviceId]) -> Vec<(String, cpal::Device)> {
    let host = cpal::default_host();
    let mut devices: Vec<(u8, String, cpal::Device)> = Vec::new();

    for id in preferred {
        if let Some(device) = host.device_by_id(id) {
            push_device(&mut devices, device, true);
        }
    }
    if let Some(device) = host.default_input_device() {
        push_device(&mut devices, device, false);
    }
    match host.input_devices() {
        Ok(input_devices) => {
            for device in input_devices {
                push_device(&mut devices, device, false);
            }
        }
        Err(error) => log::warn!("voice input: could not enumerate microphones: {error}"),
    }

    devices.sort_by_key(|(rank, _, _)| *rank);
    if log::log_enabled!(log::Level::Debug) {
        let names = devices
            .iter()
            .map(|(_, name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        log::debug!("voice input: microphone candidates: {names}");
    }
    devices
        .into_iter()
        .map(|(_, name, device)| (name, device))
        .collect()
}

/// Rank of one candidate; a preferred device is used first unless it is
/// clearly not a microphone.
///
/// `voice_input.device` and the audio settings persist a device id, and an id
/// saved as `alsa:default` points at ALSA's default PCM, which PipeWire wires
/// to the default *sink*. Such a device is still offered to us as an input, so
/// honouring the preference blindly records the monitor of the system output and
/// produces silence. Falling back to ranked order is strictly better there,
/// because no audio can be recovered from that selection.
fn candidate_rank(name: &str, preferred: bool) -> u8 {
    let rank = device_rank(name);
    if preferred && rank < 3 { 0 } else { rank }
}

fn push_device(
    devices: &mut Vec<(u8, String, cpal::Device)>,
    device: cpal::Device,
    preferred: bool,
) {
    let name = device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| "unknown microphone".to_string());
    if devices.iter().any(|(_, existing, _)| *existing == name) {
        return;
    }
    let rank = candidate_rank(&name, preferred);
    devices.push((rank, name, device));
}

fn peak_of(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
}

fn to_mono_f32(format: SampleFormat, data: &cpal::Data, channels: usize) -> Option<Vec<f32>> {
    let mono: Vec<f32> = match format {
        SampleFormat::F32 => downmix(data.as_slice::<f32>()?, channels),
        SampleFormat::F64 => downmix(
            &data
                .as_slice::<f64>()?
                .iter()
                .map(|sample| *sample as f32)
                .collect::<Vec<_>>(),
            channels,
        ),
        SampleFormat::I16 => downmix(
            &data
                .as_slice::<i16>()?
                .iter()
                .map(|sample| *sample as f32 / i16::MAX as f32)
                .collect::<Vec<_>>(),
            channels,
        ),
        SampleFormat::U16 => downmix(
            &data
                .as_slice::<u16>()?
                .iter()
                .map(|sample| (*sample as f32 - 32768.0) / 32768.0)
                .collect::<Vec<_>>(),
            channels,
        ),
        SampleFormat::I32 => downmix(
            &data
                .as_slice::<i32>()?
                .iter()
                .map(|sample| *sample as f32 / i32::MAX as f32)
                .collect::<Vec<_>>(),
            channels,
        ),
        other => {
            log::warn!("voice input: unsupported microphone sample format {other:?}");
            return None;
        }
    };

    Some(mono)
}

fn downmix(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }

    samples
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(max: u64, silence_timeout: u64) -> VoiceInputSettingsContent {
        VoiceInputSettingsContent {
            max_duration_secs: Some(max),
            silence_timeout_secs: Some(silence_timeout),
            ..Default::default()
        }
    }

    #[test]
    fn peak_tracks_loudest_sample() {
        assert!((peak_of(&[0.1, -0.5, 0.2]) - 0.5).abs() < f32::EPSILON);
        assert_eq!(peak_of(&[]), 0.0);
    }

    #[test]
    fn no_auto_stop_before_bounds() {
        let content = content(10, 5);
        assert_eq!(
            auto_stop_reason(Duration::from_secs(1), Duration::from_secs(1), &content),
            None
        );
    }

    #[test]
    fn max_duration_triggers_auto_stop() {
        let content = content(10, 0);
        assert_eq!(
            auto_stop_reason(Duration::from_secs(10), Duration::ZERO, &content),
            Some(AutoStopReason::MaxDuration)
        );
    }

    #[test]
    fn silence_timeout_triggers_auto_stop() {
        let content = content(0, 3);
        assert_eq!(
            auto_stop_reason(Duration::from_secs(1), Duration::from_secs(3), &content),
            Some(AutoStopReason::Silence)
        );
    }

    #[test]
    fn zero_disables_both_bounds() {
        let content = content(0, 0);
        assert_eq!(
            auto_stop_reason(Duration::from_secs(600), Duration::from_secs(600), &content),
            None
        );
    }

    #[test]
    fn too_short_detects_quick_taps() {
        let content = VoiceInputSettingsContent {
            min_duration_ms: Some(500),
            ..Default::default()
        };
        assert!(is_too_short(Duration::from_millis(100), &content));
        assert!(!is_too_short(Duration::from_millis(600), &content));
    }

    #[test]
    fn pipewire_server_outranks_the_alsa_output_default() {
        // On PipeWire, ALSA's `default` PCM is the default *sink* even though the
        // host reports it as an input; capturing it records silence.
        let output = device_rank("Default ALSA Output (currently PipeWire Media Server)");
        let server = device_rank("PipeWire Sound Server");
        assert!(server < output, "{server} should rank before {output}");
    }

    #[test]
    fn null_and_monitor_devices_rank_last() {
        let real = device_rank("USB Microphone");
        let null = device_rank("Discard all samples (playback) or generate zero samples (capture)");
        let monitor = device_rank("output.monitor");
        assert!(real < monitor, "{real} should rank before {monitor}");
        assert!(monitor < null, "{monitor} should rank before {null}");
    }

    /// A saved `voice_input.device` of `alsa:default` used to win over every
    /// other candidate, so dictation recorded the sink monitor and produced
    /// silence. A preferred device must lose to the ranked order when it is
    /// clearly not a microphone.
    #[test]
    fn preferred_output_device_does_not_beat_the_pipewire_server() {
        let preferred_sink = candidate_rank(
            "Default ALSA Output (currently PipeWire Media Server)",
            true,
        );
        let server = candidate_rank("PipeWire Sound Server", false);
        assert!(server < preferred_sink);
    }

    #[test]
    fn preferred_real_microphone_still_comes_first() {
        assert_eq!(candidate_rank("USB Microphone", true), 0);
        assert_eq!(candidate_rank("PipeWire Sound Server", false), 0);
    }
}
