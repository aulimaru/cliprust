use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Database(PathBuf);

impl Database {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "cliprust-recording-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("config.toml"), "db_dir_path = 'history'").unwrap();
        Self(path)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        cmd.current_dir(&self.0)
            .env_remove("CLIPBOARD_STATE")
            .args(["--config", "config.toml"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run(&self, args: &[&str], input: &[u8]) -> Vec<u8> {
        let mut child = self.command(args).stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        success(finish(child))
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Bound waits so a stdin or database-lock regression fails the test.
fn finish(mut child: Child) -> Output {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() >= Duration::from_secs(5) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("cliprust did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn controls_preserve_history_and_skip_open_stdin() {
    let db = Database::new();
    assert_eq!(db.run(&["status"], b""), b"active\n");
    assert!(!db.0.join("history").exists());
    db.run(&["store"], b"first");
    db.run(&["pause"], b"");
    db.run(&["pause"], b"");
    assert_eq!(db.run(&["status"], b""), b"paused\n");
    assert_eq!(db.run(&["--db-path", "other", "status"], b""), b"active\n");

    for (args, state) in [
        (&["store"][..], "data"),
        (&["store", "--count-marked"][..], "sensitive"),
    ] {
        let mut store = db
            .command(args)
            .env("CLIPBOARD_STATE", state)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let _open_stdin = store.stdin.take().unwrap();
        success(finish(store));
    }

    assert_eq!(db.run(&["decode"], b"1"), b"first");
    let list = db.run(&["list"], b"");
    assert_eq!(db.run(&["--rebuild-db", "list"], b""), list);
    assert_eq!(db.run(&["status"], b""), b"paused\n");
    db.run(&["resume"], b"");
    db.run(&["resume"], b"");
    db.run(&["store"], b"second");
    assert_eq!(db.run(&["decode"], b"1"), b"first");
    assert_eq!(db.run(&["decode"], b"2"), b"second");

    db.run(&["pause"], b"");
    db.run(&["clear"], b"");
    assert_eq!(db.run(&["status"], b""), b"paused\n");
    assert!(db.run(&["--rebuild-db", "list"], b"").is_empty());
}

#[test]
fn controls_bypass_corrupt_metadata_and_report_state_errors() {
    let db = Database::new();
    let history = db.0.join("history");
    fs::create_dir(&history).unwrap();
    let metadata = history.join("db");
    fs::write(&metadata, b"invalid metadata").unwrap();
    for command in ["pause", "status", "resume"] {
        db.run(&["--rebuild-db", command], b"");
    }
    assert_eq!(fs::read(metadata).unwrap(), b"invalid metadata");

    fs::create_dir(history.join(".cliprust.paused")).unwrap();
    for command in ["pause", "resume", "status", "store"] {
        let output = db.command(&[command]).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("pause marker"));
    }
    let output = db
        .command(&["store"])
        .env("CLIPBOARD_STATE", "sensitive")
        .output()
        .unwrap();
    success(output);
}

#[cfg(target_os = "linux")]
#[test]
fn pause_completes_while_store_is_reading_and_blocks_its_write() {
    use std::os::fd::AsRawFd;

    let db = Database::new();
    let mut store = db
        .command(&["store"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = store.stdin.take().unwrap();
    writer.write_all(b"x").unwrap();

    // Wait until store has consumed the byte, keeping stdin open so it cannot
    // finish reading. This places pause strictly between the two state checks.
    let start = Instant::now();
    loop {
        let mut unread: libc::c_int = 0;
        // SAFETY: FIONREAD writes one int and writer owns the live pipe fd.
        assert_eq!(
            unsafe { libc::ioctl(writer.as_raw_fd(), libc::FIONREAD, &mut unread) },
            0
        );
        if unread == 0 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "store did not read stdin"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    db.run(&["pause"], b"");
    drop(writer);
    success(finish(store));
    assert!(!db.0.join("history/db").exists());
    assert!(db.run(&["list"], b"").is_empty());
}
