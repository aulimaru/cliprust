use crate::Cli;
use clap::ValueEnum;
use dirs;
use serde::Deserialize;
use serde::Serialize;
use std::path::{Path, PathBuf};
use toml;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug, Deserialize, Serialize)]
pub enum ThumbMode {
    Wofi,
    Rofi,
    None,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default = "default_db_dir_path")]
    pub db_dir_path: PathBuf,
    #[serde(default = "default_max_dedupe_depth")]
    pub max_dedupe_depth: usize,
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    #[serde(default = "default_preview_width")]
    pub preview_width: usize,
    #[serde(default = "default_generate_thumb")]
    pub generate_thumb: ThumbMode,
    #[serde(default = "default_rebuild_db_on_corrupt")]
    pub rebuild_db_on_corrupt: bool,
    #[serde(default = "default_rebuild_on_access_failure")]
    pub rebuild_on_access_failure: bool,
}

impl Config {
    pub fn cli_override(&mut self, cli: &Cli) {
        if let Some(db_path) = &cli.db_path {
            self.db_dir_path = db_path.clone();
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
            self.generate_thumb = generate_thumb.clone();
        }
        if cli.rebuild_db {
            self.rebuild_db_on_corrupt = true;
        }
        if cli.rebuild_on_access_failure {
            self.rebuild_on_access_failure = true;
        }
    }
    pub fn from_file(path: &PathBuf) -> Self {
        match std::fs::read_to_string(path) {
            Ok(config_str) => {
                let parsed: Result<Config, _> = toml::from_str(&config_str);
                match parsed {
                    Ok(mut config) => {
                        config.db_dir_path = expand_tilde(&config.db_dir_path);
                        config
                    }
                    Err(e) => {
                        eprintln!("Warning: failed to parse config: {}. Using defaults.", e);
                        default_config()
                    }
                }
            }
            Err(e) => {
                eprintln!("Warning: failed to read config: {}. Using defaults.", e);
                default_config()
            }
        }
    }
    pub fn to_file(&self, path: &PathBuf) {
        let config_str = toml::to_string(self).expect("Failed to serialize config");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("Failed to create config directory");
        }
        std::fs::write(path, config_str).expect("Failed to write config");
    }
}

pub fn default_config_path() -> PathBuf {
    let mut path = dirs::config_dir().expect("Failed to find config directory");
    path.push("cliprust/config.toml");
    path
}

pub fn default_config() -> Config {
    Config {
        db_dir_path: default_db_dir_path(),
        max_dedupe_depth: default_max_dedupe_depth(),
        max_items: default_max_items(),
        preview_width: default_preview_width(),
        generate_thumb: default_generate_thumb(),
        rebuild_db_on_corrupt: default_rebuild_db_on_corrupt(),
        rebuild_on_access_failure: default_rebuild_on_access_failure(),
    }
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

fn default_db_dir_path() -> PathBuf {
    let mut path = dirs::data_dir().expect("Failed to find data directory");
    path.push("cliprust");
    path
}

fn expand_tilde(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(p) if p == "~" || p.starts_with("~/") => {
            let home =
                dirs::home_dir().expect("Could not determine home directory for tilde expansion");
            if p == "~" {
                home
            } else {
                home.join(&p[2..])
            }
        }
        _ => path.to_path_buf(),
    }
}
