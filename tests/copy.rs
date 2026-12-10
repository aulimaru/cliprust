#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn copy_hands_the_unlocked_entry_to_wl_copy() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("cliprust-copy-{}-{nonce}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let dir = TestDir(path);
    let root = &dir.0;
    fs::write(root.join("config.toml"), "db_dir_path = 'history'").unwrap();
    fs::create_dir(root.join("history")).unwrap();
    let content = b"\x00\xfforiginal\n";
    fs::write(root.join("history/42"), content).unwrap();
    fs::write(root.join("selection"), b"42\t\xffpreview\n").unwrap();

    let wl_copy = root.join("wl-copy");
    fs::write(
        &wl_copy,
        r#"#!/bin/sh
set -eu
PATH=/usr/bin:/bin
exec > copied
test /dev/stdin -ef history/42
flock -n history/.cliprust.lock cat
exit "${COPY_EXIT}"
"#,
    )
    .unwrap();
    fs::set_permissions(&wl_copy, fs::Permissions::from_mode(0o700)).unwrap();

    let copy = |args: &[&str], input: &str, child_exit: &str| {
        Command::new(env!("CARGO_BIN_EXE_cliprust"))
            .current_dir(root)
            .args(["--config", "config.toml", "copy"])
            .args(args)
            .env("PATH", root)
            .env("COPY_EXIT", child_exit)
            .stdin(File::open(root.join(input)).unwrap())
            .output()
            .unwrap()
    };
    let copied = root.join("copied");
    for (args, input) in [(&["42"][..], "/dev/null"), (&[][..], "selection")] {
        let output = copy(args, input, "0");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&copied).unwrap(), content);
        fs::remove_file(&copied).unwrap();
    }
    for args in [&[][..], &["43"][..]] {
        assert!(!copy(args, "/dev/null", "0").status.success());
        assert!(!copied.exists());
    }
    assert!(!copy(&["42"], "/dev/null", "7").status.success());
    fs::remove_file(wl_copy).unwrap();
    assert!(!copy(&["42"], "/dev/null", "0").status.success());
}
