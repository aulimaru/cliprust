use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn cliprust(directory: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
    cmd.current_dir(directory)
        .env_remove("CLIPBOARD_STATE")
        .env("XDG_DATA_HOME", directory)
        .args(["--config", "config.toml", "--db-path", "history"])
        .stdin(Stdio::null());
    cmd
}

#[test]
fn file_store_checks_state_before_io_and_shares_stdin_history() {
    let directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("store-file-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let store_file = || {
        let mut cmd = cliprust(&directory);
        cmd.args(["store", "--file", "input"]);
        cmd
    };

    // Even a missing input must succeed without initializing config or history.
    assert!(store_file()
        .env("CLIPBOARD_STATE", "sensitive")
        .status()
        .unwrap()
        .success());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);

    let input = directory.join("input");
    let bytes = b"\0\xffpayload\r\n";
    fs::write(&input, bytes).unwrap();
    assert!(store_file().status().unwrap().success());
    assert_eq!(fs::read(directory.join("history/1")).unwrap(), bytes);

    assert!(cliprust(&directory)
        .arg("store")
        .stdin(fs::File::open(input).unwrap())
        .status()
        .unwrap()
        .success());
    let list = cliprust(&directory).arg("list").output().unwrap();
    assert!(list.status.success());
    assert_eq!(String::from_utf8(list.stdout).unwrap().lines().count(), 1);
    fs::remove_dir_all(directory).unwrap();
}
