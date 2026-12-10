use std::fs;
use std::process::Command;

#[test]
fn recent_raw_outputs_exact_bytes_and_requires_the_requested_entry() {
    let root = (0..)
        .map(|n| std::env::temp_dir().join(format!("cliprust-raw-{}-{n}", std::process::id())))
        .find(|path| match fs::create_dir(path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => panic!("could not create test directory: {error}"),
        })
        .unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliprust"));
        cmd.arg("--config")
            .arg(root.join("config.toml"))
            .arg("--db-path")
            .arg(root.join("history"))
            .env_remove("CLIPBOARD_STATE")
            .args(["--header", "History"]);
        cmd
    };
    let store = |bytes: &[u8]| {
        let input = root.join("input");
        fs::write(&input, bytes).unwrap();
        let output = command()
            .arg("store")
            .stdin(fs::File::open(input).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let check = |args: &[&str], success: bool, bytes: &[u8]| {
        let output = command().args(args).output().unwrap();
        assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
        assert_eq!(output.stdout, bytes, "{args:?}");
    };

    check(&["last", "--raw"], false, b"");
    let binary = b"\x00\xff\n\x80";
    store(binary);
    check(&["second-last", "--raw"], false, b"");
    let secret = b"password=SYNTHETIC_DO_NOT_USE\n";
    store(secret);
    store(binary); // Promote the older index to the newest position.
    check(&["second-last"], true, b"History\n2\t[sensitive content]\n");
    check(&["last", "--raw"], true, binary);
    check(&["second-last", "--raw"], true, secret);

    fs::remove_dir_all(root).unwrap();
}
