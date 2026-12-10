#[cfg(unix)]
#[test]
fn store_skips_watch_notifications_before_config_and_stdin() {
    use std::{fs::File, process::Command};

    // A directory fails both as a config file and as a readable stdin stream.
    for state in ["nil", "clear", "sensitive"] {
        let output = Command::new(env!("CARGO_BIN_EXE_cliprust"))
            .args(["--config", ".", "store"])
            .env("CLIPBOARD_STATE", state)
            .stdin(File::open(".").unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{state}: {output:?}");
    }
}
