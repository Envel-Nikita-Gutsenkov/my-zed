//! Built-in cloud presets and local speech-recognition models.

use std::path::{Path, PathBuf};

/// A preset for an OpenAI-compatible transcription endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudPreset {
    /// Identifier used in the `voice_input.cloud.provider` setting.
    pub id: &'static str,
    /// Human-readable name shown in the UI.
    pub name: &'static str,
    /// Base URL; the request is sent to `<endpoint>/audio/transcriptions`.
    pub endpoint: &'static str,
    /// Default model name for this provider.
    pub model: &'static str,
    /// Environment variable consulted when no key is configured.
    pub api_key_env: &'static str,
    /// Whether provider routing (`cheapest` / forced provider) is supported.
    pub supports_provider_routing: bool,
}

pub const CLOUD_PRESETS: &[CloudPreset] = &[
    CloudPreset {
        id: "groq",
        name: "Groq",
        endpoint: "https://api.groq.com/openai/v1",
        model: "whisper-large-v3-turbo",
        api_key_env: "GROQ_API_KEY",
        supports_provider_routing: false,
    },
    CloudPreset {
        id: "openai",
        name: "OpenAI",
        endpoint: "https://api.openai.com/v1",
        model: "whisper-1",
        api_key_env: "OPENAI_API_KEY",
        supports_provider_routing: false,
    },
    CloudPreset {
        id: "custom",
        name: "Custom OpenAI-compatible endpoint",
        endpoint: "",
        model: "",
        api_key_env: "MYZED_VOICE_API_KEY",
        // A custom endpoint may be an aggregator such as OpenRouter, which is
        // the only way provider routing still applies to a preset.
        supports_provider_routing: true,
    },
];

pub const DEFAULT_CLOUD_PRESET: &str = "groq";

pub fn cloud_preset(id: &str) -> Option<&'static CloudPreset> {
    CLOUD_PRESETS.iter().find(|preset| preset.id == id)
}

/// How a local model is executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalEngine {
    /// A `whisper.cpp` command-line binary.
    WhisperCpp,
    /// A `sherpa-onnx` command-line binary.
    SherpaOnnx,
    /// The `tinyasr` library, linked in-process.
    TinyAsr,
}

/// A local model that can be downloaded and run on this machine.
#[derive(Clone, Copy, Debug)]
pub struct LocalModelDef {
    /// Identifier used in the `voice_input.local.model` setting.
    pub id: &'static str,
    /// Human-readable name shown in the UI.
    pub name: &'static str,
    /// One-line description of the tradeoffs shown in the model manager.
    pub description: &'static str,
    pub engine: LocalEngine,
    /// Approximate download size, for display only.
    pub approx_size: &'static str,
    /// Primary language codes the model recognises, for display and selection.
    pub languages: &'static [&'static str],
    /// Files fetched into the model directory.
    pub download: Download,
}

#[derive(Clone, Copy, Debug)]
pub enum Download {
    /// Downloaded to `<model_dir>/<file_name>`.
    File {
        url: &'static str,
        file_name: &'static str,
    },
    /// Downloaded and unpacked in place with the system `tar`.
    Archive {
        url: &'static str,
        file_name: &'static str,
    },
    /// A gzipped TinyASR model file (`<model_file>`), fetched alongside the
    /// shared VAD and language-ID files and inflated into the model directory.
    TinyAsr { model_file: &'static str },
}

const fn whisper_cpp_model(url: &'static str, file_name: &'static str) -> Download {
    Download::File { url, file_name }
}

/// Base URL for TinyASR model files on Hugging Face.
pub const TINYASR_MODELS_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/";

/// Always-downloaded TinyASR support files (gzipped on the server).
pub const TINYASR_VAD_FILE: &str = "silero_vad.onnx.gz";
pub const TINYASR_LID_FILE: &str = "tinylid.bin.gz";

/// Strips the trailing `.gz` from a downloaded file name.
pub fn ungzipped_name(file_name: &str) -> &str {
    file_name.strip_suffix(".gz").unwrap_or(file_name)
}

/// Absolute URL of a TinyASR file on Hugging Face.
pub fn tinyasr_file_url(file_name: &str) -> String {
    format!("{TINYASR_MODELS_URL}{file_name}")
}

const TINYASR_DESCRIPTION: &str = "In-process TinyASR model. Very lightweight and fast on CPU; downloads in seconds.";

const fn tinyasr_model(
    id: &'static str,
    name: &'static str,
    model_file: &'static str,
    languages: &'static [&'static str],
) -> LocalModelDef {
    LocalModelDef {
        id,
        name,
        description: TINYASR_DESCRIPTION,
        engine: LocalEngine::TinyAsr,
        approx_size: "~40 MB",
        languages,
        download: Download::TinyAsr { model_file },
    }
}

pub const LOCAL_MODELS: &[LocalModelDef] = &[
    LocalModelDef {
        id: "parakeet-tdt-0.6b-v2",
        name: "Parakeet TDT 0.6B v2 (sherpa-onnx, int8)",
        description: "Fastest English model. Best speed/accuracy balance on CPU.",
        engine: LocalEngine::SherpaOnnx,
        approx_size: "~660 MB",
        languages: &[],
        download: Download::Archive {
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2",
            file_name: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2",
        },
    },
    LocalModelDef {
        id: "whisper-large-v3-turbo",
        name: "Whisper Large v3 Turbo (whisper.cpp)",
        description: "Multilingual, near-large accuracy but the slowest option on CPU. Only pick \
                      it on a machine that keeps up with real time.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~1.6 GB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin",
            "ggml-large-v3-turbo.bin",
        ),
    },
    LocalModelDef {
        id: "whisper-large-v3",
        name: "Whisper Large v3 (whisper.cpp)",
        description: "Highest accuracy, slowest on CPU. Use only if you have a fast machine.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~3.1 GB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3.bin",
            "ggml-large-v3.bin",
        ),
    },
    LocalModelDef {
        id: "whisper-medium",
        name: "Whisper Medium (whisper.cpp)",
        description: "Balanced multilingual accuracy at a moderate cost.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~1.5 GB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin",
            "ggml-medium.bin",
        ),
    },
    LocalModelDef {
        id: "whisper-small",
        name: "Whisper Small (whisper.cpp)",
        description: "Multilingual, higher accuracy than base but noticeably slower on a \
                      CPU-only machine.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~466 MB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
            "ggml-small.bin",
        ),
    },
    LocalModelDef {
        id: "whisper-base",
        name: "Whisper Base (whisper.cpp)",
        description: "Fast and low-memory, and on a CPU it transcribes roughly in real time.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~142 MB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
            "ggml-base.bin",
        ),
    },
    LocalModelDef {
        id: "whisper-tiny",
        name: "Whisper Tiny (whisper.cpp)",
        description: "Smallest and fastest, lowest accuracy. Good for quick notes.",
        engine: LocalEngine::WhisperCpp,
        approx_size: "~75 MB",
        languages: &[],
        download: whisper_cpp_model(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.bin",
            "ggml-tiny.bin",
        ),
    },
    // TinyASR: lightweight, in-process models with broad language coverage.
    // The English + Russian + Ukrainian pack is the default.
    tinyasr_model(
        "tinyasr-en-ru-uk",
        "TinyASR: English, Russian, Ukrainian",
        "en-ru-uk.tzf.gz",
        &["en", "ru", "uk"],
    ),
    tinyasr_model(
        "tinyasr-am",
        "TinyASR: Amharic",
        "am.tzf.gz",
        &["am"],
    ),
    tinyasr_model(
        "tinyasr-ar",
        "TinyASR: Arabic",
        "ar.tzf.gz",
        &["ar"],
    ),
    tinyasr_model(
        "tinyasr-be",
        "TinyASR: Belarusian",
        "be.tzf.gz",
        &["be"],
    ),
    tinyasr_model(
        "tinyasr-bg-sr-hr-bs-sl-mk",
        "TinyASR: Bulgarian, Serbian, Croatian, Bosnian, Slovenian, Macedonian",
        "bg-sr-hr-bs-sl-mk.tzf.gz",
        &["bg", "sr", "hr", "bs", "sl", "mk"],
    ),
    tinyasr_model(
        "tinyasr-bn",
        "TinyASR: Bengali",
        "bn.tzf.gz",
        &["bn"],
    ),
    tinyasr_model(
        "tinyasr-el",
        "TinyASR: Greek",
        "el.tzf.gz",
        &["el"],
    ),
    tinyasr_model(
        "tinyasr-en-es-it-pt",
        "TinyASR: English, Spanish, Italian, Portuguese",
        "en-es-it-pt.tzf.gz",
        &["en", "es", "it", "pt"],
    ),
    tinyasr_model(
        "tinyasr-en-fa",
        "TinyASR: English, Persian",
        "en-fa.tzf.gz",
        &["en", "fa"],
    ),
    tinyasr_model(
        "tinyasr-en-km",
        "TinyASR: English, Khmer",
        "en-km.tzf.gz",
        &["en", "km"],
    ),
    tinyasr_model(
        "tinyasr-fa",
        "TinyASR: Persian",
        "fa.tzf.gz",
        &["fa"],
    ),
    tinyasr_model(
        "tinyasr-fr-de",
        "TinyASR: French, German",
        "fr-de.tzf.gz",
        &["fr", "de"],
    ),
    tinyasr_model(
        "tinyasr-gu-bn-pa-si-or-as",
        "TinyASR: Gujarati, Bengali, Punjabi, Sinhala, Odia, Assamese",
        "gu-bn-pa-si-or-as.tzf.gz",
        &["gu", "bn", "pa", "si", "or", "as"],
    ),
    tinyasr_model(
        "tinyasr-he",
        "TinyASR: Hebrew",
        "he.tzf.gz",
        &["he"],
    ),
    tinyasr_model(
        "tinyasr-hi-mr-ur",
        "TinyASR: Hindi, Marathi, Urdu",
        "hi-mr-ur.tzf.gz",
        &["hi", "mr", "ur"],
    ),
    tinyasr_model(
        "tinyasr-hu-fi-et",
        "TinyASR: Hungarian, Finnish, Estonian",
        "hu-fi-et.tzf.gz",
        &["hu", "fi", "et"],
    ),
    tinyasr_model(
        "tinyasr-id-ms",
        "TinyASR: Indonesian, Malay",
        "id-ms.tzf.gz",
        &["id", "ms"],
    ),
    tinyasr_model(
        "tinyasr-ja",
        "TinyASR: Japanese",
        "ja.tzf.gz",
        &["ja"],
    ),
    tinyasr_model(
        "tinyasr-ka-hy",
        "TinyASR: Georgian, Armenian",
        "ka-hy.tzf.gz",
        &["ka", "hy"],
    ),
    tinyasr_model(
        "tinyasr-kk-ky",
        "TinyASR: Kazakh, Kyrgyz",
        "kk-ky.tzf.gz",
        &["kk", "ky"],
    ),
    tinyasr_model(
        "tinyasr-ko",
        "TinyASR: Korean",
        "ko.tzf.gz",
        &["ko"],
    ),
    tinyasr_model(
        "tinyasr-ku",
        "TinyASR: Kurdish",
        "ku.tzf.gz",
        &["ku"],
    ),
    tinyasr_model(
        "tinyasr-lt-lv",
        "TinyASR: Lithuanian, Latvian",
        "lt-lv.tzf.gz",
        &["lt", "lv"],
    ),
    tinyasr_model(
        "tinyasr-mn",
        "TinyASR: Mongolian",
        "mn.tzf.gz",
        &["mn"],
    ),
    tinyasr_model(
        "tinyasr-my",
        "TinyASR: Burmese",
        "my.tzf.gz",
        &["my"],
    ),
    tinyasr_model(
        "tinyasr-nl-sv-no-da-is-af",
        "TinyASR: Dutch, Swedish, Norwegian, Danish, Icelandic, Afrikaans",
        "nl-sv-no-da-is-af.tzf.gz",
        &["nl", "sv", "no", "da", "is", "af"],
    ),
    tinyasr_model(
        "tinyasr-pl-cs-sk",
        "TinyASR: Polish, Czech, Slovak",
        "pl-cs-sk.tzf.gz",
        &["pl", "cs", "sk"],
    ),
    tinyasr_model(
        "tinyasr-ro-sq",
        "TinyASR: Romanian, Albanian",
        "ro-sq.tzf.gz",
        &["ro", "sq"],
    ),
    tinyasr_model(
        "tinyasr-ta-te-kn-ml",
        "TinyASR: Tamil, Telugu, Kannada, Malayalam",
        "ta-te-kn-ml.tzf.gz",
        &["ta", "te", "kn", "ml"],
    ),
    tinyasr_model(
        "tinyasr-tg",
        "TinyASR: Tajik",
        "tg.tzf.gz",
        &["tg"],
    ),
    tinyasr_model(
        "tinyasr-th-lo",
        "TinyASR: Thai, Lao",
        "th-lo.tzf.gz",
        &["th", "lo"],
    ),
    tinyasr_model(
        "tinyasr-tk",
        "TinyASR: Turkmen",
        "tk.tzf.gz",
        &["tk"],
    ),
    tinyasr_model(
        "tinyasr-tr-az",
        "TinyASR: Turkish, Azerbaijani",
        "tr-az.tzf.gz",
        &["tr", "az"],
    ),
    tinyasr_model(
        "tinyasr-tt-ba",
        "TinyASR: Tatar, Bashkir",
        "tt-ba.tzf.gz",
        &["tt", "ba"],
    ),
    tinyasr_model(
        "tinyasr-uz",
        "TinyASR: Uzbek",
        "uz.tzf.gz",
        &["uz"],
    ),
    tinyasr_model(
        "tinyasr-vi",
        "TinyASR: Vietnamese",
        "vi.tzf.gz",
        &["vi"],
    ),
    tinyasr_model(
        "tinyasr-yue",
        "TinyASR: Cantonese",
        "yue.tzf.gz",
        &["yue"],
    ),
    tinyasr_model(
        "tinyasr-zh",
        "TinyASR: Chinese",
        "zh.tzf.gz",
        &["zh"],
    ),
];

pub const DEFAULT_LOCAL_MODEL: &str = "tinyasr-en-ru-uk";

/// Human-readable name for an ISO 639 language code, or `None` if unknown.
pub fn language_name(code: &str) -> Option<&'static str> {
    let base = code.split(['-', '_']).next().unwrap_or(code);
    let name = match base.to_ascii_lowercase().as_str() {
        "af" => "Afrikaans",
        "am" => "Amharic",
        "ar" => "Arabic",
        "as" => "Assamese",
        "az" => "Azerbaijani",
        "ba" => "Bashkir",
        "be" => "Belarusian",
        "bg" => "Bulgarian",
        "bn" => "Bengali",
        "bs" => "Bosnian",
        "cs" => "Czech",
        "da" => "Danish",
        "de" => "German",
        "el" => "Greek",
        "en" => "English",
        "es" => "Spanish",
        "et" => "Estonian",
        "fa" => "Persian",
        "fi" => "Finnish",
        "fr" => "French",
        "gu" => "Gujarati",
        "he" => "Hebrew",
        "hi" => "Hindi",
        "hr" => "Croatian",
        "hu" => "Hungarian",
        "hy" => "Armenian",
        "id" => "Indonesian",
        "is" => "Icelandic",
        "it" => "Italian",
        "ja" => "Japanese",
        "ka" => "Georgian",
        "kk" => "Kazakh",
        "km" => "Khmer",
        "kn" => "Kannada",
        "ko" => "Korean",
        "ku" => "Kurdish",
        "ky" => "Kyrgyz",
        "lo" => "Lao",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "mk" => "Macedonian",
        "ml" => "Malayalam",
        "mn" => "Mongolian",
        "mr" => "Marathi",
        "ms" => "Malay",
        "my" => "Burmese",
        "nl" => "Dutch",
        "no" => "Norwegian",
        "or" => "Odia",
        "pa" => "Punjabi",
        "pl" => "Polish",
        "pt" => "Portuguese",
        "ro" => "Romanian",
        "ru" => "Russian",
        "si" => "Sinhala",
        "sk" => "Slovak",
        "sl" => "Slovenian",
        "sq" => "Albanian",
        "sr" => "Serbian",
        "sv" => "Swedish",
        "ta" => "Tamil",
        "te" => "Telugu",
        "tg" => "Tajik",
        "th" => "Thai",
        "tk" => "Turkmen",
        "tr" => "Turkish",
        "tt" => "Tatar",
        "uk" => "Ukrainian",
        "ur" => "Urdu",
        "uz" => "Uzbek",
        "vi" => "Vietnamese",
        "yue" => "Cantonese",
        "zh" => "Chinese",
        _ => return None,
    };
    Some(name)
}

pub fn local_model(id: &str) -> Option<&'static LocalModelDef> {
    LOCAL_MODELS.iter().find(|model| model.id == id)
}

/// Directory that holds downloaded local models.
pub fn models_dir() -> PathBuf {
    default_models_dir()
}

/// The built-in download directory used when no override is configured.
pub fn default_models_dir() -> PathBuf {
    paths::data_dir().join("voice-models")
}

/// Directory for a specific local model.
pub fn model_dir(model: &LocalModelDef) -> PathBuf {
    model_dir_in(&models_dir(), model)
}

/// Directory for `model` inside a caller-supplied base directory.
pub fn model_dir_in(base: &Path, model: &LocalModelDef) -> PathBuf {
    base.join(model.id)
}

/// Whether the files for `model` are already present.
pub fn is_downloaded(model: &LocalModelDef) -> bool {
    is_downloaded_in(&model_dir(model), model)
}

/// Whether the files for the local model `id` are already present.
pub fn is_downloaded_by_id(id: &str) -> bool {
    local_model(id).is_some_and(is_downloaded)
}

/// Whether the files for `model` are present in `dir`.
pub fn is_downloaded_in(dir: &Path, model: &LocalModelDef) -> bool {
    match model.download {
        Download::File { file_name, .. } => dir.join(file_name).is_file(),
        Download::Archive { .. } => {
            // Unpacked archives contain a single top-level directory.
            dir.is_dir()
                && std::fs::read_dir(dir)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false)
        }
        Download::TinyAsr { model_file } => {
            dir.join(ungzipped_name(model_file)).is_file()
                && dir.join(ungzipped_name(TINYASR_VAD_FILE)).is_file()
        }
    }
}

/// whisper.cpp release that ships prebuilt command-line binaries.
///
/// Upstream stopped attaching binaries to the newest tags, so a release known to
/// carry them is pinned instead of following `latest`.
const WHISPER_CPP_RELEASE: &str = "v1.9.2";

/// Executable names whisper.cpp and sherpa-onnx use across platforms.
pub const WHISPER_BINARY_NAMES: &[&str] = &["whisper-cli", "whisper-cpp", "main"];
pub const SHERPA_BINARY_NAMES: &[&str] = &["sherpa-onnx-offline"];

/// Archive with prebuilt whisper.cpp binaries for the current platform.
#[derive(Clone, Debug)]
pub struct WhisperBinaryArchive {
    pub url: String,
    pub file_name: &'static str,
}

/// Download for the managed whisper.cpp binary, or `None` on platforms where
/// upstream publishes no build (macOS).
pub fn whisper_binary_archive() -> Option<WhisperBinaryArchive> {
    let asset = if cfg!(target_os = "windows") {
        // Upstream ships no arm64 Windows build for the pinned release, but the
        // x64 binary runs under Windows' emulation on arm64 machines.
        if cfg!(target_arch = "x86") {
            "whisper-bin-Win32.zip"
        } else {
            "whisper-bin-x64.zip"
        }
    } else if cfg!(target_os = "linux") {
        if cfg!(target_arch = "aarch64") {
            "whisper-bin-ubuntu-arm64.tar.gz"
        } else {
            "whisper-bin-ubuntu-x64.tar.gz"
        }
    } else {
        return None;
    };

    Some(WhisperBinaryArchive {
        url: format!(
            "https://github.com/ggml-org/whisper.cpp/releases/download/{WHISPER_CPP_RELEASE}/{asset}"
        ),
        file_name: asset,
    })
}

/// Directory the app installs local engine binaries into.
pub fn binaries_dir() -> PathBuf {
    paths::data_dir().join("voice-engines")
}

/// Finds a whisper.cpp binary, checking the managed install directory and then
/// `PATH`.
pub fn whisper_binary() -> Option<PathBuf> {
    find_executable(&binaries_dir(), WHISPER_BINARY_NAMES).or_else(|| {
        // `main` is only a name inside an unpacked whisper.cpp archive; picking
        // it up from `PATH` would find an unrelated program.
        ["whisper-cli", "whisper-cpp"]
            .iter()
            .find_map(|name| which(name))
    })
}

/// Recursively searches `dir` for a file named like one of `names`.
///
/// Names are matched in the given priority order. Unpacked archives ship both
/// the current `whisper-cli` and the legacy `main` wrapper, whose only job is
/// to print a deprecation notice and exit with an error; `read_dir` order is
/// arbitrary, so returning the first match regardless of name could select
/// the wrapper and make every transcription fail.
pub fn find_executable(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    fn search(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
        let mut directories = Vec::new();
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth > 0 {
                    directories.push(path);
                }
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case(stem) {
                return Some(path);
            }
        }
        directories
            .into_iter()
            .find_map(|directory| search(&directory, name, depth - 1))
    }

    names.iter().find_map(|name| search(dir, name, 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Archives ship the modern `whisper-cli` next to the legacy `main`
    /// wrapper, which only prints a deprecation notice. `read_dir` order is
    /// arbitrary, so the search must honour the name priority instead of
    /// returning whichever file it happened to see first.
    #[test]
    fn prefers_whisper_cli_over_legacy_main_wrapper() {
        let dir = std::env::temp_dir().join(format!(
            "voice-input-binary-priority-{}",
            std::process::id()
        ));
        let nested = dir.join("whisper-bin");
        std::fs::create_dir_all(&nested).expect("create temp dir");
        for name in ["main", "whisper-cli"] {
            std::fs::write(nested.join(name), b"").expect("write decoy binary");
        }

        let found = find_executable(&dir, WHISPER_BINARY_NAMES);
        std::fs::remove_dir_all(&dir).expect("clean temp dir");

        let found = found.expect("whisper binary should be found");
        assert_eq!(
            found.file_name().and_then(|name| name.to_str()),
            Some("whisper-cli")
        );
    }

    #[test]
    fn tinyasr_models_are_gzipped_tzf_files() {
        for model in LOCAL_MODELS
            .iter()
            .filter(|model| model.engine == LocalEngine::TinyAsr)
        {
            let Download::TinyAsr { model_file } = model.download else {
                panic!("{} is not a TinyAsr download", model.id);
            };
            assert!(
                model_file.ends_with(".tzf.gz"),
                "{} has unexpected model file {model_file}",
                model.id
            );
            assert!(!model.languages.is_empty(), "{} has no languages", model.id);
        }
    }

    #[test]
    fn default_local_model_exists_in_catalog() {
        let model = local_model(DEFAULT_LOCAL_MODEL).expect("default model must exist");
        assert_eq!(model.engine, LocalEngine::TinyAsr);
    }

    #[test]
    fn tinyasr_download_requires_model_and_vad_files() {
        let model = local_model("tinyasr-en-ru-uk").expect("tinyasr en-ru-uk model must exist");
        let Download::TinyAsr { model_file } = model.download else {
            panic!("expected TinyAsr download");
        };
        let dir = std::env::temp_dir().join(format!(
            "voice-input-tinyasr-readiness-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join(ungzipped_name(model_file)), b"").expect("write model");
        assert!(!is_downloaded_in(&dir, model));

        std::fs::write(dir.join(ungzipped_name(TINYASR_VAD_FILE)), b"").expect("write vad");
        assert!(is_downloaded_in(&dir, model));
        std::fs::remove_dir_all(&dir).expect("clean temp dir");
    }

    #[test]
    fn tinyasr_engine_needs_no_binary() {
        let result = resolve_binary(LocalEngine::TinyAsr, None);
        assert!(result.is_err());
    }

    #[test]
    fn language_names_map_known_and_unknown_codes() {
        assert_eq!(language_name("ru"), Some("Russian"));
        assert_eq!(language_name("en-US"), Some("English"));
        assert_eq!(language_name("EN"), Some("English"));
        assert_eq!(language_name("xx"), None);
    }
}

/// Resolves the executable used for a local engine.
///
/// An explicit `binary_path` setting wins; then the binary installed by the app;
/// then the usual binary names looked up in `PATH`.
pub fn resolve_binary(engine: LocalEngine, configured: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(configured) = configured {
        if configured.is_file() {
            return Ok(configured.to_path_buf());
        }
        anyhow::bail!("configured binary {} does not exist", configured.display());
    }

    let candidates: &[&str] = match engine {
        LocalEngine::WhisperCpp => WHISPER_BINARY_NAMES,
        LocalEngine::SherpaOnnx => SHERPA_BINARY_NAMES,
        LocalEngine::TinyAsr => {
            anyhow::bail!("TinyASR runs in-process and needs no external binary")
        }
    };

    if let Some(path) = find_executable(&binaries_dir(), candidates) {
        return Ok(path);
    }

    for candidate in candidates {
        if let Some(path) = which(candidate) {
            return Ok(path);
        }
    }

    anyhow::bail!(
        "could not find {} in PATH; install it from Settings → Voice Input or set \
         `voice_input.local.binary_path`",
        candidates.join(" / ")
    )
}

fn which(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string())
            .split(';')
            .map(|extension| extension.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };

    for directory in std::env::split_paths(&path_var) {
        for extension in &extensions {
            let candidate = if extension.is_empty() {
                directory.join(program)
            } else {
                directory.join(format!("{program}{extension}"))
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}
