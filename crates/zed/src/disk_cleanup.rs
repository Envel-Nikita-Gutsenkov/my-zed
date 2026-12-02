//! Best-effort cleanup of files Zed accumulates over time.
//!
//! Runs once on startup on the background executor: it removes stale migration
//! backups, old hang traces and crash reports, drops leftover voice recordings
//! from older builds, and clears the cache directory of finished or aborted
//! update downloads. Every failure is logged at `debug` level because none of
//! this is essential.
//!
//! The live log file is *not* rewritten here: `zlog` keeps it open for appending
//! and enforces a size cap by rotating, so truncating it out from under the
//! writer would leave sparse NUL-filled regions.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, Result};

/// Migration backups older than this are deleted, keeping the newest one.
/// A backup is only useful to recover from a migration that just ran, so a
/// couple of days is plenty; they are full copies of the thread database and
/// can be tens of megabytes each.
const BACKUP_MAX_AGE: Duration = Duration::from_secs(2 * 24 * 60 * 60);
/// Hang traces and crash reports older than this are deleted.
const TRACE_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Downloaded update archives and their extraction trees in Zed's cache
/// directory are only needed for the few seconds it takes to install them, so
/// anything older than this is leftover from an interrupted or completed
/// update and can be removed.
const UPDATE_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Upper bound for the rotated log file that `zlog` leaves behind. The live log
/// is capped by size on rotation; the rotated copy is trimmed here to roughly
/// this many lines so a crash-loop of restarts cannot accumulate gigabytes.
const MAX_LOG_LINES: usize = 2000;

pub fn run() {
    if let Err(error) = prune_migration_backups(paths::data_dir()) {
        log::debug!("disk cleanup: failed to prune migration backups: {error:#}");
    }
    if let Err(error) = prune_old_files(paths::hang_traces_dir(), TRACE_MAX_AGE) {
        log::debug!("disk cleanup: failed to prune hang traces: {error:#}");
    }
    if let Err(error) = prune_old_files(&paths::data_dir().join("crash"), TRACE_MAX_AGE) {
        log::debug!("disk cleanup: failed to prune crash reports: {error:#}");
    }
    // Older builds persisted dictation audio here; the current implementation
    // keeps everything in memory, so anything left on disk is dead weight.
    if let Err(error) = remove_legacy_voice_recordings(&paths::data_dir().join("voice-recordings"))
    {
        log::debug!("disk cleanup: failed to prune voice recordings: {error:#}");
    }
    if let Err(error) = prune_update_artifacts(paths::temp_dir()) {
        log::debug!("disk cleanup: failed to prune update artifacts: {error:#}");
    }
    if let Err(error) = trim_rotated_log_file(paths::old_log_file()) {
        log::debug!("disk cleanup: failed to trim rotated log file: {error:#}");
    }
    if let Err(error) = prune_stale_voice_temp_files() {
        log::debug!("disk cleanup: failed to prune voice temp files: {error:#}");
    }
}

/// Local transcription hands each chunk to a whisper binary as a temporary WAV,
/// which is removed as soon as the runner returns. A crash mid-transcription
/// leaves them behind in the system temp directory, so sweep old ones here.
fn prune_stale_voice_temp_files() -> Result<()> {
    const VOICE_TEMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
    let directory = std::env::temp_dir();
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    };

    for entry in entries {
        let entry = entry.context("reading directory entry")?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("myzed-voice-") || !name.ends_with(".wav") {
            continue;
        }
        let path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let Ok(age) = SystemTime::now().duration_since(modified) else {
            continue;
        };
        if age < VOICE_TEMP_MAX_AGE {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            log::debug!(
                "disk cleanup: failed to remove {}: {error:#}",
                path.display()
            );
        }
    }
    Ok(())
}

/// The rotated log is only there to preserve the tail of a session that crashed,
/// so cap it instead of letting it grow unbounded. This is safe to rewrite: the
/// logger never reopens `.old`, unlike the live log which it keeps appending to.
fn trim_rotated_log_file(path: &Path) -> Result<()> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };

    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= MAX_LOG_LINES {
        return Ok(());
    }

    let trimmed: String = lines[lines.len() - MAX_LOG_LINES..].join("\n");
    fs::write(path, trimmed)
        .with_context(|| format!("rewriting trimmed log {}", path.display()))?;
    Ok(())
}

/// Migration backups are named `<name>.backup-<unix-seconds>`. Only the newest
/// one is kept as a safety net, and only while it is recent.
fn prune_migration_backups(data_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", data_dir.display()));
        }
    };

    let mut backups: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.context("reading directory entry")?;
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
        backups.push((stamp, entry.path()));
    }

    backups.sort_by_key(|(stamp, _)| *stamp);
    let newest = backups.pop();
    for (_, path) in backups {
        if let Err(error) = remove_recursively(&path) {
            log::debug!(
                "disk cleanup: failed to remove {}: {error:#}",
                path.display()
            );
        }
    }
    // The newest backup is only worth keeping while a recent migration could
    // still need it.
    if let Some((stamp, path)) = newest
        && is_older_than_unix_seconds(stamp, BACKUP_MAX_AGE)
        && let Err(error) = remove_recursively(&path)
    {
        log::debug!(
            "disk cleanup: failed to remove {}: {error:#}",
            path.display()
        );
    }
    Ok(())
}

/// Update downloads land in the cache directory as `<tag>.tar.gz` (or `.zip`)
/// next to an `extract*` staging directory. Both are dead once the update is
/// applied, but an interrupted install can leave hundreds of megabytes there,
/// which is what makes the cache directory grow without bound.
fn prune_update_artifacts(cache_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", cache_dir.display()));
        }
    };

    for entry in entries {
        let entry = entry.context("reading directory entry")?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_extraction_dir = name.starts_with("extract");
        let is_archive = name.ends_with(".tar.gz") || name.ends_with(".zip");
        if !is_extraction_dir && !is_archive {
            continue;
        }
        let path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let Ok(age) = SystemTime::now().duration_since(modified) else {
            continue;
        };
        if age > UPDATE_ARTIFACT_MAX_AGE
            && let Err(error) = remove_recursively(&path)
        {
            log::debug!(
                "disk cleanup: failed to remove {}: {error:#}",
                path.display()
            );
        }
    }
    Ok(())
}

fn prune_old_files(dir: &Path, max_age: Duration) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };

    for entry in entries {
        let entry = entry.context("reading directory entry")?;
        let path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let Ok(age) = SystemTime::now().duration_since(modified) else {
            continue;
        };
        if age > max_age
            && let Err(error) = remove_recursively(&path)
        {
            log::debug!(
                "disk cleanup: failed to remove {}: {error:#}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Older builds streamed dictation audio to this directory; the current
/// implementation keeps every recording in memory, so anything found here is a
/// leftover that can be deleted wholesale.
fn remove_legacy_voice_recordings(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", dir.display())),
    }
}

fn remove_recursively(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading metadata for {}", path.display()))?;
    if metadata.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }
}

fn is_older_than_unix_seconds(stamp: u64, max_age: Duration) -> bool {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    now.saturating_sub(stamp) > max_age.as_secs()
}
