mod config;
mod file_preview;
mod history;
mod panel;
mod sensitive;
use clap::Parser;
use clap::Subcommand;
use config::ThumbMode;
use std::io::{self, Read, Write};
use std::path::PathBuf;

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
    /// Open the searchable GTK clipboard picker
    Panel {
        /// Print the selected history ID instead of copying the original
        #[arg(long)]
        print_id: bool,
    },
    List,
    Decode,
    Delete,
    /// Delete indexed entries whose original text contains recognizable credentials
    PurgeSensitive {
        /// Report matching IDs without deleting entries
        #[arg(long)]
        dry_run: bool,
    },
    Clear,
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

enum PreparedCommand {
    Store(Vec<u8>),
    List,
    Decode(usize),
    Delete(usize),
    PurgeSensitive { dry_run: bool },
    Clear,
    Last,
    SecondLast,
    Debug,
}

enum Output {
    None,
    List,
    Entry(std::fs::File),
    Purge { ids: Vec<usize>, dry_run: bool },
    Line(Option<String>),
    Debug,
}

fn run(args: Cli) -> io::Result<bool> {
    // wl-paste --watch binds this state to the offered clipboard contents,
    // including x-kde-passwordManagerHint. Resolve marked input before any
    // configuration or database access. Only a finished summary leaves here.
    let marked_summary = match args.cmd {
        Commands::Store { count_marked }
            if std::env::var_os("CLIPBOARD_STATE").is_some_and(|state| state == "sensitive") =>
        {
            if !count_marked {
                return Ok(true);
            }
            let Some(summary) = sensitive::count_marked(&mut io::stdin().lock())? else {
                return Ok(true);
            };
            Some(summary)
        }
        _ => None,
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
    let mut config = load_config(&config_path, !purging).map_err(|error| {
        if purging {
            // A TOML parsing error may quote the malformed configuration.
            io::Error::new(error.kind(), "failed to read purge configuration")
        } else {
            error
        }
    })?;
    config.cli_override(&args)?;
    config.validate()?;

    if let Commands::Panel { print_id } = args.cmd {
        return panel::run(&config, &config_path, print_id, args.rebuild_db);
    }

    // A pipeline's producer may also need the database lock. Consume all input
    // before taking it so commands such as `list | delete` cannot deadlock.
    let command = match marked_summary {
        Some(summary) => PreparedCommand::Store(summary.into_bytes()),
        None => read_command(args.cmd, &mut io::stdin().lock())?,
    };
    if let PreparedCommand::Store(input) = &command {
        if input.is_empty() || input.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }
    }

    let lock_file = lock_database(&config, !purging)?;
    let mut clipboard_hist = if purging {
        history::ClipboardHistory::from_file(&config.db_dir_path).map_err(|error| {
            io::Error::new(
                error.kind(),
                "purge-sensitive requires readable, valid history metadata",
            )
        })
    } else {
        load_history(&config, args.rebuild_db)
    }
    .map_err(|error| with_context(error, "failed to load history"))?;
    // Upgrade legacy preview metadata once, under the same lock and atomic
    // write policy as other changes. Later commands reuse the classification.
    // Content files are never read or changed by this metadata-only migration.
    if !purging
        && !matches!(command, PreparedCommand::Decode(_))
        && clipboard_hist.refresh_preview_cache()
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
        PreparedCommand::Decode(index) => clipboard_hist
            .open_entry(index, &config)
            .map(Output::Entry)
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

    // The history is an owned snapshot, and decode's file is already open.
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
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory
            .create(&config.db_dir_path)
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

fn read_command(command: Commands, reader: &mut impl Read) -> io::Result<PreparedCommand> {
    match command {
        Commands::Store { .. } | Commands::Decode | Commands::Delete => {
            let mut input = Vec::new();
            reader
                .read_to_end(&mut input)
                .map_err(|error| with_context(error, "failed to read standard input"))?;
            match command {
                Commands::Store { .. } => Ok(PreparedCommand::Store(input)),
                Commands::Decode => get_index(&input).map(PreparedCommand::Decode),
                Commands::Delete => get_index(&input).map(PreparedCommand::Delete),
                _ => unreachable!(),
            }
        }
        Commands::Panel { .. } => unreachable!("panel uses its own snapshot and selection locks"),
        Commands::List => Ok(PreparedCommand::List),
        Commands::Clear => Ok(PreparedCommand::Clear),
        Commands::PurgeSensitive { dry_run } => Ok(PreparedCommand::PurgeSensitive { dry_run }),
        Commands::Last => Ok(PreparedCommand::Last),
        Commands::SecondLast => Ok(PreparedCommand::SecondLast),
        Commands::Debug => Ok(PreparedCommand::Debug),
    }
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
        Output::Entry(mut file) => {
            io::copy(&mut file, writer)?;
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
    use super::get_index;
    use std::io;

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
