use crate::config::Config;
use crate::config::ThumbMode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::Path;

#[derive(Serialize, Deserialize, Debug)]
pub struct ClipboardHistory {
    history: Vec<usize>,
    bytes_map: HashMap<usize, Entry>,
    index_counter: usize,
    #[serde(skip)]
    pub needs_rebuild: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
enum Preview {
    Text(String),
    Thumb(String, String),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Entry {
    file: usize,
    preview: Preview,
}

impl Entry {
    fn from_bytes(bytes: &[u8], index: usize, config: &Config) -> Result<Self, io::Error> {
        let path = config.db_dir_path.join(index.to_string());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = config.db_dir_path.join(format!("{}.tmp", index));
        if let Err(e) = std::fs::write(&tmp_path, bytes) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp_path, &path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(Entry {
            file: index,
            preview: Preview::from_bytes(bytes, index, config),
        })
    }

    fn as_bytes(&self, config: &Config) -> Result<Vec<u8>, std::io::Error> {
        let path = config.db_dir_path.join(self.file.to_string());
        std::fs::read(path)
    }

    fn remove_file(&self, config: &Config) -> Result<(), io::Error> {
        let path = config.db_dir_path.join(self.file.to_string());
        let preview = &self.preview;
        preview.remove_file(config)?;
        std::fs::remove_file(path)
    }
}

impl Preview {
    fn to_preview(&self, index: usize, config: &Config) -> String {
        let preview = match self {
            Preview::Text(preview) => text_with_limit(preview, config.preview_width),
            Preview::Thumb(preview, file) => match config.generate_thumb {
                ThumbMode::Wofi => {
                    let path = config.db_dir_path.join("thumbs").join(file);
                    format!(
                        ":img:{}:text:{}",
                        path.to_str().unwrap(),
                        text_with_limit(preview, config.preview_width)
                    )
                }
                ThumbMode::Rofi => {
                    let path = config.db_dir_path.join("thumbs").join(file);
                    format!(
                        "{}\0icon\x1f{}",
                        text_with_limit(preview, config.preview_width),
                        path.to_str().unwrap()
                    )
                }
                ThumbMode::None => text_with_limit(preview, config.preview_width),
            },
        };
        index.to_string() + "\t" + &preview
    }

    fn from_bytes(bytes: &[u8], index: usize, config: &Config) -> Self {
        let preview = bytes_to_preview(bytes, config);
        if let Some(kind) = infer::get(bytes) {
            match kind.matcher_type() {
                infer::MatcherType::Image => {
                    if let Some(file) = try_generate_thumb(bytes, index, kind.extension(), config) {
                        Preview::Thumb(preview, file)
                    } else {
                        Preview::Text(preview)
                    }
                }
                _ => Preview::Text(preview),
            }
        } else {
            Preview::Text(preview)
        }
    }

    fn remove_file(&self, config: &Config) -> Result<(), io::Error> {
        if let Preview::Thumb(_, file) = self {
            let path = config.db_dir_path.join("thumbs").join(file);
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl ClipboardHistory {
    pub fn new() -> Self {
        ClipboardHistory {
            history: Vec::new(),
            bytes_map: HashMap::new(),
            index_counter: 1,
            needs_rebuild: false,
        }
    }

    pub fn add_entry(&mut self, content: Vec<u8>, config: &Config) -> Result<(), io::Error> {
        if self.history.len() >= config.max_items {
            self.remove_oldest(config);
        }
        let dedupe_depth = std::cmp::min(self.history.len(), config.max_dedupe_depth);
        for i in (self.history.len() - dedupe_depth..self.history.len()).rev() {
            let index = self.history[i];
            if let Some(entry) = self.bytes_map.get(&index) {
                match entry.as_bytes(config) {
                    Ok(entry_bytes) => {
                        if entry_bytes == content {
                            self.history.remove(i);
                            self.history.push(index);
                            return Ok(());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.needs_rebuild = true;
                    }
                    Err(_) => {}
                }
            }
        }
        let entry = Entry::from_bytes(&content, self.index_counter, config)?;
        self.bytes_map.insert(self.index_counter, entry);
        self.history.push(self.index_counter);
        self.index_counter += 1;
        Ok(())
    }

    fn remove_oldest(&mut self, config: &Config) {
        let index = self.history[0];
        self.delete_entry(index, config);
    }

    pub fn get_entry(&mut self, index: usize, config: &Config) -> Result<Vec<u8>, ()> {
        match self.bytes_map.get(&index) {
            Some(entry) => match entry.as_bytes(config) {
                Ok(bytes) => Ok(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.needs_rebuild = true;
                    Err(())
                }
                Err(_) => Err(()),
            },
            None => Err(()),
        }
    }

    pub fn list_entries(&self, config: &Config) {
        for index in self.history.iter().rev() {
            if let Some(entry) = self.bytes_map.get(index) {
                println!("{}", entry.preview.to_preview(*index, config));
            }
        }
    }

    pub fn delete_entry(&mut self, index: usize, config: &Config) {
        if let Some(i) = self.history.iter().position(|&x| x == index) {
            let index = self.history.remove(i);
            if let Some(entry) = self.bytes_map.get(&index) {
                if entry.remove_file(config).is_err() {
                    self.needs_rebuild = true;
                }
            }
            self.bytes_map.remove(&index);
        }
    }

    pub fn last(&self, config: &Config) -> Option<String> {
        let index = self.history.last()?;
        let preview = self
            .bytes_map
            .get(index)?
            .preview
            .to_preview(*index, config);
        Some(preview)
    }

    pub fn second_last(&self, config: &Config) -> Option<String> {
        if self.history.len() < 2 {
            return None;
        }
        let index = &self.history[self.history.len() - 2];
        let preview = self
            .bytes_map
            .get(index)?
            .preview
            .to_preview(*index, config);
        Some(preview)
    }

    pub fn clear(&mut self, config: &Config) {
        let indices: Vec<usize> = self.history.clone();

        for index in indices {
            if let Some(entry) = self.bytes_map.remove(&index) {
                if entry.remove_file(config).is_err() {
                    self.needs_rebuild = true;
                }
            }
        }

        self.history.clear();
    }

    pub fn to_file(&self, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let db_path = path.join("db");
        let tmp_path = path.join("db.tmp");
        let encoded: Vec<u8> = bincode::serialize(&self)?;
        if let Some(parent) = tmp_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&tmp_path, encoded)?;
        std::fs::rename(&tmp_path, db_path)?;
        Ok(())
    }

    pub fn from_file(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let db_path = path.join("db");
        if !db_path.exists() {
            return Ok(ClipboardHistory::new());
        }
        let encoded = std::fs::read(&db_path)?;
        let mut history: ClipboardHistory = bincode::deserialize(&encoded)?;
        history.needs_rebuild = false;
        Ok(history)
    }

    pub fn rebuild_from_dir(
        path: &Path,
        config: &Config,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut history = Vec::new();
        let mut bytes_map = HashMap::new();
        let mut max_index = 0;

        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let file_path = entry.path();
            if let Some(name) = file_path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(index) = name.parse::<usize>() {
                    let metadata = std::fs::metadata(&file_path)?;
                    entries.push((index, file_path, metadata));
                    max_index = max_index.max(index);
                }
            }
        }

        entries.sort_by_key(|(_, _, metadata)| {
            metadata
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        });

        let start = entries.len().saturating_sub(config.max_items);
        for (index, file_path, _) in entries.into_iter().skip(start) {
            let bytes = std::fs::read(&file_path)?;
            let entry = Entry::from_bytes(&bytes, index, config)?;
            history.push(index);
            bytes_map.insert(index, entry);
        }

        Ok(ClipboardHistory {
            history,
            bytes_map,
            index_counter: max_index + 1,
            needs_rebuild: false,
        })
    }
}

fn try_generate_thumb(
    bytes: &[u8],
    index: usize,
    extension: &str,
    config: &Config,
) -> Option<String> {
    let file = format!("{}.{}", index, extension);
    let path = config.db_dir_path.join("thumbs").join(&file);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }

    let img = image::load_from_memory(bytes).ok()?;
    let img = img.resize(256, 256, image::imageops::FilterType::Lanczos3);
    img.save(&path).ok()?;

    Some(file)
}

fn bytes_to_preview(bytes: &[u8], _config: &Config) -> String {
    if let Some(kind) = infer::get(bytes) {
        format!("{} {}", kind.mime_type(), size_to_string(bytes.len()))
    } else {
        let preview: String = String::from_utf8_lossy(bytes).chars().take(500).collect();
        preview.trim().replace('\n', "↵ ")
    }
}

fn size_to_string(size: usize) -> String {
    if size < 1024 {
        format!("{} B", size)
    } else if size < 1024 * 1024 {
        format!("{:.1} KiB", size as f64 / 1024.0)
    } else if size < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", size as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GiB", size as f64 / 1024.0 / 1024.0 / 1024.0)
    }
}

fn text_with_limit(text: &str, limit: usize) -> String {
    if let Some((idx, _)) = text.char_indices().nth(limit) {
        text[..idx].to_string() + "..."
    } else {
        text.into()
    }
}
