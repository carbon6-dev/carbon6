//! The carbon6 head (`c6h`): system of record, worker hub and web UI server.

pub mod activity;
pub mod agent_ops;
mod aliases;
pub mod analytics;
pub mod api;
pub mod apps;
mod assets;
pub mod assistant;
pub mod attention;
pub mod auth;
pub mod backups;
mod brief_cache;
mod browser;
pub mod cache_lifetime;
pub mod card_chat;
pub mod catalog;
pub mod catchup;
pub mod claims;
pub(crate) mod claude_auth;
pub mod collections;
pub mod commons;
pub mod config;
mod convert;
mod cron;
pub mod decisions;
pub mod decks;
pub mod docs;
pub mod explorer;
mod export;
pub mod extract;
pub mod fabric;
pub mod files;
pub mod followups;
pub mod goals;
pub mod google;
pub mod grants;
pub mod guard;
pub mod hosts;
pub mod hub;
mod idle_metrics;
pub mod imports;
mod incognito;
pub mod instances;
mod journal_watchdog;
pub mod kitjobs;
pub mod knowledge;
mod legacy_skills;
mod listener;
pub mod lists;
pub mod liveness;
pub mod machines;
pub mod marks;
pub mod memex;
pub mod memory;
mod models;
pub mod naming;
pub mod notify;
pub mod oauth;
pub mod operations;
mod orchestration_upgrade;
pub mod packages;
pub mod pki;
pub mod pools;
pub mod projects;
pub mod prompts;
pub mod providers;
pub mod push;
pub mod quotas;
pub mod realms;
pub mod recent;
pub mod status_updates;
/// Largest message either way on a worker link (a `Restore` carries a whole session log).
pub(crate) const MAX_WORKER_MESSAGE: usize = 64 * 1024 * 1024;
mod history_fold;
pub mod registry;
pub mod remote;
pub mod schema;
pub mod search;
pub mod secrets;
pub mod series;
pub mod session_history;
mod session_moves;
pub mod sessions;
mod settings_guard;
pub mod skills;
pub mod slack;
pub mod starts;
pub mod store;
pub mod suggestions;
pub mod telemetry;
pub mod templates;
pub mod terminals;
pub mod timeline;
pub mod tls;
mod transcript;
mod tree_budget;
pub mod triggers;
pub mod ui_ca;
pub mod updates;
pub mod usage;
pub mod views;
mod voice;
pub mod watchers;
mod webauthn;
pub mod work;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use c6_proto::{enrollment_server::EnrollmentServer, worker_hub_server::WorkerHubServer};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Certificate, Server, ServerTlsConfig};
use tracing::info;

pub use config::HeadConfig;

/// An error caused by the request, shown to the user as is.
#[derive(Debug)]
pub enum UserError {
    BadRequest(String),
    NotFound(String),
    /// Not allowed for this caller (a realm-scoped token).
    Forbidden(String),
    /// What the request was based on changed since (a document's guard, a
    /// queued input that was delivered in the meantime).
    Conflict(String),
}

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UserError::BadRequest(m) | UserError::NotFound(m) | UserError::Forbidden(m) | UserError::Conflict(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for UserError {}

pub(crate) fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    UserError::BadRequest(msg.into()).into()
}

/// A connected worker that cannot edit or cancel queued inputs (an older
/// one): refuse up front, naming what to do.
pub(crate) fn queue_unsupported(worker_name: &str) -> anyhow::Error {
    conflict(format!(
        "this session's worker is older than the head: update it (or reconnect it) to edit or cancel queued messages on {}",
        if worker_name.is_empty() { "it" } else { worker_name }
    ))
}

pub(crate) fn forbidden(msg: impl Into<String>) -> anyhow::Error {
    UserError::Forbidden(msg.into()).into()
}

pub(crate) fn not_found(msg: impl Into<String>) -> anyhow::Error {
    UserError::NotFound(msg.into()).into()
}

pub(crate) fn conflict(msg: impl Into<String>) -> anyhow::Error {
    UserError::Conflict(msg.into()).into()
}

pub struct HeadState {
    pub store: store::Store,
    pub(crate) private_delegations: remote::PrivateDelegations,
    pub machines: machines::Machines,
    pub pki: pki::Pki,
    pub registry: registry::Registry,
    pub secrets: secrets::Secrets,
    pub hub: sessions::LiveHub,
    pub oauth: oauth::OAuth,
    pub(crate) models: models::Cache,
    pub terminals: terminals::Attaches,
    pub auth: auth::Auth,
    /// The web UI's certificate authority, when the head issues its own
    /// HTTPS certificate (served at /ca.pem for devices to trust).
    pub ui_ca: Option<Arc<ui_ca::UiCa>>,
    pub otlp: Option<telemetry::Otlp>,
    /// For OAuth token exchange and model listing.
    pub http: reqwest::Client,
    /// The UI port, for the OAuth loopback redirect.
    pub ui_port: u16,
    /// URL workers dial, as put into enrollment tokens.
    pub worker_url: String,
    /// Where the web UI and API are reached (set once listening).
    pub ui_urls: std::sync::OnceLock<Vec<String>>,
    /// `ui_public_url`, when a proxy is in front of the head: where
    /// providers send you back to after signing in.
    pub public_ui: Option<String>,
    /// Notifications to your channels.
    pub notifier: notify::Notifier,
    /// Wakes what sends the memex its updates.
    pub memex_feed: memex::Feed,
    /// The assistant: its conversations run in the head.
    pub assistant: assistant::Assistant,
    pub shutdown: CancellationToken,
    /// Its database, PKI and keys (never offered by `files`).
    pub data_dir: std::path::PathBuf,
    /// HeadConfig's `claude_bin`.
    pub(crate) claude_bin: Option<std::path::PathBuf>,
    #[cfg(test)]
    pub(crate) bwrap: std::sync::OnceLock<std::path::PathBuf>,
    /// The knowledge graph and its store (docs/knowledge.md), in this process.
    pub memex: std::sync::OnceLock<Arc<c6_memex::Memex>>,
    /// Credentials for calls in this process, cleared when a connection changes.
    pub(crate) local_link: std::sync::OnceLock<Arc<c6_worker::link::HeadLink>>,
    /// Updating carbon6 from GitHub releases (docs/updates.md).
    pub updates: updates::Updater,
    /// Pools of connections (docs/pools.md).
    pub pools: pools::Pools,
    /// Plan limits per connection, as last seen.
    pub quotas: quotas::Quotas,
    /// Documents' changes, for the live feed and their settled events.
    pub docs: docs::Docs,
    /// Pings the live feed when what needs you may have changed.
    pub attention: attention::Pings,
    /// When each session sent other sessions messages in the last hour,
    /// rebuilt from durable commands at startup (docs/background.md §6).
    pub(crate) messages_sent: std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<i64>>>,
    /// Catch-ups' paragraphs and timelines' turns and lines, made when
    /// looked at.
    pub(crate) catchup: catchup::Cache,
    /// Backups to a folder and S3 (docs/backups.md).
    pub backups: backups::Engine,
    /// Watchers' wakes under way, and which sessions are theirs.
    pub(crate) watchers: watchers::Runtime,
    /// Per-card action/revision guards; discussion model calls stay unlocked.
    pub(crate) card_chat: card_chat::Runtime,
    pub(crate) live_decisions: decisions::LiveDecisions,
    pub(crate) liveness: liveness::Runtime,
    /// HeadConfig's `watchers`: the shipped ones start as they ship.
    pub(crate) watchers_as_shipped: bool,
    /// The config file it was started from (for backups).
    pub(crate) config_file: Option<std::path::PathBuf>,
    /// Itself, for what must outlive a borrow (set once it is made).
    me: std::sync::OnceLock<std::sync::Weak<HeadState>>,
}

impl HeadState {
    /// The `claude` the head runs for a Claude Code connection (Ask, and
    /// the steps it asks a model itself; docs/ask.md §3): the configured
    /// one when set (none if it isn't a file), else the one on its PATH.
    pub(crate) fn claude_bin(&self) -> Option<std::path::PathBuf> {
        match &self.claude_bin {
            Some(p) => Some(p.clone()).filter(|p| p.is_file()),
            None => c6_worker::hosted::claude_bin(),
        }
    }

    /// The head, shared (none while it is being made or once it stopped).
    pub fn arc(&self) -> Option<Arc<HeadState>> {
        self.me.get()?.upgrade()
    }
}

/// A running head.
pub struct Head {
    pub state: Arc<HeadState>,
    pub ui_addrs: Vec<SocketAddr>,
    pub worker_addrs: Vec<SocketAddr>,
    /// Where to open the web UI.
    pub ui_urls: Vec<String>,
    shutdown: CancellationToken,
    tasks: JoinSet<anyhow::Result<()>>,
}

impl Head {
    /// Waits until a server task fails or shutdown is requested.
    pub async fn wait(&mut self) -> anyhow::Result<()> {
        while let Some(r) = self.tasks.join_next().await {
            r??;
            if !self.shutdown.is_cancelled() {
                anyhow::bail!("server task exited unexpectedly");
            }
        }
        Ok(())
    }

    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        self.shutdown.cancel();
        self.wait().await
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

/// Binds all listeners, prepares state and starts serving.
pub async fn start(cfg: HeadConfig) -> anyhow::Result<Head> {
    start_impl(cfg, None).await
}

/// Serves on copies of caller-owned listening sockets. The caller controls
/// their lifetime: shutdown closes these copies without shutting down the
/// shared sockets, which can be handed to a later head generation. Their
/// actual addresses replace the configured bind addresses and ports, and
/// remain subject to `allow_public_bind`.
pub async fn start_with_listeners(mut cfg: HeadConfig, ui: Vec<TcpListener>, worker: Vec<TcpListener>) -> anyhow::Result<Head> {
    anyhow::ensure!(!ui.is_empty() && !worker.is_empty(), "both UI and worker listeners are required");
    cfg.bind = ui.iter().chain(&worker).map(|l| l.local_addr().map(|a| a.ip())).collect::<Result<_, _>>()?;
    cfg.ui_port = ui[0].local_addr()?.port();
    cfg.worker_port = worker[0].local_addr()?.port();
    start_impl(cfg, Some((ui, worker))).await
}

async fn start_impl(mut cfg: HeadConfig, listeners: Option<(Vec<TcpListener>, Vec<TcpListener>)>) -> anyhow::Result<Head> {
    cfg.extra_names.extend(config::tailnet_names().await);
    let ips = cfg.bind_ips()?;
    let public_ui = cfg.public_ui()?;
    c6_core::create_private_dir(&cfg.data_dir).with_context(|| format!("creating {}", cfg.data_dir.display()))?;

    let (ui_listeners, worker_listeners) = match listeners {
        Some((ui, worker)) => {
            (ui.into_iter().map(listener::Listener::shared).collect(), worker.into_iter().map(listener::Listener::shared).collect())
        }
        None => (
            bind_all(&ips, cfg.ui_port).await.context("binding UI port")?,
            bind_all(&ips, cfg.worker_port).await.context("binding worker port")?,
        ),
    };
    start_bound(cfg, public_ui, ui_listeners, worker_listeners).await
}

async fn start_bound(
    cfg: HeadConfig,
    public_ui: Option<config::PublicUi>,
    ui_listeners: Vec<listener::Listener>,
    worker_listeners: Vec<listener::Listener>,
) -> anyhow::Result<Head> {
    let ui_addrs: Vec<_> = ui_listeners.iter().map(|l| l.get().local_addr()).collect::<Result<_, _>>()?;
    let worker_addrs: Vec<_> = worker_listeners.iter().map(|l| l.get().local_addr()).collect::<Result<_, _>>()?;

    // A wildcard bind (0.0.0.0) is reached at the interface addresses: those
    // go into the certificate, the advertised URL and the Host allowlist.
    let ui_reach = config::reachable_addrs(&ui_addrs)?;
    let worker_reach = config::reachable_addrs(&worker_addrs)?;
    let reach_ips: Vec<IpAddr> = worker_reach.iter().map(|a| a.ip()).collect();
    let (worker_url, cert_ips, dns_names) = endpoint_names(&cfg, &reach_ips, &worker_reach)?;

    let pki = pki::Pki::load_or_create(&cfg.data_dir.join("pki"), &cert_ips, &dns_names)?;

    // Only answer to our own names (see guard.rs).
    let mut names = dns_names.clone();
    names.extend(cfg.extra_names.iter().cloned());
    // Literal loopback addresses can't be rebound, and are how a published
    // container port is usually reached.
    names.extend(["127.0.0.1".to_owned(), "[::1]".to_owned()]);
    let ui_ips: Vec<IpAddr> = ui_reach.iter().map(|a| a.ip()).collect();
    let ui_tls = tls::UiTls::setup(&cfg, &names, &ui_ips)?.map(Arc::new);
    if let Some(t) = &ui_tls {
        names.push(t.name.clone());
    }
    // An update in progress counts this start (and rolls back after too many).
    let updater = updates::Updater::new(&cfg);
    updates::before_open(&updater, &cfg.data_dir)?;
    let store = store::Store::open(&cfg.data_dir.join("c6h.db")).await?;
    let machines = machines::Machines::open(&cfg.data_dir.join("machines.sqlite"), cfg.machines.clone()).await?;
    // Backups left by earlier upgrades, beyond the ones to keep.
    store::prune_backups(&cfg.data_dir, store.keep_backups().await?);
    let shutdown = CancellationToken::new();
    let registry = registry::Registry::new(shutdown.clone());
    let secrets = secrets::Secrets::load_or_create(&cfg.data_dir.join("master.key"))?;
    c6_llm::install_crypto_provider();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let messages_sent = std::sync::Mutex::new(store.recent_session_messages(c6_core::now_ms() - 3_600_000).await?);
    let state = Arc::new(HeadState {
        store,
        private_delegations: Default::default(),
        machines,
        pki,
        registry,
        secrets,
        hub: Default::default(),
        oauth: Default::default(),
        models: Default::default(),
        terminals: Default::default(),
        auth: auth::Auth::new(&cfg),
        ui_ca: ui_tls.as_ref().and_then(|t| t.ca.clone()),
        otlp: telemetry::Otlp::from_config(cfg.otlp_endpoint.as_deref(), cfg.otlp_headers.clone()),
        http,
        ui_port: ui_addrs[0].port(),
        worker_url,
        ui_urls: Default::default(),
        public_ui: public_ui.as_ref().map(|p| p.url.clone()),
        notifier: Default::default(),
        memex_feed: Default::default(),
        assistant: Default::default(),
        shutdown: shutdown.clone(),
        data_dir: cfg.data_dir.clone(),
        claude_bin: cfg.claude_bin.clone(),
        #[cfg(test)]
        bwrap: Default::default(),
        memex: Default::default(),
        local_link: Default::default(),
        updates: updater,
        pools: Default::default(),
        quotas: Default::default(),
        docs: Default::default(),
        attention: Default::default(),
        messages_sent,
        catchup: Default::default(),
        backups: Default::default(),
        watchers: Default::default(),
        card_chat: Default::default(),
        live_decisions: Default::default(),
        liveness: Default::default(),
        watchers_as_shipped: cfg.watchers.unwrap_or(false),
        config_file: cfg.config_file.clone(),
        me: Default::default(),
    });
    let _ = state.me.set(Arc::downgrade(&state));
    memory::legacy::migrate(&state.store, &state.notifier).await?;
    orchestration_upgrade::run(&state.store.pool).await?;
    updates::after_open(&state).await;
    // Sessions it stopped starting.
    sessions::release_held(&state).await;

    let mut tasks = JoinSet::new();

    // The knowledge graph is the head's (docs/knowledge.md).
    knowledge::open(&state, cfg.memex_dirs.as_deref().unwrap_or_default()).await?;

    // Apps installed before instances read their code from their package
    // from now on (docs/apps.md §14).
    if let Err(e) = apps::adopt(&state).await {
        tracing::warn!("adopting apps installed before instances: {e:#}");
    }
    // Gmail, Calendar and Contacts are packages you can install in a realm.
    if let Err(e) = google::register(&state).await {
        tracing::warn!("listing the Google apps' packages: {e:#}");
    }
    // Slack too (docs/slack.md).
    if let Err(e) = slack::register(&state).await {
        tracing::warn!("listing the Slack packages: {e:#}");
    }
    // Gmail, Calendar and Contacts the memex synced itself become apps.
    if let Err(e) = google::move_in(&state).await {
        tracing::warn!("moving Gmail, Calendar and Contacts into their apps: {e:#}");
    }
    // And each is offered a move out of the realm it was given.
    if let Err(e) = apps::offer_moves(&state).await {
        tracing::warn!("offering to move apps out of their own realms: {e:#}");
    }

    // Reports whose child events committed before the previous head
    // stopped, but whose delivery hook did not finish.
    remote::recover(&state).await?;
    legacy_skills::migrate(&state.store, &state.notifier).await?;

    sessions::backfill_start_origins(&state).await?;

    // Scheduled automations.
    triggers::spawn_scheduler(state.clone());
    // Series thresholds and retention.
    series::spawn_sweeper(state.clone());
    notify::spawn(state.clone());
    orchestration_upgrade::notify(&state).await?;
    machines::spawn(&state);
    usage::spawn_backfill(state.clone());
    cache_lifetime::spawn_backfill(state.clone());
    analytics::spawn_backfill(state.clone());
    hosts::spawn_checks(state.clone());
    memex::spawn(state.clone());
    decisions::spawn_sweeper(state.clone());
    tasks.spawn(session_moves::run_sweeper(state.clone()));
    attention::spawn(state.clone());
    // Nudges about work left open (docs/work.md §7).
    work::spawn_sweeper(state.clone());
    // ChatGPT plans' usage windows (Claude Code's come with its turns).
    quotas::spawn(state.clone());
    backups::spawn(state.clone());
    // Close abandoned assistant waits before rebuilding their decisions,
    // otherwise reconciliation could reopen a card recovery just settled.
    assistant::start(state.clone(), api::router(state.clone())).await?;
    // Watchers take up where they were (docs/watchers.md).
    watchers::spawn(state.clone());
    memory::corrections::spawn(state.clone());
    liveness::spawn(state.clone());
    tasks.spawn(incognito::run(state.clone()));
    tasks.spawn(memory::push::run(state.clone()));
    {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = decisions::reconcile(&st).await {
                tracing::warn!("opening decisions for what waits: {e:#}");
            }
        });
    }

    // Query planner statistics: at startup, then every few hours.
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = st.store.optimize().await {
                    tracing::warn!("gathering query statistics: {e:#}");
                }
                if let Some(m) = st.memex.get()
                    && let Err(e) = async {
                        let mut c = m.store.pool.acquire().await?;
                        sqlx::query("PRAGMA analysis_limit = 1000").execute(&mut *c).await?;
                        sqlx::query("PRAGMA optimize = 0x10002").execute(&mut *c).await?;
                        anyhow::Ok(())
                    }
                    .await
                {
                    tracing::warn!("gathering the memex's query statistics: {e:#}");
                }
                tokio::select! {
                    _ = st.shutdown.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(6 * 3600)) => {}
                }
            }
        });
    }

    // Build the search index in the background (first start, or new format).
    let st = state.clone();
    tokio::spawn(async move {
        if let Err(e) = search::backfill(&st.store).await {
            tracing::warn!("building the search index: {e:#}");
        }
    });

    let tls = ServerTlsConfig::new()
        .identity(state.pki.server_identity())
        .client_ca_root(Certificate::from_pem(state.pki.ca_cert_pem()))
        // Enrollment runs before the worker has a certificate; Attach checks
        // for one itself.
        .client_auth_optional(true);
    let incoming = futures::stream::select_all(worker_listeners);
    let grpc = Server::builder()
        .tls_config(tls)?
        .http2_keepalive_interval(Some(Duration::from_secs(20)))
        .http2_keepalive_timeout(Some(Duration::from_secs(10)))
        .add_service(EnrollmentServer::new(hub::EnrollmentSvc(state.clone())))
        .add_service(
            WorkerHubServer::new(hub::HubSvc(state.clone()))
                .max_decoding_message_size(MAX_WORKER_MESSAGE)
                .max_encoding_message_size(MAX_WORKER_MESSAGE),
        );
    let token = shutdown.clone();
    tasks.spawn(async move { grpc.serve_with_incoming_shutdown(incoming, token.cancelled_owned()).await.context("worker port") });

    if let Some(t) = &ui_tls {
        t.spawn_refresh(shutdown.clone());
    }
    let mut guard = guard::HostGuard::new(&ui_reach, &names);
    if let Some(p) = &public_ui {
        guard = guard.with_host(&p.host);
    }
    let app = api::router(state.clone()).layer(axum::middleware::from_fn_with_state(guard, guard::check));
    for listener in ui_listeners {
        let (app, token) = (app.clone(), shutdown.clone());
        let tls = match &ui_tls {
            Some(t) => Some((t.acceptor()?, t.name.clone())),
            None => None,
        };
        let public = public_ui.as_ref().map(|p| p.url.clone());
        tasks.spawn(async move { tls::serve_listener(listener, app, tls, public, token).await.context("UI port") });
    }
    let port = ui_addrs[0].port();
    let ui_urls = match (&public_ui, &ui_tls) {
        (Some(p), _) => vec![p.url.clone()],
        (None, Some(t)) => vec![format!("https://{}:{port}", t.name)],
        (None, None) => {
            // localhost (where passkeys work over HTTP) when reachable there,
            // and the tailnet name.
            let mut urls = Vec::new();
            if ui_reach.iter().any(|a| a.ip().is_loopback()) {
                urls.push(format!("http://localhost:{port}"));
            }
            urls.extend(cfg.extra_names.iter().find(|n| n.contains('.')).map(|n| format!("http://{n}:{port}")));
            if urls.is_empty() {
                urls = ui_addrs.iter().map(|a| format!("http://{a}")).collect();
            }
            urls
        }
    };

    if ui_tls.is_none()
        && let Some(a) = ui_addrs.iter().find(|a| !config::is_loopback_or_tailnet(&a.ip()))
    {
        tracing::warn!(
            addr = %a,
            "the web UI is plain HTTP on {}, so sign-in links and session cookies cross that network unencrypted; \
             set ui_tls_head_ca = true (or ui_tls_cert and ui_tls_key) in c6h.toml",
            a.ip()
        );
    }
    let _ = state.ui_urls.set(ui_urls.clone());
    info!(ui = ?ui_urls, worker = ?worker_addrs, worker_url = %state.worker_url, auth = cfg.auth, "head started");
    updates::started(&state).await;
    Ok(Head { state, ui_addrs, worker_addrs, ui_urls, shutdown, tasks })
}

/// The URL workers dial, plus the IPs and DNS names the server certificate
/// must cover.
fn endpoint_names(cfg: &HeadConfig, ips: &[IpAddr], worker_addrs: &[SocketAddr]) -> anyhow::Result<(String, Vec<IpAddr>, Vec<String>)> {
    let advertise = cfg.advertise_host(worker_addrs);
    let worker_port = worker_addrs.iter().find(|a| advertise.contains(&a.ip().to_string())).unwrap_or(&worker_addrs[0]).port();
    let worker_url = format!("https://{advertise}:{worker_port}");

    let mut dns_names = vec!["localhost".to_owned()];
    dns_names.extend(gethostname::gethostname().into_string().ok());
    dns_names.extend(cfg.extra_names.iter().cloned());
    let advertise_bare = advertise.trim_start_matches('[').trim_end_matches(']');
    let mut cert_ips = ips.to_vec();
    match advertise_bare.parse::<IpAddr>() {
        Ok(ip) => cert_ips.push(ip),
        Err(_) => dns_names.push(advertise_bare.to_owned()),
    }
    cert_ips.push("127.0.0.1".parse()?);
    cert_ips.sort();
    cert_ips.dedup();
    dns_names.sort();
    dns_names.dedup();
    Ok((worker_url, cert_ips, dns_names))
}

const ENROLLMENT_TTL_MS: i64 = 60 * 60 * 1000;

pub async fn create_enrollment(
    store: &store::Store,
    ca_sha256: &str,
    worker_url: &str,
    name: Option<&str>,
) -> anyhow::Result<c6_api::Enrollment> {
    let secret = hex::encode(rand::random::<[u8; 32]>());
    let now = c6_core::now_ms();
    let expires_at = now + ENROLLMENT_TTL_MS;
    store.create_enrollment(&c6_core::sha256_hex(secret.as_bytes()), name, now, expires_at).await?;
    let token = c6_core::enrollment::EnrollmentToken { url: worker_url.to_owned(), ca_sha256: ca_sha256.to_owned(), secret };
    Ok(c6_api::Enrollment { token: token.encode(), expires_at })
}

/// Creates an enrollment without a running head (for `c6h enroll-token`).
/// Safe to run alongside a running head: SQLite WAL allows it.
/// A one-time login link, made without the head running (or beside it):
/// one URL per way to reach the UI.
pub async fn offline_login_link(cfg: HeadConfig) -> anyhow::Result<Vec<String>> {
    c6_core::create_private_dir(&cfg.data_dir)?;
    let store = store::Store::open(&cfg.data_dir.join("c6h.db")).await?;
    let token = store.create_login_link().await?;
    let port = cfg.ui_port;
    let tailnet = config::tailnet_names().await;
    let bases: Vec<String> = if let Some(p) = cfg.public_ui()? {
        vec![p.url]
    } else if let (Some(cert), Some(_)) = (&cfg.ui_tls_cert, &cfg.ui_tls_key) {
        vec![format!("https://{}:{port}", tls::cert_name(cert, &cfg.extra_names)?)]
    } else if cfg.ui_tls_head_ca {
        let mut cfg = cfg.clone();
        cfg.extra_names.extend(tailnet);
        vec![format!("https://{}:{port}", tls::head_ca_name(&cfg))]
    } else {
        std::iter::once("localhost".to_owned()).chain(tailnet.into_iter().take(1)).map(|h| format!("http://{h}:{port}")).collect()
    };
    Ok(bases.into_iter().map(|b| format!("{b}/login/{token}")).collect())
}

/// A new API token, minted on the head machine (`c6h api-token`).
pub async fn offline_api_token(cfg: HeadConfig, name: &str, realm: Option<&str>) -> anyhow::Result<String> {
    c6_core::create_private_dir(&cfg.data_dir)?;
    let store = store::Store::open(&cfg.data_dir.join("c6h.db")).await?;
    if let Some(r) = realm {
        anyhow::ensure!(r != realms::ROOT, "a token for root is one with no realm: leave --realm out");
        let known: Option<String> = sqlx::query_scalar("SELECT id FROM realms WHERE id = ?").bind(r).fetch_optional(&store.pool).await?;
        anyhow::ensure!(known.is_some(), "no realm {r:?}");
    }
    Ok(store.create_api_token(name, realm).await?.token.unwrap_or_default())
}

pub async fn offline_enrollment(mut cfg: HeadConfig, name: Option<&str>) -> anyhow::Result<c6_api::Enrollment> {
    cfg.extra_names.extend(config::tailnet_names().await);
    let ips = cfg.bind_ips()?;
    let worker_addrs: Vec<_> = ips.iter().map(|ip| SocketAddr::new(*ip, cfg.worker_port)).collect();
    let worker_addrs = config::reachable_addrs(&worker_addrs)?;
    let ips: Vec<IpAddr> = worker_addrs.iter().map(|a| a.ip()).collect();
    let (worker_url, cert_ips, dns_names) = endpoint_names(&cfg, &ips, &worker_addrs)?;
    c6_core::create_private_dir(&cfg.data_dir)?;
    let pki = pki::Pki::load_or_create(&cfg.data_dir.join("pki"), &cert_ips, &dns_names)?;
    let store = store::Store::open(&cfg.data_dir.join("c6h.db")).await?;
    create_enrollment(&store, pki.ca_sha256(), &worker_url, name).await
}

async fn bind_all(ips: &[IpAddr], port: u16) -> anyhow::Result<Vec<listener::Listener>> {
    let mut out = Vec::new();
    for ip in ips {
        let addr = SocketAddr::new(*ip, port);
        out.push(listener::Listener::new(TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?));
    }
    Ok(out)
}

/// `s` cut to at most `n` characters (with an ellipsis).
pub(crate) fn util_clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsFd;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shutdown_releases_ports_with_duplicated_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let bind = vec!["127.0.0.1".parse().unwrap()];
        let ui = bind_all(&bind, c6_testkit::port()).await.unwrap();
        let worker = bind_all(&bind, c6_testkit::port()).await.unwrap();
        // Model a forked child retaining the descriptors until it execs.
        let ui_dup = std::net::TcpListener::from(ui[0].get().as_fd().try_clone_to_owned().unwrap());
        let worker_dup = std::net::TcpListener::from(worker[0].get().as_fd().try_clone_to_owned().unwrap());
        let cfg = HeadConfig {
            data_dir: dir.path().to_owned(),
            bind,
            ui_port: ui[0].get().local_addr().unwrap().port(),
            worker_port: worker[0].get().local_addr().unwrap().port(),
            auth: false,
            ..Default::default()
        };
        let head = start_bound(cfg.clone(), cfg.public_ui().unwrap(), ui, worker).await.unwrap();
        head.shutdown().await.unwrap();

        let restarted = start(cfg).await.unwrap();
        drop((ui_dup, worker_dup));
        restarted.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn caller_owned_listeners_serve_each_head_generation() {
        let dir = tempfile::tempdir().unwrap();
        let ui = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let worker = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        ui.set_nonblocking(true).unwrap();
        worker.set_nonblocking(true).unwrap();
        let cfg = HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: ui.local_addr().unwrap().port(),
            worker_port: worker.local_addr().unwrap().port(),
            auth: false,
            ..Default::default()
        };

        for _ in 0..2 {
            let head = start_with_listeners(
                cfg.clone(),
                vec![TcpListener::from_std(ui.try_clone().unwrap()).unwrap()],
                vec![TcpListener::from_std(worker.try_clone().unwrap()).unwrap()],
            )
            .await
            .unwrap();
            let response = reqwest::get(format!("http://{}/api/v1/auth/status", head.ui_addrs[0])).await.unwrap();
            assert!(response.status().is_success());
            let enrollment = api::new_enrollment(&head.state, None).await.unwrap();
            c6_worker::enroll::enroll(&enrollment.token).await.unwrap();
            head.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn caller_owned_listeners_obey_the_private_bind_policy() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HeadConfig { data_dir: dir.path().to_owned(), bind: vec!["127.0.0.1".parse().unwrap()], ..Default::default() };
        let result = start_with_listeners(
            cfg,
            vec![TcpListener::bind(("0.0.0.0", 0)).await.unwrap()],
            vec![TcpListener::bind(("127.0.0.1", 0)).await.unwrap()],
        )
        .await;
        let Err(error) = result else { panic!("caller-owned sockets must not bypass the private bind policy") };
        assert!(error.to_string().contains("refusing to bind non-private address"), "{error:#}");
    }
}
