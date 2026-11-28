use std::path::PathBuf;

use anyhow::bail;
use c6_worker::{ConnState, Identity, conn, enroll, identity};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// carbon6 worker: runs agent sessions on this machine for the head.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Where the worker keeps its identity and caches.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Enroll with a head using a token from the web UI or `c6h enroll-token`.
    Enroll {
        token: String,
        /// Replace an existing identity.
        #[arg(long)]
        force: bool,
        /// Reach the head at this `host` or `host:port` instead of the
        /// address in the token (the head's certificate is still checked
        /// against the token's name).
        #[arg(long, value_name = "HOST[:PORT]")]
        head: Option<String>,
    },
    /// Attach to the head and serve until interrupted.
    Run,
    /// Show this worker's identity.
    Status,
    /// Install an update this daemon downloaded (run as root by
    /// `c6w-update.service`; docs/updates.md §6).
    #[command(hide = true)]
    UpdateInstall { dir: PathBuf },
    /// A Claude Code session's `PreToolUse` hook: lets a call run only if
    /// its tool is one of `allowed` or carbon6's, else refuses it (exit 2,
    /// the reason on stderr; docs/background.md §4).
    #[command(hide = true)]
    ClaudeGuard { allowed: Vec<String> },
    /// Advisory polling feedback, independent of the permission hook.
    #[command(hide = true)]
    ClaudePolling { root: PathBuf },
    /// End the native loop after a successful wait subscription.
    #[command(hide = true)]
    ClaudeWait,
    /// Deterministic native project-capability reminder (command hook).
    #[command(hide = true)]
    ClaudeCapability { policy: String },
    /// Run a command under this worker's build/test admission manager.
    Lease {
        #[command(subcommand)]
        command: LeaseCommand,
    },
    /// Documented Claude Code Bash admission hook (JSON on stdin/stdout).
    #[command(hide = true)]
    LeaseHook {
        #[arg(long)]
        cli: PathBuf,
    },
}

#[derive(Subcommand)]
enum LeaseCommand {
    Run {
        #[arg(long)]
        namespace: Option<PathBuf>,
        #[arg(required = true, last = true)]
        command: Vec<std::ffi::OsString>,
    },
}

/// Set when the worker exits to be started again (an update, or a version
/// rolled back): it exits with the restart code once its runtime has shut
/// down.
static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn main() -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let r = rt.block_on(run());
    // Shutting the runtime down drops what its sessions were doing:
    // foreground commands and Claude Code processes it doesn't hold stop
    // with it; held background commands go on (docs/restarts.md).
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
    if RESTART.load(std::sync::atomic::Ordering::SeqCst) {
        restart();
    }
    r
}

async fn run() -> anyhow::Result<()> {
    // The exact version this build is (docs/updates.md).
    c6_core::set_build(option_env!("C6_BUILD_VERSION"));
    let cli = Cli::parse();
    // Before logging starts: Claude Code reads the hook's output.
    if let Command::ClaudeGuard { allowed } = &cli.command {
        claude_guard(allowed);
    }
    if let Command::ClaudeCapability { policy } = &cli.command {
        claude_capability(policy);
    }
    if let Command::LeaseHook { cli: backend } = &cli.command {
        use std::io::Read;
        let result = async {
            let mut input = String::new();
            std::io::stdin().take(64 * 1024).read_to_string(&mut input)?;
            let socket = std::env::var_os(c6_worker::lease_bridge::SOCKET_ENV)
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("local worker lease endpoint is not configured"))?;
            let session = std::env::var(c6_worker::lease_bridge::SESSION_ENV)?;
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                c6_worker::lease_bridge::hook(&socket, &session, backend, &std::env::current_exe()?, &input),
            )
            .await
            .map_err(|_| anyhow::anyhow!("lease hook timed out; command was not started"))?
        }
        .await;
        match result {
            Ok(output) => {
                println!("{output}");
                std::process::exit(0);
            }
            Err(error) => {
                eprintln!("Build admission blocked: {error}");
                std::process::exit(2);
            }
        }
    }
    if let Command::ClaudePolling { root } = &cli.command {
        use std::io::Read;
        let mut input = String::new();
        let _ = std::io::stdin().read_to_string(&mut input);
        if let Err(note) = c6_worker::claude_code::polling_guard(root, &input) {
            eprintln!("{note}");
            std::process::exit(2);
        }
        std::process::exit(0);
    }
    if let Command::ClaudeWait = &cli.command {
        use std::io::Read;
        let mut input = String::new();
        let _ = std::io::stdin().read_to_string(&mut input);
        println!("{}", c6_worker::claude_code::wait_hook(&input));
        std::process::exit(0);
    }
    tracing_subscriber::fmt().with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let state_dir = cli.state_dir.unwrap_or_else(identity::default_state_dir);

    match cli.command {
        Command::Enroll { token, force, head } => {
            if Identity::exists(&state_dir) && !force {
                bail!("already enrolled (identity in {}); pass --force to replace it", identity::identity_dir(&state_dir).display());
            }
            let id = enroll::enroll_via(&token, head.as_deref()).await?;
            id.save(&state_dir)?;
            println!("enrolled as {} ({}) with head {}", id.meta.worker_name, id.meta.worker_id, id.meta.head_url);
            println!("start the worker with: c6w run");
            Ok(())
        }
        Command::Run => {
            let worker = c6_worker::Worker::open(&state_dir, Identity::load(&state_dir)?).await?;
            let (state_tx, _state_rx) = watch::channel(ConnState::Connecting);
            let stop = CancellationToken::new();
            let token = stop.clone();
            // Ctrl-C, or SIGTERM from systemd, launchd or `docker stop`.
            let mut term = signal(SignalKind::terminate())?;
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                token.cancel();
            });
            match conn::run(worker.clone(), state_tx, stop).await {
                // This version was rolled back: the previous one runs after a restart.
                Err(e) if e.is::<c6_worker::update::RolledBack>() => {
                    eprintln!("{e}");
                    RESTART.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(());
                }
                r => r?,
            }
            // Updated (docs/updates.md): the service manager starts the new version.
            if worker.update.restart_requested() {
                RESTART.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
        Command::UpdateInstall { dir } => {
            let r = c6_core::update::install_requested(&dir, c6_core::build(), c6_core::update::RELEASE_KEYS);
            match r {
                Ok(m) => {
                    println!("{m}");
                    Ok(())
                }
                Err(e) => anyhow::bail!(e),
            }
        }
        Command::ClaudeGuard { .. } => unreachable!("handled above"),
        Command::ClaudeCapability { .. } => unreachable!("handled above"),
        Command::LeaseHook { .. } => unreachable!("handled above"),
        Command::Lease { command: LeaseCommand::Run { namespace, command } } => {
            let socket =
                std::env::var_os(c6_worker::lease_bridge::SOCKET_ENV).map(PathBuf::from).unwrap_or_else(|| state_dir.join("lease.sock"));
            let session = std::env::var(c6_worker::lease_bridge::SESSION_ENV).unwrap_or_else(|_| "local-wrapper".into());
            c6_worker::lease_bridge::run(&socket, &session, namespace, &command).await
        }
        Command::ClaudePolling { .. } | Command::ClaudeWait => unreachable!("handled above"),
        Command::Status => {
            let id = Identity::load(&state_dir)?;
            println!("worker:  {} ({})", id.meta.worker_name, id.meta.worker_id);
            println!("head:    {}", id.meta.head_url);
            println!("state:   {}", state_dir.display());
            Ok(())
        }
    }
}

/// Exits so the new version runs: with the restart code under a service
/// manager (systemd, launchd), else by running it in this process's place.
fn restart() -> ! {
    let supervised = ["INVOCATION_ID", "XPC_SERVICE_NAME", "LAUNCHD_SOCKET"].iter().any(|v| std::env::var_os(v).is_some_and(|x| x != "0"));
    // As it was started (a brew symlink now points at the new version).
    if !supervised && let Some(exe) = std::env::args_os().next() {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(exe).args(std::env::args_os().skip(1)).exec();
        eprintln!("restarting: {err}");
    }
    std::process::exit(c6_core::update::RESTART_CODE)
}

/// Runs the guard on the hook's input and exits: 0 lets the call run, 2
/// refuses it with the reason on stderr (also when the input can't be read).
fn claude_guard(allowed: &[String]) -> ! {
    use std::io::Read;
    let mut input = String::new();
    let verdict = match std::io::stdin().read_to_string(&mut input) {
        Ok(_) => c6_worker::claude_code::guard(allowed, &input),
        Err(e) => Err(format!("carbon6 could not read this tool call ({e}), so it is not run")),
    };
    match verdict {
        Ok(()) => std::process::exit(0),
        Err(reason) => {
            eprintln!("{reason}");
            std::process::exit(2)
        }
    }
}

fn claude_capability(policy: &str) -> ! {
    use std::io::Read;
    let result = (|| -> anyhow::Result<Option<String>> {
        let path = std::env::var_os(c6_worker::claude_capability::STATE_ENV)
            .ok_or_else(|| anyhow::anyhow!("missing private capability hook state"))?;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        c6_worker::claude_capability::command(policy, &PathBuf::from(path), &input)
    })();
    match result {
        Ok(Some(output)) => {
            println!("{output}");
            std::process::exit(0);
        }
        Ok(None) => std::process::exit(0),
        Err(_) => {
            // Hook input and policy are user data; never echo either on error.
            eprintln!("carbon6 could not check the project capability reminder; this action was not run. Retry after fixing the hook.");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod lease_cli_tests {
    use super::*;

    #[test]
    fn lease_run_preserves_argv_after_the_separator() {
        let cli = Cli::try_parse_from([
            "c6w",
            "--state-dir",
            "/worker/state",
            "lease",
            "run",
            "--namespace",
            "/workspace/output",
            "--",
            "/bin/bash",
            "-c",
            "compile-widget --all",
        ])
        .unwrap();
        let Command::Lease { command: LeaseCommand::Run { namespace, command } } = cli.command else { panic!("lease run expected") };
        assert_eq!(namespace, Some(PathBuf::from("/workspace/output")));
        assert_eq!(command, ["/bin/bash", "-c", "compile-widget --all"].map(std::ffi::OsString::from));
    }
}
