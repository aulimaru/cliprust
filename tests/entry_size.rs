use std::fs::{self, File};
use std::io::{Seek, Write};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn store_accepts_the_limit_and_preserves_full_history_on_overflow() {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "cliprust-entry-size-{}-{timestamp}",
        std::process::id()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("config.toml"),
        "db_dir_path = 'history'\nmax_items = 1\nmax_entry_bytes = 4\n",
    )
    .unwrap();
    let store = |input: &File| {
        Command::new(env!("CARGO_BIN_EXE_cliprust"))
            .current_dir(&dir)
            .args(["--config", "config.toml", "store"])
            .env_remove("CLIPBOARD_STATE")
            .stdin(input.try_clone().unwrap())
            .output()
            .unwrap()
    };
    let mut input = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.join("input"))
        .unwrap();
    input.write_all(b"keep").unwrap();
    input.rewind().unwrap();
    assert!(store(&input).status.success());
    let db = dir.join("history/db");
    let previous_db = fs::read(&db).unwrap();

    input.set_len(1024 * 1024).unwrap();
    input.rewind().unwrap();
    let rejected = store(&input);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("max_entry_bytes"));
    #[cfg(unix)]
    assert_eq!(input.stream_position().unwrap(), 5);
    assert_eq!(fs::read(db).unwrap(), previous_db);
    assert_eq!(fs::read(dir.join("history/1")).unwrap(), b"keep");
    drop(input);
    fs::remove_dir_all(dir).unwrap();
}
