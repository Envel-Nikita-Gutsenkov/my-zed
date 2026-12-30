//! Minimal WAV encoding and resampling for transcription uploads.
//!
//! Speech-to-text APIs expect mono 16 kHz audio, but microphones hand out
//! whatever the device is configured for (usually 44.1 or 48 kHz, often
//! stereo), so the captured samples are mixed down and resampled before being
//! wrapped in a 16-bit PCM WAV container.

use std::time::Duration;

/// Target sample rate for transcription uploads.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Mixes interleaved samples down to mono.
pub fn downmix_to_mono(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }

    samples
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect()
}

/// Resamples mono audio with linear interpolation.
pub fn resample_linear(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || samples.is_empty() || from_rate == 0 || to_rate == 0 {
        return samples.to_vec();
    }

    let ratio = from_rate as f64 / to_rate as f64;
    let output_len = ((samples.len() as f64) / ratio).floor() as usize;
    let mut output = Vec::with_capacity(output_len);

    for index in 0..output_len {
        let position = index as f64 * ratio;
        let left = position.floor() as usize;
        let right = (left + 1).min(samples.len() - 1);
        let fraction = (position - left as f64) as f32;
        let left_sample = samples[left];
        let right_sample = samples[right];
        output.push(left_sample + (right_sample - left_sample) * fraction);
    }

    output
}

/// Encodes mono f32 samples as a 16-bit PCM WAV file.
pub fn encode_wav(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() * 2;
    let mut wav = Vec::with_capacity(44 + data_len);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_len as u32).to_le_bytes());

    for sample in pcm {
        let clamped = sample.clamp(-1.0, 1.0);
        let scaled = (clamped * i16::MAX as f32).round() as i16;
        wav.extend_from_slice(&scaled.to_le_bytes());
    }

    wav
}

/// Decodes 16-bit mono PCM WAV data into f32 samples in `[-1.0, 1.0]`.
///
/// Scans RIFF chunks instead of assuming the canonical 44-byte header so
/// audio from tools that add metadata chunks still decodes correctly.
pub fn decode_pcm(wav: &[u8]) -> Vec<f32> {
    wav_data(wav)
        .chunks_exact(2)
        .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0)
        .collect()
}

fn wav_data(wav: &[u8]) -> &[u8] {
    let has_riff = wav.len() >= 12 && &wav[0..4] == b"RIFF" && &wav[8..12] == b"WAVE";
    if has_riff {
        let mut offset = 12usize;
        while offset.saturating_add(8) <= wav.len() {
            let chunk_id = &wav[offset..offset + 4];
            let size_bytes = &wav[offset + 4..offset + 8];
            let chunk_size = u32::from_le_bytes([
                size_bytes[0],
                size_bytes[1],
                size_bytes[2],
                size_bytes[3],
            ]) as usize;
            let data_start = offset + 8;
            let data_end = data_start.saturating_add(chunk_size).min(wav.len());
            if chunk_id == b"data" {
                return &wav[data_start..data_end];
            }
            offset = data_start
                .saturating_add(chunk_size)
                .saturating_add(chunk_size & 1);
        }
    }
    wav.get(44..).unwrap_or_default()
}

/// Duration of a 16 kHz mono 16-bit PCM WAV file produced by [`encode_wav`].
///
/// Used for dictation throughput stats, where the audio length is the work
/// being done and the wall time is what the user waits for.
pub fn wav_duration(wav: &[u8]) -> Duration {
    // 44-byte canonical header, then 16-bit samples.
    let samples = wav.len().saturating_sub(44) / 2;
    Duration::from_secs_f64(samples as f64 / TARGET_SAMPLE_RATE as f64)
}

/// Shortest slice worth sending to the model.
///
/// Whisper needs roughly half a second of speech to say anything reliable; on
/// less than that it fills the gap with invented words.
const MIN_LIVE_SPEECH: Duration = Duration::from_millis(700);

/// Below this peak a recording is treated as digital silence instead of quiet
/// speech, so microphone idle noise is not amplified into invented words.
const MIN_SPEECH_PEAK: f32 = 0.0005;

/// A frame quieter than this fraction of the recording's peak counts as a pause
/// even when the configured threshold is higher.
///
/// The old absolute `0.02` threshold treated whisper-level speech (peaks around
/// 0.005) as silence and dropped whole phrases. Scaling to the actual peak keeps
/// quiet takes intact while preserving the configured threshold for normal ones.
const RELATIVE_SPEECH_RATIO: f32 = 0.08;

/// Peak level sent to the model after normalization.
///
/// Whisper's accuracy drops on very quiet and clipped audio; normalizing every
/// trimmed chunk gives the decoder a consistent input level.
const NORMALIZED_SPEECH_PEAK: f32 = 0.9;

fn peak_of(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
}

/// Effective speech threshold for one recording slice.
///
/// Returns `None` when the slice never rises above [`MIN_SPEECH_PEAK`].
fn speech_threshold(pcm: &[f32], configured: f32) -> Option<f32> {
    let peak = peak_of(pcm);
    if peak <= MIN_SPEECH_PEAK {
        return None;
    }
    let relative = peak * RELATIVE_SPEECH_RATIO;
    let threshold = if configured > 0.0 {
        configured.min(relative)
    } else {
        relative
    };
    Some(threshold)
}

fn encode_normalized_wav(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    let peak = peak_of(pcm);
    if peak <= MIN_SPEECH_PEAK {
        return encode_wav(pcm, sample_rate);
    }
    let gain = NORMALIZED_SPEECH_PEAK / peak;
    let normalized: Vec<f32> = pcm.iter().map(|sample| sample * gain).collect();
    encode_wav(&normalized, sample_rate)
}

/// Converts captured mono samples into a 16 kHz 16-bit PCM WAV file.
pub fn to_transcription_wav(samples: &[f32], channels: usize, sample_rate: u32) -> Vec<u8> {
    let mono = downmix_to_mono(samples, channels);
    let resampled = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    encode_normalized_wav(&resampled, TARGET_SAMPLE_RATE)
}

/// Whether a slice contains audio above the absolute digital-silence floor.
///
/// Used by the live loop to distinguish dead air (safe to skip) from quiet
/// speech that must be kept for the final transcription.
pub fn contains_audible_speech(samples: &[f32], channels: usize, sample_rate: u32) -> bool {
    let mono = downmix_to_mono(samples, channels);
    let resampled = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    peak_of(&resampled) > MIN_SPEECH_PEAK
}

/// Encodes one live-dictation slice for transcription, trimming dead air.
///
/// Live slices are cut on the quietest frame available rather than on a real
/// pause, and everything after the last spoken word is silence. Whisper fills
/// such silence with invented phrases ("Спасибо за просмотр", subtitle
/// credits), which read as the transcription being wrong, so a slice that holds
/// no speech at all yields no request.
pub fn encode_live_chunk(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    silence_threshold: f32,
) -> Option<Vec<u8>> {
    let mono = downmix_to_mono(samples, channels);
    let resampled = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    let trimmed = trim_silence(&resampled, silence_threshold);
    let minimum = (MIN_LIVE_SPEECH.as_secs_f64() * TARGET_SAMPLE_RATE as f64) as usize;
    if trimmed.len() < minimum {
        return None;
    }
    Some(encode_normalized_wav(trimmed, TARGET_SAMPLE_RATE))
}

/// Converts captured audio into one or more self-contained 16 kHz mono WAV
/// files, splitting long recordings into chunks of at most `chunk_secs`.
///
/// Splits are placed at the quietest 10 ms frame near each nominal boundary so
/// a word is unlikely to be cut in half, falling back to a hard split when no
/// quiet frame is found. `chunk_secs == 0` or a short recording yields a single
/// chunk. Sending chunks one at a time keeps each request small so a slow or
/// failing request cannot discard a whole long dictation.
pub fn split_and_encode(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    chunk_secs: u64,
    silence_threshold: f32,
) -> Vec<Vec<u8>> {
    let mono = downmix_to_mono(samples, channels);
    let resampled = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    split_mono_and_encode(&resampled, chunk_secs, silence_threshold)
}

/// Encoded chunks are preceded and followed by this much audio so the model
/// still hears a natural onset and release instead of a hard cut.
const SILENCE_PADDING_SAMPLES: usize = 1_600; // 100 ms at 16 kHz

/// A live split ends here so the model never loses the tail of a word.
///
/// Live dictation hands audio to the backend while the user is still speaking,
/// so the cut has to look like the split between two final chunks: it lands on
/// the quietest 10 ms frame of the last `LIVE_SPLIT_SEARCH` samples and keeps
/// `LIVE_SPLIT_TAIL` samples back, so a word in progress stays in the pending
/// audio instead of being transcribed half in one request and half in the next.
const LIVE_SPLIT_SEARCH: Duration = Duration::from_millis(1_500);
const LIVE_SPLIT_TAIL: Duration = Duration::from_millis(500);

/// Shortest run of pending audio that may be sent as a live chunk.
///
/// Whisper's accuracy collapses on sub-second slices: they lose the surrounding
/// words and invent replacements. Three seconds is long enough for a complete
/// sentence, and lets the split land on the natural pause right after the first
/// phrase. With a six-second floor the search window skipped that pause in a
/// normal sentence and cut the following word in half, which then appeared twice
/// in the final transcript.
const LIVE_MIN_SPLIT: Duration = Duration::from_secs(3);

/// Continuous speech longer than this is cut anyway.
///
/// A speaker who never pauses would otherwise postpone live text forever, so
/// the split falls back to a hard cut once this much audio has queued up. Kept
/// short: the first words of a dictation are what tells the user the recording
/// works, and waiting twenty seconds for them made the feature feel dead.
const LIVE_MAX_PENDING: Duration = Duration::from_secs(12);

/// A frame this much quieter than the average of the search window counts as a
/// pause even when it does not reach `silence_threshold`.
///
/// A microphone with a high noise floor never goes below the absolute
/// threshold, and waiting for it starved the live transcript until the hard
/// cut. Frames above `LIVE_QUIET_CEILING` times the threshold are still speech
/// even when they are the quietest thing in the window, so a loud take cannot
/// be chopped in the middle of a syllable.
const LIVE_QUIET_RATIO: f32 = 0.35;
const LIVE_QUIET_CEILING: f32 = 3.0;

/// The hard cut still lands on the quietest frame when the window has a real
/// dip; on an unbroken level it falls back to the nominal boundary.
const LIVE_HARD_CUT_RATIO: f32 = 0.5;

/// Chooses how many samples of `pending` (mono, already resampled to 16 kHz)
/// can be sent for live transcription now.
///
/// Returns `0` when the tail is still too short to be worth a request, which
/// also covers the case of a continuous stream with no audible pause.
pub fn live_split_point(pending: &[f32], sample_rate: u32, silence_threshold: f32) -> usize {
    let Some(silence_threshold) = speech_threshold(pending, silence_threshold) else {
        return 0;
    };
    let samples_per_ms = sample_rate as usize / 1_000;
    let tail = LIVE_SPLIT_TAIL.as_millis() as usize * samples_per_ms;
    if pending.len() <= tail {
        return 0;
    }

    let end = pending.len() - tail;
    let min_split = LIVE_MIN_SPLIT.as_millis() as usize * samples_per_ms;
    let search = (LIVE_SPLIT_SEARCH.as_millis() as usize * samples_per_ms)
        .min(end)
        .min(end.saturating_sub(min_split));
    // Nothing is long enough yet: keep accumulating instead of shipping audio
    // the model cannot transcribe reliably.
    if search == 0 {
        return 0;
    }
    let frame = (10 * samples_per_ms).max(1);
    let mut best = None;
    // Frame levels are mean amplitudes so they are comparable with
    // `silence_threshold`, which is a per-sample amplitude everywhere else in
    // this module.
    let mut best_level = f32::INFINITY;
    let mut total_level = 0.0_f32;
    let mut frames = 0_usize;
    let mut offset = end - search;
    while offset + frame <= end {
        let level: f32 = pending[offset..offset + frame]
            .iter()
            .map(|sample| sample.abs())
            .sum::<f32>()
            / frame as f32;
        total_level += level;
        frames += 1;
        if level < best_level {
            best_level = level;
            best = Some(offset + frame);
        }
        offset += frame;
    }

    let mean_level = if frames == 0 {
        0.0
    } else {
        total_level / frames as f32
    };
    let is_pause = best_level < silence_threshold
        || (best_level < mean_level * LIVE_QUIET_RATIO
            && best_level < silence_threshold * LIVE_QUIET_CEILING);
    if is_pause {
        return best.unwrap_or(end);
    }

    // No pause in reach: only cut through speech once waiting would starve the
    // live transcript, and let the caller keep accumulating until then.
    let max_pending = LIVE_MAX_PENDING.as_millis() as usize * samples_per_ms;
    if end < max_pending {
        return 0;
    }
    if best_level < mean_level * LIVE_HARD_CUT_RATIO {
        return best.unwrap_or(end);
    }
    end
}

/// Range of `pcm` that contains speech, with a little padding. The end points
/// snap to 10 ms frames so a trimmed chunk does not start mid-word.
fn trim_silence(pcm: &[f32], silence_threshold: f32) -> &[f32] {
    match speech_threshold(pcm, silence_threshold) {
        Some(threshold) => trim_silence_with_threshold(pcm, threshold),
        None => &pcm[..0],
    }
}

fn trim_silence_with_threshold(pcm: &[f32], threshold: f32) -> &[f32] {
    const FRAME: usize = 160; // 10 ms at 16 kHz
    let is_loud = |frame: &[f32]| frame.iter().any(|sample| sample.abs() > threshold);

    let first = pcm.chunks(FRAME).position(is_loud);
    let last = pcm.chunks(FRAME).rposition(is_loud);
    let (Some(first), Some(last)) = (first, last) else {
        return &pcm[..0];
    };

    let start = (first * FRAME).saturating_sub(SILENCE_PADDING_SAMPLES);
    let end = ((last + 1) * FRAME + SILENCE_PADDING_SAMPLES).min(pcm.len());
    &pcm[start..end]
}

/// Splits 16 kHz mono samples into chunks and encodes each as a WAV.
///
/// Leading and trailing silence is trimmed first: the model tends to invent
/// subtitle credits and other text when it is fed dead air, and trimming also
/// keeps the request small. Audio that never rises above the threshold yields
/// no chunks at all.
pub fn split_mono_and_encode(pcm: &[f32], chunk_secs: u64, silence_threshold: f32) -> Vec<Vec<u8>> {
    let Some(threshold) = speech_threshold(pcm, silence_threshold) else {
        return Vec::new();
    };
    let pcm = trim_silence_with_threshold(pcm, threshold);
    if pcm.is_empty() {
        return Vec::new();
    }

    let chunk_samples = (chunk_secs as usize) * TARGET_SAMPLE_RATE as usize;
    if chunk_secs == 0 || pcm.len() <= chunk_samples {
        return vec![encode_normalized_wav(pcm, TARGET_SAMPLE_RATE)];
    }

    let frame = (TARGET_SAMPLE_RATE as usize) / 100; // 10 ms analysis frame
    let search = chunk_samples / 5; // search the trailing 20% for a quiet spot
    let mut chunks = Vec::new();
    let mut start = 0;

    while start < pcm.len() {
        if pcm.len() - start <= chunk_samples {
            chunks.push(encode_normalized_wav(&pcm[start..], TARGET_SAMPLE_RATE));
            break;
        }

        let nominal_end = start + chunk_samples;
        let search_start = nominal_end - search;
        let mut best: Option<(usize, f32)> = None;
        let mut position = search_start;
        while position + frame <= nominal_end {
            let peak = pcm[position..position + frame]
                .iter()
                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
            if best.is_none_or(|(_, best_peak)| peak < best_peak) {
                best = Some((position + frame / 2, peak));
            }
            position += frame;
        }

        let cut = match best {
            Some((at, peak)) if peak <= threshold && at > start => at,
            _ => nominal_end,
        };
        chunks.push(encode_normalized_wav(&pcm[start..cut], TARGET_SAMPLE_RATE));
        start = cut;
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_averages_channels() {
        let samples = [1.0, 0.0, 0.5, 0.5];
        assert_eq!(downmix_to_mono(&samples, 2), vec![0.5, 0.5]);
    }

    #[test]
    fn resample_halves_the_length_when_halving_the_rate() {
        let samples: Vec<f32> = (0..48_000).map(|index| index as f32).collect();
        let resampled = resample_linear(&samples, 48_000, 16_000);
        assert!((resampled.len() as i32 - 16_000).abs() <= 1);
    }

    #[test]
    fn wav_header_is_well_formed() {
        let wav = encode_wav(&[0.0, 0.5, -0.5], TARGET_SAMPLE_RATE);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + 6);
    }

    #[test]
    fn decode_pcm_round_trips_encoded_audio() {
        let samples = [0.0_f32, 0.5, -0.5, 1.0, -1.0];
        let wav = encode_wav(&samples, TARGET_SAMPLE_RATE);
        let decoded = decode_pcm(&wav);
        assert_eq!(decoded.len(), samples.len());
        for (original, round_tripped) in samples.iter().zip(&decoded) {
            assert!(
                (original - round_tripped).abs() < 0.001,
                "{original} != {round_tripped}"
            );
        }
    }

    fn loud_signal(len: usize) -> Vec<f32> {
        (0..len)
            .map(|index| if index % 2 == 0 { 0.6 } else { -0.6 })
            .collect()
    }

    fn quiet_signal(len: usize, peak: f32) -> Vec<f32> {
        let scale = peak / 0.6;
        loud_signal(len)
            .into_iter()
            .map(|sample| sample * scale)
            .collect()
    }

    fn decoded_peak(wav: &[u8]) -> f32 {
        wav[44..]
            .chunks_exact(2)
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]).unsigned_abs())
            .max()
            .unwrap_or(0) as f32
            / i16::MAX as f32
    }

    #[test]
    fn live_split_waits_for_enough_audio() {
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize / 4);
        assert_eq!(live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02), 0);
    }

    #[test]
    fn live_split_ignores_pauses_before_the_minimum_chunk() {
        // A pause two seconds in is too early to send a live chunk; a short
        // slice makes whisper invent words, so the whole sentence must stay
        // pending until enough speech has accumulated.
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = loud_signal(rate * 4);
        for sample in &mut pcm[rate * 2..rate * 2 + rate / 2] {
            *sample = 0.0;
        }
        assert_eq!(live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02), 0);
    }

    #[test]
    fn live_split_prefers_a_pause() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = loud_signal(rate * 8);
        // 500 ms of near-silence near the end of the allowed region.
        for sample in &mut pcm[rate * 6..rate * 6 + rate / 2] {
            *sample = 0.0;
        }
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert!(split > rate * 6, "split {split} should pass the pause");
        assert!(split < pcm.len(), "split must keep the tail");
    }

    #[test]
    fn live_split_finds_a_pause_right_after_the_minimum_chunk() {
        // A normal 6.7 s sentence often has its only pause around 4.5 s; the
        // split must land there instead of cutting the following word at 6 s.
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = loud_signal(rate * 54 / 10);
        for sample in &mut pcm[rate * 45 / 10..rate * 5] {
            *sample = 0.0;
        }
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert!(
            split >= rate * 45 / 10 && split <= rate * 5,
            "split {split} should land in the 4.5-5.0 s pause"
        );
    }

    #[test]
    fn live_split_waits_instead_of_cutting_continuous_speech() {
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize * 10);
        assert_eq!(live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02), 0);
    }

    #[test]
    fn live_split_forces_a_cut_on_long_unbroken_speech() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let pcm = loud_signal(rate * 25);
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert_eq!(
            split,
            rate * 25 - rate / 2,
            "a long take must still produce text"
        );
    }

    #[test]
    fn live_split_uses_a_quiet_frame_below_the_threshold() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = loud_signal(rate * 8);
        // Low-level noise (mean 0.005) around 7 s, well under the 0.02 threshold.
        for (index, sample) in pcm[rate * 68 / 10..rate * 72 / 10].iter_mut().enumerate() {
            *sample = if index % 2 == 0 { 0.005 } else { -0.005 };
        }
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        let end = pcm.len() - rate / 2;
        assert!(
            split < end,
            "split {split} should land on the quiet frame, not at {end}"
        );
        assert!(
            split >= rate * 68 / 10,
            "split {split} should not cut before the quiet frame"
        );
    }

    #[test]
    fn live_split_finds_a_pause_above_the_noise_floor() {
        // A microphone whose idle level (0.03) sits above the default 0.02
        // threshold still has audible pauses: quieter frames must count.
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = loud_signal(rate * 8);
        for sample in pcm[rate * 6..rate * 6 + rate / 2].iter_mut() {
            *sample = 0.0;
        }
        for (index, sample) in pcm.iter_mut().enumerate() {
            if index < rate * 6 || index >= rate * 6 + rate / 2 {
                *sample += if index % 2 == 0 { 0.03 } else { -0.03 };
            }
        }

        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert!(
            split > rate * 6,
            "split {split} should pass the pause at 6 s"
        );
        assert!(split < pcm.len());
    }

    #[test]
    fn live_split_forces_a_cut_after_twelve_seconds() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let pcm = loud_signal(rate * 13);
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert!(split > 0, "unbroken speech must still produce live text");
        assert!(split <= rate * 13 - rate / 2);
    }

    #[test]
    fn live_chunk_of_silence_is_dropped() {
        let samples = vec![0.0; TARGET_SAMPLE_RATE as usize * 3];
        assert!(encode_live_chunk(&samples, 1, TARGET_SAMPLE_RATE, 0.02).is_none());
        assert!(!contains_audible_speech(&samples, 1, TARGET_SAMPLE_RATE));
    }

    #[test]
    fn quiet_live_chunk_is_kept_and_normalized() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut samples = vec![0.0; rate * 3];
        samples[rate..rate * 2].copy_from_slice(&quiet_signal(rate, 0.005));
        let wav = encode_live_chunk(&samples, 1, TARGET_SAMPLE_RATE, 0.02)
            .expect("whisper-level speech must not be dropped");
        let duration = wav_duration(&wav);
        assert!(duration >= Duration::from_secs(1));
        assert!(duration <= Duration::from_millis(1_300));
        assert!(
            decoded_peak(&wav) > 0.8,
            "quiet speech should be normalized before transcription"
        );
    }

    #[test]
    fn quiet_speech_survives_final_trimming() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = vec![0.0; rate * 4];
        pcm[rate..rate * 2].copy_from_slice(&quiet_signal(rate, 0.004));
        let chunks = split_mono_and_encode(&pcm, 120, 0.02);
        assert_eq!(chunks.len(), 1);
        assert!(decoded_peak(&chunks[0]) > 0.8);
    }

    #[test]
    fn contains_audible_speech_sees_whisper_level_audio() {
        let quiet = quiet_signal(TARGET_SAMPLE_RATE as usize, 0.005);
        assert!(contains_audible_speech(&quiet, 1, TARGET_SAMPLE_RATE));
        let noise = quiet_signal(TARGET_SAMPLE_RATE as usize, 0.0001);
        assert!(!contains_audible_speech(&noise, 1, TARGET_SAMPLE_RATE));
    }

    #[test]
    fn live_split_waits_on_continuous_quiet_speech() {
        let pcm = quiet_signal(TARGET_SAMPLE_RATE as usize * 8, 0.005);
        assert_eq!(live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02), 0);
    }

    #[test]
    fn live_split_cuts_long_quiet_speech() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let pcm = quiet_signal(rate * 13, 0.005);
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        assert!(split > 0, "long quiet speech must still produce live text");
        assert!(split <= rate * 13 - rate / 2);
        assert!(encode_live_chunk(&pcm[..split], 1, TARGET_SAMPLE_RATE, 0.02).is_some());
    }

    #[test]
    fn live_chunk_is_trimmed_to_speech() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut samples = vec![0.0; rate * 3];
        samples[rate..rate * 2].copy_from_slice(&loud_signal(rate));
        let wav = encode_live_chunk(&samples, 1, TARGET_SAMPLE_RATE, 0.02)
            .expect("speech should produce a request");
        // 1 s of speech plus 100 ms padding on both sides.
        assert!(wav_duration(&wav) < Duration::from_millis(1_300));
    }

    #[test]
    fn live_chunk_of_a_breath_is_dropped() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut samples = vec![0.0; rate * 2];
        // 300 ms blip: audible, but too short to transcribe reliably.
        samples[rate / 2..rate / 2 + rate * 3 / 10].copy_from_slice(&loud_signal(rate * 3 / 10));
        assert!(encode_live_chunk(&samples, 1, TARGET_SAMPLE_RATE, 0.02).is_none());
        // It is still speech, so the live loop must not advance past it.
        assert!(contains_audible_speech(&samples, 1, TARGET_SAMPLE_RATE));
    }

    #[test]
    fn live_split_never_cuts_the_tail() {
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize * 8);
        let split = live_split_point(&pcm, TARGET_SAMPLE_RATE, 0.02);
        let tail = LIVE_SPLIT_TAIL.as_millis() as usize * (TARGET_SAMPLE_RATE as usize / 1_000);
        assert!(split + tail <= pcm.len());
    }

    #[test]
    fn short_audio_is_a_single_chunk() {
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize);
        let chunks = split_mono_and_encode(&pcm, 120, 0.02);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn zero_chunk_secs_disables_chunking() {
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize * 300);
        let chunks = split_mono_and_encode(&pcm, 0, 0.02);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn silence_is_trimmed_away_entirely() {
        let pcm = vec![0.0_f32; TARGET_SAMPLE_RATE as usize * 5];
        assert!(split_mono_and_encode(&pcm, 120, 0.02).is_empty());
    }

    #[test]
    fn surrounding_silence_is_trimmed() {
        let rate = TARGET_SAMPLE_RATE as usize;
        let mut pcm = vec![0.0_f32; rate];
        pcm.extend(loud_signal(rate / 2));
        pcm.extend(vec![0.0_f32; rate]);

        let trimmed = trim_silence(&pcm, 0.02);
        assert!(trimmed.len() < pcm.len());
        assert!(trimmed.len() > rate / 2);
        assert!(
            (trimmed.len() as i64 - (rate / 2 + 2 * SILENCE_PADDING_SAMPLES) as i64).abs() <= 320
        );
    }

    #[test]
    fn empty_audio_has_no_chunks() {
        assert!(split_mono_and_encode(&[], 120, 0.02).is_empty());
    }

    #[test]
    fn long_quiet_audio_is_split_into_bounded_chunks() {
        let seconds = 300;
        let pcm = quiet_signal(TARGET_SAMPLE_RATE as usize * seconds, 0.005);
        let chunks = split_mono_and_encode(&pcm, 60, 0.02);
        assert!(chunks.len() >= 5, "got {} chunks", chunks.len());
        for chunk in &chunks {
            assert!(decoded_peak(chunk) > 0.8);
        }
    }

    #[test]
    fn long_audio_is_split_into_bounded_chunks() {
        // 300 s of loud audio with `chunk_secs = 60` must split into ~5 chunks.
        let seconds = 300;
        let pcm = loud_signal(TARGET_SAMPLE_RATE as usize * seconds);
        let chunks = split_mono_and_encode(&pcm, 60, 0.02);
        assert!(chunks.len() >= 5, "got {} chunks", chunks.len());

        let max_len = TARGET_SAMPLE_RATE as usize * 60 * 2 + 44;
        for chunk in &chunks {
            assert!(
                chunk.len() <= max_len,
                "chunk of {} bytes too large",
                chunk.len()
            );
            assert_eq!(&chunk[0..4], b"RIFF");
        }
    }

    #[test]
    fn splits_land_on_quiet_frames() {
        // Loud audio with a silent gap right before each nominal boundary should
        // be cut inside the silence instead of at the fixed boundary.
        let seconds = 120;
        let mut pcm = loud_signal(TARGET_SAMPLE_RATE as usize * seconds);
        let gap_start = TARGET_SAMPLE_RATE as usize * 55;
        let gap_len = TARGET_SAMPLE_RATE as usize * 2;
        for sample in &mut pcm[gap_start..gap_start + gap_len] {
            *sample = 0.0;
        }

        let chunks = split_mono_and_encode(&pcm, 60, 0.02);
        assert!(chunks.len() >= 2);
        // The first chunk should end within the silent gap rather than at 60 s.
        let first_samples = (chunks[0].len() - 44) / 2;
        assert!(first_samples >= gap_start);
        assert!(first_samples <= gap_start + gap_len);
    }
}
