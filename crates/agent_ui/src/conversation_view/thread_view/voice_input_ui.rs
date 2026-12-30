//! Microphone control and dictation flow for the message composer.
//!
//! Kept out of `thread_view.rs` so that file stays navigable: everything the
//! dictation feature owns (recording toggle, transcription pipeline, engine and
//! model menu) lives here.

use super::*;
use gpui::AsyncWindowContext;

/// How often live dictation checks for audio that can be transcribed.
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(400);

/// Minimum untranscribed audio before a live request is made. Short fragments
/// produce poor transcripts and cost a full round-trip, but waiting too long
/// makes the feature feel broken: with five seconds as the floor, a take with
/// no pause only showed its first words after ten seconds or more.
const LIVE_MIN_AUDIO: Duration = Duration::from_millis(2_500);

/// Consecutive live passes that may fail before the preview is reported broken.
///
/// A single failure is a blip, but a dead backend used to retry the same audio on
/// every poll for the whole take: no text appeared and nothing was said about
/// it, which read as dictation being silently broken. After this many failures
/// the watcher stops and the take is transcribed once at the end instead.
const LIVE_MAX_FAILURES: usize = 2;

/// A live pass that hangs must not stall the watcher forever: on a machine where
/// the chosen model is slower than real time, one pass can otherwise outlive the
/// whole take and no further text is ever produced.
const LIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling for a "Test model" run. A machine that cannot finish a ten-second
/// sample within this window cannot realistically dictate, and the test must
/// always report something instead of hanging the menu.
const MODEL_TEST_TIMEOUT: Duration = Duration::from_secs(180);

/// A short status line shown inside the composer.
///
/// Dictation problems used to be raised as status toasts, which covered the
/// bottom of the window and, for errors, never expired. They are reported
/// inline instead: always dismissible, never overlapping other UI, and they
/// disappear as soon as a new recording starts.
pub(super) struct VoiceNotice {
    text: SharedString,
    is_error: bool,
    /// Offer "Retry" for a take that still has untranscribed chunks.
    can_retry: bool,
    /// Offer "Install" when the local engine or its model is missing.
    can_install: bool,
}

impl VoiceNotice {
    fn error(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            can_retry: false,
            can_install: false,
        }
    }

    fn info(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            can_retry: false,
            can_install: false,
        }
    }

    fn with_retry(mut self) -> Self {
        self.can_retry = true;
        self
    }

    fn with_install(mut self) -> Self {
        self.can_install = true;
        self
    }
}

/// Explains which part of the local engine is still being fetched.
fn local_install_progress_text(
    binary_missing: bool,
    model_missing: Option<(&str, &str)>,
) -> SharedString {
    let model = match model_missing {
        Some((name, size)) => format!("the {name} model ({size})"),
        None => String::new(),
    };
    match (binary_missing, model_missing.is_some()) {
        (true, true) => format!(
            "Downloading the local speech engine and {model} in the background. Progress is on \
             Settings → AI → Voice Input; press the microphone again when it finishes."
        )
        .into(),
        (true, false) => "Downloading the local speech engine in the background. Progress is \
             on Settings → AI → Voice Input; press the microphone again when it finishes."
            .into(),
        (false, true) => format!(
            "Downloading {model} in the background. Progress is on Settings → AI → Voice \
             Input; press the microphone again when it finishes."
        )
        .into(),
        (false, false) => SharedString::from("The local speech engine is ready."),
    }
}

/// Progress of an in-flight dictation in the message editor.
pub(super) enum VoiceInputState {
    Idle,
    Recording {
        recorder: Option<voice_input::Recorder>,
    },
    /// Chunks transcribed so far, out of the total. Kept in the state (rather
    /// than only in the local task) so the composer can show progress instead
    /// of appearing frozen for the length of a long dictation.
    Transcribing {
        done: usize,
        total: usize,
    },
}

/// Dictation progress produced while the user is still speaking.
///
/// The live pass is a provisional preview: it streams text into the composer so
/// long dictations feel responsive, but its pause-based chunks can cut close to
/// a word boundary and make the model drop or repeat the word at the seam.
/// When recording stops the whole take is transcribed again and the preview is
/// replaced, so the final text comes from one coherent pass over the audio.
#[derive(Default)]
pub(super) struct VoiceLive {
    pub cursor: usize,
    pub transcript: String,
    pub inserted: String,
}

/// A dictation broken into per-request chunks, with the index of the next chunk
/// to transcribe and the text produced so far.
pub(super) struct VoiceTake {
    /// Composer generation this take belongs to (see `ThreadView::voice_generation`).
    generation: u64,
    chunks: Vec<Vec<u8>>,
    next: usize,
    transcript: String,
    /// Text this take has already appended to the composer, in order. A late
    /// correction replaces exactly this span instead of the whole editor.
    inserted: String,
    /// Provisional live text currently in the composer that the final pass
    /// must replace once the whole recording has been transcribed. Non-empty
    /// until that replacement succeeds, so `inserted` stays empty while the
    /// final chunks arrive in the background.
    replace_inserted: String,
    /// Total audio length, for throughput stats.
    audio: Duration,
    /// When transcription started, for throughput stats.
    started: Instant,
    /// Human-readable engine/model, for per-model timing stats.
    model_label: String,
}

impl VoiceInputState {
    fn is_recording(&self) -> bool {
        matches!(self, VoiceInputState::Recording { .. })
    }

    fn recorder(&self) -> Option<&voice_input::Recorder> {
        match self {
            VoiceInputState::Recording { recorder } => recorder.as_ref(),
            _ => None,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        !matches!(self, VoiceInputState::Idle)
    }
}

/// One iteration of the live-dictation watcher.
///
/// The watcher must end when the recording ends: a detached task that only
/// stopped on a generation change kept polling the finished take forever.
enum LivePoll {
    Wait,
    Stop,
    Pending((Vec<f32>, u32, usize, String)),
}

impl ThreadView {
    /// The microphone toggle plus a small chevron that opens the dictation
    /// settings menu.
    ///
    /// They are deliberately separate controls: wrapping the microphone in the
    /// popover made every click open the menu instead of starting a recording.
    pub(super) fn render_voice_input_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        if !VoiceInputSettings::get_global(cx).content().enabled() {
            return div().into_any_element();
        }

        let (icon, tooltip, selected) = match &self.voice_input {
            VoiceInputState::Idle => (IconName::Mic, "Voice Input", false),
            VoiceInputState::Recording { .. } => {
                (IconName::MicMute, "Stop Recording and Transcribe", true)
            }
            VoiceInputState::Transcribing { .. } => (IconName::Mic, "Transcribing…", false),
        };

        let is_busy = self.voice_input.is_busy();
        let can_retry = self.last_voice_take.is_some();
        let busy = is_busy;
        let weak = cx.weak_entity();

        let mic = IconButton::new("voice-input", icon)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .aria_label(tooltip)
            .toggle_state(selected)
            .selected_icon(icon)
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_voice_input(window, cx);
            }))
            .when(selected, |button| {
                button.style(ButtonStyle::Tinted(TintColor::Error))
            })
            .when(!is_busy, |button| {
                button.tooltip(Tooltip::for_action_title(tooltip, &ToggleVoiceInput))
            })
            .when(is_busy, |button| button.tooltip(Tooltip::text(tooltip)));

        let menu = PopoverMenu::new("voice-input-menu")
            .trigger_with_tooltip(
                IconButton::new("voice-input-settings", IconName::ChevronDown)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .aria_label("Voice Input Settings"),
                Tooltip::text("Voice Input Settings"),
            )
            .anchor(gpui::Anchor::BottomLeft)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            })
            .menu(move |window, cx| {
                let content = VoiceInputSettings::get_global(cx).content().clone();
                Some(Self::build_voice_input_menu(
                    weak.clone(),
                    content,
                    can_retry,
                    busy,
                    window,
                    cx,
                ))
            });

        h_flex().gap_0p5().child(mic).child(menu).into_any_element()
    }

    fn build_voice_input_menu(
        weak: WeakEntity<Self>,
        content: voice_input::VoiceInputSettingsContent,
        can_retry: bool,
        busy: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let engine = content.engine();
        let cloud = content.cloud();
        let local = content.local();

        ContextMenu::build(window, cx, move |menu, _window, _cx| {
            let weak_for_engine = weak.clone();
            let set_engine = move |target: voice_input::VoiceInputEngine| {
                let weak = weak_for_engine.clone();
                move |_: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| this.set_voice_engine(target, cx))
                        .ok();
                }
            };

            let weak_for_cloud = weak.clone();
            let cloud_provider = cloud.provider().to_string();
            let weak_for_local = weak.clone();
            let local_model = local.model().to_string();
            let weak_for_retry = weak.clone();
            let weak_for_discard = weak.clone();
            let weak_for_test = weak.clone();
            let timings = voice_input::stats_snapshot().models;

            menu.header("Voice Input")
                .toggleable_entry(
                    "Cloud API",
                    engine == voice_input::VoiceInputEngine::Cloud,
                    IconPosition::End,
                    None,
                    set_engine(voice_input::VoiceInputEngine::Cloud),
                )
                .toggleable_entry(
                    "Local Model",
                    engine == voice_input::VoiceInputEngine::Local,
                    IconPosition::End,
                    None,
                    set_engine(voice_input::VoiceInputEngine::Local),
                )
                .separator()
                .submenu("Cloud Provider", move |menu, _window, _cx| {
                    let mut menu = menu;
                    for preset in voice_input::CLOUD_PRESETS {
                        let weak = weak_for_cloud.clone();
                        let id = preset.id;
                        menu = menu.toggleable_entry(
                            preset.name,
                            cloud_provider == id,
                            IconPosition::End,
                            None,
                            move |_: &mut Window, cx: &mut App| {
                                weak.update(cx, |this, cx| this.set_cloud_provider(id, cx))
                                    .ok();
                            },
                        );
                    }
                    menu
                })
                .submenu("Local Model", move |menu, _window, cx| {
                    let mut menu = menu;
                    for model in voice_input::LOCAL_MODELS {
                        let weak = weak_for_local.clone();
                        let id = model.id;
                        let state = match voice_input::model_download_status(cx, id) {
                            Some(download) if download.is_downloading() => {
                                format!("downloading {:.0}%", download.fraction() * 100.0)
                            }
                            Some(download)
                                if download.status == voice_input::ModelDownloadStatus::Failed =>
                            {
                                "download failed".to_string()
                            }
                            _ if voice_input::local_model(id).is_some_and(|model| {
                                voice_input::model_is_downloaded(
                                    VoiceInputSettings::get_global(cx),
                                    model,
                                )
                            }) =>
                            {
                                // Show this device's measured throughput next to a
                                // downloaded model, so choosing between them is not
                                // guesswork. Below real time the model is the
                                // bottleneck and long dictations will lag.
                                match timings
                                    .get(id)
                                    .and_then(voice_input::ModelTiming::realtime_factor)
                                {
                                    Some(factor) if factor < 1.0 => {
                                        format!("downloaded · {factor:.1}× realtime, too slow")
                                    }
                                    Some(factor) => format!("downloaded · {factor:.1}× realtime"),
                                    None => "downloaded".to_string(),
                                }
                            }
                            _ => format!("not downloaded, {}", model.approx_size),
                        };
                        let label = SharedString::from(format!("{} — {state}", model.name));
                        menu = menu.toggleable_entry(
                            label,
                            local_model == id,
                            IconPosition::End,
                            None,
                            move |_window: &mut Window, cx: &mut App| {
                                weak.update(cx, |this, cx| this.set_local_model(id, cx))
                                    .ok();
                            },
                        );
                    }
                    menu
                })
                .submenu("Test Model", move |menu, _window, _cx| {
                    let mut menu = menu;
                    for sample in voice_input::SAMPLES {
                        let weak = weak_for_test.clone();
                        menu = menu.entry(
                            SharedString::from(format!(
                                "Test with {} ({})",
                                sample.name, sample.language
                            )),
                            None,
                            move |window: &mut Window, cx: &mut App| {
                                weak.update(cx, |this, cx| {
                                    this.test_voice_model(sample.id, window, cx)
                                })
                                .ok();
                            },
                        );
                    }
                    menu
                })
                .submenu("Manage Downloads", move |menu, _window, cx| {
                    let mut menu = menu;
                    for model in voice_input::LOCAL_MODELS {
                        let id = model.id;
                        let status = voice_input::model_download_status(cx, id);
                        let present = voice_input::local_model(id).is_some_and(|model| {
                            voice_input::model_is_downloaded(
                                VoiceInputSettings::get_global(cx),
                                model,
                            )
                        });
                        let downloading = status
                            .as_ref()
                            .is_some_and(voice_input::ModelDownload::is_downloading);

                        if downloading {
                            menu = menu.entry(
                                SharedString::from(format!("Cancel {} download", model.name)),
                                None,
                                move |_: &mut Window, cx: &mut App| {
                                    voice_input::cancel_model_download(cx, id);
                                },
                            );
                        } else if present {
                            menu = menu.entry(
                                SharedString::from(format!(
                                    "Delete {} (frees {})",
                                    model.name, model.approx_size
                                )),
                                None,
                                move |_: &mut Window, cx: &mut App| {
                                    voice_input::delete_model_download(cx, id);
                                },
                            );
                        } else {
                            menu = menu.entry(
                                SharedString::from(format!(
                                    "Download {} ({})",
                                    model.name, model.approx_size
                                )),
                                None,
                                move |_: &mut Window, cx: &mut App| {
                                    voice_input::start_model_download(cx, id);
                                },
                            );
                        }
                    }
                    menu
                })
                .separator()
                .when(can_retry, |menu| {
                    menu.entry(
                        "Retry Last Dictation",
                        None,
                        move |window: &mut Window, cx: &mut App| {
                            weak_for_retry
                                .update(cx, |this, cx| this.retry_voice_transcription(window, cx))
                                .ok();
                        },
                    )
                })
                .when(busy, |menu| {
                    menu.entry(
                        "Discard Current Dictation",
                        None,
                        move |window: &mut Window, cx: &mut App| {
                            weak_for_discard
                                .update(cx, |this, cx| this.discard_voice_input(window, cx))
                                .ok();
                        },
                    )
                })
                .separator()
                .submenu("Dictation Stats", move |menu, _window, _cx| {
                    let stats = voice_input::stats_snapshot();
                    let mut menu = menu;
                    if stats.takes == 0 && stats.chunks_ok == 0 {
                        return menu.entry(
                            "No dictations yet this session",
                            None,
                            |_: &mut Window, _: &mut App| {},
                        );
                    }
                    menu = menu
                        .entry(
                            SharedString::from(format!(
                                "{} takes, {} succeeded, {} failed",
                                stats.takes,
                                stats.takes.saturating_sub(stats.takes_failed),
                                stats.takes_failed
                            )),
                            None,
                            |_: &mut Window, _: &mut App| {},
                        )
                        .entry(
                            SharedString::from(format!(
                                "{} of {} parts transcribed",
                                stats.chunks_ok,
                                stats.chunks_ok + stats.chunks_failed
                            )),
                            None,
                            |_: &mut Window, _: &mut App| {},
                        )
                        .entry(
                            SharedString::from(format!(
                                "{:.1} s of audio in {:.1} s ({})",
                                stats.audio.as_secs_f64(),
                                stats.wall.as_secs_f64(),
                                voice_input::realtime_factor(stats.audio, stats.wall)
                                    .map(|factor| format!("{factor:.1}× realtime"))
                                    .unwrap_or_else(|| "no timing yet".to_string()),
                            )),
                            None,
                            |_: &mut Window, _: &mut App| {},
                        );
                    if stats.corrections_ok + stats.corrections_failed > 0 {
                        menu = menu.entry(
                            SharedString::from(format!(
                                "Corrections: {} applied, {} fell back to raw text",
                                stats.corrections_ok, stats.corrections_failed
                            )),
                            None,
                            |_: &mut Window, _: &mut App| {},
                        );
                    }
                    if !stats.models.is_empty() {
                        menu = menu.separator();
                        for (model, timing) in &stats.models {
                            let factor = timing
                                .realtime_factor()
                                .map(|factor| format!("{factor:.1}× realtime"))
                                .unwrap_or_else(|| "no timing yet".to_string());
                            menu = menu.entry(
                                SharedString::from(format!(
                                    "{model}: {factor} over {} takes",
                                    timing.runs
                                )),
                                None,
                                |_: &mut Window, _: &mut App| {},
                            );
                        }
                    }
                    menu
                })
                .separator()
                .entry(
                    "Open Voice Input Settings",
                    None,
                    move |window: &mut Window, cx: &mut App| {
                        window.dispatch_action(
                            zed_actions::OpenSettingsAt {
                                path: "voice_input".into(),
                                target: None,
                            }
                            .boxed_clone(),
                            cx,
                        );
                    },
                )
        })
    }

    fn set_voice_engine(&mut self, engine: voice_input::VoiceInputEngine, cx: &mut Context<Self>) {
        let fs = self.thread.read(cx).project().read(cx).fs().clone();
        update_settings_file(fs, cx, move |settings, _cx| {
            settings.voice_input.get_or_insert_default().engine = Some(engine);
        });
        cx.notify();
    }

    fn set_cloud_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        let fs = self.thread.read(cx).project().read(cx).fs().clone();
        update_settings_file(fs, cx, move |settings, _cx| {
            let voice = settings.voice_input.get_or_insert_default();
            voice.engine = Some(voice_input::VoiceInputEngine::Cloud);
            voice.cloud.get_or_insert_default().provider = Some(provider.to_string());
        });
        cx.notify();
    }

    fn set_local_model(&mut self, model_id: &'static str, cx: &mut Context<Self>) {
        let fs = self.thread.read(cx).project().read(cx).fs().clone();
        update_settings_file(fs, cx, move |settings, _cx| {
            let voice = settings.voice_input.get_or_insert_default();
            voice.engine = Some(voice_input::VoiceInputEngine::Local);
            let local = voice.local.get_or_insert_default();
            local.model = Some(model_id.to_string());
            if let Some(model) = voice_input::local_model(model_id) {
                local.engine = Some(voice_input::local_engine_setting(model.engine));
            }
        });
        // Picking a model that is not on disk is an explicit request to use it,
        // so fetch it right away instead of failing on the first dictation.
        if voice_input::local_model(model_id).is_some_and(|model| {
            !voice_input::model_is_downloaded(VoiceInputSettings::get_global(cx), model)
        }) {
            self.start_model_download(model_id, cx);
        }
        cx.notify();
    }

    /// Starts the model download in the background if it is not running yet.
    ///
    /// The download itself is owned by the `voice_input` global so it survives
    /// menu and window changes; progress and cancellation are shown in the menu
    /// and on the Voice Input settings page, so no notification is raised here.
    fn start_model_download(&mut self, model_id: &'static str, cx: &mut Context<Self>) {
        voice_input::start_model_download(cx, model_id);
        cx.notify();
    }

    /// Starts whatever the selected engine still needs: the whisper.cpp binary
    /// for local dictation and the chosen model. Used by the inline notice, so a
    /// first-time user can fix a missing local engine without hunting through
    /// settings.
    fn install_voice_dependencies(&mut self, cx: &mut Context<Self>) {
        let content = VoiceInputSettings::get_global(cx).content().clone();
        if content.engine() != voice_input::VoiceInputEngine::Local {
            return;
        }

        let model_id = content.local().model().to_string();
        let model = voice_input::local_model(&model_id);
        // TinyASR runs in-process and never needs the whisper.cpp binary.
        let binary_required = model
            .is_some_and(|model| model.engine != voice_input::LocalEngine::TinyAsr);
        let binary_missing = binary_required && !voice_input::whisper_binary_ready();
        let model_missing = model.is_some_and(|model| {
            !voice_input::model_is_downloaded(VoiceInputSettings::get_global(cx), model)
        });

        let binary_started = binary_missing && voice_input::start_whisper_install(cx);
        let model_started = model_missing
            && model.is_some_and(|model| voice_input::start_model_download(cx, model.id));

        let mut notice = VoiceNotice::info(local_install_progress_text(
            binary_missing,
            model.map(|model| (model.name, model.approx_size)),
        ));
        // A download that failed (or was cancelled) is restarted from the notice;
        // while one is in flight the same click would be a no-op.
        if (binary_missing && !binary_started) || (model_missing && !model_started) {
            notice = notice.with_install();
        }
        self.set_voice_notice(notice, cx);
    }

    /// Whether a transcription attempt can start right now.
    ///
    /// The cloud engine has nothing to prepare. The local engine needs both the
    /// whisper.cpp binary and the selected model, and whichever is missing is
    /// installed instead of starting a recording that could not be transcribed.
    fn ensure_voice_engine_ready(&mut self, cx: &mut Context<Self>) -> bool {
        let content = VoiceInputSettings::get_global(cx).content().clone();
        if content.engine() != voice_input::VoiceInputEngine::Local {
            return true;
        }

        let model_id = content.local().model().to_string();
        let Some(model) = voice_input::local_model(&model_id) else {
            self.set_voice_notice(
                VoiceNotice::error(format!("Unknown local transcription model {model_id}")),
                cx,
            );
            return false;
        };

        let binary_ready = model.engine == voice_input::LocalEngine::TinyAsr
            || voice_input::whisper_binary_ready();
        let model_ready =
            voice_input::model_is_downloaded(VoiceInputSettings::get_global(cx), model);
        if binary_ready && model_ready {
            return true;
        }

        self.install_voice_dependencies(cx);
        false
    }

    pub(super) fn toggle_voice_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice_input.is_recording() {
            self.stop_voice_input(window, cx);
        } else if matches!(self.voice_input, VoiceInputState::Transcribing { .. }) {
            // Starting a second recording here used to silently replace the take
            // that was still being transcribed, and its text then landed in a
            // composer nobody expected it in.
            self.set_voice_notice(
                VoiceNotice::info("Still transcribing the previous dictation…"),
                cx,
            );
        } else {
            self.start_voice_input(window, cx);
        }
    }

    fn start_voice_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ensure_voice_engine_ready(cx) {
            return;
        }
        match voice_input::Recorder::start_from_settings(cx) {
            Ok(recorder) => {
                self.voice_generation += 1;
                self.voice_input = VoiceInputState::Recording {
                    recorder: Some(recorder),
                };
                self.voice_notice = None;
                self.voice_live = voice_input_ui::VoiceLive::default();
                cx.notify();
                self.prewarm_voice_engine(cx);
                self.spawn_auto_stop_watcher(window, cx);
                // Live transcription always runs: the point is that the user sees
                // words appear while speaking, not only after the take ends. The
                // `insertion.streaming` setting still governs the final pass.
                self.spawn_live_transcription(window, cx);
            }
            Err(error) => {
                self.set_voice_notice(
                    VoiceNotice::error(format!(
                        "Could not start recording: {error:#}. Another application may be using \
                         the microphone, or another input device can be picked under \
                         Settings → AI → Voice Input."
                    )),
                    cx,
                );
            }
        }
    }

    /// Starts the local model server ahead of the first live chunk, if the
    /// local engine is in use.
    ///
    /// Model load dominated the time to first word on a cold server, and the
    /// user paid it while already speaking. Warming it here gives the load the
    /// length of the first sentence to finish.
    fn prewarm_voice_engine(&self, cx: &mut Context<Self>) {
        if VoiceInputSettings::get_global(cx).content().engine()
            != voice_input::VoiceInputEngine::Local
        {
            return;
        }
        let settings = VoiceInputSettings::get_global(cx).clone();
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            if let Err(error) = voice_input::prewarm_local(&executor, &settings).await {
                log::debug!("voice input: could not warm the local server: {error:#}");
            }
        })
        .detach();
    }

    fn spawn_auto_stop_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let still_recording = this.update_in(cx, |this, window, cx| {
                    let reason = match &this.voice_input {
                        VoiceInputState::Recording {
                            recorder: Some(recorder),
                        } => {
                            let content = VoiceInputSettings::get_global(cx).content();
                            voice_input::auto_stop_reason(
                                recorder.elapsed(),
                                recorder.silence_duration(),
                                content,
                            )
                        }
                        _ => return false,
                    };
                    if reason.is_some() {
                        this.stop_voice_input(window, cx);
                    } else {
                        // Repaint the elapsed-time badge while recording.
                        cx.notify();
                    }
                    true
                });
                match still_recording {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    /// Transcribes the recording while it is still being made.
    ///
    /// Without this the composer stayed empty for the whole take and then for
    /// the length of the final transcription, which for a long dictation is what
    /// made the feature feel broken. Every pass sends only audio that has not
    /// been sent before, ends on a pause so a word is not cut in half, and
    /// appends its text to the composer right away.
    fn spawn_live_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.voice_generation;
        let settings = VoiceInputSettings::get_global(cx).clone();
        let content = settings.content().clone();
        let context_chars = content.context_chars();
        let silence_threshold = content.silence_threshold();
        // With streaming disabled the live pass still builds the transcript, but
        // holds the text back so the final pass inserts it in one piece. That
        // keeps the setting meaningful and avoids inserting live text that the
        // non-streaming path would then insert a second time.
        let insert_live = content.insertion().streaming();
        let keychain_endpoint = voice_input::keychain_endpoint(&settings);
        let client = cx.http_client();
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let keychain_key = match keychain_endpoint {
                Some(endpoint) => match cx.update(|_window, cx| cx.read_credentials(&endpoint)) {
                    Ok(task) => match task.await {
                        Ok(Some((_, bytes))) => voice_input::parse_credential_api_key(&bytes),
                        _ => None,
                    },
                    Err(_) => None,
                },
                None => None,
            };

            // Counts consecutive failed live requests so a broken backend stops
            // the live loop instead of retrying every poll for the whole take.
            let mut live_failures = 0usize;

            loop {
                cx.background_executor().timer(LIVE_POLL_INTERVAL).await;

                let pending = this.update_in(cx, |this, _window, _cx| {
                    if this.voice_generation != generation || !this.voice_input.is_recording() {
                        // A stop, a send, or a newer take means this watcher is done.
                        return LivePoll::Stop;
                    }
                    let VoiceInputState::Recording {
                        recorder: Some(recorder),
                    } = &this.voice_input
                    else {
                        return LivePoll::Wait;
                    };
                    let sample_rate = recorder.sample_rate();
                    let cursor = this.voice_live.cursor;
                    let available = recorder.sample_count().saturating_sub(cursor);
                    if available < (LIVE_MIN_AUDIO.as_secs_f64() * sample_rate as f64) as usize {
                        return LivePoll::Wait;
                    }
                    let mut samples = recorder.snapshot_samples();
                    samples.truncate(cursor + available);
                    let transcript = this.voice_live.transcript.clone();
                    LivePoll::Pending((samples, sample_rate, cursor, transcript))
                });

                let (samples, sample_rate, cursor, transcript_tail) = match pending {
                    Ok(LivePoll::Pending(pending)) => pending,
                    Ok(LivePoll::Wait) => continue,
                    Ok(LivePoll::Stop) | Err(_) => break,
                };
                if samples.len() <= cursor {
                    continue;
                }

                let split = voice_input::live_split_point(
                    &samples[cursor..],
                    sample_rate,
                    silence_threshold,
                );
                if split == 0 {
                    continue;
                }
                let end = cursor + split;
                // Dead air is dropped here instead of being sent: whisper fills a
                // silent slice with invented phrases that land in the composer.
                let Some(wav) = voice_input::encode_live_chunk(
                    &samples[cursor..end],
                    1,
                    sample_rate,
                    silence_threshold,
                ) else {
                    // Only dead air may be skipped. A quiet or short speech
                    // fragment must stay pending: advancing the cursor past it
                    // used to lose the start of a take with no trace.
                    if voice_input::contains_audible_speech(
                        &samples[cursor..end],
                        1,
                        sample_rate,
                    ) {
                        continue;
                    }
                    this.update_in(cx, |this, _window, cx| {
                        if this.voice_generation == generation
                            && this.voice_input.is_recording()
                            && this.voice_live.cursor == cursor
                        {
                            this.voice_live.cursor = end;
                        }
                        cx.notify();
                    })
                    .ok();
                    continue;
                };
                let chunk_audio = voice_input::wav_duration(&wav);
                let model_label = voice_engine_label(&content);
                let prompt_context = (context_chars > 0)
                    .then(|| voice_input::prompt_tail(&transcript_tail, context_chars))
                    .flatten();
                let started = Instant::now();
                let request = voice_input::transcribe(
                    &executor,
                    client.clone(),
                    settings.clone(),
                    keychain_key.clone(),
                    prompt_context,
                    wav,
                );
                let timeout = cx.background_executor().timer(LIVE_REQUEST_TIMEOUT);
                let result = match futures::future::select(request, timeout).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right(((), request)) => {
                        drop(request);
                        Err(anyhow::anyhow!(
                            "live transcription timed out after {}s",
                            LIVE_REQUEST_TIMEOUT.as_secs()
                        ))
                    }
                };
                voice_input::record_chunk(
                    &model_label,
                    chunk_audio,
                    started.elapsed(),
                    result.is_ok(),
                );

                let Ok(text) = result else {
                    // A failed live pass is not fatal: the audio is still in the
                    // recorder and the final transcription retries it. Reporting it
                    // matters though — silently retrying the same audio for the
                    // whole take looked like dictation had produced nothing at all.
                    live_failures += 1;
                    if live_failures >= LIVE_MAX_FAILURES {
                        let reason = result
                            .err()
                            .map(|error| format!("{error:#}"))
                            .unwrap_or_default();
                        this.update_in(cx, |this, _window, cx| {
                            if this.voice_generation == generation {
                                this.set_voice_notice(
                                    VoiceNotice::info(format!(
                                        "Live preview stopped: {reason}. The recording is still running \
                                         and will be transcribed when you stop it."
                                    )),
                                    cx,
                                );
                            }
                            cx.notify();
                        })
                        .ok();
                        break;
                    }
                    // Back off instead of hammering a backend that just failed.
                    cx.background_executor()
                        .timer(LIVE_POLL_INTERVAL * 4)
                        .await;
                    continue;
                };
                live_failures = 0;

                this.update_in(cx, |this, window, cx| {
                    if this.voice_generation != generation
                        || !this.voice_input.is_recording()
                        || this.voice_live.cursor != cursor
                    {
                        return;
                    }
                    let before = this.voice_live.transcript.len();
                    voice_input::append_chunk(&mut this.voice_live.transcript, &text);
                    let appended = this.voice_live.transcript[before..].to_string();
                    this.voice_live.cursor = end;
                    if insert_live && !appended.is_empty() {
                        let inserted = this.insert_voice_text(&appended, window, cx);
                        this.voice_live.inserted.push_str(&inserted);
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Stops the current recording and queues it for transcription.
    fn stop_voice_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let recorder = match std::mem::replace(&mut self.voice_input, VoiceInputState::Idle) {
            VoiceInputState::Recording {
                recorder: Some(recorder),
            } => recorder,
            other => {
                self.voice_input = other;
                return;
            }
        };

        let content = VoiceInputSettings::get_global(cx).content().clone();
        if voice_input::is_too_short(recorder.elapsed(), &content) {
            self.set_voice_notice(
                VoiceNotice::error("Recording was too short to transcribe"),
                cx,
            );
            return;
        }

        let (samples, sample_rate) = match recorder.finish_samples() {
            Ok(samples) => samples,
            Err(error) => {
                self.set_voice_notice(
                    VoiceNotice::error(format!("Could not finish recording: {error:#}")),
                    cx,
                );
                return;
            }
        };

        // Live preview text is provisional; the final pass transcribes the
        // whole recording from the start, so split and send all recorded audio.
        let live = std::mem::take(&mut self.voice_live);
        // Split into independent 16 kHz WAV chunks so a single slow or failing
        // request cannot discard the whole dictation. Each chunk is transcribed
        // separately and its text is inserted as soon as it arrives.
        let chunks = voice_input::split_and_encode(
            &samples,
            1,
            sample_rate,
            content.chunk_secs(),
            content.silence_threshold(),
        );
        // A microphone that never rises above `silence_threshold` would be
        // trimmed to nothing and the take lost without a trace. Send the
        // untrimmed recording whenever it holds audible speech.
        let chunks = if chunks.is_empty()
            && voice_input::contains_audible_speech(&samples, 1, sample_rate)
        {
            vec![voice_input::to_transcription_wav(&samples, 1, sample_rate)]
        } else {
            chunks
        };
        let recorded_secs = samples.len() as f64 / sample_rate as f64;
        drop(samples);

        let audio = Duration::from_secs_f64(recorded_secs);
        self.last_voice_take = Some(VoiceTake {
            generation: self.voice_generation,
            chunks,
            next: 0,
            transcript: String::new(),
            inserted: String::new(),
            replace_inserted: live.inserted,
            audio,
            started: Instant::now(),
            model_label: voice_engine_label(&content),
        });
        cx.notify();
        self.run_voice_transcription(window, cx);
    }

    /// Drops the dictation in flight — recording or transcription — removing the
    /// live text it already inserted for this take. Bumping the generation is what
    /// makes an unfinished transcription stop writing into the composer.
    pub(super) fn discard_voice_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.voice_input.is_busy() {
            return;
        }
        let live = std::mem::take(&mut self.voice_live);
        if !live.inserted.is_empty() {
            self.replace_dictated_text(&live.inserted, "", window, cx);
        }
        self.voice_generation += 1;
        self.voice_input = VoiceInputState::Idle;
        self.last_voice_take = None;
        voice_input::record_take_discarded();
        self.set_voice_notice(VoiceNotice::info("Dictation discarded"), cx);
    }

    /// Transcribes the pending chunks of `last_voice_take`, inserting text as it
    /// arrives and leaving the remainder in place if a request fails.
    fn run_voice_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.voice_input, VoiceInputState::Idle) {
            return;
        }
        let Some(take) = self.last_voice_take.take() else {
            return;
        };
        self.voice_input = VoiceInputState::Transcribing {
            done: take.next,
            total: take.chunks.len(),
        };
        cx.notify();

        let settings = VoiceInputSettings::get_global(cx).clone();
        let content = settings.content().clone();
        let insertion = content.insertion();
        // Text is inserted chunk by chunk even when correction is on: the raw
        // transcript is readable immediately and the corrected version replaces
        // it at the end only if the composer still holds exactly that text.
        let streaming = insertion.streaming();
        let trailing_space = insertion.trailing_space();
        let auto_submit = insertion.auto_submit();
        let context_chars = content.context_chars();
        let correction = content.correction();
        let keychain_endpoint = voice_input::keychain_endpoint(&settings);
        let client = cx.http_client();
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let keychain_key = match keychain_endpoint {
                Some(endpoint) => match cx.update(|_window, cx| cx.read_credentials(&endpoint)) {
                    Ok(task) => match task.await {
                        Ok(Some((_, bytes))) => voice_input::parse_credential_api_key(&bytes),
                        _ => None,
                    },
                    Err(_) => None,
                },
                None => None,
            };

            let mut take = take;
            let generation = take.generation;
            let mut failure: Option<anyhow::Error> = None;

            while take.next < take.chunks.len() {
                let belongs_to_composer = this
                    .update_in(cx, |this, _window, _cx| this.voice_generation == generation)
                    .unwrap_or(false);
                if !belongs_to_composer {
                    // The composer no longer belongs to this dictation (a send or a
                    // discard happened); its text must not surface later.
                    return;
                }

                let chunk = take.chunks[take.next].clone();
                let chunk_audio = voice_input::wav_duration(&chunk);
                let model_label = take.model_label.clone();
                let started = Instant::now();
                let prompt_context = (context_chars > 0)
                    .then(|| voice_input::prompt_tail(&take.transcript, context_chars))
                    .flatten();
                let result = voice_input::transcribe(
                    &executor,
                    client.clone(),
                    settings.clone(),
                    keychain_key.clone(),
                    prompt_context,
                    chunk,
                )
                .await;
                voice_input::record_chunk(
                    &model_label,
                    chunk_audio,
                    started.elapsed(),
                    result.is_ok(),
                );

                match result {
                    Ok(text) => {
                        take.next += 1;
                        // `append_chunk` drops silence annotations, repeated overlap
                        // between chunks and duplicated text, then spaces the result.
                        let before = take.transcript.len();
                        voice_input::append_chunk(&mut take.transcript, &text);
                        let appended = take.transcript[before..].to_string();
                        // With a live preview in place, wait for the whole final
                        // transcript and replace the preview in one step instead of
                        // briefly showing the dictation twice.
                        if streaming && take.replace_inserted.is_empty() && !appended.is_empty() {
                            let inserted = this
                                .update_in(cx, |this, window, cx| {
                                    this.insert_voice_text(&appended, window, cx)
                                })
                                .ok();
                            if let Some(inserted) = inserted {
                                take.inserted.push_str(&inserted);
                            }
                        }
                        let done = take.next;
                        let total = take.chunks.len();
                        this.update_in(cx, |this, _window, cx| {
                            this.voice_input = VoiceInputState::Transcribing { done, total };
                            cx.notify();
                        })
                        .ok();
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }

            if failure.is_none() && !take.replace_inserted.is_empty() && !take.transcript.is_empty()
            {
                let provisional = std::mem::take(&mut take.replace_inserted);
                let final_text = take.transcript.clone();
                let replaced = this
                    .update_in(cx, |this, window, cx| {
                        this.replace_dictated_text(&provisional, &final_text, window, cx)
                    })
                    .ok()
                    .flatten();
                if let Some(replaced) = replaced {
                    take.inserted = replaced;
                }
            }

            if failure.is_none() && correction.is_enabled() && !take.transcript.is_empty() {
                let raw = take.transcript.clone();
                match correct_voice_transcript(raw.clone(), correction, cx).await {
                    Some(corrected) if corrected != raw => {
                        let inserted = take.inserted.clone();
                        let replaced = this
                            .update_in(cx, |this, window, cx| {
                                this.replace_dictated_text(&inserted, &corrected, window, cx)
                            })
                            .ok()
                            .flatten();
                        voice_input::record_correction(replaced.is_some());
                        if let Some(replaced) = replaced {
                            take.inserted = replaced;
                            take.transcript = corrected;
                        }
                    }
                    Some(_) => voice_input::record_correction(true),
                    None => voice_input::record_correction(false),
                }
            }

            this.update_in(cx, |this, window, cx| {
                this.finish_voice_take(
                    take,
                    streaming,
                    trailing_space,
                    auto_submit,
                    failure,
                    window,
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_voice_take(
        &mut self,
        take: VoiceTake,
        streaming: bool,
        trailing_space: bool,
        auto_submit: bool,
        failure: Option<anyhow::Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        voice_input::record_take(take.audio, take.started.elapsed());
        if failure.is_some() {
            voice_input::record_take_failure();
        }

        if take.generation != self.voice_generation {
            // A send or a newer dictation superseded this take while its last
            // request was in flight; inserting now would put stale text into a
            // composer the user already moved on from.
            return;
        }

        let mut take = take;
        self.voice_input = VoiceInputState::Idle;

        let total = take.chunks.len();
        let completed = take.next;

        // In non-streaming mode nothing has been inserted yet, so insert what did
        // get transcribed before reporting a failure: spoken text is never lost.
        // Text already inserted by a live pass or a previous attempt is skipped,
        // otherwise the same words would be written twice.
        if !streaming
            && take.replace_inserted.is_empty()
            && take.inserted.is_empty()
            && !take.transcript.is_empty()
        {
            // Leave a separating space so the remainder inserted by a retry does
            // not run into the partial text, even when `trailing_space` is off.
            let add_space = trailing_space || failure.is_some();
            let text = if add_space {
                format!("{} ", take.transcript)
            } else {
                take.transcript.clone()
            };
            let inserted = self.insert_voice_text(&text, window, cx);
            take.inserted.push_str(&inserted);
            // The partial transcript now lives in the editor; clear the
            // accumulator so a retry only appends the remaining chunks instead of
            // inserting the same text twice.
            if failure.is_some() {
                take.transcript.clear();
            }
        }

        match failure {
            Some(error) => {
                // The audio stays in memory only; nothing is written to disk. Retry
                // continues from the first chunk that was not transcribed.
                self.last_voice_take = Some(take);
                self.set_voice_notice(
                    VoiceNotice::error(format!(
                        "Transcribed {completed} of {total} parts, then stopped: {error:#}. \
                         The recording is kept in memory, so Retry continues from the same place."
                    ))
                    .with_retry(),
                    cx,
                );
            }
            None => {
                if streaming && trailing_space && !take.transcript.is_empty() {
                    self.insert_voice_text(" ", window, cx);
                }
                if take.transcript.is_empty() && completed > 0 {
                    // Every chunk came back empty or was filtered as a hallucination,
                    // which usually means the microphone only picked up noise.
                    // Reported as an error, not a hint, so it cannot be missed
                    // and the take stays retryable instead of vanishing.
                    take.next = 0;
                    take.transcript.clear();
                    self.last_voice_take = Some(take);
                    self.set_voice_notice(
                        VoiceNotice::error(
                            "Nothing was transcribed: the recording was silence or noise. Check \
                             the microphone in Settings → AI → Voice Input.",
                        )
                        .with_retry(),
                        cx,
                    );
                } else {
                    self.last_voice_take = None;
                    self.voice_notice = None;
                    if auto_submit {
                        self.send(window, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// Inserts dictation text at the cursor and returns exactly what the editor
    /// received (including a separating space when one was needed), so the take
    /// knows which span it owns.
    fn insert_voice_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        if text.is_empty() {
            return String::new();
        }
        let text = if voice_input::needs_leading_space(&self.message_editor.read(cx).text(cx), text)
        {
            format!(" {text}")
        } else {
            text.to_string()
        };
        self.message_editor.update(cx, |editor, cx| {
            editor.insert_text(&text, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        text
    }

    /// Replaces the dictation text with the corrected transcript.
    ///
    /// Only replaces while the composer still contains the dictated span, so
    /// typing, sending or clearing is never overwritten by a late correction.
    /// Pre-existing composer text is preserved; the dictation is not required
    /// to be the whole editor. Returns the new span on success.
    fn replace_dictated_text(
        &mut self,
        inserted: &str,
        corrected: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if inserted.trim().is_empty() {
            return None;
        }
        let current = self.message_editor.read(cx).text(cx);
        let start = current.rfind(inserted)?;
        let mut replaced = String::with_capacity(current.len() + corrected.len());
        replaced.push_str(&current[..start]);
        replaced.push_str(corrected);
        replaced.push_str(&current[start + inserted.len()..]);
        self.message_editor.update(cx, |editor, cx| {
            editor.set_text(replaced.as_str(), window, cx);
        });
        Some(corrected.to_string())
    }

    fn retry_voice_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A retry happens in the current composer, so re-bind the kept take to it.
        if let Some(take) = self.last_voice_take.as_mut() {
            take.generation = self.voice_generation;
        }
        if self.last_voice_take.is_some() && matches!(self.voice_input, VoiceInputState::Idle) {
            self.run_voice_transcription(window, cx);
        }
    }

    /// Runs the configured engine on a bundled sample and reports speed and
    /// accuracy, so a model can be judged without dictating into a composer.
    fn test_voice_model(
        &mut self,
        sample_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.voice_input.is_busy() {
            self.set_voice_notice(
                VoiceNotice::info("Finish the current dictation before testing a model"),
                cx,
            );
            return;
        }
        let Some(sample) = voice_input::sample(sample_id) else {
            return;
        };
        if !self.ensure_voice_engine_ready(cx) {
            return;
        }

        let settings = VoiceInputSettings::get_global(cx).clone();
        let content = settings.content().clone();
        let engine = voice_engine_display(&content);
        let model_label = voice_engine_label(&content);
        let language = sample.language;
        let reference = sample.reference;
        let wav = sample.wav();
        let audio = sample.duration();
        let keychain_endpoint = voice_input::keychain_endpoint(&settings);
        let client = cx.http_client();
        let executor = cx.background_executor().clone();

        self.set_voice_notice(
            VoiceNotice::info(format!("Testing {engine} on the {language} sample…")),
            cx,
        );

        cx.spawn_in(window, async move |this, cx| {
            let keychain_key = match keychain_endpoint {
                Some(endpoint) => match cx.update(|_window, cx| cx.read_credentials(&endpoint)) {
                    Ok(task) => match task.await {
                        Ok(Some((_, bytes))) => voice_input::parse_credential_api_key(&bytes),
                        _ => None,
                    },
                    Err(_) => None,
                },
                None => None,
            };

            let started = Instant::now();
            let request =
                voice_input::transcribe(&executor, client, settings, keychain_key, None, wav);
            let timeout = executor.timer(MODEL_TEST_TIMEOUT);
            let result = match futures::future::select(request, timeout).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(((), request)) => {
                    drop(request);
                    Err(anyhow::anyhow!(
                        "timed out after {}s",
                        MODEL_TEST_TIMEOUT.as_secs()
                    ))
                }
            };
            let wall = started.elapsed();
            voice_input::record_chunk(&model_label, audio, wall, result.is_ok());

            this.update_in(cx, |this, _window, cx| {
                let notice = match result {
                    Ok(text) if !text.trim().is_empty() => {
                        let error = voice_input::word_error_rate(reference, &text);
                        let factor = voice_input::realtime_factor(audio, wall).unwrap_or(0.0);
                        let quality = if error <= 0.15 {
                            "good"
                        } else if error <= 0.4 {
                            "usable"
                        } else {
                            "poor"
                        };
                        VoiceNotice::info(format!(
                            "{engine} on {language}: {factor:.1}× realtime, {error:.0}% word error \
                             ({quality}). Got: {}",
                            truncate_for_notice(text.trim(), 140),
                            error = error * 100.0,
                        ))
                    }
                    Ok(_) => VoiceNotice::error(format!(
                        "{engine} returned no text for the {language} sample"
                    )),
                    Err(error) => VoiceNotice::error(format!(
                        "{engine} failed on the {language} sample: {error:#}"
                    )),
                };
                this.set_voice_notice(notice, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The inline dictation status line, if there is something to report.
    pub(super) fn render_voice_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.voice_notice.as_ref()?;
        let color = if notice.is_error {
            Color::Error
        } else {
            Color::Muted
        };
        let icon = if notice.is_error {
            IconName::Warning
        } else {
            IconName::Mic
        };

        let mut actions = h_flex().flex_shrink_0().gap_1().items_center();
        if notice.can_install {
            actions = actions.child(
                Button::new("voice-notice-install", "Install")
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.install_voice_dependencies(cx);
                    })),
            );
        }
        if notice.can_retry {
            actions = actions.child(
                Button::new("voice-notice-retry", "Retry")
                    .style(ButtonStyle::Outlined)
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.retry_voice_transcription(window, cx);
                    })),
            );
        }
        actions = actions.child(
            IconButton::new("voice-notice-dismiss", IconName::Close)
                .icon_size(IconSize::XSmall)
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text("Dismiss"))
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.voice_notice = None;
                    cx.notify();
                })),
        );

        Some(
            h_flex()
                .id("voice-notice")
                .mb_1()
                .px_2()
                .py_1()
                .gap_2()
                .items_center()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(notice.text.clone())
                            .size(LabelSize::XSmall)
                            .color(color),
                    ),
                )
                .child(actions)
                .into_any_element(),
        )
    }

    /// A prominent status row while dictation is in progress.
    ///
    /// The microphone button alone is easy to miss, so an active dictation
    /// always shows what is happening, for how long, and on which engine/model.
    pub(super) fn render_voice_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let content = VoiceInputSettings::get_global(cx).content().clone();
        let (label, detail, color, icon) = match &self.voice_input {
            VoiceInputState::Idle => return None,
            VoiceInputState::Recording { recorder } => {
                let elapsed = recorder
                    .as_ref()
                    .map(|recorder| recorder.elapsed())
                    .unwrap_or_default();
                let peak = recorder
                    .as_ref()
                    .map(|recorder| recorder.peak())
                    .unwrap_or_default();
                let device = recorder
                    .as_ref()
                    .map(|recorder| recorder.device_name().to_string())
                    .unwrap_or_default();
                let stream_error = recorder
                    .as_ref()
                    .and_then(|recorder| recorder.stream_error());

                // A take that captured nothing used to look exactly like one that
                // worked, and the failure only surfaced after the microphone was
                // stopped. Saying it while the user is still speaking lets them
                // fix the input device instead of losing the dictation.
                if let Some(error) = stream_error {
                    (
                        "Microphone stopped working".to_string(),
                        format!("{} — {error}", format_elapsed(elapsed)),
                        Color::Error,
                        IconName::Mic,
                    )
                } else if peak == 0.0 && elapsed > Duration::from_millis(1500) {
                    (
                        format!("No sound from \"{device}\""),
                        format!(
                            "{} — this device is silent; pick another input under Settings → AI → \
                             Voice Input",
                            format_elapsed(elapsed),
                        ),
                        Color::Warning,
                        IconName::Mic,
                    )
                } else {
                    (
                        format!("Recording voice · {}", voice_language_label(&content)),
                        format!(
                            "{} — click the microphone or press Stop to transcribe",
                            format_elapsed(elapsed),
                        ),
                        Color::Error,
                        IconName::Mic,
                    )
                }
            }
            VoiceInputState::Transcribing { done, total } => (
                "Transcribing voice".to_string(),
                format!("{done}/{total} parts · {}", voice_engine_display(&content)),
                Color::Accent,
                IconName::Mic,
            ),
        };

        let level = self
            .voice_input
            .recorder()
            .map(|recorder| recorder.peak())
            .unwrap_or_default();
        let meter_bars = 5;
        let lit_bars = (level * 2.0 * meter_bars as f32)
            .ceil()
            .min(meter_bars as f32) as usize;

        Some(
            h_flex()
                .id("voice-status")
                .mb_1()
                .px_2()
                .py_1()
                .gap_2()
                .items_center()
                .rounded_sm()
                .border_1()
                .border_color(match color {
                    Color::Error => cx.theme().status().error,
                    Color::Warning => cx.theme().status().warning,
                    _ => cx.theme().colors().border_variant,
                })
                .when(matches!(color, Color::Error | Color::Warning), |row| {
                    row.bg(cx.theme().colors().element_selected)
                })
                .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                .child(Label::new(label).size(LabelSize::XSmall).color(color))
                .when(self.voice_input.is_recording(), |row| {
                    // The bars only ever grow for the current take, so an empty
                    // meter is itself the signal that the microphone is dead.
                    row.child(h_flex().gap_px().items_end().h(px(12.)).children(
                        (0..meter_bars).map(|bar| {
                            let height = px(3.0 + bar as f32 * 2.0);
                            div()
                                .w(px(3.))
                                .h(height)
                                .rounded_sm()
                                .bg(if bar < lit_bars {
                                    cx.theme().status().error
                                } else {
                                    cx.theme().colors().border
                                })
                        }),
                    ))
                })
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(detail)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
                )
                .when(self.voice_input.is_recording(), |row| {
                    row.child(
                        Button::new("voice-status-stop", "Stop")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.stop_voice_input(window, cx);
                            })),
                    )
                })
                .when(self.voice_input.is_busy(), |row| {
                    row.child(
                        IconButton::new("voice-status-discard", IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Discard dictation"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.discard_voice_input(window, cx);
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn set_voice_notice(&mut self, notice: VoiceNotice, cx: &mut Context<Self>) {
        self.voice_notice = Some(notice);
        cx.notify();
    }
}

/// How long the optional cleanup model may take before the raw transcript is
/// used as-is. Correction is a nicety; dictation must never wait on it.
const CORRECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// The key a dictation is attributed to in the stats: a local model id, or the
/// cloud model name. Local entries must stay equal to the catalog id so the
/// model menu can show each model's measured throughput.
fn voice_engine_label(content: &voice_input::VoiceInputSettingsContent) -> String {
    match content.engine() {
        voice_input::VoiceInputEngine::Cloud => {
            let cloud = content.cloud();
            let provider = cloud.provider.as_deref().unwrap_or("cloud");
            let model = cloud.model.as_deref().unwrap_or("default");
            format!("cloud · {provider}/{model}")
        }
        voice_input::VoiceInputEngine::Local => content.local().model().to_string(),
    }
}

/// The dictation language for the recording badge. A code like `ru` is shown
/// as the language name so the badge reads "Recording voice · Russian".
fn voice_language_label(content: &voice_input::VoiceInputSettingsContent) -> &str {
    match content.language() {
        Some("ru") => "Russian",
        Some("en") => "English",
        Some("es") => "Spanish",
        Some("de") => "German",
        Some("fr") => "French",
        Some("it") => "Italian",
        Some("pt") => "Portuguese",
        Some("pl") => "Polish",
        Some("uk") => "Ukrainian",
        Some("tr") => "Turkish",
        Some("zh") => "Chinese",
        Some("ja") => "Japanese",
        Some("ko") => "Korean",
        Some(other) => other,
        None => "auto-detected language",
    }
}

/// A human-readable engine/model name for the status row.
fn voice_engine_display(content: &voice_input::VoiceInputSettingsContent) -> String {
    match content.engine() {
        voice_input::VoiceInputEngine::Cloud => {
            let cloud = content.cloud();
            let provider = cloud.provider.as_deref().unwrap_or("cloud");
            let model = cloud.model.as_deref().unwrap_or("default model");
            format!("{provider} · {model}")
        }
        voice_input::VoiceInputEngine::Local => {
            let settings = content.local();
            let id = settings.model();
            voice_input::local_model(id)
                .map(|model| model.name.to_string())
                .unwrap_or_else(|| id.to_string())
        }
    }
}

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Shortens text so a transcript fits on one status-notice line.
fn truncate_for_notice(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// Runs the finished transcript through the inline assistant model when
/// correction is enabled.
///
/// Returns `Some(text)` when the model answered (the text may be unchanged) and
/// `None` when correction was skipped, timed out, or failed, in which case the
/// caller keeps the raw transcript. The model is asked only to fix punctuation
/// and mis-heard words, so a wrong or slow model can never block dictation.
async fn correct_voice_transcript(
    raw: String,
    mode: voice_input::VoiceInputCorrection,
    cx: &mut AsyncWindowContext,
) -> Option<String> {
    if !mode.is_enabled() || raw.trim().is_empty() {
        return None;
    }

    let request = cx.update(|_, cx| {
        let registry = LanguageModelRegistry::global(cx);
        let registry = registry.read(cx);
        let model = registry.inline_assistant_model()?;
        let provider = registry.provider_for_model(&model).ok()?;
        Some((model, provider))
    });
    let Ok(Some((model, provider))) = request else {
        return None;
    };

    let prompt = voice_input::correction_prompt(mode, &raw)?;
    let request = language_model::LanguageModelRequest {
        thread_id: None,
        prompt_cache_key: None,
        prompt_id: None,
        intent: Some(language_model::CompletionIntent::VoiceInputCorrection),
        messages: vec![language_model::LanguageModelRequestMessage {
            role: language_model::Role::User,
            content: vec![prompt.into()],
            cache: false,
            reasoning_details: None,
        }],
        tools: Vec::new(),
        tool_choice: None,
        stop: Vec::new(),
        temperature: Some(0.0),
        thinking_allowed: false,
        ..Default::default()
    };

    use futures::FutureExt as _;
    let correction = async {
        match provider.stream_completion_text(&model, request, cx).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut text = String::new();
                while let Some(chunk) = stream.stream.next().await {
                    match chunk {
                        Ok(chunk) => text.push_str(&chunk),
                        Err(error) => {
                            log::warn!("dictation correction stream failed: {error}");
                            return None;
                        }
                    }
                }
                Some(text)
            }
            Err(error) => {
                log::warn!("dictation correction request failed: {error}");
                None
            }
        }
    };

    let timeout = cx.background_executor().timer(CORRECTION_TIMEOUT);
    match futures::future::select(correction.boxed_local(), timeout.boxed_local()).await {
        futures::future::Either::Left((corrected, _)) => {
            let corrected = corrected?;
            if corrected.trim().is_empty() {
                None
            } else {
                Some(voice_input::apply_correction(&raw, &corrected))
            }
        }
        futures::future::Either::Right(_) => {
            log::warn!(
                "dictation correction timed out after {}s; keeping the raw transcript",
                CORRECTION_TIMEOUT.as_secs()
            );
            None
        }
    }
}
