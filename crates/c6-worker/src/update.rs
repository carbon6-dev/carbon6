//! Updating this worker when the head says a release is out
//! (docs/updates.md §5): it checks the release's signature itself, waits
//! for its sessions to go idle (or the deadline), installs the new version
//! the way this one was installed, and exits so the service manager starts
//! it. The new version, once attached, says it's done; one that never gets
//! there is rolled back.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use c6_core::now_ms;
use c6_core::update::{self as up, Method, OnStart, Pending, Restart};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::Worker;

#[derive(Default)]
pub struct Updating {
    /// An update asked the process to exit with the restart code.
    pub restart: AtomicBool,
    /// The release this worker is updating to, while it is: the newest the
    /// head has named (a newer edge build replaces one it waits on, whose
    /// files are gone by then).
    target: Mutex<Option<Target>>,
    stop: Mutex<Option<CancellationToken>>,
    on_start: Mutex<Option<OnStart>>,
}

#[derive(Clone)]
struct Target {
    m: up::Manifest,
    raw: String,
    sig: Vec<u8>,
    base: String,
    deadline: i64,
}

impl Updating {
    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }
}

/// From `conn::run`: this version was rolled back; exit with the restart
/// code so the previous one runs.
#[derive(Debug)]
pub struct RolledBack(pub String);

impl std::fmt::Display for RolledBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RolledBack {}

fn dir(worker: &Worker) -> PathBuf {
    worker.state_dir.join("updates")
}

/// The binary to replace and how it was installed. Debug builds (tests)
/// may name another binary on the worker.
fn exe_method(w: &Worker) -> (PathBuf, Method) {
    let (exe, method) = probe_method(w);
    (exe, method.unwrap_or(Method::Tarball))
}

fn probe_method(w: &Worker) -> (PathBuf, std::io::Result<Method>) {
    if cfg!(debug_assertions)
        && let Some(exe) = w.overrides.lock().unwrap().update_exe.clone()
    {
        let m = up::method_for_update(&exe, false);
        return (exe, m);
    }
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).unwrap_or_default();
    let m = up::method_for_update(&exe, cfg!(debug_assertions));
    (exe, m)
}

/// The version this worker runs (debug builds may say another, for tests).
fn version(w: &Worker) -> String {
    if cfg!(debug_assertions)
        && let Some(v) = w.overrides.lock().unwrap().update_as_version.clone()
    {
        return v;
    }
    c6_core::build().to_owned()
}

/// Release keys: the built-in ones (debug builds may name others).
fn keys(w: &Worker) -> Vec<String> {
    if cfg!(debug_assertions)
        && let Some(k) = w.overrides.lock().unwrap().update_keys.clone()
    {
        return k;
    }
    up::RELEASE_KEYS.iter().map(|k| k.to_string()).collect()
}

/// First thing in `conn::run`: an update in progress counts this start.
pub fn on_start(worker: &Worker, stop: &CancellationToken) -> anyhow::Result<()> {
    *worker.update.stop.lock().unwrap() = Some(stop.clone());
    let (exe, method) = exe_method(worker);
    let s = up::on_start(&dir(worker), &version(worker), &method, "c6w", &exe);
    if let OnStart::RolledBack(p) = &s {
        return Err(RolledBack(p.detail.clone()).into());
    }
    *worker.update.on_start.lock().unwrap() = Some(s);
    Ok(())
}

/// Attached to the head: the update that brought this version is done (or
/// was rolled back), and the head hears it.
pub fn attached(worker: &Arc<Worker>) {
    let s = worker.update.on_start.lock().unwrap().take();
    let (_, method) = exe_method(worker);
    let report = match s {
        Some(OnStart::Trying(_)) => up::healthy(&dir(worker)).map(|p| json!({"version": p.to, "state": "done", "method": method.name()})),
        Some(OnStart::WasRolledBack(p)) => {
            Pending::clear(&dir(worker));
            Some(json!({"version": p.to, "state": "rolled_back", "method": method.name(), "detail": p.detail}))
        }
        _ => None,
    };
    if let Some(r) = report {
        let w = worker.clone();
        tokio::spawn(async move {
            if let Err(e) = w.link.call("update.status", r).await {
                warn!("telling the head how the update went: {e:#}");
            }
        });
    }
}

/// `update.apply` from the head.
pub async fn apply(worker: &Arc<Worker>, p: &Value) -> anyhow::Result<Value> {
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_owned();
    let (raw, sig) = (s("manifest"), hex::decode(s("signature"))?);
    let m = up::verify(raw.as_bytes(), &sig, &keys(worker))?;
    if !up::newer(&m.version, &version(worker)) {
        anyhow::bail!("this worker runs {} already", version(worker));
    }
    // Older callers may omit the deadline. Even a turn whose end cannot
    // be confirmed must not hold an update forever.
    let deadline = p["deadline_ms"].as_i64().filter(|d| *d > 0).unwrap_or_else(|| now_ms() + 24 * 3600 * 1000);
    let mut t = Target { m, raw, sig, base: s("base_url"), deadline };
    {
        let mut slot = worker.update.target.lock().unwrap();
        match slot.as_ref() {
            Some(o) if !up::newer(&t.m.version, &o.m.version) => return Ok(json!({"already": true})),
            // Under way: it takes this one instead.
            Some(o) => {
                // Waiting is per machine, not per edge build. Also preserve
                // Update now if another release arrives before the next poll.
                t.deadline = t.deadline.min(o.deadline);
                *slot = Some(t);
                return Ok(json!({"started": true}));
            }
            None => *slot = Some(t),
        }
    }
    let w = worker.clone();
    tokio::spawn(async move {
        loop {
            let Some(t) = wait_target(&w).await else { return };
            let (exe, method) = probe_method(&w);
            let label = method.as_ref().map_or("tarball", Method::name);
            let result = match method.context("checking the install filesystem") {
                Ok(method) => run(&w, &t, &exe, &method).await,
                Err(e) => Err(e),
            };
            let Err(e) = result else { return };
            warn!(to = %t.m.version, "updating: {e:#}");
            say(&w, &t.m.version, "failed", label, &format!("{e:#}")).await;
            // A newer one came while this failed: try that.
            let mut slot = w.update.target.lock().unwrap();
            if slot.as_ref().is_none_or(|n| n.m.version == t.m.version) {
                *slot = None;
                return;
            }
        }
    });
    Ok(json!({"started": true}))
}

fn current(w: &Worker) -> Option<Target> {
    w.update.target.lock().unwrap().clone()
}

fn drain_now(w: &Worker) -> i64 {
    if cfg!(debug_assertions)
        && let Some(now) = w.overrides.lock().unwrap().update_now_ms
    {
        return now;
    }
    now_ms()
}

/// Tells the head how the update goes (`update.status`).
async fn say(w: &Worker, version: &str, state: &str, method: &str, detail: &str) {
    let r = json!({"version": version, "state": state, "method": method, "detail": detail});
    if let Err(e) = w.link.call("update.status", r).await {
        warn!("telling the head how the update goes: {e:#}");
    }
}

/// Says it waits, and on what: `holding` as (session, what) pairs.
async fn say_holding(w: &Worker, version: &str, holding: &[(String, String)]) {
    let list: Vec<serde_json::Value> = holding.iter().map(|(s, what)| json!({"session": s, "what": what})).collect();
    let r = json!({"version": version, "state": "waiting", "method": exe_method(w).1.name(), "detail": "", "holding": list});
    if let Err(e) = w.link.call("update.status", r).await {
        warn!("telling the head how the update goes: {e:#}");
    }
}

/// `update.now` from the head: stop waiting for work to finish.
pub fn now(worker: &Worker) -> anyhow::Result<Value> {
    let mut slot = worker.update.target.lock().unwrap();
    let t = slot.as_mut().ok_or_else(|| anyhow::anyhow!("no update is waiting here"))?;
    t.deadline = 1;
    Ok(json!({"version": t.m.version}))
}

/// Select the actual attempt after waiting, so failures are reported against
/// that release even if a newer target supersedes one that was draining.
async fn wait_target(w: &Worker) -> Option<Target> {
    // Idle first: no session in the middle of a turn (or the deadline).
    // The head may name a newer release meanwhile.
    // Waits for all work a restart would cut short, background work
    // included (docs/restarts.md §2), and says what it waits on.
    let mut said = (String::new(), Vec::new());
    loop {
        let t = current(w)?;
        let holding = w.sessions.holding();
        if holding.is_empty() || drain_now(w) >= t.deadline {
            return Some(t);
        }
        if (t.m.version.as_str(), &holding) != (said.0.as_str(), &said.1) {
            say_holding(w, &t.m.version, &holding).await;
            said = (t.m.version.clone(), holding);
        }
        tokio::time::sleep(Duration::from_secs(if cfg!(debug_assertions) { 1 } else { 15 })).await;
    }
}

async fn run(w: &Arc<Worker>, t: &Target, exe: &std::path::Path, method: &Method) -> anyhow::Result<()> {
    if *method == Method::Source {
        anyhow::bail!("built from source: update it yourself");
    }
    let (m, signed, base) = (&t.m, (t.raw.as_str(), t.sig.as_slice()), t.base.as_str());
    let v = m.version.as_str();
    say(w, v, "downloading", method.name(), "").await;
    let asset = match method {
        // Homebrew installs a release itself; an edge build is put in place.
        Method::Brew { .. } if !up::in_place(method, m) => None,
        _ => {
            let (name, sum) = up::asset(m, "c6w", method.name(), std::env::consts::OS, std::env::consts::ARCH)
                .ok_or_else(|| anyhow::anyhow!("the release has no c6w for {} {}", std::env::consts::OS, std::env::consts::ARCH))?;
            let r = reqwest::Client::new()
                .get(format!("{base}{name}"))
                .header("User-Agent", format!("carbon6/{}", c6_core::VERSION))
                .timeout(Duration::from_secs(600))
                .send()
                .await?
                .error_for_status()?;
            let bytes = r.bytes().await?.to_vec();
            if up::checksum(&bytes) != sum {
                anyhow::bail!("{name} isn't the file the release signed");
            }
            Some((name, bytes))
        }
    };
    // Before installing: a .deb's postinst restarts the worker mid-install.
    Pending {
        from: version(w),
        to: m.version.clone(),
        state: "installed".into(),
        started_at: now_ms(),
        in_place: up::in_place(method, m),
        ..Default::default()
    }
    .save(&dir(w))
    .context("saving pending update state")?;
    // Await the head's installing acknowledgement before the installer can
    // disconnect us. Liveness treats this as a planned, bounded restart.
    say(w, v, "installing", method.name(), "planned restart; waiting for worker reattachment").await;
    let (m2, raw, sig, exe2, method2) = (m.clone(), signed.0.to_owned(), signed.1.to_vec(), exe.to_owned(), method.clone());
    let restart = tokio::task::spawn_blocking(move || {
        up::install(&method2, "c6w", &exe2, &m2, (raw.as_bytes(), &sig), asset.as_ref().map(|(n, b)| (n.as_str(), b.as_slice())))
    })
    .await
    .context("joining the update installer")
    .and_then(|result| result.map_err(anyhow::Error::msg))
    .inspect_err(|_| Pending::clear(&dir(w)))?;
    say(w, v, "restarting", method.name(), "").await;
    info!(to = %m.version, "updated; restarting");
    if restart == Restart::Exit {
        w.update.restart.store(true, Ordering::SeqCst);
        if let Some(stop) = w.update.stop.lock().unwrap().clone() {
            stop.cancel();
        }
    }
    Ok(())
}
