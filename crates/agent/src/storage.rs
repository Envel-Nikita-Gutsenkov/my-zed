//! Storage reporting, artifact cleanup, and thread database compaction.
//!
//! Everything here is safe to run against a live data directory: cleanup only
//! removes files Zed itself generates with short retention windows, and
//! database compaction runs SQLite's own `VACUUM` / `PRAGMA incremental_vacuum`
//! while holding the same connection mutex normal saves use.

use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use gpui::{App, AppContext as _, Task};
use settings::{RegisterSetting, Settings, SettingsStore, StorageSettingsContent};

use crate::db::{DbOptimizeReport, ThreadsDatabase, ThreadsDbStats};

const BACKUP_MAX_AGE: Duration = Duration::from_secs(2 * 24 * 60 * 60);
const TRACE_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const UPDATE_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const VOICE_TEMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_LOG_LINES: usize = 2000;

/// Resolved storage settings.
#[derive(Clone, Debug, Default, RegisterSetting)]
pub struct StorageSettings {
    content: StorageSettingsContent,
}

impl StorageSettings {
    pub fn content(&self) -> &StorageSettingsContent {
        &self.content
    }
}

impl Settings for StorageSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            content: content.storage.clone().unwrap_or_default(),
        }
    }
}

/// Categories selected for a cleanup run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupSelection {
    pub migration_backups: bool,
    pub hang_traces: bool,
    pub crash_reports: bool,
    pub legacy_voice_recordings: bool,
    pub update_artifacts: bool,
    pub trim_rotated_log: bool,
    pub voice_temp_files: bool,
}

impl CleanupSelection {
    pub fn all() -> Self {
        Self {
            migration_backups: true,
            hang_traces: true,
            crash_reports: true,
            legacy_voice_recordings: true,
            update_artifacts: true,
            trim_rotated_log: true,
            voice_temp_files: true,
        }
    }

    pub fn none() -> Self {
        Self::default()
    }

    pub fn from_content(content: &StorageSettingsContent) -> Self {
        Self {
            migration_backups: content.cleanup_migration_backups(),
            hang_traces: content.cleanup_hang_traces(),
            crash_reports: content.cleanup_crash_reports(),
            legacy_voice_recordings: content.cleanup_legacy_voice_recordings(),
            update_artifacts: content.cleanup_update_artifacts(),
            trim_rotated_log: content.trim_rotated_log(),
            voice_temp_files: content.cleanup_voice_temp_files(),
        }
    }

    pub fn any(&self) -> bool {
        self.migration_backups
            || self.hang_traces
            || self.crash_reports
            || self.legacy_voice_recordings
            || self.update_artifacts
            || self.trim_rotated_log
            || self.voice_temp_files
    }
}

/// Filesystem roots touched by cleanup. Injectable so tests stay in temp dirs.
#[derive(Clone, Debug)]
pub struct CleanupPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub old_log_file: PathBuf,
}

impl CleanupPaths {
    pub fn system() -> Self {
        Self {
            data_dir: paths::data_dir().to_path_buf(),
            cache_dir: paths::temp_dir().to_path_buf(),
            temp_dir: std::env::temp_dir(),
            old_log_file: paths::old_log_file().to_path_buf(),
        }
    }
}

/// Per-category outcome shown in the Storage settings report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupItemReport {
    pub category: &'static str,
    pub title: &'static str,
    pub removed_files: u64,
    pub removed_directories: u64,
    pub reclaimed_bytes: u64,
    pub errors: Vec<String>,
}

/// Complete cleanup report across all selected categories.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub items: Vec<CleanupItemReport>,
}

impl CleanupReport {
    pub fn total_reclaimed_bytes(&self) -> u64 {
        self.items.iter().fold(0u64, |total, item| {
            total.saturating_add(item.reclaimed_bytes)
        })
    }

    pub fn total_removed_files(&self) -> u64 {
        self.items
            .iter()
            .fold(0u64, |total, item| total.saturating_add(item.removed_files))
    }

    pub fn total_removed_directories(&self) -> u64 {
        self.items.iter().fold(0u64, |total, item| {
            total.saturating_add(item.removed_directories)
        })
    }

    pub fn errors(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .flat_map(|item| item.errors.iter().map(String::as_str))
    }

    pub fn has_errors(&self) -> bool {
        self.items.iter().any(|item| !item.errors.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PathMeasure {
    bytes: u64,
    files: u64,
    directories: u64,
}

#[derive(Default)]
struct CleanupOutcome {
    removed_files: u64,
    removed_directories: u64,
    reclaimed_bytes: u64,
    errors: Vec<String>,
}

impl CleanupOutcome {
    fn record_error(&mut self, message: String) {
        log::debug!("storage cleanup: {message}");
        self.errors.push(message);
    }

    fn remove_path(&mut self, path: &Path) {
        let measure = measure_path(path);
        match remove_recursively(path) {
            Ok(()) => {
                self.removed_files = self.removed_files.saturating_add(measure.files);
                self.removed_directories =
                    self.removed_directories.saturating_add(measure.directories);
                self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(measure.bytes);
            }
            Err(error) => {
                self.record_error(format!("failed to remove {}: {error:#}", path.display()))
            }
        }
    }

    fn remove_file(&mut self, path: &Path) {
        let bytes = file_len(path);
        match fs::remove_file(path) {
            Ok(()) => {
                self.removed_files = self.removed_files.saturating_add(1);
                self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
            }
            Err(error) => {
                self.record_error(format!("failed to remove {}: {error:#}", path.display()))
            }
        }
    }
}

fn report_item(
    category: &'static str,
    title: &'static str,
    outcome: CleanupOutcome,
) -> CleanupItemReport {
    CleanupItemReport {
        category,
        title,
        removed_files: outcome.removed_files,
        removed_directories: outcome.removed_directories,
        reclaimed_bytes: outcome.reclaimed_bytes,
        errors: outcome.errors,
    }
}

/// Best-effort size of a file or directory tree in bytes without following
/// symlinks. Missing paths count as zero.
pub fn path_size(path: &Path) -> u64 {
    measure_path(path).bytes
}

/// Runs selected cleanup categories against the live Zed data directories.
pub fn run_system_cleanup(selection: &CleanupSelection) -> CleanupReport {
    run_cleanup(&CleanupPaths::system(), selection, SystemTime::now())
}

/// Runs selected cleanup categories against explicit paths and reference time.
pub fn run_cleanup(
    paths: &CleanupPaths,
    selection: &CleanupSelection,
    now: SystemTime,
) -> CleanupReport {
    let mut report = CleanupReport::default();

    if selection.migration_backups {
        let mut outcome = CleanupOutcome::default();
        prune_migration_backups(&paths.data_dir, now, &mut outcome);
        report.items.push(report_item(
            "migration_backups",
            "Migration backups",
            outcome,
        ));
    }
    if selection.hang_traces {
        let mut outcome = CleanupOutcome::default();
        prune_old_files(
            &paths.data_dir.join("hang_traces"),
            TRACE_MAX_AGE,
            now,
            &mut outcome,
        );
        report
            .items
            .push(report_item("hang_traces", "Hang traces", outcome));
    }
    if selection.crash_reports {
        let mut outcome = CleanupOutcome::default();
        prune_old_files(
            &paths.data_dir.join("crash"),
            TRACE_MAX_AGE,
            now,
            &mut outcome,
        );
        report
            .items
            .push(report_item("crash_reports", "Crash reports", outcome));
    }
    if selection.legacy_voice_recordings {
        let mut outcome = CleanupOutcome::default();
        remove_legacy_voice_recordings(&paths.data_dir.join("voice-recordings"), &mut outcome);
        report.items.push(report_item(
            "legacy_voice_recordings",
            "Legacy voice recordings",
            outcome,
        ));
    }
    if selection.update_artifacts {
        let mut outcome = CleanupOutcome::default();
        prune_update_artifacts(&paths.cache_dir, now, &mut outcome);
        report
            .items
            .push(report_item("update_artifacts", "Update artifacts", outcome));
    }
    if selection.trim_rotated_log {
        let mut outcome = CleanupOutcome::default();
        trim_rotated_log_file(&paths.old_log_file, &mut outcome);
        report
            .items
            .push(report_item("rotated_log", "Rotated log", outcome));
    }
    if selection.voice_temp_files {
        let mut outcome = CleanupOutcome::default();
        prune_stale_voice_temp_files(&paths.temp_dir, now, &mut outcome);
        report
            .items
            .push(report_item("voice_temp_files", "Voice temp files", outcome));
    }

    report
}

/// Collection of stats for the threads database.
pub fn threads_database_stats(cx: &mut App) -> Task<Result<ThreadsDbStats>> {
    let database = ThreadsDatabase::connect(cx);
    cx.background_spawn(async move {
        let database = database.await.map_err(|error| anyhow!("{error}"))?;
        database.storage_stats().await
    })
}

/// Compacts the threads database and switches it to incremental auto-vacuum.
pub fn optimize_threads_database(cx: &mut App) -> Task<Result<DbOptimizeReport>> {
    let database = ThreadsDatabase::connect(cx);
    cx.background_spawn(async move {
        let database = database.await.map_err(|error| anyhow!("{error}"))?;
        database.optimize_storage().await
    })
}

#[derive(Default)]
struct AutoCleanupSlot {
    task: Option<Task<()>>,
    scheduled: Option<(bool, u64)>,
}

/// Starts the periodic automatic cleanup loop and keeps it in sync with the
/// `storage` settings. Cleanup stays dormant until `auto_cleanup_enabled` is
/// turned on; manual cleanup from the Storage settings page is independent.
pub fn spawn_auto_cleanup(cx: &mut App) {
    let slot = Rc::new(RefCell::new(AutoCleanupSlot::default()));
    schedule_auto_cleanup(cx, &slot);
    cx.observe_global::<SettingsStore>({
        let slot = slot.clone();
        move |cx| schedule_auto_cleanup(cx, &slot)
    })
    .detach();
}

fn schedule_auto_cleanup(cx: &mut App, slot: &Rc<RefCell<AutoCleanupSlot>>) {
    let content = StorageSettings::get_global(cx).content().clone();
    let desired = (
        content.auto_cleanup_enabled(),
        content.auto_cleanup_interval_hours(),
    );
    if slot.borrow().scheduled == Some(desired) {
        return;
    }
    {
        let mut slot = slot.borrow_mut();
        // Dropping the previous task cancels its pending timer.
        slot.task = None;
        slot.scheduled = Some(desired);
    }
    if !content.auto_cleanup_enabled() {
        return;
    }

    let task = cx.spawn(async move |cx| {
        loop {
            let content = cx.update(|cx| StorageSettings::get_global(cx).content().clone());
            if !content.auto_cleanup_enabled() {
                break;
            }

            let selection = CleanupSelection::from_content(&content);
            if selection.any() {
                let report = cx
                    .background_spawn(async move { run_system_cleanup(&selection) })
                    .await;
                log_cleanup_report(&report);
            }

            if content.compact_threads_database() {
                let optimize = cx.update(|cx| optimize_threads_database(cx));
                match optimize.await {
                    Ok(report) => {
                        log::info!(
                            "auto storage cleanup: compacted threads database, reclaimed {} bytes (full vacuum: {}, incremental vacuum: {})",
                            report.reclaimed_bytes,
                            report.vacuum_ran,
                            report.incremental_vacuum_ran,
                        );
                        for warning in &report.warnings {
                            log::warn!("auto storage cleanup: {warning}");
                        }
                    }
                    Err(error) => {
                        log::warn!("auto storage cleanup: failed to compact threads database: {error:#}");
                    }
                }
            }

            let interval_hours = content.auto_cleanup_interval_hours();
            if interval_hours == 0 {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_secs(interval_hours.saturating_mul(3600)))
                .await;
        }
    });
    slot.borrow_mut().task = Some(task);
}

fn log_cleanup_report(report: &CleanupReport) {
    log::info!(
        "auto storage cleanup: removed {} files and {} directories, reclaimed {} bytes",
        report.total_removed_files(),
        report.total_removed_directories(),
        report.total_reclaimed_bytes(),
    );
    for error in report.errors() {
        log::warn!("auto storage cleanup: {error}");
    }
}

fn measure_path(path: &Path) -> PathMeasure {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::debug!("failed to read metadata for {}: {error:#}", path.display());
            }
            return PathMeasure::default();
        }
    };
    if metadata.file_type().is_symlink() {
        return PathMeasure::default();
    }
    if !metadata.is_dir() {
        return PathMeasure {
            bytes: metadata.len(),
            files: 1,
            directories: 0,
        };
    }

    let mut measure = PathMeasure {
        bytes: 0,
        files: 0,
        directories: 1,
    };
    let mut stack = vec![path.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::debug!(
                        "failed to read directory {}: {error:#}",
                        directory.display()
                    );
                }
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log::debug!("failed to read entry in {}: {error:#}", directory.display());
                    continue;
                }
            };
            let entry_path = entry.path();
            let metadata = match fs::symlink_metadata(&entry_path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    log::debug!(
                        "failed to read metadata for {}: {error:#}",
                        entry_path.display()
                    );
                    continue;
                }
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                measure.directories = measure.directories.saturating_add(1);
                stack.push(entry_path);
            } else {
                measure.files = measure.files.saturating_add(1);
                measure.bytes = measure.bytes.saturating_add(metadata.len());
            }
        }
    }
    measure
}

fn collect_entries(dir: &Path, outcome: &mut CleanupOutcome) -> Vec<(fs::DirEntry, PathBuf)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            outcome.record_error(format!("reading {}: {error:#}", dir.display()));
            return Vec::new();
        }
    };
    let mut result = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                result.push((entry, path));
            }
            Err(error) => outcome.record_error(format!(
                "reading directory entry in {}: {error:#}",
                dir.display()
            )),
        }
    }
    result
}

fn prune_migration_backups(data_dir: &Path, now: SystemTime, outcome: &mut CleanupOutcome) {
    let mut backups: Vec<(u64, PathBuf)> = Vec::new();
    for (entry, path) in collect_entries(data_dir, outcome) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((_, stamp)) = name.rsplit_once(".backup-") else {
            continue;
        };
        let Ok(stamp) = stamp.parse::<u64>() else {
            continue;
        };
        backups.push((stamp, path));
    }
    backups.sort_by_key(|(stamp, _)| *stamp);
    let newest = backups.pop();
    for (_, path) in backups {
        outcome.remove_path(&path);
    }
    if let Some((stamp, path)) = newest
        && is_older_than_unix_seconds(stamp, BACKUP_MAX_AGE, now)
    {
        outcome.remove_path(&path);
    }
}

fn prune_old_files(dir: &Path, max_age: Duration, now: SystemTime, outcome: &mut CleanupOutcome) {
    for (entry, path) in collect_entries(dir, outcome) {
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > max_age {
            outcome.remove_path(&path);
        }
    }
}

fn prune_update_artifacts(cache_dir: &Path, now: SystemTime, outcome: &mut CleanupOutcome) {
    for (entry, path) in collect_entries(cache_dir, outcome) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_extraction_dir = name.starts_with("extract");
        let is_archive = name.ends_with(".tar.gz") || name.ends_with(".zip");
        if !is_extraction_dir && !is_archive {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > UPDATE_ARTIFACT_MAX_AGE {
            outcome.remove_path(&path);
        }
    }
}

fn remove_legacy_voice_recordings(dir: &Path, outcome: &mut CleanupOutcome) {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            outcome.record_error(format!("reading {}: {error:#}", dir.display()));
            return;
        }
    }
    let measure = measure_path(dir);
    match fs::remove_dir_all(dir) {
        Ok(()) => {
            outcome.removed_files = outcome.removed_files.saturating_add(measure.files);
            outcome.removed_directories = outcome
                .removed_directories
                .saturating_add(measure.directories);
            outcome.reclaimed_bytes = outcome.reclaimed_bytes.saturating_add(measure.bytes);
        }
        Err(error) => outcome.record_error(format!("removing {}: {error:#}", dir.display())),
    }
}

fn trim_rotated_log_file(path: &Path, outcome: &mut CleanupOutcome) {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            outcome.record_error(format!("reading {}: {error:#}", path.display()));
            return;
        }
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= MAX_LOG_LINES {
        return;
    }
    let start = lines.len().saturating_sub(MAX_LOG_LINES);
    let trimmed = lines
        .iter()
        .skip(start)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let before = content.len() as u64;
    let after = trimmed.len() as u64;
    match fs::write(path, trimmed) {
        Ok(()) => {
            outcome.reclaimed_bytes = outcome
                .reclaimed_bytes
                .saturating_add(before.saturating_sub(after));
        }
        Err(error) => outcome.record_error(format!(
            "rewriting trimmed log {}: {error:#}",
            path.display()
        )),
    }
}

fn prune_stale_voice_temp_files(temp_dir: &Path, now: SystemTime, outcome: &mut CleanupOutcome) {
    for (entry, path) in collect_entries(temp_dir, outcome) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("myzed-voice-") || !name.ends_with(".wav") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < VOICE_TEMP_MAX_AGE {
            continue;
        }
        outcome.remove_file(&path);
    }
}

fn remove_recursively(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn is_older_than_unix_seconds(stamp: u64, max_age: Duration, now: SystemTime) -> bool {
    let now_seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    now_seconds.saturating_sub(stamp) > max_age.as_secs()
}

fn file_len(path: &Path) -> u64 {
    match fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => {
            log::debug!("failed to read metadata for {}: {error:#}", path.display());
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{optimize_threads_connection, read_threads_db_stats};
    use sqlez::connection::Connection;
    use std::io::Write as _;

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        let file = fs::File::create(path).expect("create file");
        let mut writer = std::io::BufWriter::new(file);
        writer
            .write_all(&vec![b'x'; bytes])
            .expect("write file bytes");
        writer.flush().expect("flush file");
    }

    fn set_modified(path: &Path, time: SystemTime) {
        let file = if path.is_dir() {
            fs::File::open(path).expect("open directory")
        } else {
            fs::File::options()
                .write(true)
                .open(path)
                .expect("open file for time update")
        };
        file.set_times(fs::FileTimes::new().set_modified(time))
            .expect("set modified time");
    }

    fn temp_paths(root: &Path) -> CleanupPaths {
        CleanupPaths {
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            temp_dir: root.join("temp"),
            old_log_file: root.join("data/logs/Zed.log.old"),
        }
    }

    #[test]
    fn path_size_sums_nested_files_and_ignores_missing_paths() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        write_file(&root.join("a.bin"), 100);
        write_file(&root.join("nested/b/c.bin"), 250);
        assert_eq!(path_size(&root.join("a.bin")), 100);
        assert_eq!(path_size(root), 350);
        assert_eq!(path_size(&root.join("does-not-exist")), 0);
    }

    #[cfg(unix)]
    #[test]
    fn path_size_does_not_follow_symlink_loops() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        write_file(&root.join("nested/file.bin"), 128);
        std::os::unix::fs::symlink(root, root.join("nested/loop")).expect("create symlink loop");
        assert_eq!(path_size(root), 128);
    }

    #[test]
    fn migration_backups_keep_only_newest_recent_backup() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        fs::create_dir_all(&paths.data_dir).expect("create data dir");
        let now = SystemTime::now();
        let now_seconds = now
            .duration_since(UNIX_EPOCH)
            .expect("now after epoch")
            .as_secs();

        write_file(
            &paths
                .data_dir
                .join(format!("threads.db.backup-{}", now_seconds - 500)),
            100,
        );
        write_file(
            &paths
                .data_dir
                .join(format!("threads.db.backup-{}", now_seconds - 300)),
            200,
        );
        write_file(
            &paths
                .data_dir
                .join(format!("threads.db.backup-{}", now_seconds - 10)),
            300,
        );
        write_file(&paths.data_dir.join("unrelated.txt"), 50);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                migration_backups: true,
                ..CleanupSelection::none()
            },
            now,
        );
        assert_eq!(report.items.len(), 1);
        let item = &report.items[0];
        assert_eq!(item.removed_files, 2);
        assert_eq!(item.reclaimed_bytes, 300);
        assert!(item.errors.is_empty());
        assert!(
            !paths
                .data_dir
                .join(format!("threads.db.backup-{}", now_seconds - 500))
                .exists()
        );
        assert!(
            paths
                .data_dir
                .join(format!("threads.db.backup-{}", now_seconds - 10))
                .exists()
        );
        assert!(paths.data_dir.join("unrelated.txt").exists());
    }

    #[test]
    fn migration_backup_newest_is_removed_when_older_than_retention() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        fs::create_dir_all(&paths.data_dir).expect("create data dir");
        let now = SystemTime::now();
        let now_seconds = now
            .duration_since(UNIX_EPOCH)
            .expect("now after epoch")
            .as_secs();
        let stamp = now_seconds - 3 * 24 * 60 * 60;
        write_file(
            &paths.data_dir.join(format!("threads.db.backup-{stamp}")),
            123,
        );

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                migration_backups: true,
                ..CleanupSelection::none()
            },
            now,
        );
        assert_eq!(report.items[0].removed_files, 1);
        assert_eq!(report.items[0].reclaimed_bytes, 123);
        assert!(
            !paths
                .data_dir
                .join(format!("threads.db.backup-{stamp}"))
                .exists()
        );
    }

    #[test]
    fn stale_hang_traces_and_crash_reports_are_pruned_but_fresh_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(20 * 24 * 60 * 60);
        let fresh_time = now - Duration::from_secs(60);

        let old_trace = paths.data_dir.join("hang_traces/old.trace");
        let fresh_trace = paths.data_dir.join("hang_traces/fresh.trace");
        let old_crash = paths.data_dir.join("crash/old.crash");
        write_file(&old_trace, 90);
        write_file(&fresh_trace, 80);
        write_file(&old_crash, 70);
        set_modified(&old_trace, old_time);
        set_modified(&fresh_trace, fresh_time);
        set_modified(&old_crash, old_time);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                hang_traces: true,
                crash_reports: true,
                ..CleanupSelection::none()
            },
            now,
        );
        assert_eq!(report.items.len(), 2);
        assert_eq!(report.items[0].removed_files, 1);
        assert_eq!(report.items[0].reclaimed_bytes, 90);
        assert_eq!(report.items[1].removed_files, 1);
        assert_eq!(report.items[1].reclaimed_bytes, 70);
        assert!(!old_trace.exists());
        assert!(fresh_trace.exists());
        assert!(!old_crash.exists());
    }

    #[test]
    fn unselected_categories_are_left_alone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(20 * 24 * 60 * 60);
        let old_trace = paths.data_dir.join("hang_traces/old.trace");
        let old_crash = paths.data_dir.join("crash/old.crash");
        write_file(&old_trace, 10);
        write_file(&old_crash, 10);
        set_modified(&old_trace, old_time);
        set_modified(&old_crash, old_time);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                hang_traces: true,
                ..CleanupSelection::none()
            },
            now,
        );
        assert_eq!(report.items.len(), 1);
        assert!(!old_trace.exists());
        assert!(old_crash.exists());
    }

    #[test]
    fn legacy_voice_recordings_are_removed_wholesale() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let recordings = paths.data_dir.join("voice-recordings");
        write_file(&recordings.join("one.wav"), 111);
        write_file(&recordings.join("nested/two.wav"), 222);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                legacy_voice_recordings: true,
                ..CleanupSelection::none()
            },
            SystemTime::now(),
        );
        let item = &report.items[0];
        assert_eq!(item.removed_files, 2);
        assert_eq!(item.removed_directories, 2);
        assert_eq!(item.reclaimed_bytes, 333);
        assert!(item.errors.is_empty());
        assert!(!recordings.exists());
    }

    #[test]
    fn update_artifacts_only_old_archives_and_staging_dirs_are_removed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(3 * 60 * 60);
        let fresh_time = now - Duration::from_secs(5 * 60);

        let old_archive = paths.cache_dir.join("v1.0.0.tar.gz");
        let old_zip = paths.cache_dir.join("v1.0.0.zip");
        let fresh_archive = paths.cache_dir.join("v2.0.0.tar.gz");
        let staging = paths.cache_dir.join("extract-old");
        let staging_file = staging.join("binary");
        let unrelated = paths.cache_dir.join("notes.txt");
        write_file(&old_archive, 400);
        write_file(&old_zip, 300);
        write_file(&fresh_archive, 200);
        write_file(&staging_file, 500);
        write_file(&unrelated, 100);
        set_modified(&old_archive, old_time);
        set_modified(&old_zip, old_time);
        set_modified(&fresh_archive, fresh_time);
        set_modified(&staging_file, old_time);
        set_modified(&staging, old_time);
        set_modified(&unrelated, old_time);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                update_artifacts: true,
                ..CleanupSelection::none()
            },
            now,
        );
        let item = &report.items[0];
        assert_eq!(item.removed_files, 3);
        assert_eq!(item.removed_directories, 1);
        assert_eq!(item.reclaimed_bytes, 1200);
        assert!(item.errors.is_empty());
        assert!(!old_archive.exists());
        assert!(!old_zip.exists());
        assert!(!staging.exists());
        assert!(fresh_archive.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn rotated_log_is_trimmed_and_live_log_is_untouched() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let live_log = paths.data_dir.join("logs/Zed.log");
        let live_content = "live line 1\nlive line 2\n".to_string();
        if let Some(parent) = paths.old_log_file.parent() {
            fs::create_dir_all(parent).expect("create log dir");
        }
        let mut file = fs::File::create(&paths.old_log_file).expect("create old log");
        for index in 0..2505 {
            writeln!(file, "line-{index}").expect("write log line");
        }
        write_file(&live_log, live_content.len());
        fs::write(&live_log, &live_content).expect("write live log");

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                trim_rotated_log: true,
                ..CleanupSelection::none()
            },
            SystemTime::now(),
        );
        let item = &report.items[0];
        assert!(item.reclaimed_bytes > 0);
        assert!(item.errors.is_empty());

        let trimmed = fs::read_to_string(&paths.old_log_file).expect("read trimmed log");
        let lines: Vec<&str> = trimmed.lines().collect();
        assert_eq!(lines.len(), MAX_LOG_LINES);
        assert_eq!(lines[0], "line-505");
        assert_eq!(lines[lines.len() - 1], "line-2504");
        assert_eq!(
            fs::read_to_string(&live_log).expect("read live log"),
            live_content
        );
    }

    #[test]
    fn stale_voice_temp_files_are_removed_without_touching_other_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let paths = temp_paths(root);
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(2 * 60 * 60);
        let fresh_time = now - Duration::from_secs(60);

        let old_voice = paths.temp_dir.join("myzed-voice-old.wav");
        let fresh_voice = paths.temp_dir.join("myzed-voice-new.wav");
        let other_file = paths.temp_dir.join("other-old.wav");
        write_file(&old_voice, 64);
        write_file(&fresh_voice, 64);
        write_file(&other_file, 64);
        set_modified(&old_voice, old_time);
        set_modified(&fresh_voice, fresh_time);
        set_modified(&other_file, old_time);

        let report = run_cleanup(
            &paths,
            &CleanupSelection {
                voice_temp_files: true,
                ..CleanupSelection::none()
            },
            now,
        );
        let item = &report.items[0];
        assert_eq!(item.removed_files, 1);
        assert_eq!(item.reclaimed_bytes, 64);
        assert!(item.errors.is_empty());
        assert!(!old_voice.exists());
        assert!(fresh_voice.exists());
        assert!(other_file.exists());
    }

    #[test]
    fn missing_directories_produce_no_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = temp_paths(dir.path());
        let report = run_cleanup(&paths, &CleanupSelection::all(), SystemTime::now());
        assert_eq!(report.items.len(), 7);
        assert!(!report.has_errors());
        assert_eq!(report.total_reclaimed_bytes(), 0);
    }

    #[test]
    fn selection_from_content_matches_setting_toggles() {
        let mut content = StorageSettingsContent::default();
        content.cleanup_hang_traces = Some(false);
        content.trim_rotated_log = Some(false);
        let selection = CleanupSelection::from_content(&content);
        assert!(selection.migration_backups);
        assert!(!selection.hang_traces);
        assert!(selection.crash_reports);
        assert!(!selection.trim_rotated_log);
        assert!(selection.any());
        assert!(!CleanupSelection::none().any());
    }

    #[derive(Clone)]
    struct StoredRow {
        id: String,
        data: Vec<u8>,
        estimated_tokens: i64,
    }

    fn insert_row(connection: &Connection, row: &StoredRow) -> Result<()> {
        let mut insert = connection.exec_bound::<(String, Vec<u8>, i64)>(
            "INSERT INTO threads (id, data, estimated_tokens) VALUES (?1, ?2, ?3)",
        )?;
        insert((row.id.clone(), row.data.clone(), row.estimated_tokens))?;
        Ok(())
    }

    #[test]
    fn optimizing_threads_database_switches_to_incremental_and_reclaims_pages() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("threads.db");
        let connection = Connection::open_file(&db_path.to_string_lossy());
        assert!(connection.persistent(), "test database must be a real file");
        let mut create = connection
            .exec("CREATE TABLE threads (id TEXT PRIMARY KEY, data BLOB, estimated_tokens INTEGER)")
            .expect("prepare create table");
        create().expect("create table");

        insert_row(
            &connection,
            &StoredRow {
                id: "kept".into(),
                data: vec![1u8; 4096],
                estimated_tokens: 12,
            },
        )
        .expect("insert kept row");
        insert_row(
            &connection,
            &StoredRow {
                id: "large".into(),
                data: vec![7u8; 2 * 1024 * 1024],
                estimated_tokens: 500_000,
            },
        )
        .expect("insert large row");

        let mut delete = connection
            .exec_bound::<String>("DELETE FROM threads WHERE id = ?1")
            .expect("prepare delete");
        delete("large".into()).expect("delete large row");

        let before = read_threads_db_stats(&connection, Some(&db_path)).expect("read stats");
        assert!(
            before.freelist_count > 0,
            "deleted blob should leave free pages"
        );

        let report =
            optimize_threads_connection(&connection, Some(&db_path)).expect("optimize database");
        assert!(report.vacuum_ran);
        assert!(!report.incremental_vacuum_ran);
        assert_eq!(report.after.auto_vacuum, 2);
        assert_eq!(report.after.freelist_count, 0);
        assert_eq!(report.after.thread_count, 1);
        assert_eq!(report.after.largest_thread_estimated_tokens, 12);
        assert!(report.after.file_bytes < report.before.file_bytes);
        assert_eq!(
            report.reclaimed_bytes,
            report.before.file_bytes - report.after.file_bytes
        );
        assert!(report.warnings.is_empty());

        let mut select = connection
            .select_row::<(String, Vec<u8>)>("SELECT id, data FROM threads WHERE id = 'kept'")
            .expect("prepare select");
        let (id, data) = select().expect("select kept row").expect("kept row exists");
        assert_eq!(id, "kept");
        assert_eq!(data, vec![1u8; 4096]);

        let second =
            optimize_threads_connection(&connection, Some(&db_path)).expect("second optimize");
        assert!(!second.vacuum_ran);
        assert!(second.incremental_vacuum_ran);
        assert_eq!(second.reclaimed_bytes, 0);
        assert_eq!(second.before.freelist_count, 0);
        assert_eq!(second.after.freelist_count, 0);
    }

    #[test]
    fn incremental_vacuum_reclaims_pages_on_already_incremental_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("threads.db");
        let connection = Connection::open_file(&db_path.to_string_lossy());
        assert!(connection.persistent(), "test database must be a real file");
        let mut enable = connection
            .exec("PRAGMA auto_vacuum = INCREMENTAL")
            .expect("prepare auto_vacuum");
        enable().expect("enable incremental auto_vacuum");
        let mut vacuum = connection.exec("VACUUM").expect("prepare vacuum");
        vacuum().expect("vacuum");
        let mut create = connection
            .exec("CREATE TABLE threads (id TEXT PRIMARY KEY, data BLOB, estimated_tokens INTEGER)")
            .expect("prepare create table");
        create().expect("create table");

        insert_row(
            &connection,
            &StoredRow {
                id: "kept".into(),
                data: vec![1u8; 4096],
                estimated_tokens: 12,
            },
        )
        .expect("insert kept row");
        insert_row(
            &connection,
            &StoredRow {
                id: "large".into(),
                data: vec![7u8; 2 * 1024 * 1024],
                estimated_tokens: 500_000,
            },
        )
        .expect("insert large row");
        let mut delete = connection
            .exec_bound::<String>("DELETE FROM threads WHERE id = ?1")
            .expect("prepare delete");
        delete("large".into()).expect("delete large row");

        let before = read_threads_db_stats(&connection, Some(&db_path)).expect("read stats");
        assert_eq!(before.auto_vacuum, 2);
        assert!(before.freelist_count > 0);

        let report =
            optimize_threads_connection(&connection, Some(&db_path)).expect("optimize database");
        assert!(!report.vacuum_ran);
        assert!(report.incremental_vacuum_ran);
        assert_eq!(report.after.auto_vacuum, 2);
        assert_eq!(report.after.freelist_count, 0);
        assert_eq!(report.after.thread_count, 1);
        assert!(report.after.file_bytes < report.before.file_bytes);
        assert_eq!(
            report.reclaimed_bytes,
            report.before.file_bytes - report.after.file_bytes
        );
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn threads_db_stats_reports_path_and_empty_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("threads.db");
        let connection = Connection::open_file(&db_path.to_string_lossy());
        let mut create = connection
            .exec("CREATE TABLE threads (id TEXT PRIMARY KEY, data BLOB, estimated_tokens INTEGER)")
            .expect("prepare create table");
        create().expect("create table");

        let stats = read_threads_db_stats(&connection, Some(&db_path)).expect("read stats");
        assert_eq!(stats.path.as_deref(), Some(db_path.as_path()));
        assert_eq!(stats.thread_count, 0);
        assert_eq!(stats.freelist_count, 0);
        assert!(stats.page_size > 0);
        assert!(stats.file_bytes > 0);
        assert!(stats.total_file_bytes() >= stats.file_bytes);
    }
}
