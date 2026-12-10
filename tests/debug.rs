#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn debug_reports_the_selected_config_without_clipboard_previews() {
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "cliprust-debug-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let history = root.join("data/cliprust");
    fs::create_dir_all(&history).unwrap();
    let preview = "ordinary clipboard text";
    fs::write(history.join("1"), preview).unwrap();

    let explicit = Path::new("watcher\nsecond.toml");
    fs::write(root.join(explicit), "max_items = 17\n").unwrap();
    for (argument, expected) in [
        (None, root.join("config/cliprust/config.toml")),
        (Some(explicit), root.join(explicit)),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        command
            .current_dir(&root)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"));
        if let Some(path) = argument {
            command.arg("--config").arg(path);
        }
        let output = command.arg("debug").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.lines().last().unwrap(),
            format!("config_path: {expected:?}")
        );
        assert!(stdout.contains("entry_count: 1"));
        assert!(!stdout.contains(preview));
    }
    fs::remove_dir_all(root).unwrap();
}
