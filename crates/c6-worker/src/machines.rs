//! Best-effort machine observations, independent of durable event delivery.
#[path = "build_folders.rs"]
pub(crate) mod build_folders;
#[path = "resource_usage.rs"]
mod resource_usage;

use std::sync::Arc;
use std::time::Duration;

use c6_api::machines::MachineSample;
use c6_proto::{WorkerMsg, worker_msg};
use tokio_util::sync::CancellationToken;

use crate::Worker;

pub(crate) type SampleFn = Box<dyn FnMut(&[(u32, String)]) -> MachineSample + Send>;

pub(crate) fn sampler() -> SampleFn {
    // Initialize on the blocking pool rather than on the worker's run loop.
    let mut sampler = None;
    Box::new(move |roots| sampler.get_or_insert_with(c6_core::machines::Sampler::new).sample_with_roots(roots))
}

fn interval(worker: &Worker) -> Duration {
    let configured = worker.machine_sample_secs.load(std::sync::atomic::Ordering::Relaxed);
    worker
        .overrides
        .lock()
        .unwrap()
        .machine_every
        .unwrap_or_else(|| {
            Duration::from_secs(
                (if configured > 0 {
                    configured
                } else {
                    std::env::var("C6_MACHINE_SAMPLE_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(15)
                })
                .clamp(1, 86_400),
            )
        })
        .max(Duration::from_millis(10))
}

async fn persist_guardian(worker: &Worker) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(&*worker.resource_guardian.lock().unwrap())?;
    worker.journal.save_guardian_episodes(&bytes).await
}

pub(crate) async fn run(worker: Arc<Worker>, tx: crate::link::WorkerTx, stop: CancellationToken) {
    let mut tick = tokio::time::interval(interval(&worker));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_cleanup = None;
    let usage = Arc::new(std::sync::Mutex::new(resource_usage::Inventory::default()));
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        // This permit belongs to the worker, not the connection. A probe
        // abandoned during reconnect still owns it until its OS work exits.
        let Ok(permit) = worker.machine_sampling.clone().try_acquire_owned() else { continue };
        let roots = match tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            roots = worker.journal.machine_process_roots() => roots,
        } {
            Ok(roots) => roots,
            Err(error) => {
                tracing::warn!(%error, "reading machine attribution roots");
                Vec::new()
            }
        };
        if stop.is_cancelled() {
            return;
        }
        let sampler = worker.machine_sampler.clone();
        // Hold the permit inside the closure, including while queued on the
        // blocking pool. Cancelling this async wait cannot abort a blocking
        // syscall, but reconnects cannot enqueue more probes behind it.
        let sample = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (sampler.lock().unwrap())(&roots)
        });
        let sample = tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            sample = sample => sample,
        };
        if let Ok(mut sample) = sample {
            let advisories = worker.resource_guardian.lock().unwrap().advisories(&sample);
            sample.owned_processes.clear();
            let mut paths = worker.sessions.launch_pressure.disk_paths();
            paths.push(worker.state_dir.clone());
            if let Some(home) = dirs::home_dir() {
                paths.push(home);
            }
            paths.push(std::env::temp_dir());
            let scoped = crate::resource_guardian::scoped_sample(&sample, &paths);
            let forecasts = worker.resource_guardian.lock().unwrap().sample(&scoped, &sample);
            // Persist identity/recovery before external effects when possible.
            // A full journal must not hide critical pressure: owner delivery
            // still requires its durable id, while review can proceed safely.
            let checkpoint = persist_guardian(&worker).await;
            if let Err(error) = &checkpoint {
                tracing::warn!(%error, "resource guardian episode checkpoint deferred");
            }
            if let Some(advice) = worker.sessions.launch_pressure.machine_advice(&scoped) {
                sample.pressure.insert(crate::resource_pressure::MACHINE_ADVISORY_KEY.into(), advice);
            }
            send_sample(&tx, &sample);
            if checkpoint.is_ok() {
                for (session, processes) in advisories {
                    if let Err(error) = worker.sessions.machine_pressure_notice(&session, processes).await {
                        tracing::warn!(%session, %error, "resource advisory unavailable");
                    }
                }
            }
            for (mount, forecast) in forecasts {
                let available = sample.disks.iter().find(|disk| disk.mount == mount && disk.total > 0).map(|disk| disk.available);
                let episode = worker.resource_guardian.lock().unwrap().mount(&mount).episode(&mount, available);
                if forecast.recovered
                    && worker.link.call("resource_guardian.pressure", serde_json::json!({"critical": false, "mount": mount})).await.is_ok()
                {
                    worker.resource_guardian.lock().unwrap().mount(&mount).recovery_reported();
                    let _ = persist_guardian(&worker).await;
                }
                // A projection or a latched episode is not measured disk pressure.
                if !forecast.measured_warning {
                    continue;
                }
                let inventory = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    result = pressure_inventory(&worker, usage.clone(), sample.at_ms, available, forecast.disk_critical, &mount, &sample) => result,
                };
                if let Err(error) = inventory {
                    tracing::warn!(%error, "resource pressure inventory deferred");
                    let notify = forecast.disk_critical && worker.resource_guardian.lock().unwrap().mount(&mount).needs_critical_notice();
                    if worker.link.call("resource_guardian.pressure", serde_json::json!({"critical": forecast.disk_critical,
                        "warning": true, "notify": notify, "episode": episode,
                        "message": format!("Resource pressure: available bytes {available:?}; consumer inventory is unavailable"), "folders": []})).await.is_ok() && notify {
                        worker.resource_guardian.lock().unwrap().mount(&mount).critical_notified();
                        let _ = persist_guardian(&worker).await;
                    }
                    if let Err(error) = pressure_review_unavailable(&worker, &mount, available, forecast.disk_critical).await {
                        tracing::warn!(%error, "resource guardian could not request review of unavailable inventory");
                    }
                }
            }
            if last_cleanup.is_none_or(|last: tokio::time::Instant| last.elapsed() >= Duration::from_secs(300)) {
                last_cleanup = Some(tokio::time::Instant::now());
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    result = maintain_build_folders(&worker) => {
                        if let Err(error) = result { tracing::debug!(%error, "build folder maintenance skipped"); }
                    }
                }
            }
        }
    }
}

/// Advising an idle owner must not depend on cleanup's writer exclusion or
/// on a complete archive backfill. This read-only pass runs even during work.
async fn pressure_inventory(
    worker: &Worker,
    usage: Arc<std::sync::Mutex<resource_usage::Inventory>>,
    now_ms: i64,
    available: Option<u64>,
    critical: bool,
    mount: &str,
    sample: &MachineSample,
) -> anyhow::Result<()> {
    let worker_id = worker.identity.meta.worker_id.to_string();
    // A full filesystem may reject archive projection writes or backfill.
    // Continue discovery without attribution instead of hiding its consumers.
    let (mut places, _) = worker.journal.build_folder_places(&worker_id).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "pressure inventory cannot refresh placement; continuing unowned");
        (Vec::new(), true)
    });
    let mut ids: std::collections::BTreeSet<_> = worker.journal.resource_session_ids().await.unwrap_or_default().into_iter().collect();
    ids.extend(places.iter().map(|r| r.session_id.clone()).filter(|id| !id.is_empty()));
    let mut archives = std::collections::BTreeMap::new();
    for ids in ids.into_iter().collect::<Vec<_>>().chunks(256) {
        // Unknown/missing context is unavailable, never permission to wake.
        archives.extend(ids.iter().cloned().map(|id| (id, Some(i64::MAX))));
        let context = tokio::time::timeout(
            Duration::from_secs(3),
            worker.link.call("build_folders.context", serde_json::json!({"session_ids": ids})),
        )
        .await;
        if let Ok(Ok(context)) = context
            && let Some(states) = context["sessions"].as_array()
        {
            for state in states {
                if let Some(id) = state["session_id"].as_str().filter(|id| archives.contains_key(*id)) {
                    let archived =
                        if state["archived_at_ms"].is_null() { None } else { Some(state["archived_at_ms"].as_i64().unwrap_or(i64::MAX)) };
                    archives.insert(id.to_owned(), archived);
                }
            }
            // Unlike maintenance, advice needs no lifecycle lock or durable
            // archive write. At zero free bytes that write may be impossible.
        }
    }
    // Archive state is authoritative on the head. Re-resolve ownership after
    // refreshing it, before waking anyone, including an otherwise idle actor.
    for place in &mut places {
        place.archived_at_ms = archives.get(&place.session_id).copied().unwrap_or(Some(i64::MAX));
    }
    let mut targets = worker.journal.resource_target_references_with_archives(&worker_id, &archives).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "pressure inventory cannot read target attribution; continuing unowned");
        Vec::new()
    });
    if archives.is_empty() {
        for target in &mut targets {
            target.session_id.clear();
        }
    }
    let owners = worker.journal.resource_scope_owners(&archives).await.unwrap_or_default();
    let (home, temp) = {
        let overrides = worker.overrides.lock().unwrap();
        (overrides.guardian_home.clone().or_else(dirs::home_dir), overrides.guardian_temp.clone().unwrap_or_else(std::env::temp_dir))
    };
    let state = worker.state_dir.clone();
    let (folders, inventory_incomplete) = tokio::task::spawn_blocking(move || {
        let (mut references, _) = build_folders::prepare_references(&state, places);
        // Workspace-discovered output follows a child's lead too. Resolve the
        // original managed scope before replacing the attribution session id.
        for reference in &mut references {
            reference.session_id = owners.get(&reference.session_id).cloned().unwrap_or_default();
            reference.archived_at_ms = archives.get(&reference.session_id).copied().unwrap_or(Some(i64::MAX));
        }
        // Exact command references are not workspace scopes: do not broaden
        // them to the repository containing their build output.
        references.extend(targets.into_iter().filter_map(|mut r| {
            r.path = r.path.canonicalize().ok()?;
            r.carbon6_owned = false;
            Some(r)
        }));
        let mut usage = usage.lock().unwrap();
        let folders = usage.advance(home.as_deref(), &temp, &references, now_ms);
        (folders, usage.incomplete())
    })
    .await?;
    // Generic small directories do not warrant a cleanup card. Marker-proven
    // output is retained even when small; incomplete sizes remain lower bounds.
    let folders = pressure_folders(
        folders
            .into_iter()
            .filter(|folder| {
                crate::resource_guardian::disk_for(sample, std::path::Path::new(&folder.path)).is_some_and(|disk| disk.mount == mount)
            })
            .collect(),
    )?;
    let plan = crate::resource_guardian::plan(&folders);
    tracing::info!(
        consumers = folders.len(),
        owners = plan.sessions.len(),
        unowned = plan.foreign.len() + plan.orphans.len(),
        inventory_incomplete,
        "resource guardian consumer inventory advanced (partial sizes are lower bounds)"
    );
    {
        let notify = critical && worker.resource_guardian.lock().unwrap().mount(mount).needs_critical_notice();
        let message = format!(
            "{} disk/resource pressure: available bytes {available:?}. Top consumers (incomplete sizes are lower bounds):\n{}",
            if critical { "Critical" } else { "Warning" },
            crate::resource_guardian::listing(&folders)
        );
        let message: String = message.chars().take(1024).collect();
        let episode = worker.resource_guardian.lock().unwrap().mount(mount).episode(mount, available);
        match worker
            .link
            .call(
                "resource_guardian.pressure",
                serde_json::json!({"critical": critical, "warning": true, "notify": notify, "message": message, "folders": folders, "episode": episode}),
            )
            .await
        {
            Ok(_) => {
                if notify {
                    worker.resource_guardian.lock().unwrap().mount(mount).critical_notified();
                    persist_guardian(worker).await?;
                }
            }
            Err(error) => tracing::warn!(%error, "resource guardian could not report pressure to Machines"),
        }
    }
    if folders.is_empty() {
        tracing::info!("resource guardian no consumers identified yet; requesting pressure review without deletion options");
        pressure_review_unavailable(worker, mount, available, critical).await?;
    }
    let mut review = plan.foreign;
    // Automatic maintenance may be busy or unable to write archive context.
    // Unowned managed output still deserves review; ownership is not recovery.
    review.extend(plan.orphans);
    let mut escalated = Vec::new();
    for (session, owned) in &plan.sessions {
        if worker.resource_guardian.lock().unwrap().mount(mount).needs_notice(session) {
            let notice_id = worker.resource_guardian.lock().unwrap().mount(mount).notice_id(session, now_ms);
            // The command id is durable before delivery; a crash after actor
            // acceptance retries that same id, which the actor deduplicates.
            persist_guardian(worker).await?;
            let summary = cleanup_summary(owned, &worker.identity.meta.worker_name);
            let listing = format!("{summary}\n\n{}", crate::resource_guardian::listing(owned));
            match worker.sessions.machine_reclaim_notice(session, &listing, &notice_id).await {
                Ok(()) => {
                    worker.resource_guardian.lock().unwrap().mount(mount).begin_followup(session, now_ms, available);
                    persist_guardian(worker).await?;
                    tracing::info!(%session, consumers = owned.len(), "resource guardian notified owner");
                }
                Err(error) => {
                    tracing::info!(%session, %error, "resource guardian owner unavailable; requesting cleanup review");
                    // A stopped actor must not silently strand its storage.
                    review.extend(owned.iter().cloned());
                }
            }
        }
        let followup_due = worker.resource_guardian.lock().unwrap().mount(mount).followup_due(session, now_ms, available);
        if followup_due {
            review.extend(owned.iter().cloned());
            escalated.push(session.clone());
        } else if critical {
            review.extend(owned.iter().cloned());
        }
    }
    // One worker card includes all unowned and escalated owned consumers;
    // independent owners must not overwrite one another's review inventory.
    review.sort_by(|a, b| a.path.cmp(&b.path));
    review.dedup_by(|a, b| a.path == b.path);
    review.sort_by_key(|f| std::cmp::Reverse(f.bytes));
    // Sizes and completeness change throughout an incremental scan. Neither is
    // a new consumer or a new episode, so neither may re-arm a review card.
    let keys = reclaim_card_keys(&review);
    let needs_unowned_card = keys.iter().any(|key| worker.resource_guardian.lock().unwrap().mount(mount).needs_card(key));
    let critical_review = critical && worker.resource_guardian.lock().unwrap().mount(mount).needs_critical_review();
    if !review.is_empty() && (needs_unowned_card || critical_review) {
        let episode = worker.resource_guardian.lock().unwrap().mount(mount).episode(mount, available);
        let card = worker
            .link
            .call(
                "build_folders.cleanup_card",
                serde_json::json!({"folders": review, "group": episode["id"], "episode": episode, "escalated": escalated, "critical": critical}),
            )
            .await?;
        {
            let mut guardians = worker.resource_guardian.lock().unwrap();
            let guardian = guardians.mount(mount);
            guardian.review_card(card["id"].as_i64(), critical);
            for key in keys {
                guardian.card_sent(&key);
            }
            for session in escalated {
                guardian.card_sent(&session);
            }
        }
        persist_guardian(worker).await?;
        tracing::info!(consumers = review.len(), "resource guardian requested cleanup review card");
    } else {
        tracing::info!(
            consumers = review.len(),
            needs_card = needs_unowned_card,
            "resource guardian no new cleanup card (empty, already reviewed, or request failed)"
        );
    }
    // Publish the completed handling state, rather than waiting another
    // sampler interval before Machines can show owners and the review link.
    let episode = worker.resource_guardian.lock().unwrap().mount(mount).episode(mount, available);
    worker
        .link
        .call(
            "resource_guardian.pressure",
            serde_json::json!({
                "critical": critical, "warning": true, "notify": false,
                "message": "Storage is low. Owner sessions are handling their output; review the linked card if help is needed.",
                "folders": folders, "episode": episode,
            }),
        )
        .await?;
    Ok(())
}

/// A bounded or unavailable scan must never make observed pressure silent.
/// This card offers no deletion, because no consumer has been identified.
async fn pressure_review_unavailable(worker: &Worker, mount: &str, available: Option<u64>, critical: bool) -> anyhow::Result<()> {
    const KEY: &str = "review:inventory-unavailable";
    if worker.resource_guardian.lock().unwrap().mount(mount).needs_card(KEY)
        || (critical && worker.resource_guardian.lock().unwrap().mount(mount).needs_critical_review())
    {
        let episode = worker.resource_guardian.lock().unwrap().mount(mount).episode(mount, available);
        let card = worker
            .link
            .call(
                "build_folders.cleanup_card",
                serde_json::json!({"folders": [], "pressure": true, "group": episode["id"], "episode": episode, "critical": critical}),
            )
            .await?;
        {
            let mut guardians = worker.resource_guardian.lock().unwrap();
            let guardian = guardians.mount(mount);
            guardian.card_sent(KEY);
            guardian.review_card(card["id"].as_i64(), critical);
        }
        persist_guardian(worker).await?;
        tracing::info!("resource guardian requested pressure review without identified consumers");
    }
    Ok(())
}

fn cleanup_summary(folders: &[c6_api::machines::MachineBuildFolder], worker: &str) -> String {
    let bytes = folders.iter().fold(0u64, |sum, folder| sum.saturating_add(folder.bytes));
    let size = if folders.iter().any(|folder| folder.partial) {
        // Round a lower bound down, never above the bytes actually observed.
        let tenths = bytes / 100_000_000;
        format!("at least {}.{} GB (scan incomplete)", tenths / 10, tenths % 10)
    } else {
        format!("about {:.1} GB", bytes as f64 / 1_000_000_000.0)
    };
    format!("cleanup requested: {size} of your build output on {worker}")
}

fn reclaim_card_keys(folders: &[c6_api::machines::MachineBuildFolder]) -> Vec<String> {
    folders.iter().map(|folder| format!("review:{}", folder.path)).collect()
}

fn pressure_folders(mut folders: Vec<c6_api::machines::MachineBuildFolder>) -> anyhow::Result<Vec<c6_api::machines::MachineBuildFolder>> {
    folders.retain(|folder| !folder.partial || folder.bytes >= 64 * 1024 * 1024);
    // Preserve the largest consumers when bounding the wire payload, rather
    // than whichever paths happen to sort first in the scanner's map.
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.bytes));
    folders.truncate(256);
    while serde_json::to_vec(&folders)?.len() > 60 * 1024 {
        folders.pop();
    }
    Ok(folders)
}

fn send_sample(tx: &crate::link::WorkerTx, sample: &MachineSample) {
    if let Ok(sample_json) = serde_json::to_vec(sample) {
        let _ = tx.try_send(WorkerMsg { msg: Some(worker_msg::Msg::MachineSample(c6_proto::MachineSample { sample_json })) });
    }
}

pub(crate) async fn disk_scan(worker: &Worker) -> anyhow::Result<serde_json::Value> {
    // Reject excess requests rather than spawning an unbounded blocking queue.
    // The permit lives in the closure even if its async caller is cancelled.
    let permit = worker.disk_scan.clone().try_acquire_owned().map_err(|_| anyhow::anyhow!("disk investigation already running"))?;
    let mut roots = worker.sessions.launch_pressure.disk_paths();
    roots.insert(0, worker.state_dir.clone());
    let (references, attribution_partial) = build_context(worker).await?;
    let state = worker.state_dir.clone();
    let scan = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let home = dirs::home_dir();
        let temp = std::env::temp_dir();
        let mut scan = investigate(&roots, home.as_deref(), &temp);
        let (references, preparation_partial) = build_folders::prepare_references(&state, references);
        let (roots, root_partial) = investigation_roots(&roots, home.as_deref(), &temp);
        let builds = build_folders::discover(&roots, &references, &[], build_folders::Limits::default());
        scan.entries += builds.entries;
        scan.partial |= builds.partial || root_partial || attribution_partial || preparation_partial;
        scan.build_folders = builds.folders;
        if attribution_partial || preparation_partial {
            for folder in &mut scan.build_folders {
                folder.partial = true;
            }
        }
        scan
    })
    .await?;
    Ok(serde_json::to_value(scan)?)
}

async fn build_context(worker: &Worker) -> anyhow::Result<(Vec<build_folders::Reference>, bool)> {
    use std::collections::BTreeSet;
    let (mut references, partial) =
        tokio::time::timeout(Duration::from_secs(5), worker.journal.build_folder_places(&worker.identity.meta.worker_id.to_string()))
            .await??;
    let active: BTreeSet<_> = worker
        .journal
        .build_folder_active_sessions()
        .await?
        .into_iter()
        .chain(
            worker
                .sessions
                .liveness_report()
                .sessions
                .into_iter()
                .filter(|s| {
                    s.actor_state != c6_proto::SessionActorState::Idle as i32
                        && s.actor_state != c6_proto::SessionActorState::Stopped as i32
                        || s.running_background_tasks > 0
                        || s.running_background_processes > 0
                })
                .map(|s| s.session_id),
        )
        .collect();
    // Shells, held CLI processes and terminals may cd after launch, including
    // into another session's archived workspace. Their initial session scope
    // cannot prove which build outputs they currently use. Durable pending
    // launch receipts count too; cleanup requires worker-wide quiescence.
    let terminal = worker.terminals.list().iter().any(|t| t.exited.is_none());
    let writer_active = terminal || !active.is_empty();
    for reference in &mut references {
        reference.active = writer_active;
    }
    Ok((references, partial || writer_active))
}

pub(crate) async fn build_folder_archives(worker: &Worker, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct State {
        session_id: String,
        archived_at_ms: Option<i64>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        sessions: Vec<State>,
    }
    let request: Request = serde_json::from_value(params)?;
    anyhow::ensure!(request.sessions.len() <= 256, "too many archive states");
    let _build_use = worker.journal.build_folder_lifecycle.read().await;
    let states: Vec<_> = request.sessions.into_iter().map(|s| (s.session_id, s.archived_at_ms)).collect();
    worker.journal.set_build_folder_archives(&worker.identity.meta.worker_id.to_string(), &states).await?;
    Ok(serde_json::json!({"updated": states.len()}))
}

pub(crate) async fn remove_build_folders(worker: &Worker, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        path: std::path::PathBuf,
        #[serde(default)]
        incremental_only: bool,
        #[serde(default)]
        confirmed: bool,
    }
    let request: Request = serde_json::from_value(params)?;
    anyhow::ensure!(request.confirmed, "explicit confirmation is required to remove build folders");
    // Never await a queued writer: turns can reserve shell writers while
    // already holding a reader. try_write also makes manual refusal immediate.
    let lifecycle = worker
        .journal
        .build_folder_lifecycle
        .clone()
        .try_write_owned()
        .map_err(|_| anyhow::anyhow!("build folders are in use; try again when sessions are idle"))?;
    let permit = worker.disk_scan.clone().try_acquire_owned().map_err(|_| anyhow::anyhow!("disk investigation already running"))?;
    let (references, partial) = build_context(worker).await?;
    anyhow::ensure!(!partial, "cannot establish complete active build-folder attribution");
    let state = worker.state_dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        let (_permit, _lifecycle) = (permit, lifecycle);
        anyhow::ensure!(
            request.path.canonicalize().is_ok_and(|path| path == request.path),
            "use the exact canonical path returned by disk investigation"
        );
        let (references, preparation_partial) = build_folders::prepare_references(&state, references);
        anyhow::ensure!(!preparation_partial, "cannot resolve complete build-folder attribution");
        // Only a recognized target/custom Rust directory or its incremental
        // child is removable. Never treat an arbitrary requested path as owned.
        anyhow::ensure!(
            !references.iter().any(|r| r.scope && r.path == request.path),
            "a session workspace is not a removable build folder"
        );
        // A complete byte inventory is not needed to identify an explicitly
        // selected Cargo root. Large targets routinely exceed the scan budget.
        // Keep the existing worker-wide writer exclusion and fd-relative,
        // no-follow bounded removal; never widen this to a containing folder.
        if !request.incremental_only && request.confirmed && resource_usage::cargo_target(&request.path) {
            let folder = c6_api::machines::MachineBuildFolder { path: request.path.to_string_lossy().into_owned(), ..Default::default() };
            return Ok::<_, anyhow::Error>(build_folders::cleanup_with(
                &[folder],
                false,
                |_| false,
                build_folders::remove_cargo_target_local,
            ));
        }
        let scan_root = if request.incremental_only {
            build_folders::incremental_scan_root(&build_folders::LocalFs, &request.path)
        } else {
            request.path.clone()
        };
        let scan = build_folders::discover(&[scan_root], &references, &[], build_folders::Limits::default());
        anyhow::ensure!(
            scan.folders.iter().any(|f| std::path::Path::new(&f.path) == request.path),
            "requested path is not a recognized build folder"
        );
        let selected: Vec<_> = if request.incremental_only {
            scan.folders.into_iter().filter(|f| f.incremental && std::path::Path::new(&f.path).starts_with(&request.path)).collect()
        } else {
            scan.folders.into_iter().filter(|f| std::path::Path::new(&f.path) == request.path).collect()
        };
        anyhow::ensure!(!selected.is_empty(), "no recognized build folder at the requested path");
        anyhow::ensure!(!selected.iter().any(|f| f.active), "build folder is active");
        anyhow::ensure!(!selected.iter().any(|f| f.partial), "build folder scan is incomplete; removal is not safe");
        let mut planned = Vec::new();
        for folder in selected {
            let exact = build_folders::CleanupRequest::Confirmed { path: folder.path.clone().into(), confirmed: request.confirmed };
            planned.extend(build_folders::plan(&[folder], &exact, c6_core::now_ms(), build_folders::DEFAULT_ARCHIVED_GRACE));
        }
        Ok::<_, anyhow::Error>(build_folders::cleanup_with(&planned, false, |_| false, build_folders::remove_local))
    })
    .await??;
    Ok(serde_json::to_value(result)?)
}

async fn maintain_build_folders(worker: &Worker) -> anyhow::Result<()> {
    // Archive state belongs to the head, not the worker event stream. Refresh
    // before lifecycle exclusion so a slow head cannot block session starts.
    // A disconnected worker must not trust an old archive after an unarchive.
    if !worker.link.is_connected() {
        return Ok(());
    }
    let (places, partial) = worker.journal.build_folder_places(&worker.identity.meta.worker_id.to_string()).await?;
    anyhow::ensure!(!partial, "build folder archive attribution is partial");
    let ids: Vec<_> = places.into_iter().map(|p| p.session_id).collect();
    let context =
        tokio::time::timeout(Duration::from_secs(3), worker.link.call("build_folders.context", serde_json::json!({"session_ids": ids})))
            .await??;
    let states = context["sessions"].as_array().ok_or_else(|| anyhow::anyhow!("invalid build folder archive context"))?;
    for batch in states.chunks(256) {
        build_folder_archives(worker, serde_json::json!({"sessions": batch})).await?;
    }
    let lifecycle =
        worker.journal.build_folder_lifecycle.clone().try_write_owned().map_err(|_| anyhow::anyhow!("session lifecycle is active"))?;
    let permit = worker.disk_scan.clone().try_acquire_owned().map_err(|_| anyhow::anyhow!("disk scan is busy"))?;
    let (references, partial) = build_context(worker).await?;
    let state = worker.state_dir.clone();
    let warning_percent = worker.disk_warning_percent();
    let result = tokio::task::spawn_blocking(move || {
        let (_permit, _lifecycle) = (permit, lifecycle);
        let grace = crate::compile_cache::load(&state).map(|c| Duration::from_secs(u64::from(c.archived_grace_days) * 86_400))?;
        let (references, preparation_partial) = build_folders::prepare_references(&state, references);
        // Scan only managed storage and attributed session scopes. Unrelated
        // home directories are never traversed by automatic maintenance.
        let roots: Vec<_> = [state.join("worktrees"), state.join("scratch")].into_iter().filter_map(|p| p.canonicalize().ok()).collect();
        let mut scan = build_folders::discover(&roots, &references, &[], build_folders::Limits::default());
        for folder in &mut scan.folders {
            folder.partial |= partial || preparation_partial;
            if folder.session_ids.is_empty() && roots.iter().any(|root| std::path::Path::new(&folder.path).starts_with(root)) {
                folder.carbon6_owned = true;
                // A retained modification time starts the ordinary archive
                // grace for unreferenced managed output, never immediate deletion.
                folder.archived_at_ms = folder.modified_ms;
            }
        }
        let (planned, pressure) = maintenance_plan(scan.folders.clone(), warning_percent, c6_core::now_ms(), grace, crate::disk::sample);
        let notice_sessions: Vec<_> = planned.iter().flat_map(|f| f.session_ids.clone()).collect();
        let result = build_folders::cleanup_with(&planned, pressure, |_| false, build_folders::remove_local);
        Ok::<_, anyhow::Error>((result, notice_sessions, scan.folders))
    })
    .await??;
    if let Some(notice) = result.0.notice {
        tracing::warn!(%notice, "automatic build folder cleanup");
        if worker.link.call("build_folders.cleaned", serde_json::json!({"message": notice})).await.is_err() {
            worker.sessions.build_cleanup_notice(&result.1, notice).await?;
        }
    }
    for error in result.0.errors {
        tracing::warn!(%error, "automatic build folder cleanup failed");
    }
    Ok(())
}

fn maintenance_plan(
    folders: Vec<c6_api::machines::MachineBuildFolder>,
    warning_percent: f64,
    now_ms: i64,
    grace: Duration,
    mut sample: impl FnMut(&std::path::Path) -> Option<crate::disk::Space>,
) -> (Vec<c6_api::machines::MachineBuildFolder>, bool) {
    use std::collections::BTreeMap;
    // Use statfs/statvfs's actual mount identity, not lexical longest-prefix:
    // /private/tmp is on Darwin's Data volume via an APFS firmlink.
    let mut partitions = BTreeMap::<std::path::PathBuf, (u64, Vec<_>)>::new();
    let mut ordinary = Vec::new();
    for folder in folders {
        let space = sample(std::path::Path::new(&folder.path));
        if let Some(space) = space.filter(|s| s.total > 0) {
            let threshold = (space.total as f64 * warning_percent / 100.0).ceil() as u64;
            let deficit = threshold.saturating_sub(space.free);
            if deficit > 0 {
                let partition = partitions.entry(space.mount).or_default();
                partition.0 = partition.0.max(deficit);
                partition.1.push(folder);
                continue;
            }
        }
        ordinary.push(folder);
    }
    let mut planned = build_folders::plan(&ordinary, &build_folders::CleanupRequest::Archived, now_ms, grace);
    let mut pressure = false;
    for (_, (deficit, folders)) in partitions {
        let cleanup = build_folders::plan(&folders, &build_folders::CleanupRequest::DiskPressure { bytes_to_free: deficit }, now_ms, grace);
        pressure |= !cleanup.is_empty();
        planned.extend(cleanup);
    }
    (planned, pressure)
}

fn investigation_roots(
    known: &[std::path::PathBuf],
    home: Option<&std::path::Path>,
    temp: &std::path::Path,
) -> (Vec<std::path::PathBuf>, bool) {
    use std::path::{Path, PathBuf};
    const MAX_ROOTS: usize = 64;
    fn add(roots: &mut Vec<PathBuf>, path: &Path, partial: &mut bool) {
        if roots.len() >= MAX_ROOTS {
            *partial = true;
            return;
        }
        // Resolve only these trusted starting directories, never traversal's
        // symlinks. /tmp itself is a symlink on macOS.
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) => {
                *partial |= error.kind() != std::io::ErrorKind::NotFound;
                return;
            }
        };
        if !path.is_dir() || roots.iter().any(|root| path.starts_with(root)) {
            return;
        }
        if roots.iter().any(|root| root.starts_with(&path)) {
            *partial = true;
            return;
        }
        roots.push(path);
    }
    fn children(roots: &mut Vec<PathBuf>, path: &Path, partial: &mut bool) {
        if path.canonicalize().is_ok_and(|path| roots.iter().any(|root| path.starts_with(root))) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            *partial = true;
            return;
        };
        let entries: Vec<_> = entries.take(129).collect();
        *partial |= entries.len() > 128;
        let mut paths = Vec::new();
        for entry in entries.into_iter().take(128) {
            match entry.and_then(|entry| Ok((entry.file_type()?, entry.path()))) {
                Ok((kind, path)) if kind.is_dir() => paths.push(path),
                Ok(_) => {}
                Err(_) => *partial = true,
            }
        }
        paths.sort();
        for path in paths {
            add(roots, &path, partial);
        }
    }
    let mut roots = Vec::new();
    let mut partial = false;
    if let Some(state) = known.first() {
        add(&mut roots, state, &mut partial);
    }
    if let Some(home) = home {
        add(&mut roots, &home.join("targets"), &mut partial);
        add(&mut roots, &home.join(".cargo"), &mut partial);
    }
    // Broad home/temp ancestors would swallow prioritized roots, so those
    // are covered by bounded child-directory enumeration below instead.
    for path in known.iter().skip(1) {
        if Some(path.as_path()) != home && path != temp {
            add(&mut roots, path, &mut partial);
        }
    }
    add(&mut roots, temp, &mut partial);
    children(&mut roots, temp, &mut partial);
    if let Some(home) = home {
        children(&mut roots, home, &mut partial);
    }
    (roots, partial)
}

fn investigate(known: &[std::path::PathBuf], home: Option<&std::path::Path>, temp: &std::path::Path) -> c6_api::machines::MachineDiskScan {
    let started = std::time::Instant::now();
    let (roots, partial) = investigation_roots(known, home, temp);
    scan_each(
        &roots,
        partial,
        c6_core::now_ms(),
        || started.elapsed(),
        |root, limits| c6_core::machines::scan_disk(&[root.to_owned()], limits),
    )
}

fn scan_each(
    roots: &[std::path::PathBuf],
    partial: bool,
    at_ms: i64,
    elapsed: impl Fn() -> Duration,
    mut scan: impl FnMut(&std::path::Path, c6_core::machines::DiskScanLimits) -> c6_api::machines::MachineDiskScan,
) -> c6_api::machines::MachineDiskScan {
    let limits = c6_core::machines::DiskScanLimits::default();
    let mut result = c6_api::machines::MachineDiskScan { at_ms, partial, ..Default::default() };
    let mut remaining = limits.max_entries;
    for (i, root) in roots.iter().enumerate() {
        let time = limits.max_duration.saturating_sub(elapsed());
        if remaining == 0 || time.is_zero() {
            result.partial = true;
            break;
        }
        let count = roots.len() - i;
        // A huge first directory cannot spend every other root's budget.
        let part = c6_core::machines::DiskScanLimits {
            max_entries: (remaining / count).max(1),
            max_duration: time / count as u32,
            max_folders: limits.max_folders,
        };
        let scan = scan(root, part);
        remaining = remaining.saturating_sub(scan.entries);
        result.entries += scan.entries;
        result.partial |= scan.partial;
        result.folders.extend(scan.folders);
    }
    result.folders.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    result.folders.truncate(limits.max_folders);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_cleanup_summary_keeps_partial_inventory_as_a_lower_bound() {
        use c6_api::machines::MachineBuildFolder;
        let mut folders = [
            MachineBuildFolder { bytes: 1_260_000_000, partial: true, ..Default::default() },
            MachineBuildFolder { bytes: 490_000_000, ..Default::default() },
        ];
        assert_eq!(
            cleanup_summary(&folders, "Fixture worker"),
            "cleanup requested: at least 1.7 GB (scan incomplete) of your build output on Fixture worker"
        );
        folders[0].partial = false;
        assert_eq!(cleanup_summary(&folders, "Fixture worker"), "cleanup requested: about 1.8 GB of your build output on Fixture worker");
    }

    #[test]
    fn large_unowned_test_data_survives_incomplete_inventory_and_receives_review_keys() {
        use c6_api::machines::MachineBuildFolder;
        let folders = pressure_folders(vec![MachineBuildFolder {
            path: "/fixture/temporary/test-data".into(),
            bytes: 67 << 30,
            partial: true,
            ..Default::default()
        }])
        .unwrap();
        let plan = crate::resource_guardian::plan(&folders);
        assert_eq!(plan.foreign.len(), 1);
        assert!(plan.sessions.is_empty());
        assert!(plan.foreign[0].partial, "incomplete generic data cannot authorize deletion");
        assert_eq!(reclaim_card_keys(&plan.foreign), ["review:/fixture/temporary/test-data"]);

        // Even tiny marker-proven rows can exceed the head's 256-row limit.
        let many = (0..300).map(|n| MachineBuildFolder { path: format!("/fixture/target-{n}"), bytes: n, ..Default::default() }).collect();
        let bounded = pressure_folders(many).unwrap();
        assert_eq!(bounded.len(), 256);
        assert_eq!(bounded[0].bytes, 299);
    }

    #[test]
    fn incremental_sizes_and_completeness_do_not_rearm_review_cards() {
        use c6_api::machines::MachineBuildFolder;
        let mut guardian = crate::resource_guardian::Guardian::default();
        let mut folder = MachineBuildFolder { path: "/fixture/output".into(), bytes: 64 << 20, partial: true, ..Default::default() };
        let keys = reclaim_card_keys(&[folder.clone()]);
        guardian.card_sent(&keys[0]);
        folder.bytes *= 2;
        folder.partial = false;
        let completed = reclaim_card_keys(&[folder]);
        assert_eq!(keys, completed);
        assert!(!guardian.needs_card(&completed[0]));
    }

    #[test]
    fn maintenance_uses_actual_mount_deficits_without_cross_partition_credit() {
        use c6_api::machines::MachineBuildFolder;
        const GIB: u64 = 1 << 30;
        let folder = |path: &str, bytes, used| MachineBuildFolder {
            path: path.into(),
            bytes,
            last_used_ms: Some(used),
            archived_at_ms: Some(0),
            carbon6_owned: true,
            ..Default::default()
        };
        let folders = vec![
            folder("/private/tmp/a1/target", 60 * GIB, 1),
            folder("/Users/caches/a2/target", 60 * GIB, 2),
            folder("/Users/caches/a3/target", 60 * GIB, 3),
            folder("/Volumes/other/b1/target", 5 * GIB, 1),
            folder("/Volumes/other/b2/target", 5 * GIB, 2),
            folder("/Volumes/other/b3/target", 5 * GIB, 3),
        ];
        let (planned, pressure) = maintenance_plan(folders, 10.0, 100, Duration::ZERO, |path| {
            Some(if path.starts_with("/Volumes/other") {
                crate::disk::Space { mount: "/Volumes/other".into(), free: 0, total: 100 * GIB }
            } else {
                crate::disk::Space { mount: "/System/Volumes/Data".into(), free: 100 * GIB, total: 2 * 1024 * GIB }
            })
        });
        assert!(pressure);
        let paths: Vec<_> = planned.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["/private/tmp/a1/target", "/Users/caches/a2/target", "/Volumes/other/b1/target", "/Volumes/other/b2/target"]);
        let result = build_folders::cleanup_with(&planned, pressure, |_| false, |_| Ok(()));
        assert_eq!(result.bytes, 130 * GIB);
        assert!(result.notice.unwrap().contains("4 inactive carbon6"));
    }

    #[tokio::test]
    async fn build_folder_removal_requires_confirmation_and_excludes_launches_and_only_removes_selected_output() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().canonicalize().unwrap();
        let cwd = state.join("worktrees/repo/session");
        let target = cwd.join("target");
        std::fs::create_dir_all(target.join("debug/incremental")).unwrap();
        std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(target.join("debug/app"), "binary").unwrap();
        std::fs::write(target.join("debug/incremental/object"), "object").unwrap();
        let identity = crate::Identity {
            meta: crate::identity::IdentityMeta {
                worker_id: c6_core::WorkerId::new(),
                worker_name: "build-cleanup".into(),
                head_url: "https://localhost:1".into(),
                tls_domain: None,
            },
            key_pem: String::new(),
            cert_pem: String::new(),
            ca_pem: String::new(),
        };
        let worker = Worker::open_with_resource_sampler(&state, identity, crate::ResourceMeasurement::default).await.unwrap();
        let started = c6_proto::SessionEvent {
            seq: 1,
            ts_ms: 1,
            kind: Some(c6_proto::session_event::Kind::Started(c6_proto::SessionStarted {
                cwd: cwd.to_string_lossy().into_owned(),
                ..Default::default()
            })),
        };
        worker.journal.create_session("s", &c6_proto::CreateSession::default(), &started).await.unwrap();
        assert!(remove_build_folders(&worker, serde_json::json!({"path": target})).await.unwrap_err().to_string().contains("confirmation"));
        let turn = worker.journal.build_folder_lifecycle.clone().read_owned().await;
        assert!(remove_build_folders(&worker, serde_json::json!({"path": target, "confirmed": true})).await.is_err());
        drop(turn);
        let owner = worker.journal.shell_owner("s", "s");
        let reservation = owner.reserve("task").await.unwrap();
        assert!(
            remove_build_folders(&worker, serde_json::json!({"path": target, "confirmed": true}))
                .await
                .unwrap_err()
                .to_string()
                .contains("active")
        );
        assert!(target.join("debug/app").exists());
        owner.not_launched(&reservation).await.unwrap();
        let other_cwd = state.join("worktrees/repo/other-session");
        std::fs::create_dir_all(&other_cwd).unwrap();
        worker
            .journal
            .create_session(
                "other-session",
                &c6_proto::CreateSession::default(),
                &c6_proto::SessionEvent {
                    seq: 1,
                    kind: Some(c6_proto::session_event::Kind::Started(c6_proto::SessionStarted {
                        cwd: other_cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let other_owner = worker.journal.shell_owner("other-session", "other-session");
        let pending = other_owner.reserve("may-cd-into-shared-target").await.unwrap();
        let (references, partial) = build_context(&worker).await.unwrap();
        assert!(partial, "a pending shell from another scope must block global cleanup");
        assert!(references.iter().all(|reference| reference.active));
        assert!(remove_build_folders(&worker, serde_json::json!({"path": target, "confirmed": true})).await.is_err());
        assert!(target.join("debug/app").exists());
        other_owner.not_launched(&pending).await.unwrap();
        worker.journal.track_claude_process("other-session", 123).await.unwrap();
        assert!(
            remove_build_folders(&worker, serde_json::json!({"path": target, "confirmed": true})).await.is_err(),
            "an idle held CLI in another scope may still write this target"
        );
        worker.journal.untrack_claude_process("other-session", 123).await.unwrap();
        assert!(!build_context(&worker).await.unwrap().1, "cleanup becomes available once durable writer barriers are gone");
        assert!(
            remove_build_folders(&worker, serde_json::json!({"path": state, "incremental_only": true, "confirmed": true}))
                .await
                .unwrap_err()
                .to_string()
                .contains("recognized")
        );
        let result =
            remove_build_folders(&worker, serde_json::json!({"path": target, "incremental_only": true, "confirmed": true})).await.unwrap();
        assert_eq!(result["removed"].as_array().unwrap().len(), 1);
        assert!(!target.join("debug/incremental").exists());
        assert!(target.join("debug/app").exists());
        let result = remove_build_folders(&worker, serde_json::json!({"path": target, "confirmed": true})).await.unwrap();
        assert_eq!(result["removed"].as_array().unwrap().len(), 1);
        assert!(!target.exists());
        let external = tempfile::tempdir().unwrap();
        let external_target = external.path().canonicalize().unwrap().join("custom-cache");
        let incremental = external_target.join("triple/debug/incremental");
        std::fs::create_dir_all(&incremental).unwrap();
        std::fs::write(external_target.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(external_target.join("triple/debug/app"), "keep").unwrap();
        std::fs::write(incremental.join("object"), "remove").unwrap();
        let result = remove_build_folders(&worker, serde_json::json!({"path": incremental, "incremental_only": true, "confirmed": true}))
            .await
            .unwrap();
        assert_eq!(result["removed"], serde_json::json!([incremental]));
        assert!(!incremental.exists());
        assert!(external_target.join("triple/debug/app").exists(), "explicit incremental removal must preserve external sibling output");
    }

    #[tokio::test]
    async fn high_load_telemetry_never_requests_reclaim_or_a_cleanup_card() {
        use c6_proto::{WorkerMsg, worker_msg};
        const GIB: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().canonicalize().unwrap();
        let identity = crate::Identity {
            meta: crate::identity::IdentityMeta {
                worker_id: c6_core::WorkerId::new(),
                worker_name: "synthetic-load".into(),
                head_url: "https://localhost:1".into(),
                tls_domain: None,
            },
            key_pem: String::new(),
            cert_pem: String::new(),
            ca_pem: String::new(),
        };
        let worker = Worker::open_with_resource_sampler(&state, identity, crate::ResourceMeasurement::default).await.unwrap();
        let home = state.join("synthetic-home");
        let temp = state.join("synthetic-temp");
        let cwd = state.join("workspace");
        for path in [&home, &temp, &cwd] {
            std::fs::create_dir(path).unwrap();
        }
        {
            let mut overrides = worker.overrides.lock().unwrap();
            overrides.guardian_home = Some(home);
            overrides.guardian_temp = Some(temp);
            overrides.machine_every = Some(Duration::from_secs(86_400));
        }
        worker
            .journal
            .create_session(
                "synthetic-session",
                &c6_proto::CreateSession::default(),
                &c6_proto::SessionEvent {
                    seq: 1,
                    kind: Some(c6_proto::session_event::Kind::Started(c6_proto::SessionStarted {
                        cwd: cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        worker.set_machine_sampler(|| MachineSample {
            at_ms: 1,
            load: [1000.0; 3],
            cpu_percent: 100.0,
            cpu_count: 8,
            memory_total: 100 * GIB,
            memory_available: 83 * GIB,
            disks: vec![c6_api::machines::MachineDisk {
                mount: "/".into(),
                total: 7300 * GIB,
                available: 1900 * GIB,
                ..Default::default()
            }],
            ..Default::default()
        });
        let (tx, mut rx) = crate::link::WorkerTx::new();
        worker.link.connected(tx.clone());
        let stop = CancellationToken::new();
        let sampling = tokio::spawn(run(worker.clone(), tx, stop.clone()));
        let mut sampled = false;
        c6_testkit::within("healthy high-load telemetry reaching maintenance", async {
            loop {
                match rx.recv().await.unwrap().msg {
                    Some(worker_msg::Msg::MachineSample(_)) => sampled = true,
                    Some(worker_msg::Msg::HeadCall(call)) => {
                        let params: serde_json::Value = serde_json::from_slice(&call.params_json).unwrap();
                        let result = match call.method.as_str() {
                            "resource_guardian.pressure" => {
                                assert_eq!(params, serde_json::json!({"critical": false}), "only clearing a retained report is permitted");
                                b"null".to_vec()
                            }
                            "build_folders.context" => {
                                // This request follows the forecast branch: it
                                // proves the sample was processed, not merely queued.
                                worker.link.on_call_reply(c6_proto::HeadCallReply {
                                    id: call.id,
                                    result_json: b"{\"sessions\":[]}".to_vec(),
                                    ..Default::default()
                                });
                                break;
                            }
                            _ => panic!("healthy high load must not request reclamation"),
                        };
                        worker.link.on_call_reply(c6_proto::HeadCallReply { id: call.id, result_json: result, ..Default::default() });
                    }
                    _ => panic!("unexpected telemetry message"),
                }
            }
        })
        .await;
        stop.cancel();
        c6_testkit::within("high-load telemetry stopping", sampling).await.unwrap();
        while let Ok(WorkerMsg { msg, .. }) = rx.try_recv() {
            assert!(matches!(msg, Some(worker_msg::Msg::MachineSample(_))), "no reclaim requests may remain queued");
            sampled = true;
        }
        assert!(sampled);
        assert!(
            worker
                .resource_guardian
                .lock()
                .unwrap()
                .sample(&MachineSample::default(), &MachineSample::default())
                .iter()
                .all(|(_, forecast)| !forecast.warning)
        );
    }

    #[tokio::test]
    async fn critical_guardian_sample_requests_cleanup_without_holding_admission() {
        guardian_sample_requests_review(1_000, 1, true, true).await;
    }

    #[tokio::test]
    async fn warning_guardian_sample_requests_cleanup_without_holding_admission() {
        // Above the absolute free-space threshold, but below the 15% warning threshold.
        let total = 2 * (1_u64 << 40);
        guardian_sample_requests_review(total, total * 11 / 100, false, true).await;
    }

    #[tokio::test]
    async fn warning_guardian_sample_requests_review_without_identified_consumers() {
        let total = 2 * (1_u64 << 40);
        guardian_sample_requests_review(total, total * 11 / 100, false, false).await;
    }

    async fn guardian_sample_requests_review(total: u64, available: u64, critical: bool, has_target: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let repository = root.join("external");
        let target = repository.join("target");
        std::fs::create_dir(&repository).unwrap();
        if has_target {
            std::fs::create_dir(&target).unwrap();
            std::fs::create_dir(repository.join(".git")).unwrap();
            std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        }
        let identity = crate::Identity {
            meta: crate::identity::IdentityMeta {
                worker_id: c6_core::WorkerId::new(),
                worker_name: "guardian".into(),
                head_url: "https://localhost:1".into(),
                tls_domain: None,
            },
            key_pem: String::new(),
            cert_pem: String::new(),
            ca_pem: String::new(),
        };
        let worker = Worker::open_with_resource_sampler(&state, identity, crate::ResourceMeasurement::default).await.unwrap();
        let home = root.join("synthetic-home");
        let telemetry = (worker.machine_sampler.lock().unwrap())(&[]);
        assert!(telemetry.disks.is_empty() && telemetry.memory_total == 0, "deterministic workers must not sample host pressure");
        let temp = root.join("synthetic-temp");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&temp).unwrap();
        {
            let mut overrides = worker.overrides.lock().unwrap();
            overrides.guardian_home = Some(home);
            overrides.guardian_temp = Some(temp);
            overrides.machine_every = Some(Duration::from_secs(86_400));
        }
        if has_target {
            worker
                .journal
                .create_session(
                    "external",
                    &c6_proto::CreateSession::default(),
                    &c6_proto::SessionEvent {
                        seq: 1,
                        kind: Some(c6_proto::session_event::Kind::Started(c6_proto::SessionStarted {
                            cwd: repository.to_string_lossy().into_owned(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        worker.set_machine_sampler(move || MachineSample {
            at_ms: 1,
            disks: vec![c6_api::machines::MachineDisk { mount: "/".into(), total, available, ..Default::default() }],
            ..Default::default()
        });
        let (tx, mut rx) = crate::link::WorkerTx::new();
        worker.link.connected(tx.clone());
        let stop = CancellationToken::new();
        let sampling = tokio::spawn(run(worker.clone(), tx, stop.clone()));

        // Telemetry is bulk traffic; interactive RPCs may overtake it when
        // both are queued. Require the sample without imposing cross-lane FIFO.
        fn assert_sample(sample: c6_proto::MachineSample, total: u64, available: u64) {
            let sample: MachineSample = serde_json::from_slice(&sample.sample_json).unwrap();
            assert_eq!(sample.disks.len(), 1);
            assert_eq!((sample.disks[0].total, sample.disks[0].available), (total, available));
            if available == 1 {
                assert!(sample.pressure[crate::resource_pressure::MACHINE_ADVISORY_KEY].contains("disk nearly full"));
            }
        }

        async fn next_call(rx: &mut c6_link::Receiver<WorkerMsg>, sampled: &mut bool, total: u64, available: u64) -> c6_proto::HeadCall {
            c6_testkit::within("the next guardian RPC", async {
                loop {
                    match rx.recv().await.unwrap().msg {
                        Some(worker_msg::Msg::MachineSample(sample)) => {
                            assert_sample(sample, total, available);
                            *sampled = true;
                        }
                        Some(worker_msg::Msg::HeadCall(call)) => return call,
                        _ => panic!("expected machine telemetry or a guardian RPC"),
                    }
                }
            })
            .await
        }
        let mut sampled = false;
        if has_target {
            let request = next_call(&mut rx, &mut sampled, total, available).await;
            assert_eq!(request.method, "build_folders.context");
            worker.link.on_call_reply(c6_proto::HeadCallReply {
                id: request.id,
                result_json: serde_json::to_vec(&serde_json::json!({"sessions": [{"session_id": "external", "archived_at_ms": 1}]}))
                    .unwrap(),
                ..Default::default()
            });
        }
        let pressure = next_call(&mut rx, &mut sampled, total, available).await;
        assert_eq!(pressure.method, "resource_guardian.pressure");
        let pressure_params: serde_json::Value = serde_json::from_slice(&pressure.params_json).unwrap();
        assert_eq!(pressure_params["critical"], critical);
        assert_eq!(pressure_params["warning"], true);
        worker.link.on_call_reply(c6_proto::HeadCallReply { id: pressure.id, result_json: b"null".to_vec(), ..Default::default() });
        let card = next_call(&mut rx, &mut sampled, total, available).await;
        assert_eq!(card.method, "build_folders.cleanup_card");
        if !sampled {
            let telemetry = c6_testkit::within("machine telemetry", rx.recv()).await.unwrap();
            let Some(worker_msg::Msg::MachineSample(sample)) = telemetry.msg else { panic!("expected machine telemetry") };
            assert_sample(sample, total, available);
        }
        let params: serde_json::Value = serde_json::from_slice(&card.params_json).unwrap();
        if has_target {
            let folders = params["folders"].as_array().unwrap();
            assert_eq!(folders.len(), 1);
            assert_eq!(folders[0]["path"], serde_json::json!(target));
            assert_eq!(folders[0]["carbon6_owned"], false);
            assert_eq!(folders[0]["session_ids"], serde_json::json!([]));
            assert!(target.exists(), "advisory cards never delete external output");
        } else {
            assert_eq!(pressure_params["folders"], serde_json::json!([]));
            assert_eq!(params["folders"], serde_json::json!([]));
            assert_eq!(params["pressure"], true);
            assert_eq!(params["group"], params["episode"]["id"]);
            assert_eq!(params["episode"]["mount"], "/");
        }
        assert!(worker.sessions.role_guard.guard("ordinary").refusal("cargo build", &repository).is_none());
        worker.link.on_call_reply(c6_proto::HeadCallReply { id: card.id, result_json: b"null".to_vec(), ..Default::default() });
        stop.cancel();
        c6_testkit::within("the telemetry task to stop", sampling).await.unwrap();
    }

    #[tokio::test]
    async fn reconnects_cancel_without_accumulating_blocked_sampler_probes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let identity = crate::Identity {
            meta: crate::identity::IdentityMeta {
                worker_id: c6_core::WorkerId::new(),
                worker_name: "blocked-telemetry".into(),
                head_url: "https://localhost:1".into(),
                tls_domain: None,
            },
            key_pem: String::new(),
            cert_pem: String::new(),
            ca_pem: String::new(),
        };
        let worker = Worker::open_with_resource_sampler(dir.path(), identity, crate::ResourceMeasurement::default).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered, started) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        // Dropping the sender releases the fake OS call, even if an assertion
        // panics: runtime teardown must never wait forever for this test probe.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        worker.set_machine_sampler({
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                if let Some(entered) = entered.take() {
                    let _ = entered.send(());
                }
                let _ = blocked.recv();
                MachineSample::default()
            }
        });
        let (tx, mut rx) = crate::link::WorkerTx::with_flow_limit(1);
        let stop = CancellationToken::new();
        let first = tokio::spawn(run(worker.clone(), tx.clone(), stop.clone()));
        c6_testkit::within("the first telemetry probe to enter the fake OS call", started).await.unwrap();
        stop.cancel();
        c6_testkit::within("the blocked telemetry connection to stop without releasing its probe", first).await.unwrap();

        for _ in 0..32 {
            let stop = CancellationToken::new();
            let mut reconnect = Box::pin(run(worker.clone(), tx.clone(), stop.clone()));
            assert!(futures::poll!(reconnect.as_mut()).is_pending());
            tokio::task::yield_now().await;
            assert!(futures::poll!(reconnect.as_mut()).is_pending());
            stop.cancel();
            c6_testkit::within("a reconnect to stop while the original telemetry probe is blocked", reconnect).await;
            assert_eq!(worker.machine_sampling.available_permits(), 0);
            // Counting sampler calls alone would miss extra blocking tasks
            // queued on the sampler mutex. Each such task also owns an Arc.
            assert_eq!(Arc::strong_count(&worker.machine_sampler), 2);
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
        assert!(rx.try_recv().is_err(), "cancelled connections never send the abandoned result");
        drop(release);
        c6_testkit::within("the abandoned telemetry probe to release its worker permit", async {
            let permit = worker.machine_sampling.acquire().await.unwrap();
            drop(permit);
        })
        .await;
    }

    #[tokio::test]
    async fn telemetry_never_waits_on_capacity_and_keeps_sample_timestamp() {
        use prost::Message as _;

        let (tx, mut rx) = crate::link::WorkerTx::with_flow_limit(1);
        let sample = MachineSample {
            at_ms: 1234,
            cpu_percent: 42.0,
            pressure: [(crate::resource_pressure::MACHINE_ADVISORY_KEY.into(), "CPU utilization is high".into())].into(),
            ..Default::default()
        };
        send_sample(&tx, &sample);
        // Saturation drops telemetry, not durable events or acks.
        send_sample(&tx, &MachineSample { at_ms: 9999, ..Default::default() });
        let message = rx.recv().await.unwrap();
        // Advisory text uses the existing opaque JSON map inside the same
        // MachineSample wire message; no new required field or protocol tag.
        let message = WorkerMsg::decode(message.encode_to_vec().as_slice()).unwrap();
        let Some(worker_msg::Msg::MachineSample(wire)) = message.msg else { panic!("expected machine sample") };
        assert_eq!(serde_json::from_slice::<MachineSample>(&wire.sample_json).unwrap(), sample);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn prioritized_scan_roots_do_not_disappear_inside_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let state = home.join(".local/state/c6w");
        let temp = dir.path().join("temp");
        for path in [&state, &home.join("targets"), &home.join(".cargo"), &home.join("bulk"), &temp] {
            std::fs::create_dir_all(path).unwrap();
        }
        let (roots, _) = investigation_roots(&[state.clone(), home.clone(), temp.clone()], Some(&home), &temp);
        assert_eq!(roots[0], state.canonicalize().unwrap());
        assert_eq!(roots[1], home.join("targets").canonicalize().unwrap());
        assert_eq!(roots[2], home.join(".cargo").canonicalize().unwrap());
        assert!(roots.contains(&home.join("bulk").canonicalize().unwrap()));
        assert!(!roots.contains(&home.canonicalize().unwrap()));
        assert!(!roots.iter().any(|a| roots.iter().any(|b| a != b && a.starts_with(b))));
    }

    #[test]
    fn huge_first_root_cannot_spend_target_or_cargo_budget() {
        let elapsed = std::cell::Cell::new(Duration::ZERO);
        let roots: Vec<_> = ["/state", "/targets", "/cargo"].into_iter().map(std::path::PathBuf::from).collect();
        let mut seen = Vec::new();
        let result = scan_each(
            &roots,
            false,
            1234,
            || elapsed.get(),
            |root, limits| {
                assert!(limits.max_entries > 0);
                assert!(!limits.max_duration.is_zero());
                elapsed.set(elapsed.get() + limits.max_duration);
                seen.push(root.to_owned());
                c6_api::machines::MachineDiskScan { entries: limits.max_entries, partial: true, ..Default::default() }
            },
        );
        assert_eq!(seen, roots);
        assert_eq!(result.at_ms, 1234);
        assert!(result.partial);
        assert_eq!(result.entries, 100_000);
        assert_eq!(elapsed.get(), Duration::from_secs(5));
    }
}
