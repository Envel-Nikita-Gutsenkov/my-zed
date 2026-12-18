use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::MergeFrom;

/// Default hours between automatic storage cleanup runs.
pub const DEFAULT_AUTO_CLEANUP_INTERVAL_HOURS: u64 = 6;

/// Settings for disk usage reporting and cleanup of files Zed accumulates over
/// time.
///
/// Automatic cleanup is disabled by default: until it is enabled, cleanup only
/// runs when started manually from the Storage settings page. Every knob is
/// optional; the documented defaults apply when a field is omitted.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct StorageSettingsContent {
    /// Whether periodic background cleanup runs automatically. When false,
    /// cleanup is only performed when triggered manually from settings.
    ///
    /// Default: false
    pub auto_cleanup_enabled: Option<bool>,
    /// Hours between automatic cleanup runs when `auto_cleanup_enabled` is true.
    /// `0` disables the periodic loop after the initial run.
    ///
    /// Default: 6
    pub auto_cleanup_interval_hours: Option<u64>,
    /// Delete old migration backups of the thread database, keeping the newest
    /// recent one as a recovery net.
    ///
    /// Default: true
    pub cleanup_migration_backups: Option<bool>,
    /// Delete hang traces older than 14 days.
    ///
    /// Default: true
    pub cleanup_hang_traces: Option<bool>,
    /// Delete crash reports older than 14 days.
    ///
    /// Default: true
    pub cleanup_crash_reports: Option<bool>,
    /// Delete leftover voice recordings from older builds.
    ///
    /// Default: true
    pub cleanup_legacy_voice_recordings: Option<bool>,
    /// Delete downloaded update archives and extraction trees older than an hour.
    ///
    /// Default: true
    pub cleanup_update_artifacts: Option<bool>,
    /// Trim the rotated `Zed.log.old` file to its last 2000 lines. The live log
    /// is never touched.
    ///
    /// Default: true
    pub trim_rotated_log: Option<bool>,
    /// Delete stale temporary WAV files left behind by interrupted local
    /// transcription runs.
    ///
    /// Default: true
    pub cleanup_voice_temp_files: Option<bool>,
    /// Also reclaim free pages in the thread database with SQLite's incremental
    /// vacuum during cleanup.
    ///
    /// Default: false
    pub compact_threads_database: Option<bool>,
}

impl StorageSettingsContent {
    pub fn auto_cleanup_enabled(&self) -> bool {
        self.auto_cleanup_enabled.unwrap_or(false)
    }

    pub fn auto_cleanup_interval_hours(&self) -> u64 {
        self.auto_cleanup_interval_hours
            .unwrap_or(DEFAULT_AUTO_CLEANUP_INTERVAL_HOURS)
    }

    pub fn cleanup_migration_backups(&self) -> bool {
        self.cleanup_migration_backups.unwrap_or(true)
    }

    pub fn cleanup_hang_traces(&self) -> bool {
        self.cleanup_hang_traces.unwrap_or(true)
    }

    pub fn cleanup_crash_reports(&self) -> bool {
        self.cleanup_crash_reports.unwrap_or(true)
    }

    pub fn cleanup_legacy_voice_recordings(&self) -> bool {
        self.cleanup_legacy_voice_recordings.unwrap_or(true)
    }

    pub fn cleanup_update_artifacts(&self) -> bool {
        self.cleanup_update_artifacts.unwrap_or(true)
    }

    pub fn trim_rotated_log(&self) -> bool {
        self.trim_rotated_log.unwrap_or(true)
    }

    pub fn cleanup_voice_temp_files(&self) -> bool {
        self.cleanup_voice_temp_files.unwrap_or(true)
    }

    pub fn compact_threads_database(&self) -> bool {
        self.compact_threads_database.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> StorageSettingsContent {
        serde_json::from_str(json).expect("valid storage settings")
    }

    #[test]
    fn defaults_are_manual_only_with_all_cleanup_categories_on() {
        let content = StorageSettingsContent::default();
        assert!(!content.auto_cleanup_enabled());
        assert_eq!(
            content.auto_cleanup_interval_hours(),
            DEFAULT_AUTO_CLEANUP_INTERVAL_HOURS
        );
        assert!(content.cleanup_migration_backups());
        assert!(content.cleanup_hang_traces());
        assert!(content.cleanup_crash_reports());
        assert!(content.cleanup_legacy_voice_recordings());
        assert!(content.cleanup_update_artifacts());
        assert!(content.trim_rotated_log());
        assert!(content.cleanup_voice_temp_files());
        assert!(!content.compact_threads_database());
    }

    #[test]
    fn every_knob_is_driven_by_settings() {
        let content = parse(
            r#"{
                "auto_cleanup_enabled": true,
                "auto_cleanup_interval_hours": 12,
                "cleanup_migration_backups": false,
                "cleanup_hang_traces": false,
                "cleanup_crash_reports": false,
                "cleanup_legacy_voice_recordings": false,
                "cleanup_update_artifacts": false,
                "trim_rotated_log": false,
                "cleanup_voice_temp_files": false,
                "compact_threads_database": true
            }"#,
        );
        assert!(content.auto_cleanup_enabled());
        assert_eq!(content.auto_cleanup_interval_hours(), 12);
        assert!(!content.cleanup_migration_backups());
        assert!(!content.cleanup_hang_traces());
        assert!(!content.cleanup_crash_reports());
        assert!(!content.cleanup_legacy_voice_recordings());
        assert!(!content.cleanup_update_artifacts());
        assert!(!content.trim_rotated_log());
        assert!(!content.cleanup_voice_temp_files());
        assert!(content.compact_threads_database());
    }

    #[test]
    fn partial_and_empty_json_use_defaults() {
        let content = parse("{}");
        assert!(!content.auto_cleanup_enabled());
        assert!(content.cleanup_hang_traces());

        let content = parse(r#"{"auto_cleanup_enabled": true}"#);
        assert!(content.auto_cleanup_enabled());
        assert_eq!(content.auto_cleanup_interval_hours(), 6);
        assert!(content.cleanup_crash_reports());
    }
}
