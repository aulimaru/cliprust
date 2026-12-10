#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn only_opted_in_marked_events_store_counts() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cliprust-marked-{}-{unique}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        cmd.current_dir(&dir)
            .args(["--config", "config.toml", "--db-path", "history"])
            .args(["--max-preview-width", "0"])
            .env("XDG_DATA_HOME", &dir)
            .env("CLIPBOARD_STATE", "sensitive")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    // A directory fd fails on read. A missing config would be created on access.
    let skipped = cli()
        .arg("store")
        .stdin(fs::File::open(&dir).unwrap())
        .output()
        .unwrap();
    assert!(skipped.status.success());
    assert!(skipped.stderr.is_empty());
    let empty = cli().args(["store", "--count-marked"]).output().unwrap();
    assert!(empty.status.success());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    let failed = cli()
        .args(["store", "--count-marked"])
        .stdin(fs::File::open(&dir).unwrap())
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

    let run = |args: &[&str], state: &str, input: &[u8]| {
        let mut child = cli()
            .args(args)
            .env("CLIPBOARD_STATE", state)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        output
    };
    let store = ["store", "--count-marked"];
    let payload = b"synthetic marked content\xff";
    let marker = b"[sensitive content] (25 bytes)";
    let stored = run(&store, "sensitive", payload);
    assert!(stored.stderr.is_empty() && stored.stdout.is_empty());
    assert_eq!(fs::read(dir.join("history/1")).unwrap(), marker);
    assert!(!fs::read(dir.join("history/db"))
        .unwrap()
        .windows(b"synthetic marked".len())
        .any(|s| s == b"synthetic marked"));
    run(&store, "data", b"ordinary");
    assert_eq!(run(&["decode"], "data", b"2").stdout, b"ordinary");
    fs::write(dir.join("config.toml"), "sensitive_storage = 'length-only'").unwrap();
    let text = format!("{}\0🙂", "a".repeat(8190));
    run(&store, "sensitive", text.as_bytes());
    assert_eq!(
        fs::read(dir.join("history/3")).unwrap(),
        b"[sensitive content] (8195 bytes, 8192 characters)"
    );
    // Equal byte counts promote the existing summary even with different invalid input.
    run(&store, "sensitive", &[0xff; 25]);
    let row = b"1\t[sensitive content] (25 bytes)\n";
    assert_eq!(run(&["last"], "data", b"").stdout, row);
    assert_eq!(
        run(&["purge-sensitive"], "data", b"").stdout,
        b"Purged 0 entries\n"
    );
    let rebuilt = run(&["--rebuild-db", "list"], "data", b"");
    assert!(rebuilt.stdout.windows(row.len()).any(|s| s == row));
    assert_eq!(run(&["decode"], "data", b"1").stdout, marker);
    fs::remove_dir_all(dir).unwrap();
}
