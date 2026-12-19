//! The carbon6 worker (`c6w`): a headless daemon that attaches to the head and
//! runs agent sessions on this machine.

mod attachments;
pub mod browser_bridge;
mod browser_tools;
pub mod checkpoint;
mod checkpoint_process;
pub mod claude_capability;
pub mod claude_code;
mod claude_trim;
pub mod codex_limits;
pub mod commands;
mod compile_cache;
pub mod conn;
mod disk;
pub mod enroll;
mod git_trust;
pub mod hooks;
pub mod hosted;
pub mod identity;
pub mod imports;
pub mod journal;
pub mod journal_watchdog;
mod keep_warm;
pub mod link;
mod machines;
mod mcp_bridge;
pub mod mentions;
mod move_files;
mod move_sessions;
mod notice_guard;
mod place_files;
pub mod policy;
pub mod pty;
mod resource_guardian;
mod resource_pressure;
mod role_guard;
pub mod role_guard_bridge;
pub use resource_pressure::Measurement as ResourceMeasurement;
mod process_liveness;
pub mod rpc;
pub mod session;
mod subagent;
pub mod update;
pub mod worktree;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;

pub use conn::ConnState;
pub use identity::Identity;
pub use session::{delivered_local_report_inputs, delivered_local_report_receipts};
pub use subagent::{digest_text, final_assistant_report, report_input, spawned_children, status_of, task_report_notice};

/// Idle, synced sessions stay in the journal this long.
const JOURNAL_KEEP_MS: i64 = 7 * 24 * 3600 * 1000;

/// More of what a node does, beyond running sessions: its own RPC methods
/// and capabilities (the memex is a node like this).
#[async_trait::async_trait]
pub trait Extension: Send + Sync {
    /// Added to the Hello (e.g. "memex").
    fn capabilities(&self) -> Vec<String>;
    /// Handles a method the worker itself does not; None: not ours either.
    async fn handle(&self, method: &str, params: serde_json::Value) -> Option<anyhow::Result<serde_json::Value>>;
}

/// What tests set on a worker instead of the environment (docs/testing.md).
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    /// Machine telemetry cadence; production defaults to 15 seconds.
    pub machine_every: Option<std::time::Duration>,
    /// Synthetic pressure inventories must not inspect the test host's home.
    pub guardian_home: Option<PathBuf>,
    pub guardian_temp: Option<PathBuf>,
    /// Session imports: whose home to read, how often, and how long a file
    /// must be unchanged.
    pub import_home: Option<PathBuf>,
    pub import_every: Option<std::time::Duration>,
    pub import_settle: Option<std::time::Duration>,
    /// Updates (debug builds only): the binary to replace, the release keys,
    /// and the version to say it runs.
    pub update_exe: Option<PathBuf>,
    pub update_keys: Option<Vec<String>>,
    pub update_as_version: Option<String>,
    /// Update drain clock (debug builds only); other worker clocks are real.
    pub update_now_ms: Option<i64>,
    /// Runs the head's kit jobs (instead of `C6_KIT_JOBS`).
    pub kit_jobs: Option<bool>,
    /// Codex plan-limit polling: test binary and timing, never global env.
    pub codex_bin: Option<PathBuf>,
    pub codex_shell_timeout: Option<std::time::Duration>,
    pub codex_timeout: Option<std::time::Duration>,
    pub codex_every: Option<std::time::Duration>,
    pub codex_config_every: Option<std::time::Duration>,
}

/// Everything a running worker shares between its connection and sessions.
pub struct Worker {
    _role_guard_server: role_guard_bridge::Server,
    resource_guardian: Mutex<resource_guardian::Guardians>,
    machine_sampler: Arc<Mutex<machines::SampleFn>>,
    machine_sampling: Arc<tokio::sync::Semaphore>,
    machine_sample_secs: std::sync::atomic::AtomicU64,
    machine_disk_warn_percent: std::sync::atomic::AtomicU64,
    disk_scan: Arc<tokio::sync::Semaphore>,
    kit_cancels: Mutex<std::collections::HashMap<String, rpc::KitJobState>>,
    pub identity: Identity,
    pub state_dir: PathBuf,
    pub journal: Arc<journal::Journal>,
    journal_health: Mutex<Option<c6_proto::JournalHealth>>,
    pub link: Arc<link::HeadLink>,
    pub sessions: session::SessionManager,
    pub terminals: pty::Terminals,
    /// The live connection to the head, for opening extra streams.
    channel: Mutex<Option<tonic::transport::Channel>>,
    extension: Mutex<Option<Arc<dyn Extension>>>,
    move_gates: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Updating to a release the head says is out (docs/updates.md).
    pub update: update::Updating,
    /// Settings tests give this worker (never the process's environment,
    /// which the tests running beside them share).
    pub overrides: Mutex<Overrides>,
    /// Held for the process lifetime: one worker per state directory.
    _lock: std::fs::File,
}

impl Worker {
    pub(crate) fn disk_warning_percent(&self) -> f64 {
        f64::from_bits(self.machine_disk_warn_percent.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub async fn open(state_dir: &Path, identity: Identity) -> anyhow::Result<Arc<Self>> {
        Self::open_with_gate(state_dir, identity, resource_pressure::Gate::for_state(state_dir)).await
    }

    /// Constructor for in-process tests that require deterministic measurements
    /// and telemetry. Pressure tests can inject telemetry with `set_machine_sampler`.
    #[doc(hidden)]
    pub async fn open_with_resource_sampler(
        state_dir: &Path,
        identity: Identity,
        sample: impl Fn() -> ResourceMeasurement + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let worker = Self::open_with_gate(state_dir, identity, resource_pressure::Gate::new(sample)).await?;
        worker.set_machine_sampler(c6_api::machines::MachineSample::default);
        Ok(worker)
    }

    async fn open_with_gate(state_dir: &Path, identity: Identity, gate: resource_pressure::Gate) -> anyhow::Result<Arc<Self>> {
        c6_llm::install_crypto_provider();
        c6_core::create_private_dir(state_dir)?;
        let lock_path = state_dir.join("c6w.lock");
        let lock = std::fs::File::create(&lock_path).with_context(|| format!("creating {}", lock_path.display()))?;
        if lock.try_lock().is_err() {
            anyhow::bail!("another c6w is already running with state directory {}", state_dir.display());
        }
        if let Err(error) = checkpoint::Checkpoints::recover(state_dir).await {
            tracing::warn!(%error, "could not finish checkpoint startup recovery");
        }
        let journal = Arc::new(journal::Journal::open(&state_dir.join("journal.db")).await?);
        journal.sweep_incognito().await.context("cleaning up incognito runtimes from a previous worker process")?;
        // What its kit runs make on the container runtime carries its id.
        c6_tools::kits::set_owner(&identity.meta.worker_id.to_string());
        let link = Arc::new(link::HeadLink::default());
        let mut sessions = session::SessionManager::new(journal.clone(), link.clone(), state_dir.join("worktrees"));
        sessions.browser_bridge = Some((browser_bridge::Bridge::start(state_dir), identity.meta.worker_id.to_string()));
        let role_guard_server = role_guard_bridge::start(sessions.role_guard.clone(), &role_guard_bridge::socket_path(state_dir))
            .context("opening worker role guard socket (Unix socket path limits require a short worker state directory)")?;
        sessions.launch_pressure = Arc::new(gate);
        sessions.await_initial_specs();
        sessions.recover().await?;
        // Keep the journal small: idle, fully synced sessions can be restored
        // from the head when they are used again.
        let orphans = journal.drop_orphans().await?;
        if orphans > 0 {
            tracing::warn!(orphans, "dropped journal events of sessions with no session row; the head will restore them");
        }
        let trimmed = journal.trim(c6_core::now_ms() - JOURNAL_KEEP_MS, &sessions.active()).await?;
        if trimmed > 0 {
            tracing::info!(trimmed, "trimmed idle sessions from the journal");
        }
        if let Err(error) = attachments::prune(state_dir, &journal).await {
            tracing::warn!(?error, "could not clean up evicted sessions' attachments");
        }
        let guardian_state = journal.guardian_episodes().await?;
        let resource_guardian = resource_guardian::Guardians::open(state_dir, guardian_state.as_deref())?;
        let worker = Arc::new(Self {
            _role_guard_server: role_guard_server,
            resource_guardian: Mutex::new(resource_guardian),
            machine_sampler: Arc::new(Mutex::new(machines::sampler())),
            machine_sampling: Arc::new(tokio::sync::Semaphore::new(1)),
            machine_sample_secs: std::sync::atomic::AtomicU64::new(0),
            machine_disk_warn_percent: std::sync::atomic::AtomicU64::new(
                c6_api::machines::DiskWarningThresholds::DEFAULT_PERCENT.to_bits(),
            ),
            disk_scan: Arc::new(tokio::sync::Semaphore::new(1)),
            kit_cancels: Mutex::default(),
            identity,
            state_dir: state_dir.to_owned(),
            journal,
            journal_health: Mutex::default(),
            link,
            sessions,
            terminals: pty::Terminals::default(),
            channel: Mutex::new(None),
            move_gates: Mutex::default(),
            extension: Mutex::new(None),
            update: Default::default(),
            overrides: Default::default(),
            _lock: lock,
        });
        session::SessionManager::start_process_monitor(&worker);
        // Optional attribution must never replay an old journal on the
        // startup path. Each historical transaction covers at most 128
        // events, releasing the writer between pages for live work.
        let journal = Arc::downgrade(&worker.journal);
        tokio::spawn(async move {
            if let Some(journal) = journal.upgrade()
                && let Err(error) = journal.backfill_target_index().await
            {
                tracing::warn!(%error, "resource target index backfill deferred until next startup");
            }
        });
        Ok(worker)
    }

    /// Adds an extension (before connecting, so its capabilities are in the
    /// Hello).
    pub fn set_extension(&self, ext: Arc<dyn Extension>) {
        *self.extension.lock().unwrap() = Some(ext);
    }

    /// Deterministic telemetry seam; set before starting the connection.
    #[doc(hidden)]
    pub fn set_machine_sampler(&self, mut sample: impl FnMut() -> c6_api::machines::MachineSample + Send + 'static) {
        *self.machine_sampler.lock().unwrap() = Box::new(move |_| sample());
    }

    pub fn extension(&self) -> Option<Arc<dyn Extension>> {
        self.extension.lock().unwrap().clone()
    }

    pub fn channel(&self) -> Option<tonic::transport::Channel> {
        self.channel.lock().unwrap().clone()
    }

    pub(crate) fn set_channel(&self, c: Option<tonic::transport::Channel>) {
        *self.channel.lock().unwrap() = c;
    }

    /// Whether it runs the head's kit jobs when it has a container runtime
    /// (docs/knowledge.md §6.2): not with `C6_KIT_JOBS=off`. Its sessions'
    /// kits run either way.
    pub fn runs_kit_jobs(&self) -> bool {
        let env = || !matches!(std::env::var("C6_KIT_JOBS").as_deref(), Ok("off" | "0" | "false" | "no"));
        self.overrides.lock().unwrap().kit_jobs.unwrap_or_else(env)
    }
}

/// What a worker says it can do in its Hello: Claude Code, the head's kit
/// jobs (a container runtime, `kits`, unless turned off), editing and
/// cancelling queued inputs (`queue_ops`), Send now (`send_now`:
/// `UserInput.send_now`, `Interrupt.send_now`), enriched input prompts
/// (`user_input_prompt_v1`: string tag 16, human provenance at 18), and its extension's.
/// `claude_code_subagents_v1` means a Task on a Claude Code connection runs
/// in Claude Code, not carbon6's ordinary loop; only offered with `claude`.
pub(crate) fn capabilities(worker: &Worker, claude_code: bool, runtime: bool) -> Vec<String> {
    let mut c: Vec<String> = claude_code.then(|| "claude_code".to_owned()).into_iter().collect();
    if claude_code {
        c.push("claude_rewind".into());
        c.push("claude_code_subagents_v1".into());
    }
    c.push("queue_ops".into());
    c.push("send_now".into());
    c.push("user_input_prompt_v1".into());
    c.push("same_worker_placement_v1".into());
    c.push("quiet_notice_v1".into());
    c.push(c6_proto::INCOGNITO_CAPABILITY.into());
    c.push(c6_api::principles::POLICY_CAPABILITY.into());
    c.push(c6_api::principles::SCAN_CAPABILITY.into());
    if runtime && worker.runs_kit_jobs() {
        c.push("kits".into());
    }
    if let Some(ext) = worker.extension() {
        c.extend(ext.capabilities());
    }
    c
}

/// Expands a leading `~` to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            dirs::home_dir().map(|h| h.join(rest.trim_start_matches('/'))).unwrap_or_else(|| PathBuf::from(path))
        }
        _ => PathBuf::from(path),
    }
}

pub(crate) fn hostname() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}
