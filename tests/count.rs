use std::fs;
use std::process::{self, Command};
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn count_prints_only_the_number_of_indexed_entries() {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "cliprust-count-{}-{}",
        process::id(),
        nonce.as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("config.toml"), "db_dir_path = 'history'\n").unwrap();

    let count = |options: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cliprust"))
            .current_dir(&dir)
            .args(["--config", "config.toml", "--header", "picker header"])
            .args(options)
            .arg("count")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    assert_eq!(count(&[]).as_slice(), b"0\n");
    fs::write(dir.join("history/7"), b"first").unwrap();
    fs::write(dir.join("history/42"), b"second").unwrap();
    assert_eq!(count(&["--rebuild-db"]).as_slice(), b"2\n");
    fs::remove_file(dir.join("history/7")).unwrap();
    assert_eq!(count(&[]).as_slice(), b"2\n");

    fs::remove_dir_all(dir).unwrap();
}
