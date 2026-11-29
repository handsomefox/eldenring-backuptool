//! Versioned JSON config with atomic writes and malformed-file recovery.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;
pub const MIN_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_INTERVAL_SECS: u64 = 300;
pub const MAX_RETENTION: usize = 10_000;
pub const DEFAULT_RETENTION: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    /// Numeric `SteamID64` folder the user chose to protect.
    pub selected_steamid: Option<String>,
    pub backup_dest: Option<PathBuf>,
    pub interval_secs: u64,
    pub retention: usize,
    pub pre_launch: bool,
    pub periodic: bool,
    pub post_exit: bool,
    pub log_level: String,
    /// How often the dashboard checks for a new app version, and what the
    /// user chose to skip. The background monitor never reads it.
    pub app_updates: crate::update::Settings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            selected_steamid: None,
            backup_dest: None,
            interval_secs: DEFAULT_INTERVAL_SECS,
            retention: DEFAULT_RETENTION,
            pre_launch: true,
            periodic: true,
            post_exit: true,
            log_level: "info".to_string(),
            app_updates: crate::update::Settings::default(),
        }
    }
}

impl Config {
    /// Clamp values to safe ranges. Applied on load and before every save so a
    /// hand-edited file can never create a tight backup loop or absurd retention.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.version = CONFIG_VERSION;
        self.interval_secs = self.interval_secs.max(MIN_INTERVAL_SECS);
        self.retention = self.retention.clamp(1, MAX_RETENTION);
        if self.log_level.trim().is_empty() {
            self.log_level = "info".to_string();
        }
        self
    }
}

/// Result of loading config: the effective config plus, if the file on disk
/// was malformed, the path it was preserved to.
pub struct LoadResult {
    pub config: Config,
    pub recovered_from: Option<PathBuf>,
}

/// Load config from `path`. Missing file → defaults. Malformed file → the
/// broken file is preserved next to it and defaults are returned (the account
/// selection is never silently discarded on a *readable* file, only on an
/// unparsable one, and even then the original bytes are kept for inspection).
#[must_use]
pub fn load(path: &Path) -> LoadResult {
    let Ok(bytes) = std::fs::read(path) else {
        return LoadResult {
            config: Config::default(),
            recovered_from: None,
        };
    };
    if let Ok(cfg) = serde_json::from_slice::<Config>(&bytes) {
        LoadResult {
            config: cfg.sanitized(),
            recovered_from: None,
        }
    } else {
        let preserved = preserve_broken(path);
        LoadResult {
            config: Config::default(),
            recovered_from: preserved,
        }
    }
}

/// Load config from `path` without changing anything on disk. Missing file →
/// defaults. Unlike [`load`], a malformed file is an error and stays where it
/// is, so the dashboard's own [`load`] still finds it and can tell the user
/// their settings were reset. The background monitor uses this.
///
/// # Errors
///
/// Returns an error if the file exists but cannot be read or parsed.
pub fn read(path: &Path) -> Result<Config> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!("reading {}", path.display())));
        }
    };
    let config = serde_json::from_slice::<Config>(&bytes)
        .with_context(|| format!("the settings file {} is unreadable", path.display()))?;
    Ok(config.sanitized())
}

/// The configured log level, or the default one when the file is missing or
/// malformed. Like [`read`], this never moves a malformed file aside.
#[must_use]
pub fn log_level(path: &Path) -> String {
    read(path).unwrap_or_default().sanitized().log_level
}

fn preserve_broken(path: &Path) -> Option<PathBuf> {
    let ts = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S");
    let mut bad = path.as_os_str().to_owned();
    bad.push(format!(".bad-{ts}"));
    let bad = PathBuf::from(bad);
    std::fs::rename(path, &bad).ok().map(|()| bad)
}

/// Atomically write config: serialize, write to a temp file in the same
/// directory, flush it to disk, then rename over the target. Without the
/// flush, a power cut after the rename could leave an empty `config.json`.
///
/// # Errors
///
/// Returns an error if serialization or any filesystem operation fails.
pub fn save(path: &Path, config: &Config) -> Result<()> {
    let config = config.clone().sanitized();
    let dir = path
        .parent()
        .context("config path has no parent directory")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating config dir {}", dir.display()))?;
    let json = serde_json::to_vec_pretty(&config)?;

    let tmp = dir.join(format!(".config.tmp-{}", std::process::id()));
    let result = write_synced(&tmp, &json)
        .with_context(|| format!("writing {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, path).with_context(|| format!("finalizing {}", path.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Write `bytes` to a new file at `path` and flush them to disk.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let r = load(&dir.join("config.json"));
        assert_eq!(r.config, Config::default());
        assert!(r.recovered_from.is_none());
    }

    #[test]
    fn round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.join("config.json");
        let cfg = Config {
            selected_steamid: Some("76561198000000000".into()),
            backup_dest: Some(PathBuf::from("/backups")),
            ..Default::default()
        };
        save(&path, &cfg).unwrap();
        let r = load(&path);
        assert_eq!(r.config, cfg);
        assert!(r.recovered_from.is_none());
    }

    #[test]
    fn failed_save_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        // A directory in the way makes the final rename fail.
        let path = dir.join("config.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), b"").unwrap();
        assert!(save(&path, &Config::default()).is_err());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.json"]);
    }

    #[test]
    fn malformed_preserved_and_defaults_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.join("config.json");
        std::fs::write(&path, b"{ not valid json").unwrap();
        let r = load(&path);
        assert_eq!(r.config, Config::default());
        let preserved = r.recovered_from.expect("broken file preserved");
        assert!(preserved.exists());
        assert!(!path.exists(), "original replaced by defaults on next save");
    }

    #[test]
    fn log_level_leaves_a_malformed_file_for_load_to_recover() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.join("config.json");
        std::fs::write(&path, br#"{"log_level":"debug"}"#).unwrap();
        assert_eq!(log_level(&path), "debug");

        std::fs::write(&path, b"{ not valid json").unwrap();
        assert_eq!(log_level(&path), "info");
        assert!(path.exists());
        assert!(load(&path).recovered_from.is_some());
    }

    #[test]
    fn read_reports_a_malformed_file_and_leaves_it_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        assert_eq!(read(&path).unwrap(), Config::default());

        std::fs::write(&path, br#"{"selected_steamid":"123","interval_secs":1}"#).unwrap();
        let config = read(&path).unwrap();
        assert_eq!(config.selected_steamid.as_deref(), Some("123"));
        assert_eq!(config.interval_secs, MIN_INTERVAL_SECS);

        std::fs::write(&path, b"{ not valid json").unwrap();
        let error = read(&path).unwrap_err();
        assert!(format!("{error:#}").contains("unreadable"), "{error:#}");
        // Nothing moved: the dashboard's load still finds it and says so.
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.json"]);
        assert!(load(&path).recovered_from.is_some());
    }

    #[test]
    fn sanitize_clamps() {
        let cfg = Config {
            interval_secs: 1,
            retention: 0,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.interval_secs, MIN_INTERVAL_SECS);
        assert_eq!(cfg.retention, 1);
    }

    #[test]
    fn unknown_fields_and_partial_ok() {
        // serde(default) tolerates missing fields; extra fields are ignored.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.join("config.json");
        std::fs::write(&path, br#"{"selected_steamid":"123","extra":true}"#).unwrap();
        let r = load(&path);
        assert_eq!(r.config.selected_steamid.as_deref(), Some("123"));
        assert_eq!(r.config.interval_secs, DEFAULT_INTERVAL_SECS);
        assert!(r.recovered_from.is_none());
    }

    #[test]
    fn update_settings_round_trip_and_default_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let path = dir.join("config.json");
        // A config written before the updater existed keeps its other fields.
        std::fs::write(&path, br#"{"selected_steamid":"123","retention":7}"#).unwrap();
        let r = load(&path);
        assert_eq!(r.config.app_updates, crate::update::Settings::default());
        assert_eq!(r.config.retention, 7);

        let mut cfg = r.config;
        cfg.app_updates.period = crate::update::CheckPeriod::Weekly;
        cfg.app_updates.last_check = Some(1_700_000_000);
        cfg.app_updates.skipped = Some("1.2.0".into());
        save(&path, &cfg).unwrap();
        assert_eq!(load(&path).config, cfg);
    }
}
