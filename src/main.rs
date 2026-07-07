mod integration;

use std::fs::{OpenOptions, create_dir_all, read_dir, remove_file};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, Subcommand};
use muster_core::{AgentState, PaneId};
use muster_proto::{ClientAction, Request, socket_dir, socket_path, to_line};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "muster")]
#[command(about = "Terminal multiplexer", version)]
struct Cli {
    #[arg(long, default_value = "main")]
    session: String,

    #[arg(long)]
    headless_smoke: Option<String>,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    Server {
        #[arg(long)]
        session: Option<String>,
    },
    Attach {
        #[arg(long)]
        session: Option<String>,
    },
    KillServer {
        #[arg(long)]
        session: Option<String>,
    },
    /// Opens the standalone Git diff TUI for the current working directory.
    Diff {
        rev: Option<String>,
    },
    Ls,
    /// Reports this pane's agent status to the server (used by hook
    /// integrations and can be called manually). Pane/socket default to
    /// the `MUSTER_PANE_ID` / `MUSTER_SOCK` environment variables injected
    /// into every muster pane.
    Report {
        #[arg(long)]
        state: String,
        #[arg(long)]
        pane: Option<u64>,
        #[arg(long)]
        sock: Option<PathBuf>,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Installs hook integrations for a supported agent.
    Integration {
        #[command(subcommand)]
        command: IntegrationCommand,
    },
}

#[derive(Debug, Subcommand)]
enum IntegrationCommand {
    /// Idempotently wires up `muster report` in the agent's hook config.
    Install {
        /// Agent to install hooks for. Only `claude` is currently supported.
        agent: String,
    },
}

fn main() {
    if let Err(err) = run() {
        let _ = writeln!(io::stderr(), "muster: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    install_panic_hook();
    let cli = Cli::parse();
    if let Some(command) = cli.headless_smoke {
        init_tracing()?;
        let output = muster_client::headless_smoke(&command)?;
        print!("{output}");
        io::stdout().flush()?;
        return Ok(());
    }

    match cli.command {
        Some(CliCommand::Server { session }) => {
            let session = session.unwrap_or(cli.session);
            init_server_tracing(&session)?;
            run_server(&session)?;
        }
        Some(CliCommand::Attach { session }) => {
            init_tracing()?;
            let session = session.unwrap_or(cli.session);
            attach(&session)?;
        }
        Some(CliCommand::KillServer { session }) => {
            init_tracing()?;
            let session = session.unwrap_or(cli.session);
            kill_server(&session)?;
        }
        Some(CliCommand::Diff { rev }) => {
            init_tracing()?;
            muster_client::run_diff_tui(rev.as_deref())?;
        }
        Some(CliCommand::Ls) => {
            init_tracing()?;
            list_sessions()?;
        }
        Some(CliCommand::Report {
            state,
            pane,
            sock,
            agent,
        }) => {
            run_report(&state, pane, sock, agent)?;
        }
        Some(CliCommand::Integration { command }) => match command {
            IntegrationCommand::Install { agent } => run_integration_install(&agent)?,
        },
        None => {
            init_tracing()?;
            auto_attach(&cli.session)?;
        }
    }
    Ok(())
}

fn auto_attach(session: &str) -> anyhow::Result<()> {
    if !server_is_reachable(session) {
        remove_stale_socket(session)?;
        spawn_detached_server(session)?;
        wait_for_server(session).with_context(|| format!("wait for server session {session}"))?;
    }
    attach(session)
}

fn attach(session: &str) -> anyhow::Result<()> {
    let path = socket_path(session);
    muster_client::run_attached_tui(&path).with_context(|| format!("attach {}", path.display()))
}

fn kill_server(session: &str) -> anyhow::Result<()> {
    let path = socket_path(session);
    let mut stream =
        UnixStream::connect(&path).with_context(|| format!("connect {}", path.display()))?;
    let line = to_line(&Request::Action {
        action: ClientAction::KillServer,
    })?;
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// `muster report --state <working|blocked|done|idle> [--pane N] [--sock
/// PATH] [--agent NAME]`: sends one `AgentReport` line to the server and
/// exits. Pane/socket default to the `MUSTER_PANE_ID` / `MUSTER_SOCK`
/// environment variables injected into every muster pane.
fn run_report(
    state: &str,
    pane: Option<u64>,
    sock: Option<PathBuf>,
    agent: Option<String>,
) -> anyhow::Result<()> {
    let state: AgentState = state
        .parse()
        .map_err(|error| anyhow::anyhow!("{error}"))
        .with_context(|| format!("invalid --state `{state}`"))?;
    let pane = match pane {
        Some(raw) => PaneId::new(raw),
        None => {
            let raw = std::env::var("MUSTER_PANE_ID")
                .context("MUSTER_PANE_ID is not set; pass --pane or run inside a muster pane")?;
            PaneId::new(
                raw.parse()
                    .with_context(|| format!("invalid MUSTER_PANE_ID `{raw}`"))?,
            )
        }
    };
    let sock_path = match sock {
        Some(path) => path,
        None => {
            let raw = std::env::var_os("MUSTER_SOCK")
                .context("MUSTER_SOCK is not set; pass --sock or run inside a muster pane")?;
            PathBuf::from(raw)
        }
    };

    let mut stream = UnixStream::connect(&sock_path)
        .with_context(|| format!("connect {}", sock_path.display()))?;
    let line = to_line(&Request::AgentReport { pane, state, agent })?;
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// `muster integration install <agent>`: currently only `claude` is
/// supported.
fn run_integration_install(agent: &str) -> anyhow::Result<()> {
    match agent {
        "claude" => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            let outcome = integration::install_claude_hooks(Path::new(&home))?;
            println!("{}", outcome.message());
            Ok(())
        }
        other => {
            anyhow::bail!("unsupported integration agent `{other}` (only `claude` is supported)")
        }
    }
}

fn list_sessions() -> anyhow::Result<()> {
    let dir = socket_dir();
    if !dir.exists() {
        return Ok(());
    }
    for entry in read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("sock")
            && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
        {
            println!("{stem}");
        }
    }
    Ok(())
}

fn run_server(session: &str) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(muster_server::run_server(session.to_string()))?;
    Ok(())
}

fn server_is_reachable(session: &str) -> bool {
    UnixStream::connect(socket_path(session)).is_ok()
}

fn remove_stale_socket(session: &str) -> anyhow::Result<()> {
    let path = socket_path(session);
    if path.exists() {
        remove_file(&path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    Ok(())
}

fn wait_for_server(session: &str) -> anyhow::Result<()> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if server_is_reachable(session) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!("server did not create socket")
}

fn spawn_detached_server(session: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("resolve current executable")?;
    let mut command = Command::new(exe);
    command
        .arg("server")
        .arg("--session")
        .arg(session)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("spawn detached server")?;
    Ok(())
}

fn init_tracing() -> anyhow::Result<()> {
    let Ok(level) = std::env::var("MUSTER_LOG") else {
        return Ok(());
    };

    let log_path = log_path().context("resolve log path")?;
    if let Some(parent) = log_path.parent() {
        create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(level))
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .try_init()
        .map_err(|error| anyhow::anyhow!("initialize tracing subscriber: {error}"))?;

    Ok(())
}

fn init_server_tracing(session: &str) -> anyhow::Result<()> {
    let log_path = server_log_path(session).context("resolve server log path")?;
    if let Some(parent) = log_path.parent()
        && create_dir_all(parent).is_err()
    {
        return Ok(());
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&log_path) else {
        return Ok(());
    };

    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(
            std::env::var("MUSTER_LOG").unwrap_or_else(|_| "info".to_string()),
        ))
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .try_init();

    Ok(())
}

fn log_path() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("muster")
        .join("muster.log"))
}

fn server_log_path(session: &str) -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("muster")
        .join(format!("server-{session}.log")))
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        muster_client::restore_terminal();
        let _ = writeln!(io::stderr(), "{info}");
    }));
}
