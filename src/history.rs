use crate::config::{Config, SensitiveStorage, ThumbMode};
use crate::sensitive::{self, is_sensitive, POLICY_VERSION, REDACTED_PREVIEW};
use bincode::Options;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Serialize, Deserialize)]
pub struct ClipboardHistory {
    history: Vec<usize>,
    bytes_map: HashMap<usize, Entry>,
    index_counter: usize,
    #[serde(skip)]
    pub needs_rebuild: bool,
    // Keep the on-disk bincode layout compatible with existing databases.
    // Content is only removed after the updated metadata has been committed.
    #[serde(skip)]
    pending_deletions: Vec<Entry>,
    #[serde(skip)]
    pending_thumbnails: Vec<String>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    pending_directory_sync: bool,
    #[serde(skip)]
    pending_thumbnail_sync: bool,
}

// Debug output must not bypass preview privacy for pre-existing databases.
impl std::fmt::Debug for ClipboardHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardHistory")
            .field("history", &self.history)
            .field("entry_count", &self.bytes_map.len())
            .field("index_counter", &self.index_counter)
            .field("needs_rebuild", &self.needs_rebuild)
            .field("pending_deletions", &self.pending_deletions.len())
            .finish()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
enum Preview {
    // Keep these original variant tags readable when upgrading old databases.
    Text(String),
    Thumb(String, String),
    CheckedText(String, u32),
    CheckedThumb(String, String, u32),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Entry {
    file: usize,
    preview: Preview,
}

impl Entry {
    fn from_bytes(bytes: &[u8], index: usize, config: &Config) -> io::Result<Self> {
        let path = config.db_dir_path.join(index.to_string());
        atomic_write(&path, false, config.sync_writes, |file| {
            file.write_all(bytes)
        })?;
        Ok(Self {
            file: index,
            preview: Preview::from_bytes(bytes, index, config),
        })
    }

    fn open(&self, config: &Config, directory: Option<&File>) -> io::Result<(File, fs::Metadata)> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Reject symlinks atomically and avoid blocking on unexpected FIFOs.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match directory {
            #[cfg(unix)]
            Some(directory) => {
                use std::os::fd::{AsRawFd, FromRawFd};
                let name = format!("{}\0", self.file);
                // SAFETY: name is a live NUL-terminated decimal filename. The
                // directory handle is borrowed and the returned fd is owned here.
                let descriptor = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        name.as_ptr().cast(),
                        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                    )
                };
                if descriptor < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: openat succeeded and this is the sole owner of the fd.
                unsafe { File::from_raw_fd(descriptor) }
            }
            _ => options.open(config.db_dir_path.join(self.file.to_string()))?,
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard content is not a regular file",
            ));
        }
        Ok((file, metadata))
    }

    fn matches(
        &self,
        content: &[u8],
        config: &Config,
        buffer: &mut [u8],
        directory: Option<&File>,
    ) -> io::Result<Option<File>> {
        let (mut file, metadata) = self.open(config, directory)?;
        if metadata.len() != content.len() as u64 {
            return Ok(None);
        }
        // Check a small prefix first; use larger reads only for long common
        // prefixes so both early mismatches and complete matches stay cheap.
        let prefix_length = content.len().min(buffer.len()).min(4096);
        let (prefix, mut remaining) = content.split_at(prefix_length);
        match file.read_exact(&mut buffer[..prefix_length]) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        if &buffer[..prefix_length] != prefix {
            return Ok(None);
        }
        // Files with a shared header often differ at the end. A positional read
        // rejects those cheaply without disturbing the sequential read offset.
        #[cfg(unix)]
        if content.len() >= 64 * 1024 {
            use std::os::unix::fs::FileExt;
            let tail_length = remaining.len().min(buffer.len()).min(4096);
            let (middle, tail) = remaining.split_at(remaining.len() - tail_length);
            match file.read_exact_at(
                &mut buffer[..tail_length],
                (content.len() - tail_length) as u64,
            ) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
            if &buffer[..tail_length] != tail {
                return Ok(None);
            }
            remaining = middle;
        }
        for chunk in remaining.chunks(buffer.len()) {
            match file.read_exact(&mut buffer[..chunk.len()]) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
            if &buffer[..chunk.len()] != chunk {
                return Ok(None);
            }
        }
        // The opened regular file's length was checked above. cliprust never
        // modifies content files in place, and callers hold the database lock.
        Ok(Some(file))
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        // A missing/failed thumbnail must never prevent deleting clipboard data.
        remove_if_exists(&path.join(self.file.to_string()))?;
        if let Some(file) = self.preview.thumbnail() {
            remove_if_exists(&path.join("thumbs").join(file))?;
        }
        Ok(())
    }
}

impl Preview {
    fn text(&self) -> &str {
        match self {
            Self::Text(text)
            | Self::Thumb(text, _)
            | Self::CheckedText(text, _)
            | Self::CheckedThumb(text, _, _) => text,
        }
    }

    fn thumbnail(&self) -> Option<&str> {
        match self {
            Self::Thumb(_, file) | Self::CheckedThumb(_, file, _) => Some(file),
            Self::Text(_) | Self::CheckedText(_, _) => None,
        }
    }

    fn has_current_policy(&self) -> bool {
        match self {
            Self::CheckedText(text, version) | Self::CheckedThumb(text, _, version) => {
                match (*version, POLICY_VERSION) {
                    // Only byte-only markers changed between these policies.
                    (2, 3) => !text.ends_with(" bytes)") || !sensitive::is_length_summary(text),
                    (cached, current) => cached == current,
                }
            }
            _ => false,
        }
    }

    fn refresh_cache(&mut self) -> bool {
        if self.has_current_policy() {
            return false;
        }
        let redact = self.protected_text() == Some(REDACTED_PREVIEW);
        let cached_text = |text: &mut String| {
            if redact {
                REDACTED_PREVIEW.to_owned()
            } else {
                std::mem::take(text)
            }
        };
        *self = match self {
            Self::Text(text) | Self::CheckedText(text, _) => {
                Self::CheckedText(cached_text(text), POLICY_VERSION)
            }
            Self::Thumb(text, file) | Self::CheckedThumb(text, file, _) => {
                Self::CheckedThumb(cached_text(text), std::mem::take(file), POLICY_VERSION)
            }
        };
        true
    }

    // These values must bypass both truncation and thumbnail rendering in every picker.
    fn protected_text(&self) -> Option<&str> {
        let text = self.text();
        if sensitive::is_length_summary(text) {
            // Only text caches from policies that verified the entire marker
            // distinguish a stored summary from truncated or trimmed input.
            let verified = match self {
                Self::CheckedText(_, 2) => !text.ends_with(" bytes)"),
                Self::CheckedText(_, 3) => true,
                _ => false,
            };
            Some(if verified { text } else { REDACTED_PREVIEW })
        } else if text == REDACTED_PREVIEW
            || (!self.has_current_policy() && sensitive::is_sensitive_cache(text))
        {
            Some(REDACTED_PREVIEW)
        } else {
            None
        }
    }

    fn to_preview(&self, index: usize, config: &Config) -> String {
        let text = self.text();
        if let Some(protected) = self.protected_text() {
            return format!("{index}\t{protected}");
        }
        // Sanitize old database previews as well as newly stored ones. Control
        // bytes in text must not inject picker metadata or extra output rows.
        use std::fmt::Write;
        let mut output =
            String::with_capacity(text.len().min(config.preview_width).saturating_add(32));
        write!(output, "{index}\t").unwrap();
        match self.thumbnail() {
            Some(file) => {
                let path = config.db_dir_path.join("thumbs").join(file);
                match config.generate_thumb {
                    ThumbMode::Wofi => {
                        write!(output, ":img:{}:text:", path.display()).unwrap();
                        append_preview_text(&mut output, text, config.preview_width);
                    }
                    ThumbMode::Rofi => {
                        append_preview_text(&mut output, text, config.preview_width);
                        write!(output, "\0icon\x1f{}", path.display()).unwrap();
                    }
                    ThumbMode::None => {
                        append_preview_text(&mut output, text, config.preview_width);
                    }
                }
            }
            None => append_preview_text(&mut output, text, config.preview_width),
        }
        output
    }

    fn from_bytes(bytes: &[u8], index: usize, config: &Config) -> Self {
        let kind = infer::get(bytes);
        let preview = match kind {
            Some(kind)
                if sensitive::is_text_format(kind)
                    && sensitive::sensitive_text(bytes).is_some() =>
            {
                REDACTED_PREVIEW.to_owned()
            }
            Some(kind) => {
                let mime = kind.mime_type();
                let summary = crate::file_preview::summary(mime, bytes);
                format!(
                    "{} {}",
                    summary.as_deref().unwrap_or(mime),
                    size_to_string(bytes.len())
                )
            }
            None => {
                // At most four bytes per Unicode character are needed for the
                // 500-character cache. Avoid copying a whole large binary blob
                // through from_utf8_lossy just to construct its preview.
                let prefix = &bytes[..bytes.len().min(500 * 4)];
                let text = match std::str::from_utf8(prefix) {
                    Ok(text) => Some(text),
                    // A bounded prefix may end in the middle of a valid UTF-8
                    // character. Only discard that incomplete trailing part.
                    Err(error) if error.error_len().is_none() && prefix.len() < bytes.len() => {
                        std::str::from_utf8(&prefix[..error.valid_up_to()]).ok()
                    }
                    Err(_) => None,
                };
                match text {
                    Some(text) => {
                        // Classify the bounded source before truncation, so a
                        // password crossing the display boundary is not shown
                        // as an unrecognizable fragment.
                        if is_sensitive(text) {
                            REDACTED_PREVIEW.to_owned()
                        } else {
                            let end = text.char_indices().nth(500).map_or(text.len(), |(i, _)| i);
                            sanitize_preview(text[..end].trim())
                        }
                    }
                    None => format!("application/octet-stream {}", size_to_string(bytes.len())),
                }
            }
        };
        // Trimming or truncating ordinary input must never manufacture a marker.
        if sensitive::is_length_summary(&preview) && preview.as_bytes() != bytes {
            return Self::CheckedText(REDACTED_PREVIEW.to_owned(), POLICY_VERSION);
        }
        let thumb = match kind {
            Some(kind) if kind.matcher_type() == infer::MatcherType::Image => {
                image_thumbnail(bytes)
            }
            Some(kind) if kind.extension() == "wav" => crate::file_preview::waveform(bytes),
            _ => None,
        };
        if let Some(file) = thumb.and_then(|image| write_thumbnail(&image, index, config)) {
            return Self::CheckedThumb(preview, file, POLICY_VERSION);
        }
        Self::CheckedText(preview, POLICY_VERSION)
    }
}

impl ClipboardHistory {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
            bytes_map: HashMap::new(),
            index_counter: 1,
            needs_rebuild: false,
            pending_deletions: Vec::new(),
            pending_thumbnails: Vec::new(),
            dirty: true,
            pending_directory_sync: false,
            pending_thumbnail_sync: false,
        }
    }

    /// Upgrade cached classification without reopening the clipboard content.
    /// Callers persist a changed cache while holding the database lock.
    pub fn refresh_preview_cache(&mut self) -> bool {
        let mut changed = false;
        for entry in self.bytes_map.values_mut() {
            changed |= entry.preview.refresh_cache();
        }
        self.dirty |= changed;
        changed
    }

    pub fn add_entry(&mut self, content: &[u8], config: &Config) -> io::Result<()> {
        if config.max_items == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_items must be greater than zero",
            ));
        }
        let summary = match config.sensitive_storage {
            SensitiveStorage::LengthOnly => sensitive::sensitive_text(content).map(|text| {
                sensitive::length_summary(text.len() as u64, Some(text.chars().count() as u64))
            }),
            SensitiveStorage::Redact => None,
        };
        let content = summary.as_ref().map_or(content, |text| text.as_bytes());
        let dedupe_depth = self.history.len().min(config.max_dedupe_depth);
        // Reuse one bounded buffer for all candidates, sized for short text too.
        let mut buffer = vec![
            0;
            if dedupe_depth == 0 {
                0
            } else {
                content.len().clamp(1, 256 * 1024)
            }
        ];
        // Resolve the database path once for a whole dedupe scan.
        let directory = if dedupe_depth > 0 {
            Some(File::open(&config.db_dir_path)?)
        } else {
            None
        };
        for i in (self.history.len() - dedupe_depth..self.history.len()).rev() {
            let index = self.history[i];
            if let Some(entry) = self.bytes_map.get_mut(&index) {
                match entry.matches(content, config, &mut buffer, directory.as_ref()) {
                    Ok(Some(file)) => {
                        // A cache upgrade can conservatively hide an old literal
                        // marker. A byte-exact dedupe match now verifies it.
                        if content.starts_with(REDACTED_PREVIEW.as_bytes())
                            && entry.preview.protected_text() == Some(REDACTED_PREVIEW)
                        {
                            if let Some(marker) = std::str::from_utf8(content)
                                .ok()
                                .filter(|text| sensitive::is_length_summary(text))
                            {
                                if entry.preview.thumbnail().is_some() {
                                    // Keep a legacy thumbnail attached to its
                                    // protected entry until deletion or rebuild.
                                    continue;
                                }
                                entry.preview = Preview::CheckedText(marker.into(), POLICY_VERSION);
                                self.dirty = true;
                            }
                        }
                        let promoted = i + 1 != self.history.len();
                        if promoted {
                            // Only a promotion changes recovery order. Reuse the
                            // comparison handle instead of reopening the file.
                            file.set_times(FileTimes::new().set_modified(SystemTime::now()))?;
                        }
                        // Explicit synchronization also covers a repeated entry
                        // that may have been stored earlier without fsync.
                        if config.sync_writes {
                            file.sync_all()?;
                        }
                        if promoted {
                            self.history.remove(i);
                            self.history.push(index);
                        }
                        self.dirty |= promoted || config.sync_writes;
                        self.enforce_limit(config.max_items);
                        return Ok(());
                    }
                    Ok(None) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => self.needs_rebuild = true,
                    Err(e) => return Err(e),
                }
            }
        }

        // An interrupted previous store can leave an unindexed content file.
        // Reserve a fresh index; never overwrite a recoverable orphan.
        let mut index = self.index_counter;
        loop {
            let next = index
                .checked_add(1)
                .ok_or_else(|| io::Error::other("clipboard entry index exhausted"))?;
            match fs::symlink_metadata(config.db_dir_path.join(index.to_string())) {
                Ok(_) => {
                    index = next;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            match Entry::from_bytes(content, index, config) {
                Ok(entry) => {
                    self.bytes_map.insert(index, entry);
                    self.history.push(index);
                    self.index_counter = next;
                    self.dirty = true;
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => index = next,
                Err(e) => return Err(e),
            }
        }
        // Do not evict before dedupe or before the new content was saved.
        self.enforce_limit(config.max_items);
        Ok(())
    }

    fn enforce_limit(&mut self, limit: usize) {
        let excess = self.history.len().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        self.dirty = true;
        let removed: Vec<_> = self.history.drain(..excess).collect();
        for index in removed {
            if let Some(entry) = self.bytes_map.remove(&index) {
                self.pending_deletions.push(entry);
            }
        }
    }

    pub fn open_entry(&mut self, index: usize, config: &Config) -> io::Result<File> {
        let entry = self.bytes_map.get(&index).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("entry {index} not found"))
        })?;
        match entry.open(config, None) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.needs_rebuild = true;
                Err(e)
            }
            result => result.map(|(file, _)| file),
        }
    }

    /// Build panel rows from indexed metadata alone. Legacy previews may still
    /// need classification, even when the backing file is missing.
    pub fn panel_rows(&self, config: &Config) -> Vec<crate::panel::Row> {
        self.history
            .iter()
            .rev()
            .map(|&id| {
                let preview = &self.bytes_map[&id].preview;
                let protected = preview.protected_text();
                let mut display = String::new();
                let privacy = if let Some(label) = protected {
                    display.push_str(label);
                    Some(if label == REDACTED_PREVIEW {
                        "redacted"
                    } else {
                        "length-only"
                    })
                } else {
                    append_preview_text(&mut display, preview.text(), config.preview_width);
                    None
                };
                let has_thumbnail = privacy.is_none()
                    && config.panel.show_images
                    && preview
                        .thumbnail()
                        .is_some_and(|name| name == format!("{id}.png"));
                let metadata = fs::symlink_metadata(config.db_dir_path.join(id.to_string()))
                    .ok()
                    .filter(fs::Metadata::is_file);
                crate::panel::Row::new(id, display, privacy, has_thumbnail, metadata)
            })
            .collect()
    }

    pub fn list_entries(&self, config: &Config, output: &mut impl Write) -> io::Result<()> {
        for index in self.history.iter().rev() {
            if let Some(entry) = self.bytes_map.get(index) {
                writeln!(output, "{}", entry.preview.to_preview(*index, config))?;
            }
        }
        Ok(())
    }

    pub fn delete_entry(&mut self, index: usize, config: &Config) -> io::Result<()> {
        if index == 0 {
            return Ok(());
        }
        let thumbnails = numbered_thumbnails(&config.db_dir_path)?;
        if let Some(i) = self.history.iter().position(|&x| x == index) {
            self.history.remove(i);
            self.dirty = true;
        }
        // Retry file cleanup even if an earlier process committed metadata but
        // could not unlink the content. The index remains confined to this DB.
        self.pending_deletions
            .push(self.bytes_map.remove(&index).unwrap_or(Entry {
                file: index,
                preview: Preview::Text(String::new()),
            }));
        self.pending_thumbnails.extend(
            thumbnails
                .into_iter()
                .filter_map(|(file_index, file)| (file_index == index).then_some(file)),
        );
        Ok(())
    }

    pub fn expire(
        &mut self,
        older_than: Duration,
        now: SystemTime,
        config: &Config,
    ) -> io::Result<()> {
        let mut expired = Vec::new();
        for &index in &self.history {
            let metadata = fs::symlink_metadata(config.db_dir_path.join(index.to_string()))
                .map_err(|e| {
                    io::Error::new(e.kind(), format!("cannot inspect entry {index}: {e}"))
                })?;
            if !metadata.is_file() {
                return Err(invalid_data(format!("entry {index} is not a regular file")));
            }
            if now
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age > older_than)
            {
                expired.push(index);
            }
        }
        if !expired.is_empty() {
            if expired
                .iter()
                .any(|index| self.bytes_map[index].preview.thumbnail().is_some())
            {
                // Cleanup uses paths relative to thumbs. Check the directory
                // before committing so cleanup cannot follow an existing symlink.
                match fs::symlink_metadata(config.db_dir_path.join("thumbs")) {
                    Ok(metadata) if !metadata.is_dir() => {
                        return Err(invalid_data("thumbs is not a directory"));
                    }
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
            for index in expired {
                self.pending_deletions
                    .push(self.bytes_map.remove(&index).unwrap());
            }
            self.history
                .retain(|index| self.bytes_map.contains_key(index));
            self.dirty = true;
        }
        Ok(())
    }

    pub fn purge_sensitive(&mut self, config: &Config, dry_run: bool) -> io::Result<Vec<usize>> {
        #[cfg(unix)]
        let directory = Some(File::open(&config.db_dir_path)?);
        #[cfg(not(unix))]
        let directory = None;
        let mut ids = Vec::new();
        let mut bytes = Vec::new();
        for &index in &self.history {
            let (mut file, metadata) = self.bytes_map[&index].open(config, directory.as_ref())?;
            bytes.clear();
            if metadata.len() > sensitive::SNIFF_BYTES as u64 {
                bytes.resize(sensitive::SNIFF_BYTES, 0);
                file.read_exact(&mut bytes)?;
                if !sensitive::may_be_text(&bytes) {
                    continue;
                }
            }
            file.read_to_end(&mut bytes)?;
            if sensitive::sensitive_text(&bytes).is_some() {
                ids.push(index);
            }
        }
        if dry_run || ids.is_empty() {
            return Ok(ids);
        }

        // Finish all fallible discovery before changing the index. Legacy
        // thumbnails may have extensions absent from today's preview metadata.
        let thumbnails = numbered_thumbnails(&config.db_dir_path)?;
        let matches: HashSet<_> = ids.iter().copied().collect();
        self.pending_thumbnails.extend(
            thumbnails
                .into_iter()
                .filter_map(|(id, name)| matches.contains(&id).then_some(name)),
        );
        self.history.retain(|id| !matches.contains(id));
        for id in &ids {
            self.pending_deletions
                .push(self.bytes_map.remove(id).unwrap());
        }
        self.dirty = true;
        self.save(config)?;
        Ok(ids)
    }

    pub fn last(&self, config: &Config) -> Option<String> {
        let index = self.history.last()?;
        Some(
            self.bytes_map
                .get(index)?
                .preview
                .to_preview(*index, config),
        )
    }

    pub fn second_last(&self, config: &Config) -> Option<String> {
        let index = self.history.get(self.history.len().checked_sub(2)?)?;
        Some(
            self.bytes_map
                .get(index)?
                .preview
                .to_preview(*index, config),
        )
    }

    pub fn clear(&mut self, config: &Config) -> io::Result<()> {
        let mut orphaned = Vec::new();
        for entry in fs::read_dir(&config.db_dir_path)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(index) = entry.file_name().to_str().and_then(content_index) {
                if !self.bytes_map.contains_key(&index) {
                    orphaned.push(Entry {
                        file: index,
                        preview: Preview::Text(String::new()),
                    });
                }
            }
        }
        let thumbnails = numbered_thumbnails(&config.db_dir_path)?;
        self.pending_deletions.extend(orphaned);
        self.pending_thumbnails
            .extend(thumbnails.into_iter().map(|(_, file)| file));
        self.pending_deletions
            .extend(self.bytes_map.drain().map(|(_, entry)| entry));
        self.dirty |= !self.history.is_empty();
        self.history.clear();
        Ok(())
    }

    pub fn save(&mut self, config: &Config) -> io::Result<()> {
        let path = &config.db_dir_path;
        if self.dirty {
            let encoded = bincode::serialize(self).map_err(invalid_data)?;
            atomic_write(&path.join("db"), true, config.sync_writes, |file| {
                file.write_all(&encoded)
            })?;
            self.dirty = false;
        }

        let mut failure = None;
        let removed_content = !self.pending_deletions.is_empty();
        let removed_thumbnails = !self.pending_thumbnails.is_empty()
            || self
                .pending_deletions
                .iter()
                .any(|entry| entry.preview.thumbnail().is_some());
        if config.sync_writes {
            self.pending_directory_sync |= removed_content;
            self.pending_thumbnail_sync |= removed_thumbnails;
        }
        self.pending_deletions
            .retain(|entry| match entry.remove_file(path) {
                Ok(()) => false,
                Err(e) => {
                    failure = Some(e);
                    true
                }
            });
        self.pending_thumbnails.retain(|file| {
            match remove_if_exists(&path.join("thumbs").join(file)) {
                Ok(()) => false,
                Err(e) => {
                    failure = Some(e);
                    true
                }
            }
        });
        if self.pending_directory_sync && config.sync_writes {
            sync_directory(path)?;
            self.pending_directory_sync = false;
        }
        if self.pending_thumbnail_sync && config.sync_writes {
            match sync_directory(&path.join("thumbs")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
            self.pending_thumbnail_sync = false;
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn from_file(path: &Path) -> io::Result<Self> {
        let encoded = fs::read(path.join("db"))?;
        // Match the original bincode encoding, but reject trailing garbage and
        // bound deserialization by the actual file size.
        let history: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(encoded.len() as u64)
            .reject_trailing_bytes()
            .deserialize(&encoded)
            .map_err(invalid_data)?;
        history.validate()?;
        Ok(history)
    }

    fn validate(&self) -> io::Result<()> {
        if self.history.len() != self.bytes_map.len() || self.index_counter == 0 {
            return Err(invalid_data("inconsistent clipboard database"));
        }
        // Numeric indices need only a uniqueness check. Sorting a compact copy
        // avoids a second hash table and repeated hashing on every CLI startup;
        // chronological histories are also already mostly sorted.
        let mut indices = self.history.clone();
        indices.sort_unstable();
        if indices.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid_data("invalid clipboard entry index"));
        }
        for &index in &self.history {
            let Some(entry) = self.bytes_map.get(&index) else {
                return Err(invalid_data("missing clipboard metadata"));
            };
            if index == 0 || index >= self.index_counter || entry.file != index {
                return Err(invalid_data("invalid clipboard entry index"));
            }
            if let Some(file) = entry.preview.thumbnail() {
                let mut components = Path::new(file).components();
                if !matches!(components.next(), Some(Component::Normal(_)))
                    || components.next().is_some()
                    || Path::new(file)
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .and_then(content_index)
                        != Some(index)
                    || Path::new(file).extension().is_none()
                {
                    return Err(invalid_data("invalid thumbnail filename"));
                }
            }
        }
        Ok(())
    }

    pub fn rebuild_from_dir(path: &Path, config: &Config) -> io::Result<Self> {
        let mut result = Self::new();
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            // Ignore temporary files, extensions, directories and symlinks.
            // Only files named exactly like indices created by store qualify.
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(index) = name.to_str().and_then(content_index) else {
                continue;
            };
            let modified = entry.metadata()?.modified()?;
            result.index_counter = result.index_counter.max(
                index
                    .checked_add(1)
                    .ok_or_else(|| invalid_data("clipboard entry index exhausted"))?,
            );
            entries.push((modified, index, entry.path()));
        }
        entries.sort_by_key(|(modified, index, _)| (*modified, *index));
        let excess = entries.len().saturating_sub(config.max_items);
        for (position, (_, index, file_path)) in entries.into_iter().enumerate() {
            if position < excess {
                result.pending_deletions.push(Entry {
                    file: index,
                    preview: Preview::Text(String::new()),
                });
                continue;
            }
            let bytes = fs::read(file_path)?;
            // Reconstruct metadata only. Rewriting content would reset mtimes,
            // change recovery order and double the I/O during rebuild.
            let entry = Entry {
                file: index,
                preview: Preview::from_bytes(&bytes, index, config),
            };
            result.history.push(index);
            result.bytes_map.insert(index, entry);
        }
        let referenced: HashSet<_> = result
            .bytes_map
            .values()
            .filter_map(|entry| entry.preview.thumbnail())
            .collect();
        result.pending_thumbnails = numbered_thumbnails(path)?
            .into_iter()
            .filter_map(|(_, file)| (!referenced.contains(file.as_str())).then_some(file))
            .collect();
        Ok(result)
    }
}

fn content_index(name: &str) -> Option<usize> {
    let index: usize = name.parse().ok()?;
    (index > 0 && index.to_string() == name).then_some(index)
}

fn numbered_thumbnails(path: &Path) -> io::Result<Vec<(usize, String)>> {
    let directory = path.join("thumbs");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(invalid_data("thumbnail path is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    let mut files = Vec::new();
    for thumbnail in fs::read_dir(directory)? {
        let thumbnail = thumbnail?;
        if !thumbnail.file_type()?.is_file() {
            continue;
        }
        let filename = thumbnail.file_name();
        let Some(filename) = filename.to_str() else {
            continue;
        };
        if let Some(index) = Path::new(filename)
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(content_index)
        {
            if Path::new(filename).extension().is_some() {
                files.push((index, filename.to_owned()));
            }
        }
    }
    Ok(files)
}

fn image_thumbnail(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    Some(image.thumbnail(256, 256))
}

fn write_thumbnail(image: &image::DynamicImage, index: usize, config: &Config) -> Option<String> {
    // Always encode as PNG: not every recognized input format has an encoder.
    let file = format!("{index}.png");
    let directory = config.db_dir_path.join("thumbs");
    create_private_dir(&directory).ok()?;
    atomic_write(&directory.join(&file), true, config.sync_writes, |output| {
        image
            .write_to(output, image::ImageFormat::Png)
            .map_err(io::Error::other)
    })
    .ok()?;
    Some(file)
}

const PAUSE_MARKER: &str = ".cliprust.paused";

pub fn is_paused(directory: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(directory.join(PAUSE_MARKER)) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid_data("pause marker is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("failed to check pause marker: {error}"),
        )),
    }
}

/// Called with the database writer lock held.
pub fn set_paused(config: &Config, paused: bool) -> io::Result<()> {
    let directory = &config.db_dir_path;
    if is_paused(directory)? == paused {
        return Ok(());
    }
    let marker = directory.join(PAUSE_MARKER);
    if paused {
        atomic_write(&marker, false, config.sync_writes, |_| Ok(()))
    } else {
        fs::remove_file(marker)?;
        if config.sync_writes {
            sync_directory(directory)?;
        }
        Ok(())
    }
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn atomic_write(
    path: &Path,
    replace: bool,
    sync_writes: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    create_private_dir(parent)?;
    let (temporary, mut file) = loop {
        let temporary = parent.join(format!(
            ".cliprust-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result: io::Result<()> = (|| {
        write(&mut file)?;
        if sync_writes {
            file.sync_all()?;
        }
        if replace {
            fs::rename(&temporary, path)?;
        } else {
            // Unlike rename, linking fails if the destination already exists.
            fs::hard_link(&temporary, path)?;
        }
        Ok(())
    })();
    drop(file);
    let cleanup = remove_if_exists(&temporary);
    result?;
    cleanup?;
    if sync_writes {
        sync_directory(parent)?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("failed to remove {}: {e}", path.display()),
        )),
        Ok(()) => Ok(()),
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn sanitize_preview(text: &str) -> String {
    let mut result = String::new();
    append_preview_text(&mut result, text, usize::MAX);
    result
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

// Sanitize and truncate directly into the final row, without allocating or
// scanning the invisible suffix. Newlines expand to two preview characters.
fn append_preview_text(output: &mut String, text: &str, mut remaining: usize) {
    output.reserve(text.len().min(remaining).saturating_add(3));
    for character in text.chars() {
        if remaining == 0 {
            output.push_str("...");
            return;
        }
        match character {
            '\n' => {
                output.push('↵');
                remaining -= 1;
                if remaining == 0 {
                    output.push_str("...");
                    return;
                }
                output.push(' ');
            }
            '\t' | '\r' => output.push(' '),
            c if c.is_control() => output.push('�'),
            c => output.push(c),
        }
        remaining -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TestHistory {
        directory: PathBuf,
        config: Config,
    }

    impl TestHistory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = loop {
                let path = std::env::temp_dir().join(format!(
                    "cliprust-history-tests-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => break path,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("could not create test directory: {e}"),
                }
            };
            let mut config = crate::config::default_config().unwrap();
            config.db_dir_path = directory.join("history");
            create_private_dir(&config.db_dir_path).unwrap();
            Self { directory, config }
        }
    }

    impl Drop for TestHistory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn png() -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(600, 200)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn length_only_stores_dedupes_and_recovers_only_the_full_payload_counts() {
        let mut test = TestHistory::new();
        test.config.sensitive_storage = SensitiveStorage::LengthOnly;
        test.config.preview_width = 0;
        let path = &test.config.db_dir_path;
        let value = "synthetic-only-one";
        let source = format!("  {}🙂e\u{301}\npassword={value}\t\n", "文".repeat(3000));
        let summary = format!(
            "[sensitive content] ({} bytes, {} characters)",
            source.len(),
            source.chars().count()
        );
        let mut history = ClipboardHistory::new();
        history.add_entry(source.as_bytes(), &test.config).unwrap();
        history
            .add_entry(
                source.replace(value, "synthetic-only-two").as_bytes(),
                &test.config,
            )
            .unwrap();
        history.save(&test.config).unwrap();
        assert_eq!(history.history, [1]);
        assert_eq!(fs::read(path.join("1")).unwrap(), summary.as_bytes());
        let files: HashSet<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["1", "db"].map(std::ffi::OsString::from).into());
        let metadata = fs::read(path.join("db")).unwrap();
        for fragment in ["synthetic-only", "password=", "文"] {
            assert!(!metadata
                .windows(fragment.len())
                .any(|part| part == fragment.as_bytes()));
        }
        for mut recovered in [
            ClipboardHistory::from_file(path).unwrap(),
            ClipboardHistory::rebuild_from_dir(path, &test.config).unwrap(),
        ] {
            assert_eq!(recovered.bytes_map[&1].preview.text(), summary);
            let row = toml::Value::try_from(&recovered.panel_rows(&test.config)[0]).unwrap();
            assert_eq!(row["preview"].as_str(), Some(summary.as_str()));
            assert_eq!(row["privacy"].as_str(), Some("length-only"));
            assert_eq!(row["has_thumbnail"].as_bool(), Some(false));
            let mut rows = Vec::new();
            recovered.list_entries(&test.config, &mut rows).unwrap();
            assert_eq!(rows, format!("1\t{summary}\n").as_bytes());
            let mut decoded = String::new();
            recovered
                .open_entry(1, &test.config)
                .unwrap()
                .read_to_string(&mut decoded)
                .unwrap();
            assert_eq!(decoded, summary);
        }
    }

    #[test]
    fn length_markers_require_an_exact_content_match() {
        let mut test = TestHistory::new();
        test.config.preview_width = 0;
        let marker = "[sensitive content] (17 bytes)";
        let both = "[sensitive content] (17 bytes, 10 characters)";
        assert_eq!(
            Preview::CheckedText(both.into(), 2).protected_text(),
            Some(both)
        );
        for label in [marker, both] {
            assert_eq!(
                Preview::CheckedText(label.into(), 3).protected_text(),
                Some(label)
            );
            for mut preview in [
                Preview::Text(label.into()),
                Preview::Thumb(label.into(), "1.png".into()),
                Preview::CheckedText(label.into(), 0),
                Preview::CheckedText(label.into(), 1),
                Preview::CheckedText(label.into(), 4),
                Preview::CheckedThumb(label.into(), "1.png".into(), 2),
                Preview::CheckedThumb(label.into(), "1.png".into(), 3),
            ] {
                assert_eq!(preview.protected_text(), Some(REDACTED_PREVIEW));
                preview.refresh_cache();
                assert_eq!(preview.protected_text(), Some(REDACTED_PREVIEW));
            }
        }
        let mut history = ClipboardHistory::new();
        for original in [format!("{marker}\n"), marker.to_owned()] {
            history
                .add_entry(original.as_bytes(), &test.config)
                .unwrap();
        }
        assert_eq!(history.bytes_map[&1].preview.text(), REDACTED_PREVIEW);
        // Policy 2 cached identical text for both of these entries.
        for entry in history.bytes_map.values_mut() {
            entry.preview = Preview::CheckedText(marker.into(), 2);
        }
        for row in history.panel_rows(&test.config) {
            let row = toml::Value::try_from(&row).unwrap();
            assert_eq!(row["privacy"].as_str(), Some("redacted"));
        }
        history.refresh_preview_cache();
        history.add_entry(marker.as_bytes(), &test.config).unwrap();
        let rows = history.panel_rows(&test.config);
        let exact = toml::Value::try_from(&rows[0]).unwrap();
        assert_eq!(exact["privacy"].as_str(), Some("length-only"));
        assert_eq!(exact["preview"].as_str(), Some(marker));
        assert_eq!(exact["bytes"].as_integer(), Some(marker.len() as i64));
        assert_eq!(
            history.second_last(&test.config).unwrap(),
            format!("1\t{REDACTED_PREVIEW}")
        );
    }

    #[test]
    fn purge_plans_from_complete_indexed_text_and_cleans_legacy_thumbnails() {
        let mut test = TestHistory::new();
        test.config.sync_writes = true;
        let path = &test.config.db_dir_path;
        let mut history = ClipboardHistory::new();
        let retained = format!(
            "{}\nhttps://example.invalid/?sig=demo",
            "note ".repeat(2000)
        );
        history
            .add_entry(retained.as_bytes(), &test.config)
            .unwrap();
        test.config.sensitive_storage = SensitiveStorage::LengthOnly;
        history.add_entry(b"ASIA", &test.config).unwrap();
        // A stale preview is insufficient evidence to delete the original.
        history.bytes_map.get_mut(&2).unwrap().preview = Preview::Text(REDACTED_PREVIEW.to_owned());
        let mut unknown_binary = b"password=demo".to_vec();
        unknown_binary.resize(9000, b' ');
        unknown_binary.push(0xff);
        history.add_entry(&unknown_binary, &test.config).unwrap();
        let mut image = png();
        image.extend_from_slice(b"password=demo");
        history.add_entry(&image, &test.config).unwrap();
        assert_eq!(fs::read(path.join("3")).unwrap(), unknown_binary);
        assert_eq!(fs::read(path.join("4")).unwrap(), image);
        let thumbs = path.join("thumbs");
        fs::write(thumbs.join("1.jpg"), b"legacy thumbnail").unwrap();
        fs::write(thumbs.join("1.webp"), b"unreferenced thumbnail").unwrap();
        history.bytes_map.get_mut(&1).unwrap().preview =
            Preview::Thumb("old preview".into(), "1.jpg".into());
        history
            .add_entry(retained.as_bytes(), &test.config)
            .unwrap();
        history.save(&test.config).unwrap();
        let before = fs::read(path.join("db")).unwrap();
        fs::write(path.join("99"), b"password=unindexed").unwrap();
        assert_eq!(history.purge_sensitive(&test.config, true).unwrap(), [1]);
        assert_eq!(fs::read(path.join("db")).unwrap(), before);
        assert_eq!(fs::read(path.join("1")).unwrap(), retained.as_bytes());
        fs::rename(path.join("5"), path.join("missing")).unwrap();
        assert!(history.purge_sensitive(&test.config, false).is_err());
        assert_eq!(fs::read(path.join("db")).unwrap(), before);
        assert!(path.join("1").exists());
        fs::rename(path.join("missing"), path.join("5")).unwrap();

        assert_eq!(history.purge_sensitive(&test.config, false).unwrap(), [1]);
        assert_eq!(
            ClipboardHistory::from_file(path).unwrap().history,
            [2, 3, 4, 5]
        );
        for removed in [path.join("1"), thumbs.join("1.jpg"), thumbs.join("1.webp")] {
            assert!(!removed.exists());
        }
        assert!(thumbs.join("4.png").exists());
        assert!(path.join("99").exists());
        assert!(history
            .purge_sensitive(&test.config, false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn failed_metadata_write_does_not_delete_previous_content() {
        let mut test = TestHistory::new();
        test.config.max_items = 1;
        let path = &test.config.db_dir_path;
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        history.save(&test.config).unwrap();
        let original_db = fs::read(path.join("db")).unwrap();
        history.add_entry(b"second", &test.config).unwrap();
        assert_eq!(fs::read(path.join("1")).unwrap(), b"first");

        // A directory at the metadata destination deterministically makes the
        // atomic replacement fail, independent of the account running tests.
        fs::rename(path.join("db"), path.join("original-db")).unwrap();
        fs::create_dir(path.join("db")).unwrap();
        assert!(history.save(&test.config).is_err());
        assert_eq!(fs::read(path.join("1")).unwrap(), b"first");
        assert_eq!(fs::read(path.join("original-db")).unwrap(), original_db);
        fs::remove_dir(path.join("db")).unwrap();
        history.save(&test.config).unwrap();
        assert!(!path.join("1").exists());
        assert_eq!(fs::read(path.join("2")).unwrap(), b"second");
    }

    #[test]
    fn interrupted_content_is_not_overwritten_by_the_next_store() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        history.save(&test.config).unwrap();
        fs::write(test.config.db_dir_path.join("2"), b"recoverable orphan").unwrap();
        history.add_entry(b"third", &test.config).unwrap();
        assert_eq!(history.history, [1, 3]);
        assert_eq!(
            fs::read(test.config.db_dir_path.join("2")).unwrap(),
            b"recoverable orphan"
        );
        assert_eq!(
            fs::read(test.config.db_dir_path.join("3")).unwrap(),
            b"third"
        );
    }

    #[test]
    fn index_exhaustion_does_not_evict_existing_entries() {
        let mut test = TestHistory::new();
        test.config.max_items = 1;
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        history.index_counter = usize::MAX;
        assert!(history.add_entry(b"second", &test.config).is_err());
        assert_eq!(history.history, [1]);
        assert_eq!(
            fs::read(test.config.db_dir_path.join("1")).unwrap(),
            b"first"
        );
    }

    #[test]
    fn duplicate_promotions_survive_rebuilding() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        for bytes in [b"first".as_slice(), b"second"] {
            history.add_entry(bytes, &test.config).unwrap();
        }
        for index in [1, 2] {
            File::open(test.config.db_dir_path.join(index.to_string()))
                .unwrap()
                .set_times(
                    FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(index)),
                )
                .unwrap();
        }
        history.add_entry(b"first", &test.config).unwrap();
        history.save(&test.config).unwrap();
        let rebuilt =
            ClipboardHistory::rebuild_from_dir(&test.config.db_dir_path, &test.config).unwrap();
        assert_eq!(rebuilt.history, [2, 1]);
    }

    #[test]
    fn newest_duplicate_only_commits_when_synchronization_is_requested() {
        for sync_writes in [false, true] {
            let mut test = TestHistory::new();
            test.config.sync_writes = sync_writes;
            let mut history = ClipboardHistory::new();
            history.add_entry(b"already newest", &test.config).unwrap();
            history.save(&test.config).unwrap();
            let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(123);
            for name in ["1", "db"] {
                File::open(test.config.db_dir_path.join(name))
                    .unwrap()
                    .set_times(FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            let mut reloaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
            reloaded.add_entry(b"already newest", &test.config).unwrap();
            reloaded.save(&test.config).unwrap();
            for name in ["1", "db"] {
                let actual = fs::metadata(test.config.db_dir_path.join(name))
                    .unwrap()
                    .modified()
                    .unwrap();
                if name == "db" && sync_writes {
                    assert_ne!(actual, modified);
                } else {
                    assert_eq!(actual, modified);
                }
            }
            assert_eq!(reloaded.history, [1]);
        }
    }

    #[test]
    fn synchronous_writes_preserve_promotions_and_deletions() {
        let mut test = TestHistory::new();
        test.config.sync_writes = true;
        let mut history = ClipboardHistory::new();
        for content in [b"first".as_slice(), b"second", b"first"] {
            history.add_entry(content, &test.config).unwrap();
            history.save(&test.config).unwrap();
        }
        let mut loaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        assert_eq!(loaded.history, [2, 1]);
        loaded.clear(&test.config).unwrap();
        loaded.save(&test.config).unwrap();
        assert!(!test.config.db_dir_path.join("1").exists());
        assert!(!test.config.db_dir_path.join("2").exists());
        assert!(ClipboardHistory::from_file(&test.config.db_dir_path)
            .unwrap()
            .history
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn opening_clipboard_content_does_not_follow_symlinks() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        let content_path = test.config.db_dir_path.join("1");
        fs::remove_file(&content_path).unwrap();
        let outside = test.directory.join("outside");
        fs::write(&outside, b"must not be read").unwrap();
        std::os::unix::fs::symlink(&outside, &content_path).unwrap();
        assert!(history.open_entry(1, &test.config).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"must not be read");
    }

    #[test]
    fn chunked_comparison_checks_sizes_and_late_differences() {
        let test = TestHistory::new();
        let content = vec![0x85; 100_000];
        let mut history = ClipboardHistory::new();
        history.add_entry(&content, &test.config).unwrap();
        let entry = &history.bytes_map[&1];
        let mut buffer = vec![0; 64 * 1024];
        assert!(entry
            .matches(&content, &test.config, &mut buffer, None)
            .unwrap()
            .is_some());
        assert!(entry
            .matches(
                &content[..content.len() - 1],
                &test.config,
                &mut buffer,
                None
            )
            .unwrap()
            .is_none());
        let mut different = content.clone();
        *different.last_mut().unwrap() = 0x86;
        assert!(entry
            .matches(&different, &test.config, &mut buffer, None)
            .unwrap()
            .is_none());
        different[0] = 0x87;
        assert!(entry
            .matches(&different, &test.config, &mut buffer, None)
            .unwrap()
            .is_none());
        for position in [
            0,
            4095,
            4096,
            32768,
            65535,
            content.len() - 4097,
            content.len() - 4096,
            content.len() - 1,
        ] {
            let mut changed = content.clone();
            changed[position] ^= 1;
            assert!(
                entry
                    .matches(&changed, &test.config, &mut buffer, None)
                    .unwrap()
                    .is_none(),
                "missed difference at {position}"
            );
        }
        history.add_entry(&different, &test.config).unwrap();
        assert_eq!(history.history, [1, 2]);
    }

    #[test]
    fn dedupe_respects_the_configured_search_depth() {
        let mut test = TestHistory::new();
        test.config.max_dedupe_depth = 1;
        let mut history = ClipboardHistory::new();
        for bytes in [b"first".as_slice(), b"second", b"first"] {
            history.add_entry(bytes, &test.config).unwrap();
        }
        assert_eq!(history.history, [1, 2, 3]);
        history.add_entry(b"first", &test.config).unwrap();
        assert_eq!(history.history, [1, 2, 3]);
        test.config.max_dedupe_depth = 0;
        history.add_entry(b"first", &test.config).unwrap();
        assert_eq!(history.history, [1, 2, 3, 4]);
    }

    #[test]
    fn original_bincode_layout_remains_compatible() {
        #[derive(Serialize)]
        enum LegacyPreview {
            Text(String),
            Thumb(String, String),
        }
        #[derive(Serialize)]
        struct LegacyEntry {
            file: usize,
            preview: LegacyPreview,
        }
        let test = TestHistory::new();
        let entries = HashMap::from([
            (
                1usize,
                LegacyEntry {
                    file: 1,
                    preview: LegacyPreview::Text("legacy".into()),
                },
            ),
            (
                2,
                LegacyEntry {
                    file: 2,
                    preview: LegacyPreview::Thumb("image/png 100 B".into(), "2.png".into()),
                },
            ),
        ]);
        // Original layout and variant tags, independent of the current enum.
        let legacy = bincode::serialize(&(vec![1usize, 2], entries, 3usize)).unwrap();
        fs::write(test.config.db_dir_path.join("db"), &legacy).unwrap();
        let mut loaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        assert_eq!(loaded.history, [1, 2]);
        assert!(matches!(loaded.bytes_map[&1].preview, Preview::Text(_)));
        assert!(matches!(loaded.bytes_map[&2].preview, Preview::Thumb(_, _)));
        loaded.save(&test.config).unwrap();
        assert_eq!(
            fs::read(test.config.db_dir_path.join("db")).unwrap(),
            legacy
        );
        // No content files exist: migration only inspects the cached metadata.
        assert!(loaded.refresh_preview_cache());
        assert!(loaded
            .bytes_map
            .values()
            .all(|entry| entry.preview.has_current_policy()));
        assert!(!loaded.refresh_preview_cache());
    }

    #[test]
    fn preview_cache_migration_redacts_metadata_once_and_preserves_content() {
        let mut test = TestHistory::new();
        let secret = "password=SYNTHETIC_DO_NOT_USE";
        let mut history = ClipboardHistory::new();
        history.add_entry(b"ordinary note", &test.config).unwrap();
        history.add_entry(secret.as_bytes(), &test.config).unwrap();
        history.bytes_map.get_mut(&1).unwrap().preview = Preview::Text("ordinary note".into());
        history.bytes_map.get_mut(&2).unwrap().preview =
            Preview::Thumb(secret.into(), "2.png".into());
        let thumbnail = test.config.db_dir_path.join("thumbs/2.png");
        create_private_dir(thumbnail.parent().unwrap()).unwrap();
        fs::write(&thumbnail, b"synthetic thumbnail").unwrap();
        history.save(&test.config).unwrap();

        let mut loaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        let row = toml::Value::try_from(&loaded.panel_rows(&test.config)[0]).unwrap();
        assert_eq!(row["preview"].as_str(), Some(REDACTED_PREVIEW));
        assert_eq!(row["bytes"].as_integer(), Some(secret.len() as i64));
        assert_eq!(row["has_thumbnail"].as_bool(), Some(false));

        assert!(loaded.refresh_preview_cache());
        assert!(loaded.dirty);
        assert_eq!(loaded.bytes_map[&1].preview.text(), "ordinary note");
        assert!(matches!(
            &loaded.bytes_map[&2].preview,
            Preview::CheckedThumb(text, file, POLICY_VERSION)
                if text == REDACTED_PREVIEW && file == "2.png"
        ));
        for mode in [ThumbMode::None, ThumbMode::Wofi, ThumbMode::Rofi] {
            test.config.generate_thumb = mode;
            assert_eq!(
                loaded.last(&test.config).unwrap(),
                format!("2\t{REDACTED_PREVIEW}")
            );
        }
        loaded.save(&test.config).unwrap();
        let metadata = fs::read(test.config.db_dir_path.join("db")).unwrap();
        assert!(!metadata
            .windows(secret.len())
            .any(|bytes| bytes == secret.as_bytes()));
        assert_eq!(
            fs::read(test.config.db_dir_path.join("2")).unwrap(),
            secret.as_bytes()
        );
        assert_eq!(fs::read(&thumbnail).unwrap(), b"synthetic thumbnail");

        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(123);
        File::open(test.config.db_dir_path.join("db"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        let mut reloaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        assert!(!reloaded.refresh_preview_cache());
        assert!(!reloaded.dirty);
        reloaded.save(&test.config).unwrap();
        assert_eq!(
            fs::read(test.config.db_dir_path.join("db")).unwrap(),
            metadata
        );
        assert_eq!(
            fs::metadata(test.config.db_dir_path.join("db"))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
        reloaded.delete_entry(2, &test.config).unwrap();
        reloaded.save(&test.config).unwrap();
        assert!(!thumbnail.exists());
    }

    #[test]
    fn outdated_preview_policies_are_rechecked_before_rendering_and_cached() {
        let mut test = TestHistory::new();
        test.config.generate_thumb = ThumbMode::Wofi;
        let secret = "token=SYNTHETIC_DO_NOT_USE";
        for version in [1, POLICY_VERSION.wrapping_add(1)] {
            for mut preview in [
                Preview::CheckedText(secret.into(), version),
                Preview::CheckedThumb(secret.into(), "1.png".into(), version),
            ] {
                let thumbnail = preview.thumbnail().map(str::to_owned);
                assert_eq!(
                    preview.to_preview(1, &test.config),
                    format!("1\t{REDACTED_PREVIEW}")
                );
                assert!(preview.refresh_cache());
                assert!(preview.has_current_policy());
                assert_eq!(preview.text(), REDACTED_PREVIEW);
                assert_eq!(preview.thumbnail(), thumbnail.as_deref());
                assert_eq!(
                    preview.to_preview(1, &test.config),
                    format!("1\t{REDACTED_PREVIEW}")
                );
                assert!(!preview.refresh_cache());
            }
        }
        let mut ordinary = Preview::CheckedText("ordinary note".into(), 1);
        assert!(ordinary.refresh_cache());
        assert!(ordinary.has_current_policy());
        assert_eq!(ordinary.to_preview(1, &test.config), "1\tordinary note");
        for text in ["ASIA", REDACTED_PREVIEW] {
            let mut old = Preview::CheckedText(text.to_owned(), 1);
            assert!(old.refresh_cache());
            assert_eq!(old.text(), REDACTED_PREVIEW);
        }
    }

    #[test]
    fn inconsistent_metadata_and_thumbnail_traversal_are_rejected() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        for filename in ["../victim", "/victim", "2.png", "unrelated", "subdir/1.png"] {
            for preview in [
                Preview::Thumb("preview".into(), filename.into()),
                Preview::CheckedThumb("preview".into(), filename.into(), POLICY_VERSION),
            ] {
                history.bytes_map.get_mut(&1).unwrap().preview = preview;
                fs::write(
                    test.config.db_dir_path.join("db"),
                    bincode::serialize(&history).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    ClipboardHistory::from_file(&test.config.db_dir_path)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
        history.bytes_map.get_mut(&1).unwrap().preview = Preview::Text("preview".into());
        history.history.push(1);
        assert!(history.validate().is_err());
        history.history.pop();
        history.add_entry(b"second", &test.config).unwrap();
        history.add_entry(b"third", &test.config).unwrap();
        history.history = vec![3, 1, 2];
        assert!(history.validate().is_ok());
        assert_eq!(history.history, [3, 1, 2]);
        // Same lengths and valid per-entry references, but one missing index
        // and a nonadjacent duplicate. Uniqueness must be checked separately.
        history.history = vec![1, 2, 1];
        assert!(history.validate().is_err());
        history.history = vec![1, 2, 3];
        history.index_counter = 1;
        assert!(history.validate().is_err());
    }

    #[test]
    fn corrupt_lengths_and_trailing_bytes_are_rejected() {
        let test = TestHistory::new();
        fs::write(test.config.db_dir_path.join("db"), [0xff; 24]).unwrap();
        assert_eq!(
            ClipboardHistory::from_file(&test.config.db_dir_path)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut encoded = bincode::serialize(&ClipboardHistory::new()).unwrap();
        encoded.push(0);
        fs::write(test.config.db_dir_path.join("db"), encoded).unwrap();
        assert!(ClipboardHistory::from_file(&test.config.db_dir_path).is_err());
    }

    #[test]
    fn preview_width_counts_sanitized_unicode_characters() {
        let mut test = TestHistory::new();
        let preview = Preview::Text("甲\n乙\r\t\0".to_owned());
        for (width, expected) in [
            (0, "1\t..."),
            (1, "1\t甲..."),
            (2, "1\t甲↵..."),
            (3, "1\t甲↵ ..."),
            (4, "1\t甲↵ 乙..."),
            (7, "1\t甲↵ 乙  �"),
        ] {
            test.config.preview_width = width;
            assert_eq!(preview.to_preview(1, &test.config), expected);
        }
        test.config.preview_width = 1;
        assert_eq!(
            Preview::Text("\n".to_owned()).to_preview(1, &test.config),
            "1\t↵..."
        );
        test.config.preview_width = 2;
        assert_eq!(
            Preview::Text("\n".to_owned()).to_preview(1, &test.config),
            "1\t↵ "
        );
    }

    #[test]
    fn failed_atomic_write_preserves_destination_and_cleans_temporary_file() {
        let test = TestHistory::new();
        let path = test.config.db_dir_path.join("db");
        fs::write(&path, b"original").unwrap();
        let result = atomic_write(&path, true, false, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(&test.config.db_dir_path).unwrap().count(), 1);
    }

    #[test]
    fn removal_errors_are_reported_and_can_be_retried() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        history.save(&test.config).unwrap();
        fs::remove_file(test.config.db_dir_path.join("1")).unwrap();
        fs::create_dir(test.config.db_dir_path.join("1")).unwrap();
        history.delete_entry(1, &test.config).unwrap();
        assert!(history.save(&test.config).is_err());
        assert_eq!(history.pending_deletions.len(), 1);
        fs::remove_dir(test.config.db_dir_path.join("1")).unwrap();
        history.save(&test.config).unwrap();
        assert!(history.pending_deletions.is_empty());
    }

    #[test]
    fn delete_can_retry_orphan_cleanup_in_a_new_process() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"first", &test.config).unwrap();
        history.save(&test.config).unwrap();
        fs::remove_file(test.config.db_dir_path.join("1")).unwrap();
        fs::create_dir(test.config.db_dir_path.join("1")).unwrap();
        history.delete_entry(1, &test.config).unwrap();
        assert!(history.save(&test.config).is_err());
        drop(history);
        fs::remove_dir(test.config.db_dir_path.join("1")).unwrap();
        fs::write(test.config.db_dir_path.join("1"), b"remaining content").unwrap();
        let mut reloaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        reloaded.delete_entry(1, &test.config).unwrap();
        reloaded.save(&test.config).unwrap();
        assert!(!test.config.db_dir_path.join("1").exists());
    }

    #[test]
    fn expire_keeps_cutoff_newer_future_and_unindexed_files() {
        let test = TestHistory::new();
        let path = &test.config.db_dir_path;
        let mut history = ClipboardHistory::new();
        for content in [&png()[..], b"at cutoff", b"newer", b"future", b"also old"] {
            history.add_entry(content, &test.config).unwrap();
        }
        history.save(&test.config).unwrap();
        fs::write(path.join("9"), b"orphan content").unwrap();
        fs::write(path.join("thumbs/9.png"), b"orphan thumbnail").unwrap();
        for (index, seconds) in [(1, 89), (2, 90), (3, 91), (4, 101), (5, 85), (9, 80)] {
            File::open(path.join(index.to_string()))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        #[cfg(unix)]
        {
            fs::rename(path.join("thumbs"), path.join("saved-thumbs")).unwrap();
            std::os::unix::fs::symlink(path.join("saved-thumbs"), path.join("thumbs")).unwrap();
            assert!(history
                .expire(Duration::from_secs(10), now, &test.config)
                .is_err());
            fs::remove_file(path.join("thumbs")).unwrap();
            fs::rename(path.join("saved-thumbs"), path.join("thumbs")).unwrap();
        }
        history
            .expire(Duration::from_secs(10), now, &test.config)
            .unwrap();
        for name in ["1", "5", "thumbs/1.png"] {
            assert!(path.join(name).is_file());
        }
        history.save(&test.config).unwrap();
        assert_eq!(
            ClipboardHistory::from_file(path).unwrap().history,
            [2, 3, 4]
        );
        for name in ["1", "5", "thumbs/1.png"] {
            assert!(!path.join(name).exists());
        }
        for name in ["2", "3", "4", "9", "thumbs/9.png"] {
            assert!(path.join(name).is_file());
        }
    }

    #[test]
    fn expire_cli_requires_intact_index_and_all_indexed_content() {
        use clap::Parser;

        let mut test = TestHistory::new();
        test.config.rebuild_db_on_corrupt = true;
        test.config.rebuild_on_access_failure = true;
        test.config.max_items = 1;
        let config_path = test.directory.join("config.toml");
        test.config.to_file(&config_path).unwrap();
        let expire = |force_rebuild: bool| {
            let mut args = vec!["cliprust", "--config", config_path.to_str().unwrap()];
            if force_rebuild {
                args.push("--rebuild-db");
            }
            args.extend(["expire", "--older-than", "1s"]);
            crate::run(crate::Cli::try_parse_from(args).unwrap()).unwrap_err()
        };
        let path = &test.config.db_dir_path;
        fs::write(path.join("8"), b"orphan").unwrap();
        fs::write(path.join("9"), b"another orphan").unwrap();
        assert_eq!(expire(true).kind(), io::ErrorKind::InvalidInput);
        assert_eq!(expire(false).kind(), io::ErrorKind::NotFound);
        assert!(!path.join("db").exists());
        fs::write(path.join("db"), b"corrupt").unwrap();
        assert_eq!(expire(false).kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path.join("db")).unwrap(), b"corrupt");

        let mut history = ClipboardHistory::new();
        test.config.max_items = 2;
        history.add_entry(b"old", &test.config).unwrap();
        history.add_entry(b"missing", &test.config).unwrap();
        history.bytes_map.get_mut(&1).unwrap().preview = Preview::Text("old".into());
        history.save(&test.config).unwrap();
        let original_db = fs::read(path.join("db")).unwrap();
        File::open(path.join("1"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        fs::remove_file(path.join("2")).unwrap();
        let error = expire(false);
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("entry 2"));
        assert_eq!(fs::read(path.join("db")).unwrap(), original_db);
        for name in ["1", "8", "9"] {
            assert!(path.join(name).is_file());
        }
    }

    #[test]
    fn clear_also_removes_orphaned_content_and_thumbnails() {
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(b"tracked", &test.config).unwrap();
        fs::write(test.config.db_dir_path.join("9"), b"orphan").unwrap();
        fs::write(test.config.db_dir_path.join("notes.txt"), b"unrelated").unwrap();
        create_private_dir(&test.config.db_dir_path.join("thumbs")).unwrap();
        fs::write(
            test.config.db_dir_path.join("thumbs/9.jpg"),
            b"orphan thumb",
        )
        .unwrap();
        history.clear(&test.config).unwrap();
        history.save(&test.config).unwrap();
        assert!(!test.config.db_dir_path.join("9").exists());
        assert!(!test.config.db_dir_path.join("thumbs/9.jpg").exists());
        assert_eq!(
            fs::read(test.config.db_dir_path.join("notes.txt")).unwrap(),
            b"unrelated"
        );
        assert!(
            ClipboardHistory::rebuild_from_dir(&test.config.db_dir_path, &test.config)
                .unwrap()
                .history
                .is_empty()
        );
    }

    #[test]
    fn thumbnails_use_png_and_picker_formats_remain_valid() {
        let mut test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(&png(), &test.config).unwrap();
        let thumbnail = test.config.db_dir_path.join("thumbs/1.png");
        assert_eq!(image::image_dimensions(&thumbnail).unwrap(), (256, 85));
        test.config.generate_thumb = ThumbMode::Rofi;
        assert!(history.last(&test.config).unwrap().contains("\0icon\x1f"));
        test.config.generate_thumb = ThumbMode::Wofi;
        assert!(history.last(&test.config).unwrap().starts_with("1\t:img:"));
        history.clear(&test.config).unwrap();
        history.save(&test.config).unwrap();
        assert!(!thumbnail.exists());
    }

    #[test]
    fn file_previews_survive_reload_and_decode_preserves_original_bytes() {
        let mut test = TestHistory::new();
        // One little-endian 16-bit PCM sample at 8 kHz.
        let wave = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\x80";
        let cases = [
            (b"%PDF-1.7\n%private\xff\0".as_slice(), "PDF 1.7", None),
            (b"%PDF-1.77\n%private", "application/pdf", None),
            (b"PK\x03\x04truncated archive", "application/zip", None),
            (b"\x89PNG\r\n\x1a\ninvalid image data", "image/png", None),
            (wave, "WAV 1 ch 8000 Hz <1 ms", Some("5.png")),
        ];
        let mut history = ClipboardHistory::new();
        for (bytes, _, _) in cases {
            history.add_entry(bytes, &test.config).unwrap();
        }
        history.save(&test.config).unwrap();
        let mut loaded = ClipboardHistory::from_file(&test.config.db_dir_path).unwrap();
        for (i, (bytes, label, thumbnail)) in cases.iter().enumerate() {
            let index = i + 1;
            let preview = &loaded.bytes_map[&index].preview;
            assert!(preview.has_current_policy());
            assert_eq!(preview.thumbnail(), *thumbnail);
            assert_eq!(preview.text(), format!("{label} {} B", bytes.len()));
            let mut decoded = Vec::new();
            loaded
                .open_entry(index, &test.config)
                .unwrap()
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(&decoded, bytes);
        }
        test.config.preview_width = 5;
        assert_eq!(
            loaded.bytes_map[&1].preview.to_preview(1, &test.config),
            "1\tPDF 1..."
        );
    }

    #[test]
    fn rebuild_cleans_numbered_orphan_thumbnails_after_commit() {
        let mut test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(&png(), &test.config).unwrap();
        history.add_entry(b"newer text", &test.config).unwrap();
        history.save(&test.config).unwrap();
        let thumbnails = test.config.db_dir_path.join("thumbs");
        fs::write(thumbnails.join("1.jpg"), b"legacy thumbnail").unwrap();
        fs::write(thumbnails.join("99.png"), b"orphan thumbnail").unwrap();
        fs::write(thumbnails.join("notes.txt"), b"unrelated").unwrap();
        test.config.max_items = 1;
        let mut rebuilt =
            ClipboardHistory::rebuild_from_dir(&test.config.db_dir_path, &test.config).unwrap();
        assert!(thumbnails.join("1.png").exists());
        assert!(test.config.db_dir_path.join("1").exists());
        rebuilt.save(&test.config).unwrap();
        assert_eq!(rebuilt.history, [2]);
        assert!(!test.config.db_dir_path.join("1").exists());
        assert!(!thumbnails.join("1.png").exists());
        assert!(!thumbnails.join("1.jpg").exists());
        assert!(!thumbnails.join("99.png").exists());
        assert_eq!(
            fs::read(thumbnails.join("notes.txt")).unwrap(),
            b"unrelated"
        );
    }

    #[test]
    fn previews_preserve_unicode_and_do_not_inject_picker_controls() {
        let test = TestHistory::new();
        let mut limited = String::new();
        append_preview_text(&mut limited, "剪贴板🙂", 3);
        assert_eq!(limited, "剪贴板...");
        let preview = Preview::from_bytes("甲\n乙\t丙\0\x1b[31m".as_bytes(), 1, &test.config);
        let output = preview.to_preview(1, &test.config);
        assert!(output.contains("甲↵ 乙 丙"));
        assert!(!output.contains(['\n', '\r', '\0', '\x1b']));
        assert_eq!(output.matches('\t').count(), 1);
        assert_eq!(content_index("01"), None);
        assert_eq!(content_index("+1"), None);
    }

    #[test]
    fn unknown_binary_previews_do_not_show_readable_fragments() {
        let test = TestHistory::new();
        for bytes in [
            b"\xffprivate fragment\xfe".as_slice(),
            b"partial UTF-8 \xf0\x9f",
        ] {
            let preview = Preview::from_bytes(bytes, 1, &test.config);
            assert_eq!(
                preview.to_preview(1, &test.config),
                format!("1\tapplication/octet-stream {} B", bytes.len())
            );
        }
    }

    #[test]
    fn a_partial_utf8_character_at_the_preview_boundary_is_not_binary() {
        let mut test = TestHistory::new();
        test.config.preview_width = 600;
        let text = "a".repeat(499) + &"🙂".repeat(1000);
        let preview = Preview::from_bytes(text.as_bytes(), 1, &test.config);
        assert_eq!(
            preview.to_preview(1, &test.config),
            format!("1\t{}🙂", "a".repeat(499))
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_clipboard_files_and_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let test = TestHistory::new();
        let mut history = ClipboardHistory::new();
        history.add_entry(&png(), &test.config).unwrap();
        history.save(&test.config).unwrap();
        for filename in ["1", "db", "thumbs/1.png"] {
            assert_eq!(
                fs::metadata(test.config.db_dir_path.join(filename))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        for path in [
            &test.config.db_dir_path,
            &test.config.db_dir_path.join("thumbs"),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }
}
