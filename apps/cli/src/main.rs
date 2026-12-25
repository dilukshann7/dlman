//! DLMan CLI - Command-line download manager
//!
//! A powerful CLI tool for managing downloads with multi-segment acceleration.

mod commands;
mod verify;
#[expect(dead_code, reason = "Output helpers are not yet wired into CLI commands.")]
mod output;
mod progress;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// DLMan - Modern Download Manager
#[derive(Parser)]
#[command(name = "dlman")]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
struct Cli {
    /// Data directory for DLMan
    #[arg(long, env = "DLMAN_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Output format
    #[arg(long, default_value = "human")]
    output: OutputFormat,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    #[command(subcommand)]
    command: Action,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum OutputFormat {
    Human,
    Json,
    Table,
}

#[derive(Subcommand)]
enum Action {
    /// Print a local file's SHA-256, optionally checking an expected digest (offline)
    Verify {
        /// Local file to read
        file: PathBuf,

        /// Expected SHA-256 digest (64 hexadecimal digits)
        #[arg(long, value_name = "EXPECTED")]
        sha256: Option<String>,
    },

    #[command(flatten)]
    Managed(Commands),
}

#[derive(Subcommand)]
enum Commands {
    /// Add a new download
    Add {
        /// URL to download
        url: String,

        /// Folder to save the file in (default: the current folder)
        #[arg(short, long, value_name = "FOLDER")]
        output: Option<PathBuf>,

        /// Queue ID to add to
        #[arg(short, long)]
        queue: Option<String>,

        /// Connections for this download (1-32; default from settings)
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..=32))]
        segments: Option<u32>,

        /// Start now and stay until it finishes (Ctrl+C pauses)
        #[arg(short = 'n', long)]
        now: bool,
    },

    /// List downloads
    List {
        /// Filter by status
        #[arg(short, long)]
        status: Option<String>,

        /// Filter by queue
        #[arg(short, long)]
        queue: Option<String>,

        /// Show all details
        #[arg(short, long)]
        all: bool,
    },

    /// Show download info
    Info {
        /// Download ID or URL
        id: String,
    },

    /// Pause a download
    Pause {
        /// Download ID
        id: String,
    },

    /// Resume a download
    Resume {
        /// Download ID
        id: String,
    },

    /// Cancel a download
    Cancel {
        /// Download ID
        id: String,
    },

    /// Delete a download
    Delete {
        /// Download ID
        id: String,

        /// Also delete the downloaded file
        #[arg(long)]
        with_file: bool,
    },

    /// Queue management
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },

    /// Probe a URL for information
    Probe {
        /// URLs to probe
        urls: Vec<String>,
    },

    /// Import data from JSON
    Import {
        /// Path to JSON file
        file: PathBuf,
    },

    /// Export data to JSON
    Export {
        /// Output path
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Include browser cookies and the proxy password. Do not share such a file
        #[arg(long)]
        include_secrets: bool,
    },

    /// Show/update settings
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
enum QueueAction {
    /// List all queues
    List,

    /// Create a new queue
    Create {
        /// Queue name
        name: String,

        /// Color (hex, such as "#3b82f6")
        #[arg(long, value_parser = parse_color)]
        color: Option<String>,

        /// Max concurrent downloads
        #[arg(long)]
        max_concurrent: Option<u32>,

        /// Speed limit in bytes/sec
        #[arg(long)]
        speed_limit: Option<u64>,
    },

    /// Delete a queue
    Delete {
        /// Queue ID
        id: String,
    },

    /// Run a queue and stay until it is done (Ctrl+C pauses)
    Start {
        /// Queue ID
        id: String,
    },

    /// Stop a queue
    Stop {
        /// Queue ID
        id: String,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Get a config value
    Get {
        /// Config key
        key: String,
    },

    /// Set a config value
    Set {
        /// Config key
        key: String,

        /// Config value
        value: String,
    },

    /// Show all config
    Show,

    /// Reset to defaults
    Reset,
}

/// Accept `#3b82f6`, or the same without the `#` that some shells need quoted.
fn parse_color(value: &str) -> Result<String, String> {
    let digits = value.strip_prefix('#').unwrap_or(value);
    if digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        Ok(format!("#{digits}"))
    } else {
        Err("expected six hexadecimal digits, such as #3b82f6".into())
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Action::Verify { file, sha256 } => verify::run(&file, sha256.as_deref(), cli.output),
        Action::Managed(command) => run_managed(command, cli.data_dir, cli.output),
    }
}

#[tokio::main]
async fn run_managed(
    command: Commands,
    data_dir: Option<PathBuf>,
    format: OutputFormat,
) -> Result<()> {
    // Determine data directory
    let data_dir = data_dir.unwrap_or_else(|| {
        dirs::data_dir()
            .map(|d| d.join("dlman"))
            .unwrap_or_else(|| PathBuf::from(".dlman"))
    });

    // Initialize core
    let core = dlman_core::DlmanCore::new(data_dir).await?;

    // Execute command
    match command {
        Commands::Add {
            url,
            output,
            queue,
            segments,
            now,
        } => commands::add_download(&core, &url, output, queue, segments, now, format).await?,

        Commands::List { status, queue, all } => {
            commands::list_downloads(&core, status, queue, all, format).await?
        }

        Commands::Info { id } => commands::show_info(&core, &id, format).await?,

        Commands::Pause { id } => commands::pause_download(&core, &id, format).await?,

        Commands::Resume { id } => commands::resume_download(&core, &id, format).await?,

        Commands::Cancel { id } => commands::cancel_download(&core, &id, format).await?,

        Commands::Delete { id, with_file } => {
            commands::delete_download(&core, &id, with_file, format).await?
        }

        Commands::Queue { action } => commands::queue_action(&core, action, format).await?,

        Commands::Probe { urls } => commands::probe_urls(&core, urls, format).await?,

        Commands::Import { file } => commands::import_data(&core, file, format).await?,

        Commands::Export { output, include_secrets } => {
            commands::export_data(&core, output, include_secrets, format).await?
        }

        Commands::Config { action } => commands::config_action(&core, action, format).await?,

        Commands::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(shell, &mut Cli::command(), "dlman", &mut std::io::stdout());
        }
    }

    Ok(())
}
