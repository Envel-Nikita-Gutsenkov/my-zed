//! Local (on-device) transcription.
//!
//! Models are downloaded into the app data directory (or a directory chosen in
//! settings) and executed through a command-line binary (`whisper.cpp` or
//! `sherpa-onnx`). Downloads stream to disk while reporting progress, and
//! archives are unpacked with the system `tar` (bsdtar on Windows 10+, GNU tar
//! elsewhere).
//!
//! Nothing about the invocation is hardcoded beyond the arguments the engines
//! require: the model, binary, thread count, and any extra arguments all come
//! from `voice_input.local` settings.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use futures::{AsyncReadExt as _, AsyncWriteExt as _};
use gpui::BackgroundExecutor;
use http_client::{AsyncBody, HttpClient, Method, Request};
use smol::process::Command;
use util::ResultExt as _;

use crate::VoiceInputLocalEngine;
use crate::catalog::{self, Download, LocalEngine, LocalModelDef};
use crate::settings::VoiceInputSettings;
use crate::wav::{decode_pcm, wav_duration};

/// Shared counters for an in-progress model download.
#[derive(Clone, Debug, Default)]
pub struct DownloadProgress {
    pub downloaded: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
}

impl DownloadProgress {
    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Fraction in `0.0..=1.0`, or `None` when the size is unknown.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total();
        (total > 0).then(|| (self.downloaded() as f32 / total as f32).min(1.0))
    }
}

/// Directory that built-in models are downloaded into, honoring
/// `voice_input.local.models_dir`.
pub fn models_dir(settings: &VoiceInputSettings) -> PathBuf {
    let local = settings.content().local();
    local
        .models_dir()
        .map(PathBuf::from)
        .unwrap_or_else(catalog::default_models_dir)
}

/// Ensures the model is present on disk, downloading it if necessary.
///
/// Returns the primary path of the model: the model file for whisper.cpp, or
/// the unpacked model directory for sherpa-onnx.
pub async fn ensure_model(
    model: &LocalModelDef,
    base_dir: &Path,
    client: &dyn HttpClient,
    progress: &DownloadProgress,
) -> Result<PathBuf> {
    let dir = catalog::model_dir_in(base_dir, model);
    if catalog::is_downloaded_in(&dir, model) {
        return primary_path(model, &dir);
    }

    std::fs::create_dir_all(&dir)
        .with_context(|| format!("could not create model directory {}", dir.display()))?;

    match model.download {
        Download::File { url, file_name } => {
            let destination = dir.join(file_name);
            let partial = dir.join(format!("{file_name}.part"));
            download_to_file(client, url, &partial, progress).await?;
            std::fs::rename(&partial, &destination).with_context(|| {
                format!(
                    "could not move the downloaded model to {}",
                    destination.display()
                )
            })?;
            Ok(destination)
        }
        Download::Archive { url, file_name } => {
            let archive_path = dir.join(file_name);
            download_to_file(client, url, &archive_path, progress).await?;
            extract_archive(&archive_path, &dir).await?;
            std::fs::remove_file(&archive_path).log_err();
            primary_path(model, &dir)
        }
        Download::TinyAsr { model_file } => {
            for file_name in [
                model_file,
                catalog::TINYASR_VAD_FILE,
                catalog::TINYASR_LID_FILE,
            ] {
                download_and_inflate(client, file_name, &dir, progress).await?;
            }
            primary_path(model, &dir)
        }
    }
}

/// Downloads a gzipped TinyASR file and inflates it next to the part file.
async fn download_and_inflate(
    client: &dyn HttpClient,
    source_file: &str,
    dir: &Path,
    progress: &DownloadProgress,
) -> Result<()> {
    let target = dir.join(catalog::ungzipped_name(source_file));
    if target.is_file() {
        return Ok(());
    }
    let url = catalog::tinyasr_file_url(source_file);
    let partial = dir.join(format!("{source_file}.part"));
    if let Err(error) = download_to_file(client, &url, &partial, progress).await {
        std::fs::remove_file(&partial).log_err();
        return Err(error);
    }
    let inflate_result = inflate_gzip_file(&partial, &target);
    std::fs::remove_file(&partial).log_err();
    if inflate_result.is_err() {
        std::fs::remove_file(&target).log_err();
    }
    inflate_result
}

fn inflate_gzip_file(source: &Path, destination: &Path) -> Result<()> {
    let compressed = std::fs::File::open(source)
        .with_context(|| format!("could not open {}", source.display()))?;
    let mut decoder = flate2::read::GzDecoder::new(std::io::BufReader::new(compressed));
    let mut output = std::fs::File::create(destination)
        .with_context(|| format!("could not create {}", destination.display()))?;
    std::io::copy(&mut decoder, &mut output)
        .with_context(|| format!("could not decompress {}", source.display()))?;
    Ok(())
}

fn primary_path(model: &LocalModelDef, dir: &Path) -> Result<PathBuf> {
    match model.download {
        Download::File { file_name, .. } => Ok(dir.join(file_name)),
        Download::TinyAsr { model_file } => {
            Ok(dir.join(catalog::ungzipped_name(model_file)))
        }
        Download::Archive { .. } => {
            // Unpacked archives contain a single top-level directory that holds
            // the model files; sherpa's engine reads them from there.
            let entry = std::fs::read_dir(dir)
                .with_context(|| format!("could not read {}", dir.display()))?
                .filter_map(|entry| entry.ok())
                .find(|entry| entry.path().is_dir())
                .ok_or_else(|| anyhow!("no model directory found in {}", dir.display()))?;
            Ok(entry.path())
        }
    }
}

pub(crate) async fn download_to_file(
    client: &dyn HttpClient,
    url: &str,
    destination: &Path,
    progress: &DownloadProgress,
) -> Result<()> {
    let request = Request::builder()
        .method(Method::GET)
        .uri(url)
        .body(AsyncBody::empty())
        .with_context(|| format!("invalid download URL {url}"))?;

    let mut response = client
        .send(request)
        .await
        .with_context(|| format!("could not reach {url}"))?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("download failed with {status} for {url}");
    }

    let total = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    progress.total.store(total, Ordering::Relaxed);

    let mut file = std::fs::File::create(destination)
        .with_context(|| format!("could not create {}", destination.display()))?;
    let mut buffer = vec![0u8; 256 * 1024];
    let body = response.body_mut();

    loop {
        let read = body
            .read(&mut buffer)
            .await
            .context("could not read the download")?;
        if read == 0 {
            break;
        }
        std::io::Write::write_all(&mut file, &buffer[..read])
            .with_context(|| format!("could not write {}", destination.display()))?;
        progress
            .downloaded
            .fetch_add(read as u64, Ordering::Relaxed);
    }

    Ok(())
}

pub(crate) async fn extract_archive(archive: &Path, destination: &Path) -> Result<()> {
    let status = hidden_command(Path::new("tar"))
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .status()
        .await
        .context("could not run `tar` to unpack the archive")?;
    if !status.success() {
        anyhow::bail!("`tar` failed to unpack {}", archive.display());
    }
    Ok(())
}

/// Builds a command that does not flash a console window on Windows.
fn hidden_command(binary: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(binary);
    #[cfg(windows)]
    {
        // `Command` here is smol's, so the trait has to come from smol's
        // re-exported `async-process`; std's `CommandExt` does not apply to it.
        use smol::process::windows::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Downloads and unpacks the prebuilt whisper.cpp binary into the directory the
/// app owns, so the local engine works without a manual install.
pub async fn install_whisper_binary(
    client: &dyn HttpClient,
    progress: &DownloadProgress,
) -> Result<PathBuf> {
    let archive = catalog::whisper_binary_archive().ok_or_else(|| {
        anyhow!(
            "there is no prebuilt whisper.cpp binary for this platform; install it yourself \
             and set `voice_input.local.binary_path`"
        )
    })?;
    let directory = catalog::binaries_dir();
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("could not create {}", directory.display()))?;

    let archive_path = directory.join(archive.file_name);
    let partial_path = directory.join(format!("{}.part", archive.file_name));
    download_to_file(client, &archive.url, &partial_path, progress).await?;
    std::fs::rename(&partial_path, &archive_path)
        .with_context(|| format!("could not rename {}", partial_path.display()))?;

    extract_archive(&archive_path, &directory).await?;
    std::fs::remove_file(&archive_path).log_err();

    let binary = catalog::find_executable(&directory, catalog::WHISPER_BINARY_NAMES)
        .ok_or_else(|| anyhow!("the downloaded archive did not contain whisper.cpp"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&binary)
            .map(|metadata| metadata.permissions().mode())
            .unwrap_or(0o755);
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(mode | 0o755))
            .with_context(|| format!("could not make {} executable", binary.display()))?;
    }
    log::info!("voice input: installed whisper.cpp at {}", binary.display());
    Ok(binary)
}

/// Resolves the local engine and the model file it should load.
fn local_engine_and_model(settings: &VoiceInputSettings) -> Result<(LocalEngine, PathBuf)> {
    let local = settings.content().local();
    if let Some(path) = local.model_path() {
        let engine = catalog_engine(local.engine())?;
        return Ok((engine, PathBuf::from(path)));
    }

    let model_id = local.model();
    let model = catalog::local_model(model_id)
        .ok_or_else(|| anyhow!("unknown `voice_input.local.model` {model_id:?}"))?;
    let dir = catalog::model_dir_in(&models_dir(settings), model);
    if !catalog::is_downloaded_in(&dir, model) {
        anyhow::bail!(
            "the local model {model_id:?} is not downloaded yet; open the microphone menu to fetch it or set `voice_input.local.model_path`"
        );
    }
    Ok((model.engine, primary_path(model, &dir)?))
}

/// Starts the local model server ahead of the first live chunk.
///
/// Loading a model into memory costs seconds (a Large model takes ~10 s on
/// CPU), and that cost used to land on the first live chunk, so the whole load
/// happened while the user was already speaking and nothing appeared in the
/// composer. Warming the server when the recording starts moves that wait to
/// the moment the microphone opens, where it overlaps with the first sentence.
pub async fn prewarm_local(
    executor: &BackgroundExecutor,
    settings: &VoiceInputSettings,
) -> Result<()> {
    let local = settings.content().local();
    let (engine, model_path) = local_engine_and_model(settings)?;
    if engine != LocalEngine::WhisperCpp {
        return Ok(());
    }
    let binary = catalog::resolve_binary(engine, local.binary_path().map(Path::new))?;
    let Some(server_binary) = whisper_server_binary(&binary) else {
        return Ok(());
    };
    ensure_whisper_server(executor, &server_binary, &model_path, local.threads())
        .await
        .map(|_port| ())
}

/// Transcribes 16 kHz mono WAV audio with a local model.
pub async fn transcribe_local(
    executor: &BackgroundExecutor,
    settings: &VoiceInputSettings,
    wav: &[u8],
    prompt_context: Option<&str>,
) -> Result<String> {
    let content = settings.content();
    let local = content.local();

    let language = content.language().unwrap_or("auto").to_string();
    let binary_path = local.binary_path().map(Path::new);
    let extra_args = local.extra_args();

    let (engine, model_path) = local_engine_and_model(settings)?;

    if engine == LocalEngine::TinyAsr {
        let vad_path = model_path
            .parent()
            .map(|dir| dir.join(catalog::ungzipped_name(catalog::TINYASR_VAD_FILE)))
            .ok_or_else(|| {
                anyhow!(
                    "TinyASR model {} has no parent directory",
                    model_path.display()
                )
            })?;
        let pcm = decode_pcm(wav);
        return transcribe_tinyasr(
            &model_path,
            &vad_path,
            content.language(),
            local.threads(),
            prompt_context,
            &pcm,
        );
    }

    let binary = catalog::resolve_binary(engine, binary_path)?;
    let wav_path = write_temp_wav(wav)?;
    let timeout = local_timeout(wav);
    let result = match engine {
        LocalEngine::WhisperCpp => {
            // Loading a model costs seconds (a Large model takes ~10 s on CPU),
            // so a per-chunk process made every dictation feel frozen.
            // `whisper-server` keeps the model in memory; fall back to one-shot
            // `whisper-cli` only if the server cannot be started.
            let server = run_whisper_server(
                executor,
                &binary,
                &model_path,
                wav,
                &language,
                local.threads(),
                prompt_context,
            )
            .await;
            match server {
                Ok(Some(text)) => Ok(text),
                Ok(None) => {
                    run_whisper_cpp(
                        executor,
                        &binary,
                        &model_path,
                        &wav_path,
                        &language,
                        local.threads(),
                        prompt_context,
                        extra_args,
                        timeout,
                    )
                    .await
                }
                Err(server_error) => {
                    log::warn!(
                        "whisper-server request failed, falling back to a one-shot run: {server_error:#}"
                    );
                    match run_whisper_cpp(
                        executor,
                        &binary,
                        &model_path,
                        &wav_path,
                        &language,
                        local.threads(),
                        prompt_context,
                        extra_args,
                        timeout,
                    )
                    .await
                    {
                        Ok(text) => Ok(text),
                        Err(cli_error) => Err(server_error.context(format!(
                            "one-shot whisper-cli fallback also failed: {cli_error:#}"
                        ))),
                    }
                }
            }
        }
        LocalEngine::SherpaOnnx => {
            run_sherpa_onnx(
                executor,
                &binary,
                &model_path,
                &wav_path,
                extra_args,
                timeout,
            )
            .await
        }
        LocalEngine::TinyAsr => {
            unreachable!("TinyASR is transcribed in-process before binary resolution")
        }
    };
    std::fs::remove_file(&wav_path).log_err();
    result
}

fn transcribe_tinyasr(
    model_path: &Path,
    vad_path: &Path,
    requested_language: Option<&str>,
    threads: Option<usize>,
    prompt_context: Option<&str>,
    pcm: &[f32],
) -> Result<String> {
    let mut models = tinyasr::Models::load_file(model_path, vad_path).map_err(|error| {
        anyhow!(
            "could not load TinyASR model {}: {error}",
            model_path.display()
        )
    })?;
    models.set_threads(threads.unwrap_or_else(default_threads).max(1));

    let available = models.langs();
    let language = select_tinyasr_language(
        requested_language,
        &available,
        model_path.parent(),
        vad_path,
        pcm,
    );
    let mut transcription = tinyasr::Transcription::new(&models, &language, tinyasr::DEFAULT_BEAM)
        .map_err(|error| anyhow!("could not start TinyASR transcription: {error}"))?;
    if let Some(context) = prompt_context.map(str::trim).filter(|text| !text.is_empty()) {
        transcription.set_context(&[(context, 1.0)], tinyasr::DEFAULT_CONTEXT_SCORE);
    }
    transcription.push(pcm);
    transcription.finish();

    let mut text = String::new();
    for piece in transcription {
        append_tinyasr_piece(&mut text, &piece);
    }
    Ok(text.trim().to_string())
}

fn append_tinyasr_piece(text: &mut String, words: &[tinyasr::Word]) {
    for word in words {
        if !text.is_empty() && !word.join {
            text.push(' ');
        }
        text.push_str(&word.text);
    }
}

fn select_tinyasr_language(
    requested: Option<&str>,
    available: &[&str],
    model_dir: Option<&Path>,
    vad_path: &Path,
    pcm: &[f32],
) -> String {
    if let Some(requested) = requested
        .map(str::trim)
        .filter(|code| !code.is_empty() && !code.eq_ignore_ascii_case("auto"))
    {
        if let Some(matched) = available
            .iter()
            .find(|code| tinyasr_language_matches(code, requested))
        {
            return (*matched).to_string();
        }
        log::warn!(
            "voice input: language {requested:?} is not supported by this TinyASR model ({available:?}); detecting it instead"
        );
    }

    let fallback = available
        .first()
        .map(|code| (*code).to_string())
        .unwrap_or_else(|| "en".to_string());
    let Some(directory) = model_dir else {
        return fallback;
    };
    let lid_path = directory.join(catalog::ungzipped_name(catalog::TINYASR_LID_FILE));
    if !lid_path.is_file() {
        return fallback;
    }
    let mut lid = match tinyasr::lid::Model::from_file(&lid_path) {
        Ok(model) => model,
        Err(error) => {
            log::warn!("voice input: could not load TinyASR language ID model: {error}");
            return fallback;
        }
    };
    if let Ok(vad_bytes) = std::fs::read(vad_path) {
        if let Err(error) = lid.set_vad(&vad_bytes) {
            log::warn!("voice input: could not give TinyASR language ID the VAD model: {error}");
        }
    }
    lid.detect(pcm, available)
        .map(|(code, _)| code)
        .unwrap_or(fallback)
}

fn tinyasr_language_matches(model_code: &str, requested: &str) -> bool {
    let model_code = model_code.trim().to_ascii_lowercase().replace('_', "-");
    let requested = requested.trim().to_ascii_lowercase().replace('_', "-");
    if model_code == requested {
        return true;
    }
    let model_base = model_code.split('-').next().unwrap_or(&model_code);
    model_base == requested
}

/// Ceiling for one engine invocation.
///
/// A healthy on-device model runs faster than real time, so a multiple of the
/// audio length is only reached by a stuck process (a model that does not fit
/// in memory, a wedged decoder). Previously such a process blocked the
/// dictation forever and the take silently vanished.
fn local_timeout(wav: &[u8]) -> Duration {
    let audio_secs = wav_duration(wav).as_secs_f64();
    Duration::from_secs_f64((audio_secs * 6.0).clamp(60.0, 900.0))
}

/// Runs an engine process, killing it once `timeout` elapses.
async fn output_with_timeout(
    executor: &BackgroundExecutor,
    mut command: Command,
    binary: &Path,
    timeout: Duration,
) -> Result<std::process::Output> {
    // Dropping the `output` future drops the child, which SIGKILLs it; without
    // this a wedged model would keep running after the timeout fired.
    command.kill_on_drop(true);
    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {}", binary.display()))?;

    let completed = {
        match futures::future::select(Box::pin(child.output()), Box::pin(executor.timer(timeout)))
            .await
        {
            futures::future::Either::Left((output, _)) => Some(output),
            futures::future::Either::Right(_) => None,
        }
    };

    match completed {
        Some(output) => output.with_context(|| format!("could not run {}", binary.display())),
        None => {
            anyhow::bail!(
                "{} did not finish within {}s and was stopped; the model is probably too slow for this device",
                binary.display(),
                timeout.as_secs()
            )
        }
    }
}

fn catalog_engine(engine: VoiceInputLocalEngine) -> Result<LocalEngine> {
    match engine {
        VoiceInputLocalEngine::WhisperCpp => Ok(LocalEngine::WhisperCpp),
        VoiceInputLocalEngine::SherpaOnnx => Ok(LocalEngine::SherpaOnnx),
        VoiceInputLocalEngine::TinyAsr => Ok(LocalEngine::TinyAsr),
        VoiceInputLocalEngine::Server => anyhow::bail!(
            "the `server` local engine transcribes over HTTP; use the cloud request path instead of `transcribe_local`"
        ),
    }
}

/// Settings value that records an explicit choice of a catalog model's engine.
pub fn local_engine_setting(engine: LocalEngine) -> VoiceInputLocalEngine {
    match engine {
        LocalEngine::WhisperCpp => VoiceInputLocalEngine::WhisperCpp,
        LocalEngine::SherpaOnnx => VoiceInputLocalEngine::SherpaOnnx,
        LocalEngine::TinyAsr => VoiceInputLocalEngine::TinyAsr,
    }
}

/// How long an idle model server is kept in memory before it is killed.
///
/// Reloading is expensive, but a Large model holds ~2 GB resident, so it must
/// not sit around forever after the user stops dictating.
const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

struct WhisperServer {
    port: u16,
    child: smol::process::Child,
    last_used: Instant,
}

impl Drop for WhisperServer {
    fn drop(&mut self) {
        // Dropping the child with `kill_on_drop` set would be enough, but being
        // explicit also covers a server wedged in a request.
        self.child.kill().ok();
    }
}

fn servers() -> &'static Mutex<HashMap<String, WhisperServer>> {
    static SERVERS: OnceLock<Mutex<HashMap<String, WhisperServer>>> = OnceLock::new();
    SERVERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Transcribes through a long-lived `whisper-server` process.
///
/// Returns `Ok(None)` when the binary next to `whisper-cli` is missing, so the
/// caller can fall back to a one-shot invocation.
async fn run_whisper_server(
    executor: &BackgroundExecutor,
    binary: &Path,
    model_path: &Path,
    wav: &[u8],
    language: &str,
    threads: Option<usize>,
    prompt_context: Option<&str>,
) -> Result<Option<String>> {
    let Some(server_binary) = whisper_server_binary(binary) else {
        return Ok(None);
    };
    let port = match ensure_whisper_server(executor, &server_binary, model_path, threads).await {
        Ok(port) => port,
        Err(error) => {
            log::warn!("whisper-server unavailable, falling back to a one-shot run: {error:#}");
            return Ok(None);
        }
    };
    let text = request_whisper_server(port, wav, language, prompt_context, executor).await?;
    if let Ok(mut servers) = servers().lock() {
        if let Some(server) = servers.get_mut(&server_key(&server_binary, model_path)) {
            server.last_used = Instant::now();
        }
    }
    Ok(Some(text))
}

fn server_key(binary: &Path, model_path: &Path) -> String {
    format!("{}|{}", binary.display(), model_path.display())
}

/// Locates `whisper-server` beside `whisper-cli` in the same install directory.
fn whisper_server_binary(whisper_cli: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "whisper-server.exe"
    } else {
        "whisper-server"
    };
    let candidate = whisper_cli.with_file_name(name);
    candidate.is_file().then_some(candidate)
}

async fn ensure_whisper_server(
    executor: &BackgroundExecutor,
    server_binary: &Path,
    model_path: &Path,
    threads: Option<usize>,
) -> Result<u16> {
    let key = server_key(server_binary, model_path);

    if let Ok(mut servers) = servers().lock() {
        servers.retain(|_, server| {
            server.last_used.elapsed() < SERVER_IDLE_TIMEOUT
                && server.child.try_status().ok().flatten().is_none()
        });
        if let Some(server) = servers.get_mut(&key) {
            server.last_used = Instant::now();
            return Ok(server.port);
        }
    }

    let port = free_port()?;
    let mut command = hidden_command(server_binary);
    command
        .arg("-m")
        .arg(model_path)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        // Each chunk is short and independent; a carried context invites
        // repetition loops, exactly like the one-shot CLI path.
        .arg("-mc")
        .arg("0")
        // Without this the model emits subtitle credits and "thanks for
        // watching" on quiet slices, which then appear in the composer.
        .arg("-sns")
        .arg("-t")
        .arg(threads.unwrap_or_else(default_threads).to_string());
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not run {}", server_binary.display()))?;

    if let Err(error) = wait_for_server(executor, port, &mut child).await {
        child.kill().ok();
        return Err(error);
    }

    if let Ok(mut servers) = servers().lock() {
        servers.insert(
            key,
            WhisperServer {
                port,
                child,
                last_used: Instant::now(),
            },
        );
    }
    Ok(port)
}

fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|threads| threads.get())
        .unwrap_or(4)
        .min(8)
}

fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .context("could not reserve a local port for whisper-server")?;
    Ok(listener.local_addr()?.port())
}

async fn wait_for_server(
    executor: &BackgroundExecutor,
    port: u16,
    child: &mut smol::process::Child,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_status()? {
            anyhow::bail!("whisper-server exited during startup ({status})");
        }
        if server_is_ready(port).await {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("whisper-server did not become ready within 120s");
        }
        executor.timer(Duration::from_millis(250)).await;
    }
}

async fn server_is_ready(port: u16) -> bool {
    let Ok(mut stream) = smol::net::TcpStream::connect(("127.0.0.1", port)).await else {
        return false;
    };
    let request = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.is_ok() && response.starts_with(b"HTTP/1.1 200")
}

fn push_form_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(b"\r\n");
}

async fn request_whisper_server(
    port: u16,
    wav: &[u8],
    language: &str,
    prompt_context: Option<&str>,
    executor: &BackgroundExecutor,
) -> Result<String> {
    let boundary = "----zedvoiceboundary";
    let mut body = Vec::new();
    push_form_field(&mut body, boundary, "response_format", "json");
    push_form_field(&mut body, boundary, "language", language);
    push_form_field(&mut body, boundary, "temperature", "0");
    // Subtitle credits, "Спасибо за просмотр" and other non-speech tokens are
    // invented on quiet slices; they are pure noise in a dictated prompt.
    push_form_field(&mut body, boundary, "suppress_nst", "true");
    if let Some(context) = prompt_context.filter(|context| !context.trim().is_empty()) {
        push_form_field(&mut body, boundary, "prompt", context);
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"chunk.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let header = format!(
        "POST /inference HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let response = {
        let request = async {
            let mut stream = smol::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .context("could not reach whisper-server")?;
            stream.write_all(header.as_bytes()).await?;
            stream.write_all(&body).await?;
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await?;
            Ok::<_, anyhow::Error>(response)
        };
        match futures::future::select(
            Box::pin(request),
            Box::pin(executor.timer(local_timeout(wav))),
        )
        .await
        {
            futures::future::Either::Left((response, _)) => response?,
            futures::future::Either::Right(_) => {
                anyhow::bail!(
                    "whisper-server did not answer in time; the model is probably too slow for this device"
                )
            }
        }
    };

    let body_start = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .ok_or_else(|| anyhow!("whisper-server returned a malformed response"))?;
    let header = String::from_utf8_lossy(&response[..body_start]);
    let status_line = header.lines().next().unwrap_or_default();
    if !status_line.starts_with("HTTP/1.1 200") && !status_line.starts_with("HTTP/1.0 200") {
        let body = String::from_utf8_lossy(&response[body_start..]);
        anyhow::bail!(
            "whisper-server rejected the request ({status_line}): {}",
            tail(body.trim(), 400)
        );
    }
    let json: serde_json::Value = serde_json::from_slice(&response[body_start..])
        .context("whisper-server returned invalid JSON")?;
    Ok(json
        .get("text")
        .and_then(|text| text.as_str())
        .unwrap_or_default()
        .trim()
        .to_string())
}

async fn run_whisper_cpp(
    executor: &BackgroundExecutor,
    binary: &Path,
    model_path: &Path,
    wav_path: &Path,
    language: &str,
    threads: Option<usize>,
    prompt_context: Option<&str>,
    extra_args: &[String],
    timeout: Duration,
) -> Result<String> {
    let mut command = hidden_command(binary);
    command
        .arg("-m")
        .arg(model_path)
        .arg("-f")
        .arg(wav_path)
        .arg("-l")
        .arg(language)
        // Each chunk is a fresh process with its own short audio, so feeding the
        // model its own earlier output only invites repetition loops and
        // invented subtitle credits.
        .arg("-mc")
        .arg("0")
        .arg("-sns")
        .arg("-np")
        .arg("-nt");
    if let Some(threads) = threads {
        command.arg("-t").arg(threads.to_string());
    }
    if let Some(context) = prompt_context.filter(|context| !context.trim().is_empty()) {
        command.arg("--prompt").arg(context);
    }
    command.args(extra_args);

    let output = output_with_timeout(executor, command, binary, timeout).await?;

    if !output.status.success() {
        anyhow::bail!(
            "{}",
            describe_failure("whisper.cpp", binary, model_path, wav_path, &output)
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn run_sherpa_onnx(
    executor: &BackgroundExecutor,
    binary: &Path,
    model_dir: &Path,
    wav_path: &Path,
    extra_args: &[String],
    timeout: Duration,
) -> Result<String> {
    let tokens = model_dir.join("tokens.txt");
    let encoder = find_file(model_dir, "encoder")
        .ok_or_else(|| anyhow!("no encoder model found in {}", model_dir.display()))?;
    let decoder = find_file(model_dir, "decoder")
        .ok_or_else(|| anyhow!("no decoder model found in {}", model_dir.display()))?;
    let joiner = find_file(model_dir, "joiner")
        .ok_or_else(|| anyhow!("no joiner model found in {}", model_dir.display()))?;

    let mut command = hidden_command(binary);
    command
        .arg(format!("--tokens={}", tokens.display()))
        .arg(format!("--encoder={}", encoder.display()))
        .arg(format!("--decoder={}", decoder.display()))
        .arg(format!("--joiner={}", joiner.display()))
        .args(extra_args)
        .arg(wav_path);

    let output = output_with_timeout(executor, command, binary, timeout).await?;

    if !output.status.success() {
        anyhow::bail!(
            "{}",
            describe_failure("sherpa-onnx", binary, model_dir, wav_path, &output)
        );
    }

    Ok(parse_sherpa_output(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Builds a diagnostic message for a failed transcription process.
///
/// The binaries report most errors on stderr, but a missing model or an
/// unreadable WAV can produce an empty stderr and a non-zero exit code, which
/// used to surface as the useless "failed: .". Include the exit status, the
/// paths involved, and a tail of stdout so the failure is actionable.
fn describe_failure(
    name: &str,
    binary: &Path,
    model: &Path,
    wav_path: &Path,
    output: &std::process::Output,
) -> String {
    let status = output.status.code().map_or_else(
        || "terminated by signal".to_string(),
        |code| format!("exit code {code}"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        tail(stdout.trim(), 800)
    } else {
        tail(stderr.trim(), 800)
    };
    let detail = if detail.is_empty() {
        "(no output)".to_string()
    } else {
        detail
    };

    // The legacy `main` wrapper reports success while printing only a
    // deprecation notice; surface that explicitly instead of looking like a
    // model or audio problem.
    let legacy_wrapper = stderr.contains("is deprecated") && stderr.contains("whisper-cli");
    let hint = if legacy_wrapper {
        "; the app is running the legacy `main` wrapper instead of `whisper-cli`; \
         reinstall the speech engine from the microphone menu"
    } else {
        ""
    };

    format!(
        "{name} failed ({status}); binary: {}; model: {}; audio: {}; output: {detail}{hint}",
        binary.display(),
        model.display(),
        wav_path.display(),
    )
}

fn tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

fn find_file(dir: &Path, stem: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(stem))
        })
}

/// Sherpa prints a per-segment listing followed by a `{ "text": ... }` JSON
/// block; the JSON is the only part we want.
fn parse_sherpa_output(stdout: &str) -> String {
    let trimmed = stdout.trim();
    if let Some(start) = trimmed.rfind('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&trimmed[start..]) {
            if let Some(text) = value.get("text").and_then(|text| text.as_str()) {
                return text.trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn write_temp_wav(wav: &[u8]) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!(
        "myzed-voice-{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::write(&path, wav).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_from_sherpa_output() {
        let stdout = "0.0 -- hello\n1.0 -- world\n\n{\n  \"text\": \" hello world \"\n}\n";
        assert_eq!(parse_sherpa_output(stdout), "hello world");
    }

    #[test]
    fn falls_back_to_plain_sherpa_output() {
        assert_eq!(parse_sherpa_output("just text"), "just text");
    }

    #[test]
    fn tinyasr_pieces_join_words_and_respect_join_flags() {
        let word = |text: &str, join: bool| tinyasr::Word {
            text: text.to_string(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let mut text = String::new();
        append_tinyasr_piece(&mut text, &[word("Hello", false), word("world", false)]);
        append_tinyasr_piece(&mut text, &[word(".", true), word("Next", false)]);
        assert_eq!(text, "Hello world. Next");
    }

    #[test]
    fn tinyasr_language_matches_base_and_variants() {
        assert!(tinyasr_language_matches("ru", "ru"));
        assert!(tinyasr_language_matches("ru", "RU"));
        assert!(tinyasr_language_matches("uz-Latn", "uz"));
        assert!(tinyasr_language_matches("uz-Latn", "uz_latn"));
        assert!(!tinyasr_language_matches("en-ru-uk", "de"));
    }

    #[test]
    fn inflates_gzip_files() {
        use std::io::Write as _;

        let dir = std::env::temp_dir().join(format!(
            "voice-input-inflate-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let source = dir.join("data.bin.gz");
        let destination = dir.join("data.bin");
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"tinyasr payload").expect("write payload");
        let compressed = encoder.finish().expect("finish gzip");
        std::fs::write(&source, compressed).expect("write gzip file");

        inflate_gzip_file(&source, &destination).expect("inflate gzip");
        let inflated = std::fs::read(&destination).expect("read inflated file");
        std::fs::remove_dir_all(&dir).expect("clean temp dir");
        assert_eq!(inflated, b"tinyasr payload");
    }
}
