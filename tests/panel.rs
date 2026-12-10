// Exercise the process boundary in a private database, without GTK or Wayland.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn helper(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn panel_protocol_revalidates_selections_and_unlocks_before_child_io() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cliprust-panel-{}-{unique}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    fs::write(
        &config,
        "db_dir_path = 'history'\npreview_width = 24\n[panel]\nprompt = 'Pick an item'",
    )
    .unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        cmd.current_dir(&dir)
            .arg("--config")
            .arg(&config)
            .env("PATH", &dir)
            .env_remove("CLIPBOARD_STATE");
        cmd
    };
    let original = "an ordinary synthetic note with a hidden suffix";
    for content in [original, "Plain <b> & \"quoted\"", "missing item"] {
        let mut child = cli().arg("store").stdin(Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    fs::remove_file(dir.join("history/3")).unwrap();
    symlink(dir.join("history/2"), dir.join("history/3")).unwrap();
    helper(
        &dir,
        "python3",
        r#"
test "$#" = 3
test "$1" = -I
test "$2" = -c
case "$3" in *"ordinary synthetic"*|*"hidden suffix"*) exit 10;; esac
/usr/bin/flock -n history/.cliprust.lock -c true
/bin/cat > snapshot
if [ "${REMOVE:-}" = yes ]; then /bin/rm history/2; fi
printf '%s' "$RESULT"
"#,
    );
    helper(
        &dir,
        "wl-copy",
        r#"test /proc/self/fd/1 -ef /dev/null
test /proc/self/fd/2 -ef /dev/null
/usr/bin/flock -n history/.cliprust.lock -c true
/bin/cat > copied"#,
    );
    let select = |id, print_id| {
        let mut cmd = cli();
        cmd.arg("panel").env("RESULT", id);
        if print_id {
            cmd.arg("--print-id");
        }
        cmd.output().unwrap()
    };

    let printed = select("2\n", true);
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    assert_eq!(printed.stdout, b"2\n");
    let wire = fs::read_to_string(dir.join("snapshot")).unwrap();
    assert!(!wire.contains("hidden suffix"));
    let snapshot: toml::Value = toml::from_str(&wire).unwrap();
    let rows = snapshot["rows"].as_array().unwrap();
    assert_eq!(snapshot["panel"]["prompt"].as_str(), Some("Pick an item"));
    assert_eq!(rows[0]["id"].as_str(), Some("3"));
    assert!(rows[0].get("bytes").is_none());
    assert_eq!(rows[1]["preview"].as_str(), Some("Plain <b> & \"quoted\""));
    assert_eq!(rows[2]["bytes"].as_integer(), Some(original.len() as i64));

    for invalid in ["", "1\n2\n", "999\n", "3\n"] {
        let output = select(invalid, false);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert!(!dir.join("copied").exists());
    assert!(select("1\n", false).status.success());
    assert_eq!(fs::read(dir.join("copied")).unwrap(), original.as_bytes());
    let gone = cli()
        .arg("panel")
        .env("RESULT", "2\n")
        .env("REMOVE", "yes")
        .output()
        .unwrap();
    assert!(!gone.status.success());
    assert_eq!(fs::read(dir.join("copied")).unwrap(), original.as_bytes());
    fs::remove_dir_all(dir).unwrap();
}
