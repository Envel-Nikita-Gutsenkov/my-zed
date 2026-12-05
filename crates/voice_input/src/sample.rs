//! Bundled short dictation samples for the "Test model" action.
//!
//! Comparing models only from live dictation is unreliable: the audio differs
//! every time, so two takes cannot be compared. These clips are fixed, have a
//! known reference transcript, and are short enough to run in a few seconds on a
//! CPU. That lets the UI report both how fast a model runs on this machine and
//! how accurate its output is.

use std::time::Duration;

/// A bundled recording with the exact text that was spoken into it.
pub struct DictationSample {
    pub id: &'static str,
    pub name: &'static str,
    pub language: &'static str,
    pub reference: &'static str,
    wav: &'static [u8],
}

impl DictationSample {
    /// 16 kHz mono 16-bit WAV, ready for any transcription backend.
    pub fn wav(&self) -> Vec<u8> {
        self.wav.to_vec()
    }

    pub fn duration(&self) -> Duration {
        crate::wav::wav_duration(self.wav)
    }
}

pub const SAMPLES: &[DictationSample] = &[
    DictationSample {
        id: "sample-ru",
        name: "Russian sample",
        language: "Russian",
        reference: "Привет! Это короткая проверка голосового ввода. Сегодня хорошая погода, \
                    и я записываю сообщение на русском языке.",
        wav: include_bytes!("../assets/dictation-sample-ru.wav"),
    },
    DictationSample {
        id: "sample-en",
        name: "English sample",
        language: "English",
        reference: "Hello! This is a short check of the voice input. The weather is nice today, \
                    and I am recording a message in English.",
        wav: include_bytes!("../assets/dictation-sample-en.wav"),
    },
];

pub fn sample(id: &str) -> Option<&'static DictationSample> {
    SAMPLES.iter().find(|sample| sample.id == id)
}

/// Word error rate of `hypothesis` against `reference`, as a fraction.
///
/// Both sides are lowercased and stripped of punctuation before comparison, so
/// differences in capitalisation and commas do not count as errors. The result
/// is the Levenshtein distance over words divided by the reference word count;
/// `0.0` is a perfect transcript, `1.0` means every word was wrong.
pub fn word_error_rate(reference: &str, hypothesis: &str) -> f64 {
    let reference = normalize_words(reference);
    let hypothesis = normalize_words(hypothesis);
    if reference.is_empty() {
        return 0.0;
    }
    let distance = edit_distance(&reference, &hypothesis);
    distance as f64 / reference.len() as f64
}

fn normalize_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || character == '\'' {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(|word| word.trim_matches('\'').to_string())
        .filter(|word| !word.is_empty())
        .collect()
}

fn edit_distance(reference: &[String], hypothesis: &[String]) -> usize {
    let mut previous: Vec<usize> = (0..=hypothesis.len()).collect();
    let mut current = vec![0; hypothesis.len() + 1];
    for (row, reference_word) in reference.iter().enumerate() {
        current[0] = row + 1;
        for (column, hypothesis_word) in hypothesis.iter().enumerate() {
            let substitution = previous[column] + usize::from(reference_word != hypothesis_word);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[hypothesis.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_samples_are_valid_wavs() {
        for sample in SAMPLES {
            let duration = sample.duration();
            assert!(
                duration > Duration::from_secs(3) && duration < Duration::from_secs(20),
                "{} lasted {duration:?}",
                sample.id
            );
            assert_eq!(&sample.wav()[..4], b"RIFF");
        }
    }

    #[test]
    fn word_error_rate_ignores_case_and_punctuation() {
        assert_eq!(word_error_rate("Hello, world!", "hello world"), 0.0);
        let rate = word_error_rate("one two three four", "one too three four");
        assert!((rate - 0.25).abs() < 1e-9, "rate was {rate}");
        assert_eq!(word_error_rate("one two", ""), 1.0);
    }
}
