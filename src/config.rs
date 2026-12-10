use crate::Cli;
use clap::ValueEnum;
use serde::Deserialize;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug, Deserialize, Serialize)]
pub enum ThumbMode {
    Wofi,
    Rofi,
    None,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SensitiveStorage {
    #[default]
    Redact,
    LengthOnly,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub db_dir_path: PathBuf,
    #[serde(default = "default_max_dedupe_depth")]
    pub max_dedupe_depth: usize,
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    #[serde(default = "default_preview_width")]
    pub preview_width: usize,
    #[serde(default = "default_generate_thumb")]
    pub generate_thumb: ThumbMode,
    #[serde(default)]
    pub sensitive_storage: SensitiveStorage,
    #[serde(default)]
    pub sync_writes: bool,
    #[serde(default = "default_rebuild_db_on_corrupt")]
    pub rebuild_db_on_corrupt: bool,
    #[serde(default = "default_rebuild_on_access_failure")]
    pub rebuild_on_access_failure: bool,
    #[serde(default)]
    pub panel: PanelConfig,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PanelConfig {
    pub width: i32,
    pub height: i32,
    pub prompt: String,
    pub insensitive: bool,
    pub thumbnail_size: i32,
    pub show_images: bool,
    pub css: String,
    pub stylesheet: Option<PathBuf>,
    pub location: PanelLocation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelLocation {
    Center,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            width: 760,
            height: 440,
            prompt: "Search clipboard history".into(),
            insensitive: true,
            thumbnail_size: 32,
            show_images: true,
            css: String::new(),
            stylesheet: None,
            location: PanelLocation::Center,
        }
    }
}

impl Config {
    pub fn cli_override(&mut self, cli: &Cli) -> io::Result<()> {
        if let Some(db_path) = &cli.db_path {
            self.db_dir_path = expand_tilde(db_path)?;
        }
        if let Some(max_dedupe_depth) = cli.max_dedupe_depth {
            self.max_dedupe_depth = max_dedupe_depth;
        }
        if let Some(max_items) = cli.max_items {
            self.max_items = max_items;
        }
        if let Some(preview_width) = cli.max_preview_width {
            self.preview_width = preview_width;
        }
        if let Some(generate_thumb) = &cli.generate_thumb {
            self.generate_thumb = *generate_thumb;
        }
        if cli.sync_writes {
            self.sync_writes = true;
        }
        if cli.rebuild_db {
            self.rebuild_db_on_corrupt = true;
        }
        if cli.rebuild_on_access_failure {
            self.rebuild_on_access_failure = true;
        }
        Ok(())
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.max_items == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_items must be greater than zero",
            ));
        }
        if self.db_dir_path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "db_dir_path must not be empty",
            ));
        }
        Ok(())
    }

    pub fn from_file(path: &Path) -> io::Result<Self> {
        #[derive(Deserialize)]
        struct ConfigFile {
            db_dir_path: Option<PathBuf>,
            #[serde(flatten)]
            config: Config,
        }

        let config_str = std::fs::read_to_string(path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("failed to read config {}: {e}", path.display()),
            )
        })?;
        let parsed: ConfigFile = toml::from_str(&config_str).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse config {}: {e}", path.display()),
            )
        })?;
        let db_dir_path = match parsed.db_dir_path {
            Some(path) => path,
            None => default_db_dir_path()?,
        };
        let mut config = parsed.config;
        config.db_dir_path = expand_tilde(&db_dir_path)?;
        Ok(config)
    }

    /// Create a config without replacing an existing file, including one created
    /// concurrently by another cliprust process.
    pub fn to_file(&self, path: &Path) -> io::Result<()> {
        let config_str =
            toml::to_string(self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let (temporary_path, mut file) = loop {
            let temporary_path = parent.join(format!(
                ".cliprust-config-{}-{}.tmp",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed),
            ));
            match options.open(&temporary_path) {
                Ok(file) => break (temporary_path, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        // Publishing the fully written inode with a hard link both avoids
        // overwrites and prevents other startup processes reading partial TOML.
        let result = (|| {
            file.write_all(config_str.as_bytes())?;
            if self.sync_writes {
                file.sync_all()?;
            }
            std::fs::hard_link(&temporary_path, path)
        })();
        drop(file);
        let _ = std::fs::remove_file(temporary_path);
        result?;
        #[cfg(unix)]
        if self.sync_writes {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

pub fn default_config_path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|path| path.join("cliprust/config.toml"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not determine config directory; specify a file with --config",
            )
        })
}

pub fn default_config() -> io::Result<Config> {
    Ok(Config {
        db_dir_path: default_db_dir_path()?,
        max_dedupe_depth: default_max_dedupe_depth(),
        max_items: default_max_items(),
        preview_width: default_preview_width(),
        generate_thumb: default_generate_thumb(),
        sensitive_storage: SensitiveStorage::default(),
        sync_writes: false,
        rebuild_db_on_corrupt: default_rebuild_db_on_corrupt(),
        rebuild_on_access_failure: default_rebuild_on_access_failure(),
        panel: PanelConfig::default(),
    })
}

fn default_max_dedupe_depth() -> usize {
    100
}

fn default_max_items() -> usize {
    750
}

fn default_preview_width() -> usize {
    100
}

fn default_generate_thumb() -> ThumbMode {
    ThumbMode::None
}

fn default_rebuild_db_on_corrupt() -> bool {
    false
}

fn default_rebuild_on_access_failure() -> bool {
    false
}

fn default_db_dir_path() -> io::Result<PathBuf> {
    dirs::data_dir()
        .map(|path| path.join("cliprust"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not determine data directory; set db_dir_path in the configuration",
            )
        })
}

fn expand_tilde(path: &Path) -> io::Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(suffix) => {
            let home = dirs::home_dir().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "could not determine home directory for tilde expansion",
                )
            })?;
            Ok(home.join(suffix))
        }
        Err(_) => Ok(path.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "cliprust-config-test-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn malformed_config_does_not_silently_select_default_database() {
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "max_items = broken").unwrap();

        let err = Config::from_file(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn missing_config_preserves_not_found_error_kind() {
        let dir = TestDir::new();
        let err = Config::from_file(&dir.0.join("missing.toml")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn unreadable_config_does_not_fall_back_to_defaults() {
        let dir = TestDir::new();
        assert!(Config::from_file(&dir.0).is_err());
    }

    #[test]
    fn older_config_files_keep_defaults_for_new_fields() {
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        std::fs::write(
            &path,
            "db_dir_path = '/tmp/cliprust-legacy'\nmax_items = 17\ngenerate_thumb = 'Rofi'\n",
        )
        .unwrap();

        let config = Config::from_file(&path).unwrap();
        assert_eq!(config.db_dir_path, Path::new("/tmp/cliprust-legacy"));
        assert_eq!(config.max_items, 17);
        assert_eq!(config.generate_thumb, ThumbMode::Rofi);
        assert_eq!(config.sensitive_storage, SensitiveStorage::Redact);
        assert_eq!(config.max_dedupe_depth, default_max_dedupe_depth());
        assert_eq!(config.preview_width, default_preview_width());
        assert!(!config.sync_writes);
        assert!(!config.rebuild_db_on_corrupt);
        assert!(!config.rebuild_on_access_failure);
    }

    #[test]
    fn sync_writes_is_opt_in_and_cli_preserves_config_setting() {
        let mut config = default_config().unwrap();
        let without_flag = Cli::try_parse_from(["cliprust", "list"]).unwrap();
        config.cli_override(&without_flag).unwrap();
        assert!(!config.sync_writes);

        let with_flag = Cli::try_parse_from(["cliprust", "--sync-writes", "store"]).unwrap();
        config.cli_override(&with_flag).unwrap();
        assert!(config.sync_writes);

        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        config.to_file(&path).unwrap();
        let mut reloaded = Config::from_file(&path).unwrap();
        assert!(reloaded.sync_writes);
        reloaded.cli_override(&without_flag).unwrap();
        assert!(reloaded.sync_writes);
    }

    #[test]
    fn config_creation_never_overwrites_an_existing_file() {
        let dir = TestDir::new();
        let path = dir.0.join("nested/config.toml");
        let mut config = default_config().unwrap();
        config.max_items = 17;
        config.to_file(&path).unwrap();
        config.max_items = 23;

        let err = config.to_file(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(Config::from_file(&path).unwrap().max_items, 17);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn concurrent_config_creation_keeps_one_complete_config() {
        use std::sync::{Arc, Barrier};

        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        let barrier = Arc::new(Barrier::new(8));
        let writers: Vec<_> = (1..=8)
            .map(|max_items| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut config = default_config().unwrap();
                    config.max_items = max_items;
                    barrier.wait();
                    let result = config.to_file(&path);
                    if let Err(ref e) = result {
                        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
                    }
                    // Even losing writers can immediately read a complete file.
                    Config::from_file(&path).unwrap();
                    result.map(|()| max_items).ok()
                })
            })
            .collect();
        let winners: Vec<_> = writers
            .into_iter()
            .filter_map(|writer| writer.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(Config::from_file(&path).unwrap().max_items, winners[0]);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn new_config_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        default_config().unwrap().to_file(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn cli_can_fix_invalid_config_before_validation() {
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "db_dir_path = ''\nmax_items = 0\n").unwrap();
        let mut config = Config::from_file(&path).unwrap();
        assert!(config.validate().is_err());

        let cli = Cli::try_parse_from([
            "cliprust",
            "--max-items",
            "1",
            "--db-path",
            "overridden-database",
            "list",
        ])
        .unwrap();
        config.cli_override(&cli).unwrap();
        config.validate().unwrap();
        assert_eq!(config.max_items, 1);
        assert_eq!(config.db_dir_path, Path::new("overridden-database"));

        config.db_dir_path = PathBuf::new();
        assert!(config.validate().is_err());
    }

    #[test]
    fn cli_and_config_expand_home_directory_consistently() {
        let Some(home) = dirs::home_dir() else {
            assert!(expand_tilde(Path::new("~/cliprust-test")).is_err());
            return;
        };
        let dir = TestDir::new();
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "db_dir_path = '~/cliprust-test'\n").unwrap();
        let from_file = Config::from_file(&path).unwrap();
        assert_eq!(from_file.db_dir_path, home.join("cliprust-test"));

        let mut from_cli = default_config().unwrap();
        let cli =
            Cli::try_parse_from(["cliprust", "--db-path", "~/cliprust-test", "list"]).unwrap();
        from_cli.cli_override(&cli).unwrap();
        assert_eq!(from_cli.db_dir_path, from_file.db_dir_path);
        assert_eq!(expand_tilde(Path::new("~")).unwrap(), home);
        assert_eq!(
            expand_tilde(Path::new("~other/cliprust")).unwrap(),
            Path::new("~other/cliprust")
        );
    }

    #[cfg(unix)]
    #[test]
    fn tilde_expansion_preserves_non_utf8_path_components() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let Some(home) = dirs::home_dir() else {
            return;
        };
        let suffix = OsString::from_vec(vec![b'c', 0xff]);
        let path = Path::new("~").join(&suffix);
        assert_eq!(expand_tilde(&path).unwrap(), home.join(suffix));
    }
}
