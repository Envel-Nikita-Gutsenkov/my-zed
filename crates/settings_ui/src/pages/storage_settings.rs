//! Storage settings page: disk usage inspection and manual maintenance.
//!
//! Sizes are measured on a background task and cached in a GPUI global so the
//! page does not walk large model directories on every frame. Cleanup and
//! database compaction always run in the background and report what they
//! removed or reclaimed.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use agent::{
    CleanupReport, CleanupSelection, StorageSettings, optimize_threads_database, path_size,
    run_system_cleanup, threads_database_stats,
};
use agent::{DbOptimizeReport, ThreadsDbStats};
use gpui::{App, Global, ScrollHandle, SharedString, Window, WindowHandle, prelude::*};
use settings::{Settings as _, StorageSettingsContent};
use ui::{
    Button, ButtonStyle, ContextMenu, Divider, DropdownMenu, DropdownStyle, Label, LabelSize,
    SwitchField, TintColor, ToggleState, prelude::*,
};
use util::ResultExt as _;
use voice_input::{LOCAL_MODELS, VoiceInputSettings};

use crate::components::SettingsSectionHeader;
use crate::{SettingsUiFile, SettingsWindow, update_settings_file};

/// Snapshot of one local voice model on disk.
#[derive(Clone, Debug)]
struct ModelUsage {
    id: &'static str,
    name: &'static str,
    approx_size: &'static str,
    path: PathBuf,
    bytes: u64,
    present: bool,
}

/// Cached disk usage snapshot for the Storage page.
#[derive(Clone, Debug, Default)]
struct StorageSnapshot {
    threads_db_path: PathBuf,
    threads_db: ThreadsDbStats,
    threads_stats_error: Option<String>,
    database_dir: PathBuf,
    database_dir_bytes: u64,
    models_dir: PathBuf,
    models: Vec<ModelUsage>,
    voice_engines_bytes: u64,
    prettier_bytes: u64,
    logs_bytes: u64,
    hang_traces_bytes: u64,
    crash_bytes: u64,
    legacy_voice_recordings_bytes: u64,
    update_artifacts_dir: PathBuf,
    update_artifacts_bytes: u64,
}

impl StorageSnapshot {
    fn models_bytes(&self) -> u64 {
        self.models
            .iter()
            .fold(0u64, |total, model| total.saturating_add(model.bytes))
    }

    fn total_bytes(&self) -> u64 {
        self.threads_db
            .total_file_bytes()
            .saturating_add(self.database_dir_bytes)
            .saturating_add(self.models_bytes())
            .saturating_add(self.voice_engines_bytes)
            .saturating_add(self.prettier_bytes)
            .saturating_add(self.logs_bytes)
            .saturating_add(self.hang_traces_bytes)
            .saturating_add(self.crash_bytes)
            .saturating_add(self.legacy_voice_recordings_bytes)
            .saturating_add(self.update_artifacts_bytes)
    }
}

#[derive(Default)]
struct StoragePageState {
    snapshot: Option<StorageSnapshot>,
    last_refreshed: Option<Instant>,
    refreshing: bool,
    refresh_pending: bool,
    compacting: bool,
    compact_report: Option<Result<DbOptimizeReport, String>>,
    cleaning: bool,
    cleanup_report: Option<CleanupReport>,
}

impl Global for StoragePageState {}

struct ModelInput {
    id: &'static str,
    name: &'static str,
    approx_size: &'static str,
    path: PathBuf,
}

struct MeasureInput {
    threads_db_path: PathBuf,
    database_dir: PathBuf,
    models_dir: PathBuf,
    models: Vec<ModelInput>,
    voice_engines_dir: PathBuf,
    prettier_dir: PathBuf,
    logs_dir: PathBuf,
    hang_traces_dir: PathBuf,
    crash_dir: PathBuf,
    legacy_voice_recordings_dir: PathBuf,
    update_artifacts_dir: PathBuf,
}

impl MeasureInput {
    fn system(models_dir: PathBuf) -> Self {
        let data_dir = paths::data_dir();
        let threads_db_path = data_dir.join("threads").join("threads.db");
        let models = LOCAL_MODELS
            .iter()
            .map(|model| ModelInput {
                id: model.id,
                name: model.name,
                approx_size: model.approx_size,
                path: models_dir.join(model.id),
            })
            .collect();
        Self {
            threads_db_path,
            database_dir: paths::database_dir().clone(),
            models_dir,
            models,
            voice_engines_dir: data_dir.join("voice-engines"),
            prettier_dir: paths::default_prettier_dir().clone(),
            logs_dir: paths::logs_dir().clone(),
            hang_traces_dir: paths::hang_traces_dir().clone(),
            crash_dir: data_dir.join("crash"),
            legacy_voice_recordings_dir: data_dir.join("voice-recordings"),
            update_artifacts_dir: paths::temp_dir().clone(),
        }
    }
}

fn build_snapshot(input: MeasureInput, stats: Result<ThreadsDbStats, String>) -> StorageSnapshot {
    let fallback_threads_db = || ThreadsDbStats {
        path: Some(input.threads_db_path.clone()),
        file_bytes: path_size(&input.threads_db_path),
        ..Default::default()
    };
    let (threads_db, threads_stats_error) = match stats {
        Ok(stats) => (stats, None),
        Err(error) => (fallback_threads_db(), Some(error)),
    };
    let models = input
        .models
        .into_iter()
        .map(|model| {
            let bytes = path_size(&model.path);
            let present = model.path.exists();
            ModelUsage {
                id: model.id,
                name: model.name,
                approx_size: model.approx_size,
                path: model.path,
                bytes,
                present,
            }
        })
        .collect();

    StorageSnapshot {
        threads_db_path: input.threads_db_path,
        threads_db,
        threads_stats_error,
        database_dir_bytes: path_size(&input.database_dir),
        database_dir: input.database_dir,
        models,
        models_dir: input.models_dir,
        voice_engines_bytes: path_size(&input.voice_engines_dir),
        prettier_bytes: path_size(&input.prettier_dir),
        logs_bytes: path_size(&input.logs_dir),
        hang_traces_bytes: path_size(&input.hang_traces_dir),
        crash_bytes: path_size(&input.crash_dir),
        legacy_voice_recordings_bytes: path_size(&input.legacy_voice_recordings_dir),
        update_artifacts_bytes: path_size(&input.update_artifacts_dir),
        update_artifacts_dir: input.update_artifacts_dir,
    }
}

fn ensure_state(cx: &mut App) {
    if !cx.has_global::<StoragePageState>() {
        cx.default_global::<StoragePageState>();
    }
}

fn state(cx: &App) -> &StoragePageState {
    cx.global::<StoragePageState>()
}

fn state_mut(cx: &mut App) -> &mut StoragePageState {
    cx.global_mut::<StoragePageState>()
}

fn settings_window_handle(window: &Window) -> Option<WindowHandle<SettingsWindow>> {
    window.window_handle().downcast::<SettingsWindow>()
}

fn notify_settings_window(handle: Option<WindowHandle<SettingsWindow>>, cx: &mut App) {
    if let Some(handle) = handle {
        handle.update(cx, |_, _, cx| cx.notify()).log_err();
    }
}

fn configured_models_dir(cx: &App) -> PathBuf {
    VoiceInputSettings::get_global(cx)
        .content()
        .local()
        .models_dir()
        .map(PathBuf::from)
        .unwrap_or_else(voice_input::models_dir)
}

fn refresh_snapshot(handle: Option<WindowHandle<SettingsWindow>>, cx: &mut App) {
    ensure_state(cx);
    if state(cx).refreshing {
        state_mut(cx).refresh_pending = true;
        return;
    }
    let models_dir = configured_models_dir(cx);
    let stats_task = threads_database_stats(cx);
    {
        let state = state_mut(cx);
        state.refreshing = true;
        state.refresh_pending = false;
        state.last_refreshed = Some(Instant::now());
    }
    let input = MeasureInput::system(models_dir);
    cx.spawn(async move |cx| {
        let stats = stats_task.await.map_err(|error| format!("{error:#}"));
        let snapshot = cx
            .background_spawn(async move { build_snapshot(input, stats) })
            .await;
        let refresh_again = cx.update(|cx| {
            ensure_state(cx);
            let state = state_mut(cx);
            state.snapshot = Some(snapshot);
            state.refreshing = false;
            let again = state.refresh_pending;
            state.refresh_pending = false;
            again
        });
        if refresh_again {
            cx.update(|cx| refresh_snapshot(handle, cx));
        }
        notify_async(handle, cx);
    })
    .detach();
}

fn schedule_refresh_after(
    handle: Option<WindowHandle<SettingsWindow>>,
    delay: Duration,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(delay).await;
        cx.update(|cx| refresh_snapshot(handle, cx));
        notify_async(handle, cx);
    })
    .detach();
}

fn start_compact(handle: Option<WindowHandle<SettingsWindow>>, cx: &mut App) {
    ensure_state(cx);
    if state(cx).compacting || state(cx).cleaning {
        return;
    }
    {
        let state = state_mut(cx);
        state.compacting = true;
        state.compact_report = None;
    }
    let task = optimize_threads_database(cx);
    cx.spawn(async move |cx| {
        let result = task.await.map_err(|error| format!("{error:#}"));
        cx.update(|cx| {
            ensure_state(cx);
            let state = state_mut(cx);
            state.compacting = false;
            state.compact_report = Some(result);
            refresh_snapshot(handle, cx);
        });
        notify_async(handle, cx);
    })
    .detach();
}

fn start_cleanup(
    selection: CleanupSelection,
    handle: Option<WindowHandle<SettingsWindow>>,
    cx: &mut App,
) {
    ensure_state(cx);
    if state(cx).cleaning || state(cx).compacting {
        return;
    }
    {
        let state = state_mut(cx);
        state.cleaning = true;
        state.cleanup_report = None;
    }
    let compact_enabled = StorageSettings::get_global(cx)
        .content()
        .compact_threads_database();
    cx.spawn(async move |cx| {
        let report = cx
            .background_spawn(async move { run_system_cleanup(&selection) })
            .await;
        let compact_report = if compact_enabled {
            let task = cx.update(|cx| optimize_threads_database(cx));
            Some(task.await.map_err(|error| format!("{error:#}")))
        } else {
            None
        };
        cx.update(|cx| {
            ensure_state(cx);
            let state = state_mut(cx);
            state.cleaning = false;
            state.cleanup_report = Some(report);
            if let Some(compact_report) = compact_report {
                state.compact_report = Some(compact_report);
            }
            refresh_snapshot(handle, cx);
        });
        notify_async(handle, cx);
    })
    .detach();
}

fn notify_async(handle: Option<WindowHandle<SettingsWindow>>, cx: &mut gpui::AsyncApp) {
    if let Some(handle) = handle {
        handle.update(cx, |_, _, cx| cx.notify()).log_err();
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn toggle_state(enabled: bool) -> ToggleState {
    if enabled {
        ToggleState::Selected
    } else {
        ToggleState::Unselected
    }
}

fn setting_switch(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    settings_key: &'static str,
    current: bool,
    setter: fn(&mut StorageSettingsContent, bool),
) -> AnyElement {
    SwitchField::new(
        id,
        Some(SharedString::from(title)),
        Some(SharedString::from(description)),
        toggle_state(current),
        move |state, window, cx| {
            let enabled = *state == ToggleState::Selected;
            update_settings_file(
                SettingsUiFile::User,
                Some(settings_key),
                window,
                cx,
                move |content, _| {
                    setter(content.storage.get_or_insert_default(), enabled);
                },
            )
            .log_err();
            notify_settings_window(settings_window_handle(window), cx);
        },
    )
    .tab_index(0)
    .into_any_element()
}

fn usage_row(
    label: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bytes: u64,
    cx: &App,
) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .gap_4()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(Label::new(label).size(LabelSize::Default))
                .child(
                    Label::new(detail)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        )
        .child(Label::new(format_bytes(bytes)).size(LabelSize::Small))
        .into_any_element()
}

fn info_row(label: &'static str, value: impl Into<SharedString>) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .gap_4()
        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
        .child(Label::new(value).size(LabelSize::Small))
        .into_any_element()
}

pub(crate) fn render_storage_settings_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    ensure_state(cx);
    let handle = settings_window_handle(window);
    let should_refresh = {
        let state = state(cx);
        if state.refreshing {
            false
        } else {
            state.snapshot.is_none()
                || state
                    .last_refreshed
                    .is_some_and(|refreshed| refreshed.elapsed() >= Duration::from_secs(30))
        }
    };
    if should_refresh {
        refresh_snapshot(handle, cx);
    }

    let content = StorageSettings::get_global(cx).content().clone();
    let (snapshot, refreshing, compacting, cleaning, compact_report, cleanup_report) = {
        let state = state(cx);
        (
            state.snapshot.clone(),
            state.refreshing,
            state.compacting,
            state.cleaning,
            state.compact_report.clone(),
            state.cleanup_report.clone(),
        )
    };

    let mut page = v_flex()
        .id("storage-settings-page")
        .min_w_0()
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .gap_4()
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .child(
            Label::new("Storage")
                .size(LabelSize::Large)
                .color(Color::Default),
        )
        .child(
            Label::new(
                "Inspect what my-zed keeps on disk and free space when you need it. \
                 Cleanup and compaction run only when you start them; automatic cleanup \
                 stays off until you enable it below.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        );

    let mut actions = h_flex().gap_2().items_center();
    if let Some(snapshot) = &snapshot {
        actions = actions.child(
            Label::new(format!(
                "Total on disk: {}",
                format_bytes(snapshot.total_bytes())
            ))
            .size(LabelSize::Small)
            .color(Color::Muted),
        );
    }
    if refreshing {
        actions = actions.child(
            Label::new("Measuring…")
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        );
    }
    if compacting {
        actions = actions.child(
            Label::new("Compacting threads database…")
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        );
    }
    if cleaning {
        actions = actions.child(
            Label::new("Running cleanup…")
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        );
    }
    actions = actions
        .child(
            Button::new("storage-refresh", "Refresh")
                .style(ButtonStyle::Outlined)
                .label_size(LabelSize::Small)
                .disabled(refreshing)
                .on_click(move |_, window, cx| {
                    refresh_snapshot(settings_window_handle(window), cx);
                }),
        )
        .child({
            Button::new("storage-compact-db", "Compact DB")
                .style(ButtonStyle::Tinted(TintColor::Accent))
                .label_size(LabelSize::Small)
                .disabled(compacting || cleaning)
                .on_click(move |_, window, cx| {
                    start_compact(handle.or_else(|| settings_window_handle(window)), cx);
                })
        })
        .child({
            Button::new("storage-run-cleanup", "Run cleanup")
                .style(ButtonStyle::Tinted(TintColor::Accent))
                .label_size(LabelSize::Small)
                .disabled(compacting || cleaning)
                .on_click(move |_, window, cx| {
                    let content = StorageSettings::get_global(cx).content().clone();
                    let selection = CleanupSelection::from_content(&content);
                    start_cleanup(
                        selection,
                        handle.or_else(|| settings_window_handle(window)),
                        cx,
                    );
                })
        });
    page = page.child(actions).child(Divider::horizontal());

    page = page.child(section_threads_database(
        snapshot.as_ref(),
        &compact_report,
        cx,
    ));

    page = page.child(Divider::horizontal());
    page = page.child(section_disk_usage(snapshot.as_ref(), handle, cx));

    page = page.child(Divider::horizontal());
    page = page.child(section_cleanup_settings(&content, window, cx));

    if cleanup_report.is_some() || compact_report.is_some() {
        page = page.child(Divider::horizontal());
        page = page.child(
            v_flex()
                .gap_3()
                .child(SettingsSectionHeader::new("Last run"))
                .when_some(cleanup_report.as_ref(), |this, report| {
                    this.child(render_cleanup_report(report, cx))
                })
                .when_some(compact_report.as_ref(), |this, report| {
                    this.child(render_compact_report(report, cx))
                }),
        );
    }

    page.into_any_element()
}

fn section_threads_database(
    snapshot: Option<&StorageSnapshot>,
    compact_report: &Option<Result<DbOptimizeReport, String>>,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let mut section = v_flex()
        .gap_2()
        .child(SettingsSectionHeader::new("Thread Database"))
        .child(
            Label::new(
                "Every agent conversation is stored in threads.db. Compacting rewrites the \
                 database once to enable incremental auto-vacuum, then reclaims free pages \
                 cheaply on later runs.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        );

    match snapshot {
        Some(snapshot) => {
            let stats = &snapshot.threads_db;
            section = section
                .child(info_row(
                    "Database file",
                    snapshot.threads_db_path.display().to_string(),
                ))
                .child(info_row(
                    "Size",
                    format!(
                        "{} (WAL {}, SHM {})",
                        format_bytes(stats.file_bytes),
                        format_bytes(stats.wal_bytes),
                        format_bytes(stats.shm_bytes),
                    ),
                ))
                .child(info_row(
                    "Pages",
                    format!(
                        "{} × {} = {}",
                        stats.page_count,
                        format_bytes(stats.page_size),
                        format_bytes(stats.page_count.saturating_mul(stats.page_size)),
                    ),
                ))
                .child(info_row(
                    "Free pages",
                    format!(
                        "{} ({})",
                        stats.freelist_count,
                        format_bytes(stats.free_bytes())
                    ),
                ))
                .child(info_row("Auto-vacuum", stats.auto_vacuum_label()))
                .child(info_row("Threads stored", stats.thread_count.to_string()))
                .child(info_row(
                    "Largest thread (est.)",
                    format!("{} tokens", stats.largest_thread_estimated_tokens),
                ));
            if stats.free_bytes() > 0 {
                section = section.child(
                    Label::new(format!(
                        "{} of the file is free pages that can be reclaimed by compaction.",
                        format_bytes(stats.free_bytes())
                    ))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
                );
            }
            if let Some(error) = &snapshot.threads_stats_error {
                section = section.child(
                    Label::new(format!("Could not read SQLite statistics: {error}"))
                        .size(LabelSize::XSmall)
                        .color(Color::Warning),
                );
            }
        }
        None => {
            section = section.child(
                Label::new("Measuring the thread database…")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
    }

    if let Some(report) = compact_report {
        section = section.child(render_compact_report(report, cx));
    }

    let _ = cx;
    section.into_any_element()
}

fn section_disk_usage(
    snapshot: Option<&StorageSnapshot>,
    handle: Option<WindowHandle<SettingsWindow>>,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(snapshot) = snapshot else {
        return v_flex()
            .gap_2()
            .child(SettingsSectionHeader::new("Disk Usage"))
            .child(
                Label::new("Measuring disk usage…")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element();
    };

    let mut rows = v_flex()
        .gap_2()
        .child(usage_row(
            "Thread database",
            snapshot.threads_db_path.display().to_string(),
            snapshot.threads_db.total_file_bytes(),
            cx,
        ))
        .child(usage_row(
            "Application databases",
            snapshot.database_dir.display().to_string(),
            snapshot.database_dir_bytes,
            cx,
        ))
        .child(usage_row(
            "Voice models",
            snapshot.models_dir.display().to_string(),
            snapshot.models_bytes(),
            cx,
        ));

    for model in &snapshot.models {
        if !model.present && model.bytes == 0 {
            continue;
        }
        let model_id = model.id;
        rows = rows.child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_4()
                .pl_6()
                .pr_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(Label::new(model.name).size(LabelSize::Small))
                        .child(
                            Label::new(format!("{} · {}", model.approx_size, model.path.display()))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Label::new(format_bytes(model.bytes))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("storage-delete-model-{model_id}")),
                                "Delete model",
                            )
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::XSmall)
                            .on_click(move |_, window, cx| {
                                voice_input::delete_model_download(cx, model_id);
                                notify_settings_window(settings_window_handle(window), cx);
                                let handle = handle.or_else(|| settings_window_handle(window));
                                schedule_refresh_after(handle, Duration::from_millis(700), cx);
                                // Model deletion walks the directory in the background, so a
                                // second refresh picks up the fully removed directory on slow disks.
                                schedule_refresh_after(handle, Duration::from_secs(3), cx);
                            }),
                        ),
                ),
        );
    }

    rows = rows
        .child(usage_row(
            "Voice engines",
            paths::data_dir()
                .join("voice-engines")
                .display()
                .to_string(),
            snapshot.voice_engines_bytes,
            cx,
        ))
        .child(usage_row(
            "Prettier",
            paths::default_prettier_dir().display().to_string(),
            snapshot.prettier_bytes,
            cx,
        ))
        .child(usage_row(
            "Logs",
            paths::logs_dir().display().to_string(),
            snapshot.logs_bytes,
            cx,
        ))
        .child(usage_row(
            "Hang traces",
            paths::hang_traces_dir().display().to_string(),
            snapshot.hang_traces_bytes,
            cx,
        ))
        .child(usage_row(
            "Crash reports",
            paths::data_dir().join("crash").display().to_string(),
            snapshot.crash_bytes,
            cx,
        ))
        .child(usage_row(
            "Legacy voice recordings",
            paths::data_dir()
                .join("voice-recordings")
                .display()
                .to_string(),
            snapshot.legacy_voice_recordings_bytes,
            cx,
        ))
        .child(usage_row(
            "Update artifacts and cache",
            snapshot.update_artifacts_dir.display().to_string(),
            snapshot.update_artifacts_bytes,
            cx,
        ))
        .child(Divider::horizontal())
        .child(info_row(
            "Total measured",
            format_bytes(snapshot.total_bytes()),
        ));

    v_flex()
        .gap_2()
        .child(SettingsSectionHeader::new("Disk Usage"))
        .child(rows)
        .into_any_element()
}

fn section_cleanup_settings(
    content: &StorageSettingsContent,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let interval_hours = content.auto_cleanup_interval_hours();
    let interval_label = if interval_hours == 0 {
        "Only once".to_string()
    } else {
        format!("Every {interval_hours} hours")
    };
    let interval_menu = ContextMenu::build(window, cx, |menu, _, _| {
        let mut menu = menu;
        for hours in [1u64, 3, 6, 12, 24] {
            menu = menu.entry(format!("Every {hours} hours"), None, move |window, cx| {
                update_settings_file(
                    SettingsUiFile::User,
                    Some("storage.auto_cleanup_interval_hours"),
                    window,
                    cx,
                    move |content, _| {
                        content
                            .storage
                            .get_or_insert_default()
                            .auto_cleanup_interval_hours = Some(hours);
                    },
                )
                .log_err();
                notify_settings_window(settings_window_handle(window), cx);
            });
        }
        menu
    });

    v_flex()
        .gap_3()
        .child(SettingsSectionHeader::new("Automatic Cleanup"))
        .child(
            Label::new(
                "Off by default. While off, nothing is deleted in the background and cleanup \
                 only happens when you click Run cleanup. Turning it on immediately runs the \
                 selected categories once, then repeats on the schedule below.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(setting_switch(
            "storage-auto-cleanup-enabled",
            "Run automatic cleanup",
            "Clean the selected categories periodically in the background.",
            "storage.auto_cleanup_enabled",
            content.auto_cleanup_enabled(),
            |storage, enabled| storage.auto_cleanup_enabled = Some(enabled),
        ))
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_4()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(Label::new("Cleanup interval"))
                        .child(
                            Label::new("How often automatic cleanup repeats after its first run.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .child(
                    DropdownMenu::new(
                        "storage-cleanup-interval-dropdown",
                        interval_label,
                        interval_menu,
                    )
                    .tab_index(0)
                    .style(DropdownStyle::Outlined)
                    .attach(gpui::Anchor::BottomRight),
                ),
        )
        .child(setting_switch(
            "storage-compact-on-cleanup",
            "Compact threads database during cleanup",
            "Reclaim free pages in threads.db whenever cleanup runs.",
            "storage.compact_threads_database",
            content.compact_threads_database(),
            |storage, enabled| storage.compact_threads_database = Some(enabled),
        ))
        .child(Divider::horizontal())
        .child(SettingsSectionHeader::new("Cleanup Categories"))
        .child(setting_switch(
            "storage-cleanup-migration-backups",
            "Migration backups",
            "Delete old copies of threads.db, keeping the newest recent backup.",
            "storage.cleanup_migration_backups",
            content.cleanup_migration_backups(),
            |storage, enabled| storage.cleanup_migration_backups = Some(enabled),
        ))
        .child(setting_switch(
            "storage-cleanup-hang-traces",
            "Hang traces",
            "Delete hang traces older than 14 days.",
            "storage.cleanup_hang_traces",
            content.cleanup_hang_traces(),
            |storage, enabled| storage.cleanup_hang_traces = Some(enabled),
        ))
        .child(setting_switch(
            "storage-cleanup-crash-reports",
            "Crash reports",
            "Delete crash reports older than 14 days.",
            "storage.cleanup_crash_reports",
            content.cleanup_crash_reports(),
            |storage, enabled| storage.cleanup_crash_reports = Some(enabled),
        ))
        .child(setting_switch(
            "storage-cleanup-legacy-voice-recordings",
            "Legacy voice recordings",
            "Delete audio files left in the data directory by older builds.",
            "storage.cleanup_legacy_voice_recordings",
            content.cleanup_legacy_voice_recordings(),
            |storage, enabled| storage.cleanup_legacy_voice_recordings = Some(enabled),
        ))
        .child(setting_switch(
            "storage-cleanup-update-artifacts",
            "Update artifacts",
            "Delete downloaded update archives and extraction folders older than an hour.",
            "storage.cleanup_update_artifacts",
            content.cleanup_update_artifacts(),
            |storage, enabled| storage.cleanup_update_artifacts = Some(enabled),
        ))
        .child(setting_switch(
            "storage-trim-rotated-log",
            "Rotated log",
            "Trim Zed.log.old to its last 2000 lines. The live log is never touched.",
            "storage.trim_rotated_log",
            content.trim_rotated_log(),
            |storage, enabled| storage.trim_rotated_log = Some(enabled),
        ))
        .child(setting_switch(
            "storage-cleanup-voice-temp-files",
            "Voice temp files",
            "Delete stale temporary WAV files left by interrupted transcription.",
            "storage.cleanup_voice_temp_files",
            content.cleanup_voice_temp_files(),
            |storage, enabled| storage.cleanup_voice_temp_files = Some(enabled),
        ))
        .into_any_element()
}

fn render_cleanup_report(report: &CleanupReport, cx: &App) -> AnyElement {
    let summary = format!(
        "Cleanup removed {} files and {} directories, reclaimed {}.",
        report.total_removed_files(),
        report.total_removed_directories(),
        format_bytes(report.total_reclaimed_bytes()),
    );
    let mut card = v_flex()
        .w_full()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Label::new(summary)
                .size(LabelSize::Small)
                .color(if report.has_errors() {
                    Color::Warning
                } else {
                    Color::Success
                }),
        );

    for item in &report.items {
        card = card.child(
            h_flex()
                .w_full()
                .justify_between()
                .gap_4()
                .child(
                    Label::new(item.title)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(format!(
                        "{} files, {} dirs, {}",
                        item.removed_files,
                        item.removed_directories,
                        format_bytes(item.reclaimed_bytes),
                    ))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
                ),
        );
        for error in &item.errors {
            card = card.child(
                Label::new(format!("{}: {error}", item.title))
                    .size(LabelSize::XSmall)
                    .color(Color::Error),
            );
        }
    }
    card.into_any_element()
}

fn render_compact_report(report: &Result<DbOptimizeReport, String>, cx: &App) -> AnyElement {
    match report {
        Ok(report) => {
            let action = if report.vacuum_ran {
                "Full VACUUM (enabled incremental auto-vacuum)"
            } else if report.incremental_vacuum_ran {
                "Incremental vacuum"
            } else {
                "No compaction needed"
            };
            let mut card = v_flex()
                .w_full()
                .gap_1()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Label::new(format!(
                        "Compaction finished: {action}. Reclaimed {} ({} → {}).",
                        format_bytes(report.reclaimed_bytes),
                        format_bytes(report.before.total_file_bytes()),
                        format_bytes(report.after.total_file_bytes()),
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Success),
                )
                .child(
                    Label::new(format!(
                        "Free pages: {} → {} · Auto-vacuum: {}",
                        report.before.freelist_count,
                        report.after.freelist_count,
                        report.after.auto_vacuum_label(),
                    ))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
                );
            for warning in &report.warnings {
                card = card.child(
                    Label::new(warning)
                        .size(LabelSize::XSmall)
                        .color(Color::Warning),
                );
            }
            card.into_any_element()
        }
        Err(error) => v_flex()
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(format!("Compaction failed: {error}"))
                    .size(LabelSize::Small)
                    .color(Color::Error),
            )
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_bytes(path: &std::path::Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent directory");
        }
        fs::write(path, vec![b'x'; bytes]).expect("write file");
    }

    fn measure_input(root: &std::path::Path) -> MeasureInput {
        let models_dir = root.join("models");
        let models = LOCAL_MODELS
            .iter()
            .map(|model| ModelInput {
                id: model.id,
                name: model.name,
                approx_size: model.approx_size,
                path: models_dir.join(model.id),
            })
            .collect();
        MeasureInput {
            threads_db_path: root.join("threads/threads.db"),
            database_dir: root.join("db"),
            models_dir,
            models,
            voice_engines_dir: root.join("voice-engines"),
            prettier_dir: root.join("prettier"),
            logs_dir: root.join("logs"),
            hang_traces_dir: root.join("hang_traces"),
            crash_dir: root.join("crash"),
            legacy_voice_recordings_dir: root.join("voice-recordings"),
            update_artifacts_dir: root.join("cache"),
        }
    }

    #[test]
    fn format_bytes_uses_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
        assert_eq!(format_bytes(2 * 1024u64.pow(4)), "2.0 TB");
    }

    #[test]
    fn build_snapshot_measures_paths_models_and_total() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let input = measure_input(root);
        write_bytes(&input.threads_db_path, 64);
        write_bytes(&input.database_dir.join("db.sqlite"), 128);
        write_bytes(
            &input.models_dir.join("whisper-tiny").join("model.bin"),
            256,
        );
        write_bytes(&input.voice_engines_dir.join("engine.bin"), 32);
        write_bytes(&input.prettier_dir.join("node_modules/bin.js"), 16);
        write_bytes(&input.logs_dir.join("Zed.log"), 8);
        write_bytes(&input.hang_traces_dir.join("trace.txt"), 4);
        write_bytes(&input.crash_dir.join("crash.json"), 2);
        write_bytes(&input.legacy_voice_recordings_dir.join("recording.wav"), 1);
        write_bytes(&input.update_artifacts_dir.join("update.zip"), 3);

        let snapshot = build_snapshot(input, Err("sqlite unavailable".into()));
        assert_eq!(
            snapshot.threads_stats_error.as_deref(),
            Some("sqlite unavailable")
        );
        assert_eq!(snapshot.threads_db.file_bytes, 64);
        assert_eq!(snapshot.database_dir_bytes, 128);
        assert_eq!(snapshot.voice_engines_bytes, 32);
        assert_eq!(snapshot.prettier_bytes, 16);
        assert_eq!(snapshot.logs_bytes, 8);
        assert_eq!(snapshot.hang_traces_bytes, 4);
        assert_eq!(snapshot.crash_bytes, 2);
        assert_eq!(snapshot.legacy_voice_recordings_bytes, 1);
        assert_eq!(snapshot.update_artifacts_bytes, 3);
        assert_eq!(snapshot.models_bytes(), 256);

        let tiny = snapshot
            .models
            .iter()
            .find(|model| model.id == "whisper-tiny")
            .expect("whisper-tiny entry");
        assert!(tiny.present);
        assert_eq!(tiny.bytes, 256);
        let small = snapshot
            .models
            .iter()
            .find(|model| model.id == "whisper-small")
            .expect("whisper-small entry");
        assert!(!small.present);
        assert_eq!(small.bytes, 0);

        let expected_total =
            snapshot.threads_db.total_file_bytes() + 128 + 256 + 32 + 16 + 8 + 4 + 2 + 1 + 3;
        assert_eq!(snapshot.total_bytes(), expected_total);
    }

    #[test]
    fn build_snapshot_prefers_sqlite_stats_when_available() {
        let dir = tempfile::tempdir().expect("temp dir");
        let input = measure_input(dir.path());
        let mut stats = ThreadsDbStats {
            file_bytes: 4096,
            wal_bytes: 32,
            shm_bytes: 16,
            page_count: 10,
            page_size: 4096,
            freelist_count: 3,
            auto_vacuum: 2,
            thread_count: 7,
            largest_thread_estimated_tokens: 120_000,
            ..Default::default()
        };
        stats.path = Some(input.threads_db_path.clone());

        let snapshot = build_snapshot(input, Ok(stats));
        assert!(snapshot.threads_stats_error.is_none());
        assert_eq!(snapshot.threads_db.total_file_bytes(), 4144);
        assert_eq!(snapshot.threads_db.freelist_count, 3);
        assert_eq!(snapshot.threads_db.thread_count, 7);
        assert_eq!(snapshot.threads_db.largest_thread_estimated_tokens, 120_000);
        assert_eq!(snapshot.threads_db.auto_vacuum_label(), "Incremental");
    }
}
