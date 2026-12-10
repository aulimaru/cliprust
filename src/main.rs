mod config;
mod file_preview;
mod history;
mod panel;
mod sensitive;
use clap::Parser;
use clap::Subcommand;
use config::ThumbMode;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

#[derive(Parser, Debug)]
#[command(
    name = "cliprust",
    version = "0.1.0",
    about = "A command line tool to manage clipboard history written in rust"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,

    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    #[arg(short, long, value_name = "FILE")]
    db_path: Option<PathBuf>,

    #[arg(short = 'm', long)]
    max_dedupe_depth: Option<usize>,

    #[arg(short = 'i', long)]
    max_items: Option<usize>,

    #[arg(short = 'p', long)]
    max_preview_width: Option<usize>,

    #[arg(short = 'g', long)]
    generate_thumb: Option<ThumbMode>,

    #[arg(short = 't', long)]
    header: Option<String>,

    #[arg(
        long,
        help = "Synchronize history files and directories to disk before returning (adds latency)"
    )]
    sync_writes: bool,

    #[arg(short = 'r', long, help = "Rebuild database from disk files")]
    rebuild_db: bool,

    #[arg(
        long,
        help = "Rebuild db when a referenced file is missing during access"
    )]
    rebuild_on_access_failure: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    Store {
        /// Store only length counts for CLIPBOARD_STATE=sensitive events (normally skipped)
        #[arg(long)]
        count_marked: bool,
    },
    /// Stop recording new entries in this database.
    Pause,
    /// Resume recording new entries in this database.
    Resume,
    /// Print the recording state (paused or active).
    Status,
    /// Open the searchable GTK clipboard picker
    Panel {
        /// Print the selected history ID instead of copying the original
        #[arg(long)]
        print_id: bool,
    },
    List,
    Decode {
        /// Decode one selected entry per input line, in selection order
        #[arg(long)]
        multiple: bool,

        /// Write this text between entries (default: newline, may be empty)
        #[arg(
            long,
            value_name = "TEXT",
            requires = "multiple",
            allow_hyphen_values = true
        )]
        separator: Option<String>,
    },
    Delete,
    /// Delete indexed entries whose original text contains recognizable credentials
    PurgeSensitive {
        /// Report matching IDs without deleting entries
        #[arg(long)]
        dry_run: bool,
    },
    Clear,
    /// Remove indexed entries older than the given age
    Expire {
        /// Age based on content-file modification time, e.g. 30d (units: s, m, h, d, w)
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        older_than: Duration,
    },
    Last,
    SecondLast,
    Debug,
}

fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::FAILURE,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

struct Selection {
    indices: Vec<usize>,
    separator: String,
}

enum PreparedCommand {
    Store(Vec<u8>),
    List,
    Decode(Selection),
    Delete(usize),
    PurgeSensitive { dry_run: bool },
    Clear,
    Expire(Duration),
    Last,
    SecondLast,
    Debug,
}

enum Output {
    None,
    List,
    Entries(Vec<std::fs::File>, String),
    Purge { ids: Vec<usize>, dry_run: bool },
    Line(Option<String>),
    Debug,
}

fn run(args: Cli) -> io::Result<bool> {
    if args.rebuild_db && matches!(args.cmd, Commands::Expire { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--rebuild-db cannot be used with expire",
        ));
    }
    // wl-paste --watch binds this state to the offered clipboard contents,
    // including x-kde-passwordManagerHint. Skip by default before configuration or stdin.
    let counting_marked = match args.cmd {
        Commands::Store { count_marked }
            if std::env::var_os("CLIPBOARD_STATE").is_some_and(|state| state == "sensitive") =>
        {
            if !count_marked {
                return Ok(true);
            }
            true
        }
        _ => false,
    };
    let config_path = match &args.config {
        Some(path) => path.clone(),
        None => config::default_config_path()?,
    };
    let purging = matches!(args.cmd, Commands::PurgeSensitive { .. });
    if purging && args.rebuild_db {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "purge-sensitive requires an existing index and cannot rebuild",
        ));
    }
    let mut config = load_config(&config_path, !purging && !counting_marked).map_err(|error| {
        if purging {
            // A TOML parsing error may quote the malformed configuration.
            io::Error::new(error.kind(), "failed to read purge configuration")
        } else {
            error
        }
    })?;
    config.cli_override(&args)?;
    config.validate()?;

    match args.cmd {
        Commands::Pause | Commands::Resume => {
            let _lock = lock_database(&config, true)?;
            history::set_paused(&config, matches!(args.cmd, Commands::Pause))
                .map_err(|error| with_context(error, "failed to set recording state"))?;
            return Ok(true);
        }
        Commands::Status => {
            let paused = history::is_paused(&config.db_dir_path)?;
            writeln!(
                io::stdout().lock(),
                "{}",
                if paused { "paused" } else { "active" }
            )?;
            return Ok(true);
        }
        Commands::Store { .. } if history::is_paused(&config.db_dir_path)? => return Ok(true),
        Commands::Panel { print_id } => {
            return panel::run(&config, &config_path, print_id, args.rebuild_db);
        }
        _ => {}
    }

    // A pipeline's producer may also need the database lock. Consume all input
    // before taking it so commands such as `list | delete` cannot deadlock.
    let command = if counting_marked {
        let Some(summary) = sensitive::count_marked(&mut io::stdin().lock())? else {
            return Ok(true);
        };
        PreparedCommand::Store(summary.into_bytes())
    } else {
        read_command(args.cmd, &mut io::stdin().lock())?
    };
    if let PreparedCommand::Store(input) = &command {
        if input.is_empty() || input.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }
    }

    let lock_file = lock_database(&config, !purging)?;
    // A pause may have completed while store was reading stdin or waiting for the lock.
    if matches!(command, PreparedCommand::Store(_)) && history::is_paused(&config.db_dir_path)? {
        return Ok(true);
    }
    let mut clipboard_hist = match command {
        PreparedCommand::Expire(_) => history::ClipboardHistory::from_file(&config.db_dir_path),
        PreparedCommand::PurgeSensitive { .. } => {
            history::ClipboardHistory::from_file(&config.db_dir_path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    "purge-sensitive requires readable, valid history metadata",
                )
            })
        }
        _ => load_history(&config, args.rebuild_db),
    }
    .map_err(|error| with_context(error, "failed to load history"))?;
    // Upgrade legacy preview metadata once, under the same lock and atomic
    // write policy as other changes. Later commands reuse the classification.
    // Content files are never read or changed by this metadata-only migration.
    if !matches!(
        command,
        PreparedCommand::Decode(_)
            | PreparedCommand::Expire(_)
            | PreparedCommand::PurgeSensitive { .. }
    ) && clipboard_hist.refresh_preview_cache()
    {
        save_history(&mut clipboard_hist, &config)?;
    }
    let recover_failed_decode = matches!(command, PreparedCommand::Decode(_));
    let output = match command {
        PreparedCommand::Store(input) => clipboard_hist
            .add_entry(&input, &config)
            .map_err(|error| with_context(error, "failed to store entry"))
            .and_then(|()| save_history(&mut clipboard_hist, &config))
            .map(|()| Output::None),
        PreparedCommand::List => Ok(Output::List),
        PreparedCommand::Decode(selection) => selection
            .indices
            .into_iter()
            .map(|index| clipboard_hist.open_entry(index, &config))
            .collect::<io::Result<_>>()
            .map(|files| Output::Entries(files, selection.separator))
            .map_err(|error| with_context(error, "failed to decode entry")),
        PreparedCommand::Delete(index) => clipboard_hist
            .delete_entry(index, &config)
            .map_err(|error| with_context(error, "failed to delete entry"))
            .and_then(|()| save_history(&mut clipboard_hist, &config))
            .map(|()| Output::None),
        PreparedCommand::PurgeSensitive { dry_run } => clipboard_hist
            .purge_sensitive(&config, dry_run)
            .map(|ids| Output::Purge { ids, dry_run })
            .map_err(|error| with_context(error, "failed to purge sensitive entries")),
        PreparedCommand::Clear => clipboard_hist
            .clear(&config)
            .map_err(|error| with_context(error, "failed to clear history"))
            .and_then(|()| save_history(&mut clipboard_hist, &config))
            .map(|()| Output::None),
        PreparedCommand::Expire(older_than) => clipboard_hist
            .expire(older_than, SystemTime::now(), &config)
            .map_err(|error| with_context(error, "failed to expire history"))
            .and_then(|()| save_history(&mut clipboard_hist, &config))
            .map(|()| Output::None),
        PreparedCommand::Last => Ok(Output::Line(clipboard_hist.last(&config))),
        PreparedCommand::SecondLast => Ok(Output::Line(clipboard_hist.second_last(&config))),
        PreparedCommand::Debug => Ok(Output::Debug),
    };

    // Recovery must finish while the lock is held. A failed decode can recover
    // missing files, but a failed write must not reimport partially deleted data.
    if !purging
        && clipboard_hist.needs_rebuild
        && config.rebuild_on_access_failure
        && (output.is_ok() || recover_failed_decode)
    {
        eprintln!("Warning: missing files detected during operation. Rebuilding database...");
        let mut rebuilt = history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, &config)
            .map_err(|error| with_context(error, "failed to rebuild history"))?;
        rebuilt
            .save(&config)
            .map_err(|error| with_context(error, "failed to save rebuilt history"))?;
    }

    // Closing the sole handle releases flock before any potentially slow output.
    drop(lock_file);
    let output = output?;
    if matches!(output, Output::None) {
        return Ok(true);
    }

    // The history is an owned snapshot, and all selected files are already open.
    // Slow consumers therefore do not prevent another process from storing.
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());
    let succeeded = write_output(
        output,
        &clipboard_hist,
        &config,
        args.header.as_deref(),
        &mut writer,
    )?;
    writer.flush()?;
    Ok(succeeded)
}

fn lock_database(config: &config::Config, create_directory: bool) -> io::Result<std::fs::File> {
    if create_directory {
        history::create_private_dir(&config.db_dir_path)
            .map_err(|error| with_context(error, "failed to create database directory"))?;
    }
    let lock_path = config.db_dir_path.join(".cliprust.lock");
    let mut lock_options = std::fs::OpenOptions::new();
    lock_options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_options.mode(0o600);
    }
    let lock_file = lock_options
        .open(lock_path)
        .map_err(|error| with_context(error, "failed to open database lock"))?;
    fs2::FileExt::lock_exclusive(&lock_file)
        .map_err(|error| with_context(error, "failed to acquire database lock"))?;
    Ok(lock_file)
}

fn load_config(path: &std::path::Path, initialize: bool) -> io::Result<config::Config> {
    match config::Config::from_file(path) {
        Ok(config) => Ok(config),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let config = config::default_config()?;
            if !initialize {
                return Ok(config);
            }
            match config.to_file(path) {
                Ok(()) => Ok(config),
                // Another process may have initialized the config meanwhile.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    config::Config::from_file(path)
                        .map_err(|error| with_context(error, "failed to read configuration"))
                }
                Err(error) => {
                    eprintln!("Warning: failed to create default configuration: {error}");
                    Ok(config)
                }
            }
        }
        Err(error) => Err(with_context(error, "failed to read configuration")),
    }
}

fn read_command(command: Commands, reader: &mut impl BufRead) -> io::Result<PreparedCommand> {
    match command {
        Commands::Store { .. } => Ok(PreparedCommand::Store(read_input(reader)?)),
        Commands::Decode {
            multiple,
            separator,
        } => {
            let indices = if multiple {
                read_selected_indices(reader)?
            } else {
                vec![get_index(&read_input(reader)?)?]
            };
            Ok(PreparedCommand::Decode(Selection {
                indices,
                separator: separator.unwrap_or_else(|| "\n".into()),
            }))
        }
        Commands::Delete => get_index(&read_input(reader)?).map(PreparedCommand::Delete),
        Commands::Panel { .. } => unreachable!("panel uses its own snapshot and selection locks"),
        Commands::List => Ok(PreparedCommand::List),
        Commands::Clear => Ok(PreparedCommand::Clear),
        Commands::Expire { older_than } => Ok(PreparedCommand::Expire(older_than)),
        Commands::PurgeSensitive { dry_run } => Ok(PreparedCommand::PurgeSensitive { dry_run }),
        Commands::Last => Ok(PreparedCommand::Last),
        Commands::SecondLast => Ok(PreparedCommand::SecondLast),
        Commands::Debug => Ok(PreparedCommand::Debug),
        Commands::Pause | Commands::Resume | Commands::Status => {
            unreachable!("recording controls are handled before reading stdin")
        }
    }
}

fn read_input(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut input = Vec::new();
    reader
        .read_to_end(&mut input)
        .map_err(|error| with_context(error, "failed to read standard input"))?;
    Ok(input)
}

fn read_selected_indices(reader: &mut impl BufRead) -> io::Result<Vec<usize>> {
    let mut indices = Vec::new();
    let mut row = Vec::new();
    while reader.read_until(b'\n', &mut row)? != 0 {
        if row != b"\n" && row != b"\r\n" {
            indices.push(get_index(&row)?);
        }
        row.clear();
    }
    if indices.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty selection",
        ));
    }
    Ok(indices)
}

fn write_output(
    output: Output,
    history: &history::ClipboardHistory,
    config: &config::Config,
    header: Option<&str>,
    writer: &mut impl Write,
) -> io::Result<bool> {
    match output {
        Output::None => {}
        Output::List => {
            if let Some(header) = header {
                writeln!(writer, "{header}")?;
            }
            history.list_entries(config, writer)?;
        }
        Output::Entries(files, separator) => {
            for (position, mut file) in files.into_iter().enumerate() {
                if position > 0 {
                    writer.write_all(separator.as_bytes())?;
                }
                io::copy(&mut file, writer)?;
            }
        }
        Output::Purge { ids, dry_run } => {
            let action = if dry_run { "Would purge" } else { "Purged" };
            let noun = if ids.len() == 1 { "entry" } else { "entries" };
            writeln!(writer, "{action} {} {noun}", ids.len())?;
            for id in ids {
                writeln!(writer, "{id}")?;
            }
        }
        Output::Line(line) => {
            if let Some(header) = header {
                writeln!(writer, "{header}")?;
            }
            match line {
                Some(line) => writeln!(writer, "{line}")?,
                None => return Ok(false),
            }
        }
        Output::Debug => {
            writeln!(writer, "{config:?}")?;
            writeln!(writer, "{history:?}")?;
        }
    }
    Ok(true)
}

fn parse_duration(value: &str) -> Result<Duration, &'static str> {
    const FORMAT: &str = "expected a positive integer followed by s, m, h, d, or w";
    let unit_start = value.find(|c: char| !c.is_ascii_digit()).ok_or(FORMAT)?;
    let (count, unit) = value.split_at(unit_start);
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 604800,
        _ => return Err(FORMAT),
    };
    if count.is_empty() {
        return Err(FORMAT);
    }
    let count: u64 = count.parse().map_err(|_| "duration is too large")?;
    if count == 0 {
        return Err(FORMAT);
    }
    count
        .checked_mul(multiplier)
        .map(Duration::from_secs)
        .ok_or("duration is too large")
}

fn get_index(input: &[u8]) -> io::Result<usize> {
    let invalid_index = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a numeric history index",
        )
    };
    let token = input
        .split(u8::is_ascii_whitespace)
        .find(|token| !token.is_empty())
        .ok_or_else(invalid_index)?;
    if !token.iter().all(u8::is_ascii_digit) {
        return Err(invalid_index());
    }
    token.iter().try_fold(0usize, |index, digit| {
        index
            .checked_mul(10)
            .and_then(|index| index.checked_add(usize::from(digit - b'0')))
            .ok_or_else(invalid_index)
    })
}

fn with_context(error: io::Error, context: &str) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {error}"))
}

fn save_history(
    history: &mut history::ClipboardHistory,
    config: &config::Config,
) -> io::Result<()> {
    history
        .save(config)
        .map_err(|error| with_context(error, "failed to save history"))
}

fn load_history(
    config: &config::Config,
    force_rebuild: bool,
) -> io::Result<history::ClipboardHistory> {
    if force_rebuild {
        eprintln!("Rebuilding database from disk files...");
        let mut hist = history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, config)?;
        hist.save(config)?;
        return Ok(hist);
    }

    match history::ClipboardHistory::from_file(&config.db_dir_path) {
        Ok(hist) => Ok(hist),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut hist =
                history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, config)?;
            hist.save(config)?;
            Ok(hist)
        }
        Err(error)
            if config.rebuild_db_on_corrupt && error.kind() == io::ErrorKind::InvalidData =>
        {
            eprintln!("Warning: db corrupt or incompatible ({error}). Rebuilding from disk...");
            let mut hist =
                history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, config)?;
            hist.save(config)?;
            Ok(hist)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{get_index, parse_duration};
    use std::io;

    #[test]
    fn expire_duration_requires_a_positive_whole_number_and_unit() {
        for (value, seconds) in [
            ("1s", 1),
            ("2m", 120),
            ("3h", 10800),
            ("4d", 345600),
            ("5w", 3024000),
            ("18446744073709551615s", u64::MAX),
        ] {
            assert_eq!(parse_duration(value).unwrap().as_secs(), seconds);
        }
        for value in [
            "",
            "0d",
            "1",
            "h",
            "-1s",
            "+1s",
            "1.5h",
            "1h30m",
            "2M",
            "18446744073709551616s",
            "18446744073709551615m",
        ] {
            assert!(parse_duration(value).is_err(), "{value}");
        }
    }

    #[test]
    fn index_ignores_binary_preview() {
        assert_eq!(get_index(b"  \t42\t\xff\x00\xfe\n").unwrap(), 42);
        assert_eq!(get_index(b"0007\nsecond selection").unwrap(), 7);
    }

    #[test]
    fn index_checks_entire_token_and_overflow() {
        for input in [
            b"".as_slice(),
            b" \t\n",
            b"12x\tpreview",
            b"-1",
            b"+1",
            b"\xff\tpreview",
            b"12\xff\tpreview",
        ] {
            assert_eq!(
                get_index(input).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let maximum = usize::MAX.to_string();
        assert_eq!(get_index(maximum.as_bytes()).unwrap(), usize::MAX);
        assert_eq!(
            get_index(format!("{maximum}0").as_bytes())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
