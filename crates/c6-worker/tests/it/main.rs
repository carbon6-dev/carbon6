//! The worker's integration tests, in one binary (one link, run in
//! parallel). Tests that set environment variables (ssh, hosts,
//! templates) stay binaries of their own.

mod agent_actions;
mod agents;
mod analytics;
mod api_reference;
mod apps;
mod ask;
mod assistant;
mod attach;
mod attachments;
mod attention;
mod automations;
mod background;
mod backups;
mod batch_capture;
mod card_chat;
mod cards;
mod catchup;
mod chaos;
mod collections;
mod commands;
mod context_window;
mod decisions;
mod delivery;
mod dev_starts;
mod docs_archive;
mod documents;
mod examples;
mod explorer;
mod extract;
mod fixtures;
mod goals;
mod gradual_sessions;
mod grants;
mod hooks;
mod ide;
mod imports;
mod journal;
mod kitjobs;
mod labels;
mod m4;
mod machines;
mod memory;
mod messages;
mod naming;
mod notices;
mod notify;
mod operations;
mod outputs;
mod packages;
mod policies;
mod project_contracts;
mod projects;
mod prompts;
mod providers;
mod push;
mod realm_pages;
mod realms;
mod recently_viewed;
mod remote_subagents;
mod rewind;
mod route_tools;
mod routing;
mod running_tasks;
mod runs;
mod scratch;
mod search;
mod secrets;
mod series;
mod session;
mod session_moves;
mod session_specs;
#[path = "../support/shell_gate.rs"]
mod shell_gate;
mod side_chat;
mod subagent_models;
mod subagents;
mod suggestions;
mod take_back;
mod task_cards;
mod triggers;
mod trim;
mod updates;
mod upgrade_backups;
mod usage;
mod views;
mod watchers;
mod websearch;
mod work;
mod work_claude_code;
mod worker_access;
mod workflows;

/// Opens the worker in `state`. A worker just stopped there may still be
/// letting go of the state directory's lock (its tasks drop their handles as
/// they end), so that error is retried for a while; any other fails at once.
pub async fn open_worker(state: &std::path::Path) -> std::sync::Arc<c6_worker::Worker> {
    let deadline = tokio::time::Instant::now() + c6_testkit::wait::deadline();
    loop {
        match c6_worker::Worker::open_with_resource_sampler(
            state,
            c6_worker::Identity::load(state).unwrap(),
            c6_worker::ResourceMeasurement::default,
        )
        .await
        {
            Ok(w) => return w,
            Err(e) if format!("{e}").contains("already running") && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            Err(e) => panic!("opening the worker: {e:#}"),
        }
    }
}

/// Keeps both loopback sockets bound across head generations, so worker
/// enrollment and UI URLs survive without rebinding either port.
struct HeadListeners {
    ui: std::net::TcpListener,
    worker: std::net::TcpListener,
}

impl HeadListeners {
    fn new() -> Self {
        fn bind() -> std::net::TcpListener {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            listener
        }
        Self { ui: bind(), worker: bind() }
    }

    async fn start(&self, cfg: c6_head::HeadConfig) -> c6_head::Head {
        use tokio::net::TcpListener;

        let ui = TcpListener::from_std(self.ui.try_clone().unwrap()).unwrap();
        let worker = TcpListener::from_std(self.worker.try_clone().unwrap()).unwrap();
        c6_head::start_with_listeners(cfg, vec![ui], vec![worker]).await.unwrap_or_else(|e| panic!("starting the head: {e:#}"))
    }
}
