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
    let settings = "db_dir_path = 'history'\npreview_width = 24\n[panel]\nprompt = 'Pick an item'";
    fs::write(&config, settings).unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        cmd.current_dir(&dir)
            .arg("--config")
            .arg(&config)
            .env("PATH", &dir)
            .env_remove("CLIPBOARD_STATE");
        cmd
    };
    let store = |content: &str| {
        let mut child = cli().arg("store").stdin(Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };
    let original = "an ordinary synthetic note with a hidden suffix";
    let sensitive = "password=猫\n";
    let summary = "[sensitive content] (13 bytes, 11 characters)";
    for content in [
        original,
        "Plain <b> & \"quoted\"",
        "missing item",
        sensitive,
    ] {
        store(content);
    }
    fs::write(
        &config,
        format!("sensitive_storage = 'length-only'\n{settings}"),
    )
    .unwrap();
    store(sensitive);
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
        r#"printf '%s:%s\n' "$#" "$*" >> calls
test /proc/self/fd/1 -ef /dev/null
test /proc/self/fd/2 -ef /dev/null
/usr/bin/flock -n history/.cliprust.lock -c true
if [ "${REJECT_SENSITIVE:-}" = yes ] && [ "${1:-}" = --sensitive ]; then
    exit 2
fi
/bin/cat > copied"#,
    );
    let select = |id, print_id| {
        let mut cmd = cli();
        cmd.arg("panel")
            .env("RESULT", id)
            .env_remove("REMOVE")
            .env_remove("REJECT_SENSITIVE");
        if print_id {
            cmd.arg("--print-id");
        }
        cmd
    };

    let printed = select("4\n", true).output().unwrap();
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    assert_eq!(printed.stdout, b"4\n");
    let wire = fs::read_to_string(dir.join("snapshot")).unwrap();
    assert!(!wire.contains("hidden suffix"));
    assert!(!wire.contains("password=猫"));
    let snapshot: toml::Value = toml::from_str(&wire).unwrap();
    let rows = snapshot["rows"].as_array().unwrap();
    assert_eq!(snapshot["panel"]["prompt"].as_str(), Some("Pick an item"));
    assert_eq!(rows[2]["id"].as_str(), Some("3"));
    assert!(rows[2].get("bytes").is_none());
    assert_eq!(rows[3]["preview"].as_str(), Some("Plain <b> & \"quoted\""));
    assert_eq!(rows[4]["bytes"].as_integer(), Some(original.len() as i64));

    for invalid in ["", "1\n2\n", "999\n", "3\n"] {
        let output = select(invalid, false).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let gone = select("2\n", false).env("REMOVE", "yes").output().unwrap();
    assert!(!gone.status.success());
    let calls = dir.join("calls");
    assert!(!calls.exists());

    for (id, expected_args, expected_input) in [
        ("1\n", "0:\n", original),
        ("4\n", "1:--sensitive\n", sensitive),
        ("5\n", "0:\n", summary),
    ] {
        let copied = select(id, false).output().unwrap();
        assert!(
            copied.status.success(),
            "{}",
            String::from_utf8_lossy(&copied.stderr)
        );
        assert_eq!(fs::read_to_string(&calls).unwrap(), expected_args);
        assert_eq!(
            fs::read(dir.join("copied")).unwrap(),
            expected_input.as_bytes()
        );
        fs::remove_file(&calls).unwrap();
    }
    let rejected = select("4\n", false)
        .env("REJECT_SENSITIVE", "yes")
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("wl-copy --sensitive"));
    assert_eq!(fs::read_to_string(calls).unwrap(), "1:--sensitive\n");
    fs::remove_dir_all(dir).unwrap();
}
