//! `xuanling-peer` command line: loopback mailbox for attended agents.
//!
//! Successful commands print one JSON line on stdout (`--format text` prints a
//! human-readable form); errors print one JSON line on stderr and exit 1.
//! Idempotent no-ops (`NOT_STOPPED`, `ALREADY_ACKED`, `DUPLICATE_OK`) print
//! their JSON on stdout and exit 0. `unread --format hook` always exits 0.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use xuanling_peer::PeerError;
use xuanling_peer::control;
use xuanling_peer::datadir::DataDir;
use xuanling_peer::hook;
use xuanling_peer::mailbox::{Mailbox, Summary, UNTRUSTED_LABEL};
use xuanling_peer::schema::Message;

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

impl DataDirArg {
    fn dir(&self) -> DataDir {
        DataDir::new(&self.data_dir)
    }

    fn mailbox(&self) -> Result<Mailbox, PeerError> {
        Mailbox::open(self.dir())
    }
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
        /// Retry delivery of an existing outgoing message id.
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

/// What a command prints on success.
enum Output {
    Json(Value),
    Text(String),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Unread {
        dir,
        format: OutputFormat::Hook,
    } = &cli.command
    {
        let unread = dir.mailbox().and_then(|mailbox| mailbox.unread());
        println!("{}", hook::render(&unread));
        return ExitCode::SUCCESS;
    }
    match run(cli.command) {
        Ok(Output::Json(value)) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Ok(Output::Text(text)) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) if error.code.is_benign() => {
            let mut value = error.to_json();
            value["ok"] = Value::Bool(true);
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}", error.to_json());
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<Output, PeerError> {
    match command {
        Command::Init { dir, name } => {
            let identity = Mailbox::init(dir.dir(), &name)?;
            Ok(Output::Json(json!({
                "ok": true,
                "name": identity.name,
                "data_dir": dir.data_dir.display().to_string(),
            })))
        }
        Command::Peers {
            command: PeersCommand::Add { dir, name, addr },
        } => {
            let addr = dir.mailbox()?.add_peer(&name, &addr)?;
            Ok(Output::Json(
                json!({"ok": true, "name": name, "addr": addr}),
            ))
        }
        Command::Peers {
            command: PeersCommand::List { dir },
        } => {
            let peers = dir.mailbox()?.peers()?;
            Ok(Output::Json(json!({"ok": true, "peers": peers.peers})))
        }
        Command::List { dir, all, format } => {
            let list = dir.mailbox()?.list(all)?;
            Ok(match format {
                OutputFormat::Text => Output::Text(summaries_text(&list)),
                _ => Output::Json(json!({"ok": true, "count": list.len(), "messages": list})),
            })
        }
        Command::Read { dir, id, format } => {
            let message = dir.mailbox()?.read(&id)?;
            Ok(match format {
                OutputFormat::Text => Output::Text(message_text(&message)),
                _ => Output::Json(json!({
                    "ok": true,
                    "notice": UNTRUSTED_LABEL,
                    "message": message,
                })),
            })
        }
        Command::Ack { dir, id } => {
            dir.mailbox()?.ack(&id)?;
            Ok(Output::Json(json!({"ok": true, "id": id, "acked": true})))
        }
        Command::Unread { dir, format } => {
            let unread = dir.mailbox()?.unread()?;
            Ok(match format {
                OutputFormat::Text => Output::Text(summaries_text(&unread)),
                _ => Output::Json(json!({"ok": true, "count": unread.len(), "messages": unread})),
            })
        }
        Command::Verify { dir } => {
            let report = dir.mailbox()?.verify()?;
            Ok(Output::Json(
                serde_json::to_value(report).unwrap_or(Value::Null),
            ))
        }
        Command::Stop { dir, reason } => {
            let outcome = control::stop(&dir.dir(), reason)?;
            let mut value = serde_json::to_value(outcome).unwrap_or(Value::Null);
            value["ok"] = Value::Bool(true);
            Ok(Output::Json(value))
        }
        Command::Resume { dir } => {
            let outcome = control::resume(&dir.dir())?;
            let mut value = serde_json::to_value(outcome).unwrap_or(Value::Null);
            value["ok"] = Value::Bool(true);
            Ok(Output::Json(value))
        }
        Command::Serve { .. } => Err(PeerError::not_implemented("serve")),
        Command::Send { .. } => Err(PeerError::not_implemented("send")),
        Command::Mcp { .. } => Err(PeerError::not_implemented("mcp")),
    }
}

fn summaries_text(list: &[Summary]) -> String {
    if list.is_empty() {
        return "(no messages)".to_string();
    }
    list.iter()
        .map(|summary| {
            format!(
                "{}  {:<8} {} -> {}  [{}]  {}{}",
                summary.id,
                summary.direction.as_str(),
                summary.from,
                summary.to,
                summary.kind.as_str(),
                hook::sanitize_title(&summary.title),
                if summary.acked { "  (acked)" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn message_text(message: &Message) -> String {
    let mut out = format!("----- BEGIN {UNTRUSTED_LABEL} -----\n");
    out.push_str(&format!("id: {}\n", message.id));
    out.push_str(&format!("from: {}\n", message.from));
    out.push_str(&format!("to: {}\n", message.to));
    out.push_str(&format!("kind: {}\n", message.kind.as_str()));
    out.push_str(&format!(
        "title: {}\n",
        hook::sanitize_title(&message.title)
    ));
    out.push_str(&format!("created_at: {}\n", message.created_at));
    if let Some(parent) = &message.in_reply_to {
        out.push_str(&format!("in_reply_to: {parent}\n"));
    }
    for reference in &message.refs {
        out.push_str(&format!("ref: {}\n", hook::sanitize_title(reference)));
    }
    out.push('\n');
    out.push_str(&message.body);
    if !message.body.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("----- END {UNTRUSTED_LABEL} -----"));
    out
}
