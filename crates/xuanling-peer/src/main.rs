//! `xuanling-peer` command line: loopback mailbox for attended agents.
//!
//! Successful commands print one JSON line on stdout (`--format text` prints a
//! human-readable form); diagnostics and errors go to stderr.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::Value;
use xuanling_peer::PeerError;

#[derive(Debug, Parser)]
#[command(
    name = "xuanling-peer",
    version,
    about = "Loopback mailbox for attended agents (information exchange only)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Args)]
struct DataDirArg {
    /// Mailbox data directory (one identity per directory).
    #[arg(long)]
    data_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Json,
    Text,
    Hook,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a mailbox data directory for one identity.
    Init {
        #[command(flatten)]
        dir: DataDirArg,
        /// Identity name of this mailbox.
        #[arg(long)]
        name: String,
    },
    /// Manage registered peers.
    Peers {
        #[command(subcommand)]
        command: PeersCommand,
    },
    /// Receive messages on a loopback address until interrupted.
    Serve {
        #[command(flatten)]
        dir: DataDirArg,
        /// Loopback address to listen on, e.g. 127.0.0.1:0.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: String,
        /// Show a macOS desktop notification (sender, kind, title only).
        #[arg(long)]
        notify: bool,
    },
    /// Send one message to a registered peer.
    Send {
        #[command(flatten)]
        dir: DataDirArg,
        #[arg(long)]
        to: String,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        title: String,
        /// Read the body from this file (`-` for stdin).
        #[arg(long, conflicts_with = "body")]
        body_file: Option<PathBuf>,
        /// Inline body text.
        #[arg(long)]
        body: Option<String>,
        /// Reference strings (paths, URLs, ids); repeatable.
        #[arg(long = "ref")]
        refs: Vec<String>,
        #[arg(long)]
        in_reply_to: Option<String>,
        /// Reuse an existing outgoing message id (retry after PEER_UNREACHABLE).
        #[arg(long)]
        retry: Option<String>,
    },
    /// List message metadata (never bodies).
    List {
        #[command(flatten)]
        dir: DataDirArg,
        /// Include acknowledged and outgoing messages.
        #[arg(long)]
        all: bool,
        #[arg(long, value_enum, default_value = "json")]
        format: OutputFormat,
    },
    /// Print one full message, labelled as external data.
    Read {
        #[command(flatten)]
        dir: DataDirArg,
        id: String,
        #[arg(long, value_enum, default_value = "json")]
        format: OutputFormat,
    },
    /// Acknowledge a received message, releasing inbox capacity.
    Ack {
        #[command(flatten)]
        dir: DataDirArg,
        id: String,
    },
    /// Summarize unread messages (`--format hook` prints one metadata line).
    Unread {
        #[command(flatten)]
        dir: DataDirArg,
        #[arg(long, value_enum, default_value = "json")]
        format: OutputFormat,
    },
    /// Verify the hash-chained log.
    Verify {
        #[command(flatten)]
        dir: DataDirArg,
    },
    /// Emergency stop: refuse sending and receiving until `resume`.
    Stop {
        #[command(flatten)]
        dir: DataDirArg,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Clear an emergency stop.
    Resume {
        #[command(flatten)]
        dir: DataDirArg,
    },
    /// Serve the mailbox tools over MCP stdio.
    Mcp {
        #[command(flatten)]
        dir: DataDirArg,
    },
}

#[derive(Debug, Subcommand)]
enum PeersCommand {
    /// Register a peer name and its loopback address.
    Add {
        #[command(flatten)]
        dir: DataDirArg,
        name: String,
        /// Loopback address of the peer's `serve`, e.g. 127.0.0.1:47811.
        #[arg(long)]
        addr: String,
    },
    /// List registered peers.
    List {
        #[command(flatten)]
        dir: DataDirArg,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(Some(line)) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.to_json());
            if error.code.is_benign() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run(command: Command) -> Result<Option<Value>, PeerError> {
    let name = match command {
        Command::Init { .. } => "init",
        Command::Peers { .. } => "peers",
        Command::Serve { .. } => "serve",
        Command::Send { .. } => "send",
        Command::List { .. } => "list",
        Command::Read { .. } => "read",
        Command::Ack { .. } => "ack",
        Command::Unread { .. } => "unread",
        Command::Verify { .. } => "verify",
        Command::Stop { .. } => "stop",
        Command::Resume { .. } => "resume",
        Command::Mcp { .. } => "mcp",
    };
    Err(PeerError::not_implemented(name))
}
