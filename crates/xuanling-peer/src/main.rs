//! `xuanling-peer` command line: loopback mailbox for attended agents.
//!
//! Successful commands print one JSON line on stdout (`--format text` prints a
//! human-readable form); errors print one JSON line on stderr and exit 1.
//! Idempotent no-ops (`NOT_STOPPED`, `ALREADY_ACKED`) print their JSON on
//! stdout and exit 0. `unread --format hook` always exits 0. `serve` prints a
//! single readiness line with the bound address, then one stderr JSON line
//! per frame (metadata only).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use xuanling_peer::PeerError;
use xuanling_peer::control;
use xuanling_peer::daemon::{self, Daemon};
use xuanling_peer::datadir::DataDir;
use xuanling_peer::hook;
use xuanling_peer::mailbox::{Mailbox, Summary, UNTRUSTED_LABEL};
use xuanling_peer::notify;
use xuanling_peer::schema::{Draft, Kind, Message};
use xuanling_peer::transport::{self, LoopbackTransport};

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
        #[arg(long, required_unless_present = "retry")]
        to: Option<String>,
        #[arg(long, required_unless_present = "retry")]
        kind: Option<String>,
        #[arg(long, required_unless_present = "retry")]
        title: Option<String>,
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
        #[arg(long, conflicts_with_all = ["to", "kind", "title", "body", "body_file", "refs", "in_reply_to"])]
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
    /// The command already printed what it needed to.
    Done,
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
        Ok(Output::Done) => ExitCode::SUCCESS,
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
        Command::Serve {
            dir,
            listen,
            notify,
        } => serve(&dir, &listen, notify),
        Command::Send {
            dir,
            to,
            kind,
            title,
            body_file,
            body,
            refs,
            in_reply_to,
            retry,
        } => {
            let mailbox = dir.mailbox()?;
            let transport = LoopbackTransport::default();
            let outcome = match retry {
                Some(id) => transport::retry(&mailbox, &id, &transport)?,
                None => {
                    let limit = mailbox.limits()?.max_message_bytes;
                    let body = match (body, body_file) {
                        (Some(body), _) => body,
                        (None, Some(path)) => read_body(&path, limit)?,
                        (None, None) => String::new(),
                    };
                    let draft = Draft {
                        from: String::new(),
                        to: to.unwrap_or_default(),
                        kind: Some(Kind::parse(&kind.unwrap_or_default())?),
                        title: title.unwrap_or_default(),
                        body,
                        refs,
                        in_reply_to,
                    };
                    transport::send(&mailbox, draft, &transport)?
                }
            };
            let mut value = serde_json::to_value(outcome).unwrap_or(Value::Null);
            value["ok"] = Value::Bool(true);
            Ok(Output::Json(value))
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
        Command::Mcp { dir } => {
            xuanling_peer::mcp::serve_stdio(dir.mailbox()?)?;
            Ok(Output::Done)
        }
    }
}

fn serve(dir: &DataDirArg, listen: &str, notify: bool) -> Result<Output, PeerError> {
    let mailbox = dir.mailbox()?;
    mailbox.verify()?;
    let listener = daemon::bind(listen)?;
    let addr = listener
        .local_addr()
        .map_err(|error| PeerError::storage("read listen address", &error))?;
    let mut daemon = Daemon::new(mailbox);
    if notify {
        if notify::SUPPORTED {
            daemon = daemon.on_received(Arc::new(notify::notify));
        } else {
            eprintln!(
                "{}",
                json!({
                    "event": "warning",
                    "code": "NOTIFY_UNSUPPORTED",
                    "message": "--notify is only supported on macOS; continuing without notifications",
                })
            );
        }
    }
    let daemon = Arc::new(daemon);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| PeerError::storage("start runtime", &error))?;
    runtime.block_on(async move {
        println!(
            "{}",
            json!({
                "ok": true,
                "event": "listening",
                "name": daemon.name(),
                "addr": addr.to_string(),
                "port": addr.port(),
            })
        );
        tokio::select! {
            result = daemon::run(daemon.clone(), listener) => result,
            () = shutdown_signal() => Ok(()),
        }
    })?;
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    Ok(Output::Done)
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Read a body file without buffering more than `limit + 1` bytes.
fn read_body(path: &Path, limit: usize) -> Result<String, PeerError> {
    let mut bytes = Vec::new();
    let cap = (limit as u64).saturating_add(1);
    let read = if path == Path::new("-") {
        std::io::stdin().lock().take(cap).read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path).and_then(|file| file.take(cap).read_to_end(&mut bytes))
    };
    read.map_err(|error| {
        PeerError::invalid_argument(format!("cannot read body file: {error}"))
            .with("field", "body_file")
    })?;
    if bytes.len() > limit {
        return Err(xuanling_peer::limits::too_large(limit, bytes.len()));
    }
    String::from_utf8(bytes).map_err(|_| {
        PeerError::invalid_argument("body file is not UTF-8").with("field", "body_file")
    })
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
