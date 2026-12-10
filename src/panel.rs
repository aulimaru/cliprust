use crate::config::{Config, PanelConfig};
use crate::history::ClipboardHistory;
use crate::{lock_database, with_context};
use serde::Serialize;
use std::fs::Metadata;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::process::{Command, Stdio};

const PICKER: &str = include_str!("panel.py");

#[derive(Serialize)]
pub struct Row {
    // TOML integers are signed. Keep all valid usize IDs representable.
    id: String,
    preview: String,
    privacy: Option<&'static str>,
    has_thumbnail: bool,
    bytes: Option<u64>,
    #[serde(skip)]
    version: Option<FileVersion>,
}

// IDs can be reused after an explicit database rebuild. Compare the opened
// file with the one indexed when the picker opened before acting on an ID.
#[derive(PartialEq)]
struct FileVersion {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl From<&Metadata> for FileVersion {
    fn from(m: &Metadata) -> Self {
        Self {
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(unix)]
            inode: m.ino(),
            size: m.len(),
            modified: m.modified().ok(),
        }
    }
}

impl Row {
    pub fn new(
        id: usize,
        preview: String,
        privacy: Option<&'static str>,
        has_thumbnail: bool,
        metadata: Option<Metadata>,
    ) -> Self {
        Self {
            id: id.to_string(),
            preview,
            privacy,
            has_thumbnail,
            bytes: metadata.as_ref().map(Metadata::len),
            version: metadata.as_ref().map(FileVersion::from),
        }
    }
}

#[derive(Serialize)]
struct Snapshot<'a> {
    panel: &'a PanelConfig,
    db_path: &'a [u8],
    stylesheet_path: Option<&'a [u8]>,
    print_id: bool,
    rows: &'a [Row],
}

pub fn run(
    config: &Config,
    config_path: &std::path::Path,
    print_id: bool,
    rebuild: bool,
) -> io::Result<bool> {
    if rebuild {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "panel requires cached previews; run cliprust --rebuild-db list first",
        ));
    }
    if config.panel.width <= 0
        || config.panel.height <= 0
        || !(1..=256).contains(&config.panel.thumbnail_size)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "panel width and height must be positive; thumbnail_size must be 1 to 256 pixels",
        ));
    }

    let rows = {
        let _lock = lock_database(config, true)?;
        // The CLI recovery path reads originals. A new panel with no index
        // starts empty, and a corrupt index requires explicit recovery.
        match ClipboardHistory::from_file(&config.db_dir_path) {
            Ok(history) => history.panel_rows(config),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(with_context(e, "cannot read the cached history for panel")),
        }
    };
    let stylesheet = config.panel.stylesheet.as_ref().map(|file| {
        config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(file)
    });
    let snapshot = Snapshot {
        stylesheet_path: stylesheet
            .as_ref()
            .map(|p| p.as_os_str().as_encoded_bytes()),
        panel: &config.panel,
        db_path: config.db_dir_path.as_os_str().as_encoded_bytes(),
        print_id,
        rows: &rows,
    };
    let input = toml::to_string(&snapshot).map_err(io::Error::other)?;
    let mut picker = Command::new("python3")
        .args(["-I", "-c", PICKER])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| {
            with_context(
                e,
                "cannot start panel; install Python 3.11+, GTK 3 and PyGObject for python3",
            )
        })?;
    let written = picker.stdin.take().unwrap().write_all(input.as_bytes());
    let output = picker.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "panel exited with {}",
            output.status
        )));
    }
    written.map_err(|e| io::Error::other(format!("could not send panel snapshot: {e}")))?;
    if output.stdout.is_empty() {
        return Ok(false);
    }
    let id = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|s| s.strip_suffix('\n'));
    let row = rows
        .iter()
        .find(|r| Some(r.id.as_str()) == id)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "panel returned an unknown selection",
            )
        })?;
    let file = {
        let _lock = lock_database(config, false)?;
        let mut history = ClipboardHistory::from_file(&config.db_dir_path)?;
        let file = history
            .open_entry(row.id.parse().unwrap(), config)
            .map_err(|e| with_context(e, "selected entry is unavailable"))?;
        if row.version.as_ref() != Some(&FileVersion::from(&file.metadata()?)) {
            return Err(io::Error::other("selected entry changed; reopen the panel"));
        }
        file
    };
    if print_id {
        writeln!(io::stdout().lock(), "{}", row.id)?;
        return Ok(true);
    }
    let mut copy = Command::new("wl-copy");
    let sensitive = row.privacy == Some("redacted");
    if sensitive {
        copy.arg("--sensitive");
    }
    let status = copy
        .stdin(file)
        // The background Wayland selection owner outlives the picker. Do not
        // let it keep a caller's captured stdout or stderr pipe open.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| with_context(e, "cannot start wl-copy; install wl-clipboard"))?;
    if !status.success() {
        if sensitive {
            return Err(io::Error::other(format!(
                "wl-copy --sensitive exited with {status}. Check that your wl-copy supports --sensitive"
            )));
        }
        return Err(io::Error::other(format!("wl-copy exited with {status}")));
    }
    Ok(true)
}
