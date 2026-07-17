mod config;
mod history;
use clap::Parser;
use clap::Subcommand;
use config::ThumbMode;
use std::io::Read;
use std::io::Write;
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
    Store,
    List,
    Decode,
    Delete,
    Clear,
    Last,
    SecondLast,
    Debug,
}

fn main() {
    let args = Cli::parse();
    let mut config_path = config::default_config_path();
    if let Some(ref path) = args.config {
        config_path = path.clone();
    }
    if !config_path.exists() {
        let default_config = config::default_config();
        default_config.to_file(&config_path);
    }
    let mut config = config::Config::from_file(&config_path);
    config.cli_override(&args);

    if let Err(e) = std::fs::create_dir_all(&config.db_dir_path) {
        eprintln!("Error: failed to create database directory: {}", e);
        std::process::exit(1);
    }
    let lock_path = config.db_dir_path.join(".cliprust.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .expect("Failed to open lock file");
    fs2::FileExt::lock_exclusive(&lock_file).expect("Failed to acquire lock");

    let mut clipboard_hist = match load_history(&config, args.rebuild_db) {
        Ok(hist) => hist,
        Err(e) => {
            eprintln!("Error: failed to load history: {}", e);
            std::process::exit(1);
        }
    };

    let mut failed = false;

    match args.cmd {
        Commands::Store => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            if input.is_empty() || input.iter().all(|&b| b.is_ascii_whitespace()) {
                std::process::exit(1);
            }
            if let Err(e) = clipboard_hist.add_entry(input, &config) {
                eprintln!("Error: failed to store entry: {}", e);
                std::process::exit(1);
            }
            if let Err(e) = clipboard_hist.to_file(&config.db_dir_path) {
                eprintln!("Error: failed to save history: {}", e);
                std::process::exit(1);
            }
        }
        Commands::List => {
            if let Some(header) = &args.header {
                println!("{}", header);
            }
            clipboard_hist.list_entries(&config);
        }
        Commands::Decode => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            let input = String::from_utf8(input).unwrap();
            match get_index(input) {
                Ok(index) => {
                    let result = clipboard_hist.get_entry(index, &config);
                    if let Ok(bytes) = result {
                        std::io::stdout().write_all(&bytes).unwrap();
                    } else {
                        failed = true;
                    }
                }
                Err(_) => std::process::exit(1),
            }
        }
        Commands::Delete => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            let input = String::from_utf8(input).unwrap();
            match get_index(input) {
                Ok(index) => {
                    clipboard_hist.delete_entry(index, &config);
                    if let Err(e) = clipboard_hist.to_file(&config.db_dir_path) {
                        eprintln!("Error: failed to save history: {}", e);
                        std::process::exit(1);
                    }
                }
                Err(_) => std::process::exit(1),
            }
        }
        Commands::Clear => {
            clipboard_hist.clear(&config);
            if let Err(e) = clipboard_hist.to_file(&config.db_dir_path) {
                eprintln!("Error: failed to save history: {}", e);
                std::process::exit(1);
            }
        }
        Commands::Last => {
            if let Some(header) = &args.header {
                println!("{}", header);
            }
            match clipboard_hist.last(&config) {
                Some(result) => println!("{}", result),
                None => failed = true,
            }
        }
        Commands::SecondLast => {
            if let Some(header) = &args.header {
                println!("{}", header);
            }
            match clipboard_hist.second_last(&config) {
                Some(result) => println!("{}", result),
                None => failed = true,
            }
        }
        Commands::Debug => {
            println!("{:?}", config);
            println!("{:?}", clipboard_hist);
        }
    }

    if clipboard_hist.needs_rebuild && config.rebuild_on_access_failure {
        eprintln!("Warning: missing files detected during operation. Rebuilding database...");
        match history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, &config) {
            Ok(rebuilt) => {
                if let Err(e) = rebuilt.to_file(&config.db_dir_path) {
                    eprintln!("Error: failed to save rebuilt history: {}", e);
                }
            }
            Err(e) => eprintln!("Error: failed to rebuild history: {}", e),
        }
    }

    if failed {
        std::process::exit(1);
    }
}

fn get_index(input: String) -> Result<usize, ()> {
    let mut input = input.split_whitespace();
    let input = input.next();
    if let Some(input) = input {
        input.parse().map_err(|_| ())
    } else {
        Err(())
    }
}

fn load_history(
    config: &config::Config,
    force_rebuild: bool,
) -> Result<history::ClipboardHistory, Box<dyn std::error::Error>> {
    if force_rebuild {
        eprintln!("Rebuilding database from disk files...");
        let hist = history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, config)?;
        hist.to_file(&config.db_dir_path)?;
        return Ok(hist);
    }

    match history::ClipboardHistory::from_file(&config.db_dir_path) {
        Ok(hist) => Ok(hist),
        Err(e) => {
            if config.rebuild_db_on_corrupt {
                eprintln!(
                    "Warning: db corrupt or incompatible ({}). Rebuilding from disk...",
                    e
                );
                let hist =
                    history::ClipboardHistory::rebuild_from_dir(&config.db_dir_path, config)?;
                hist.to_file(&config.db_dir_path)?;
                Ok(hist)
            } else {
                Err(e)
            }
        }
    }
}
