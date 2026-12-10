use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn decode(directory: &Path, options: &[&str], selection: &[u8]) -> Output {
    let input = directory.join("selection");
    fs::write(&input, selection).unwrap();
    Command::new(env!("CARGO_BIN_EXE_cliprust"))
        .current_dir(directory)
        .args(["--config", "config.toml", "decode"])
        .args(options)
        .stdin(fs::File::open(input).unwrap())
        .output()
        .unwrap()
}

#[test]
fn decode_picker_selections() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cliprust-decode-{}-{unique}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db = dir.join("history");
    fs::create_dir(&db).unwrap();
    fs::write(dir.join("config.toml"), "db_dir_path = 'history'\n").unwrap();
    fs::write(db.join("1"), b"a\n\0").unwrap();
    fs::write(db.join("2"), b"\xffb").unwrap();

    let rows = b"2\t\xff\0\r\n\r\n1\n2\tlast";
    for (options, expected) in [
        (&[][..], b"\xffb".as_slice()),
        (&["--multiple"], b"\xffb\na\n\0\n\xffb"),
        (&["--multiple", "--separator", "::"], b"\xffb::a\n\0::\xffb"),
        (&["--multiple", "--separator", ""], b"\xffba\n\0\xffb"),
    ] {
        let output = decode(&dir, options, rows);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, expected);
    }

    fs::remove_file(db.join("2")).unwrap();
    for (options, selection) in [
        (&["--multiple"][..], b"".as_slice()),
        (&["--multiple"], b"1\n1x"),
        (&["--multiple"], b"1\n \t\n"),
        (&["--multiple"], b"1\n2"),
        (&["--separator", ","], b"1"),
    ] {
        let output = decode(&dir, options, selection);
        assert!(!output.status.success(), "{options:?} with {selection:?}");
        assert!(output.stdout.is_empty(), "{options:?} with {selection:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}
