//! Optional post-processing of a transcript with the inline assistant model.
//!
//! Dictation is transcribed by Whisper-like engines that get punctuation and
//! casing wrong, and occasionally mis-hear a word. Asking a small model to fix
//! exactly those things is much cheaper than asking it to rewrite the text, so
//! the prompts below are deliberately narrow and the answer is validated before
//! it is used: a model that ignores the instructions must never be able to
//! replace the spoken text with commentary.

use settings_content::VoiceInputCorrection;

const LIGHT_INSTRUCTIONS: &str = "\
You clean up a speech-to-text transcript. Rewrite it with:
- correct punctuation and sentence casing;
- filler words and false starts removed (um, uh, \"э-э\", \"ну\", repeated words);
- obvious recognition slips fixed when the intended word is clear from context.

Keep everything else: the language, the wording, the word order, technical terms,
identifiers, file names and numbers. Do not answer, summarize or explain. If the
transcript is already clean, return it unchanged.";

const FULL_INSTRUCTIONS: &str = "\
You clean up and lightly edit a speech-to-text transcript. Rewrite it with:
- correct punctuation and sentence casing;
- filler words and false starts removed (um, uh, \"э-э\", \"ну\", repeated words);
- obvious recognition slips fixed when the intended word is clear from context;
- sentences made readable: split run-ons, drop duplicated fragments.

Preserve the meaning, the language, all technical terms, identifiers, file names
and numbers. Do not answer, summarize, add information or explain. If the
transcript is already clean, return it unchanged.";

/// Builds the prompt used to correct `transcript`, or `None` when correction is
/// disabled or there is nothing worth sending to a model.
pub fn prompt(correction: VoiceInputCorrection, transcript: &str) -> Option<String> {
    let transcript = transcript.trim();
    if !correction.is_enabled() || transcript.is_empty() {
        return None;
    }

    let instructions = match correction {
        VoiceInputCorrection::Off => return None,
        VoiceInputCorrection::Light => LIGHT_INSTRUCTIONS,
        VoiceInputCorrection::Full => FULL_INSTRUCTIONS,
    };

    Some(format!(
        "{instructions}\n\nReply with the corrected transcript only, wrapped in \
         <transcript> tags.\n\n<transcript>\n{transcript}\n</transcript>"
    ))
}

/// Extracts the corrected transcript from a model reply, falling back to the
/// original text whenever the reply is not a plain, sane rewrite of it.
pub fn apply(original: &str, reply: &str) -> String {
    let original = original.trim();

    let corrected = extract_tagged(reply)
        .map(str::to_string)
        .unwrap_or_else(|| strip_wrapping(reply.trim()).to_string());
    let corrected = corrected.trim();

    if !is_plausible(original, corrected) {
        return original.to_string();
    }
    corrected.to_string()
}

fn extract_tagged(reply: &str) -> Option<&str> {
    let start = reply.find("<transcript>")? + "<transcript>".len();
    let rest = &reply[start..];
    let end = rest.find("</transcript>").unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn strip_wrapping(text: &str) -> &str {
    let mut text = text;
    for wrapper in ['"', '\'', '`'] {
        if text.len() < 2 {
            break;
        }
        if text.starts_with(wrapper) && text.ends_with(wrapper) {
            text = text[wrapper.len_utf8()..text.len() - wrapper.len_utf8()].trim();
        }
    }
    text
}

fn is_plausible(original: &str, corrected: &str) -> bool {
    if corrected.is_empty() {
        return false;
    }
    // A rewrite that is drastically longer is almost always commentary, and one
    // that is drastically shorter has dropped the spoken content.
    let budget = original.chars().count() * 3 + 40;
    if corrected.chars().count() > budget {
        return false;
    }
    let original_length = original.chars().count();
    if corrected.chars().count() < original_length / 4 {
        return false;
    }
    // Corrections stay a single block of prose; extra lines mean the model
    // answered instead of rewriting.
    if !original.contains('\n')
        && corrected
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
            > 1
    {
        return false;
    }
    // Refusals and prefaces are the usual way a model breaks the contract.
    const PREFACES: [&str; 8] = [
        "Sure",
        "Here is",
        "Here's",
        "Of course",
        "Certainly",
        "Конечно",
        "Вот",
        "Готово",
    ];
    !PREFACES
        .iter()
        .any(|preface| corrected.starts_with(preface))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_correction_sends_nothing() {
        assert!(prompt(VoiceInputCorrection::Off, "hello").is_none());
        assert!(prompt(VoiceInputCorrection::Light, "   ").is_none());
    }

    #[test]
    fn tagged_reply_is_unwrapped() {
        let reply = "Sure!\n<transcript>Привет, мир.</transcript>\nHope this helps.";
        assert_eq!(apply("привет мир", reply), "Привет, мир.");
    }

    #[test]
    fn quoted_reply_is_unwrapped() {
        assert_eq!(apply("hello world", "\"Hello, world.\""), "Hello, world.");
    }

    #[test]
    fn commentary_is_rejected() {
        let original = "open the file";
        let reply = "Here is the corrected transcript you asked for:\n\nOpen the file.";
        assert_eq!(apply(original, reply), original);
    }

    #[test]
    fn empty_reply_keeps_original() {
        assert_eq!(apply("keep me", "   "), "keep me");
    }

    #[test]
    fn run_away_length_is_rejected() {
        let original = "short";
        let reply = "short ".repeat(50);
        assert_eq!(apply(original, &reply), original);
    }

    #[test]
    fn normal_rewrite_is_kept() {
        assert_eq!(
            apply(
                "надо переделать голосовой ввод",
                "Надо переделать голосовой ввод."
            ),
            "Надо переделать голосовой ввод."
        );
    }
}
