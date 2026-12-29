//! Head → worker requests: file browsing, git, terminals.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use anyhow::{Context, anyhow, bail};
use c6_tools::process::session_command;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Worker;

/// What a kit job returns, at most (its files, together, sent back as
/// base64 in one message).
pub const MAX_JOB_OUTPUT: u64 = 44 * 1024 * 1024;

pub(crate) struct KitJobState {
    cancel: tokio_util::sync::CancellationToken,
    status: &'static str,
}

struct KitRegistration(Arc<Worker>, String);

impl Drop for KitRegistration {
    fn drop(&mut self) {
        self.0.kit_cancels.lock().unwrap().remove(&self.1);
    }
}

/// A kit tool run the head asks for, with no session (docs/knowledge.md
/// §6.2): in a folder of its own under the worker's state, with `inputs`
/// written there first; what the run leaves in `out/` comes back.
/// Register synchronously in the ordered RPC dispatcher, before spawning the
/// future. A following kit.cancel must not race an unpolled job registration.
pub(crate) fn kit_job(worker: Arc<Worker>, p: Value) -> impl std::future::Future<Output = anyhow::Result<Value>> + Send + 'static {
    let cancel = tokio_util::sync::CancellationToken::new();
    let id = p["job_id"].as_str().map(str::to_owned).unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let registration = {
        let mut jobs = worker.kit_cancels.lock().unwrap();
        match jobs.entry(id.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => Err(anyhow!("kit job already running")),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(KitJobState { cancel: cancel.clone(), status: "starting" });
                Ok(KitRegistration(worker.clone(), id.clone()))
            }
        }
    };
    async move {
        let _registration = registration?;
        kit_job_registered(&worker, &p, &id, &cancel).await
    }
}

async fn kit_job_registered(
    worker: &Arc<Worker>,
    p: &Value,
    id: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<Value> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    anyhow::ensure!(worker.runs_kit_jobs(), "this worker doesn't run kit jobs (C6_KIT_JOBS=off)");
    anyhow::ensure!(!cancel.is_cancelled(), "kit job was stopped before it started");
    if let Some(job) = worker.kit_cancels.lock().unwrap().get_mut(id) {
        job.status = "running";
    }
    let rt = c6_tools::kits::runtime().await.ok_or_else(|| anyhow!("this worker has no container runtime (Docker or Podman)"))?;
    let spec = &p["spec"];
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("kit job cancelled"),
        result = c6_tools::kits::build(&rt, spec) => result.map_err(|e| anyhow!(e))?,
    }
    let dir = worker.state_dir.join("kitjobs").join(uuid::Uuid::now_v7().to_string());
    tokio::fs::create_dir_all(dir.join("out")).await?;
    let result = async {
        for (path, data) in p["inputs"].as_object().into_iter().flatten() {
            if path.starts_with('/') || path.split('/').any(|s| s == "..") {
                bail!("{path}: not a path inside the job");
            }
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&full, b64.decode(data.as_str().unwrap_or_default())?).await?;
        }
        let command: Vec<String> = serde_json::from_value(p["command"].clone())?;
        let env: Vec<(String, String)> = serde_json::from_value(p["env"].clone()).unwrap_or_default();
        // This machine's files the job reads where they are (a watched
        // folder's photos, say), mounted read-only under /mnt.
        let mut mounts = Vec::new();
        for m in p["mounts"].as_array().into_iter().flatten() {
            let (from, at) = (crate::expand_home(m["path"].as_str().unwrap_or_default()), m["at"].as_str().unwrap_or_default());
            if !at.starts_with("/mnt/") || at.split('/').any(|s| s == "..") || !from.is_absolute() {
                bail!("{at}: mounts go under /mnt");
            }
            tokio::fs::metadata(&from).await.with_context(|| format!("{} not found", from.display()))?;
            mounts.push((from, at.to_owned()));
        }
        let out = c6_tools::kits::sandboxed(&rt, spec, &dir, &mounts, command, &env, Some(cancel)).await.map_err(|e| anyhow!(e))?;
        let mut files = serde_json::Map::new();
        let mut total = 0u64;
        let mut stack = vec![dir.join("out")];
        while let Some(d) = stack.pop() {
            let mut rd = tokio::fs::read_dir(&d).await?;
            while let Some(e) = rd.next_entry().await? {
                let path = e.path();
                if e.file_type().await?.is_dir() {
                    stack.push(path);
                    continue;
                }
                total += e.metadata().await?.len();
                if total > MAX_JOB_OUTPUT {
                    bail!("the job left more than {} MB in out/", MAX_JOB_OUTPUT / 1024 / 1024);
                }
                let rel = path.strip_prefix(dir.join("out"))?.to_string_lossy().into_owned();
                files.insert(rel, json!(b64.encode(tokio::fs::read(&path).await?)));
            }
        }
        let text = |b: &[u8]| String::from_utf8_lossy(b).chars().rev().take(30_000).collect::<String>().chars().rev().collect::<String>();
        Ok(json!({"exit": out.status.code(), "stdout": text(&out.stdout), "stderr": text(&out.stderr), "files": files}))
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result
}

/// Largest file `fs.read` returns, and `fs.read_file`.
const MAX_READ: u64 = 2 * 1024 * 1024;
const MAX_FILE: u64 = 40 * 1024 * 1024;
/// Files `fs.walk` lists at most.
const MAX_WALK: usize = 500_000;
const MAX_LIST: usize = 5000;
const MAX_DIFF: usize = 4 * 1024 * 1024;

pub async fn handle(worker: &Arc<Worker>, method: &str, params: Value) -> anyhow::Result<Value> {
    if method.starts_with("move.") {
        // Extensions can hold a lifecycle boundary in isolated fault tests;
        // production workers have no extension installed.
        if let Some(extension) = worker.extension()
            && let Some(result) = extension.handle(method, params.clone()).await
        {
            return result;
        }
        return crate::move_sessions::handle(worker, method, params).await;
    }
    match method {
        "session.request" => {
            let session = params["session_id"].as_str().ok_or_else(|| anyhow::anyhow!("missing session"))?;
            let id = params["request_id"].as_str().ok_or_else(|| anyhow::anyhow!("missing request"))?;
            worker.journal.request_body(session, id).await
        }
        "repos.list" => {
            let mut known = worker.journal.known_move_folders(&worker.identity.meta.worker_id.to_string()).await?;
            if let Some(hints) = params["known_folders"].as_array() {
                known.extend(hints.iter().filter_map(Value::as_str).map(crate::expand_home));
            }
            known.sort();
            known.dedup();
            let cwd = params["cwd"].as_str().map(crate::expand_home);
            let remote = params["remote"].as_str().map(str::to_owned);
            let state = worker.state_dir.clone();
            tokio::task::spawn_blocking(move || crate::move_files::list_repositories(&state, &known, cwd.as_deref(), remote.as_deref()))
                .await?
        }
        "machine.disk_scan" => crate::machines::disk_scan(worker).await,
        "machine.build_folders.remove" => crate::machines::remove_build_folders(worker, params).await,
        "machine.build_folders.archives" => crate::machines::build_folder_archives(worker, params).await,
        "machine.compile_cache.status" => crate::compile_cache::status(worker.state_dir.clone()).await,
        "machine.compile_cache.configure" => crate::compile_cache::configure(worker.state_dir.clone(), params).await,
        "kit.cancel" => {
            let id = params["job_id"].as_str().context("job_id required")?;
            let jobs = worker.kit_cancels.lock().unwrap();
            if let Some(job) = jobs.get(id) {
                job.cancel.cancel();
            }
            Ok(json!({"cancelled": jobs.contains_key(id)}))
        }
        "kit.status" => {
            let id = params["job_id"].as_str().context("job_id required")?;
            let jobs = worker.kit_cancels.lock().unwrap();
            Ok(json!({"status": jobs.get(id).map(|job| job.status)}))
        }
        "fs.list" => fs_list(serde_json::from_value(params)?).await,
        "fs.read" => fs_read(serde_json::from_value(params)?).await,
        "fs.read_file" => fs_read_file(&params).await,
        "fs.walk" => fs_walk(&params).await,
        "fs.mkdir" => fs_mkdir(&path_param(&params)?).await,
        "fs.find" => fs_find(serde_json::from_value(params)?).await,
        // Outside a repository, git methods answer `{"repo": false}` rather
        // than failing, so the UI can say so plainly.
        "git.status" | "git.diff" | "git.log" | "git.snapshot" => {
            let dir = path_param(&params)?;
            if !in_repo(&dir).await? {
                return Ok(json!({"repo": false}));
            }
            match method {
                "git.status" => git_status(&dir).await,
                "git.diff" => git_diff(&dir, params["file"].as_str()).await,
                "git.snapshot" => git_snapshot(&dir, params["commit"].as_str()).await,
                _ => git_log(&dir).await,
            }
        }
        "session.task" => {
            let session = params["session_id"].as_str().context("session_id required")?;
            let task = params["task_id"].as_str().context("task_id required")?;
            let Some(options) = params.get("options") else {
                return Ok(worker.sessions.task_snapshot(session, task).unwrap_or(Value::Null));
            };
            // An RPC transport failure permits metadata fallback; errors from
            // handling a received inspection request do not.
            let inspection_error = |code: &str, message: String| json!({"inspection_error": {"code": code, "message": message}});
            let options: c6_tools::InspectOptions = match serde_json::from_value(options.clone()) {
                Ok(options) => options,
                Err(error) => return Ok(inspection_error("invalid", error.to_string())),
            };
            let (session, task, worker) = (session.to_owned(), task.to_owned(), Arc::clone(worker));
            let snapshot = tokio::task::spawn_blocking(move || worker.sessions.task_snapshot_with_options(&session, &task, &options)).await;
            Ok(match snapshot {
                Ok(Ok(snapshot)) => serde_json::to_value(snapshot).unwrap_or_else(|err| inspection_error("internal", err.to_string())),
                Ok(Err(err)) => {
                    let code = match err.kind() {
                        std::io::ErrorKind::PermissionDenied => "forbidden",
                        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => "invalid",
                        std::io::ErrorKind::NotFound => "not_found",
                        _ => "internal",
                    };
                    inspection_error(code, err.to_string())
                }
                Err(err) => inspection_error("internal", err.to_string()),
            })
        }
        "session.recovery_action" => {
            let session = params["session_id"].as_str().context("session_id required")?;
            let epoch = params["ownership_epoch"].as_u64().context("ownership_epoch required")?;
            let incident = params["incident"].as_str().context("incident required")?;
            let action = params["action"].as_str().context("action required")?;
            worker.sessions.recovery_action(session, epoch, incident, action)?;
            Ok(Value::Null)
        }
        "ssh.check" => ssh_check(params["target"].as_str().unwrap_or_default()).await,
        // A work item's place, when its work ends (docs/dev-starts.md §5).
        "worktree.end" => {
            let labels: Vec<String> = serde_json::from_value(params["labels"].clone()).unwrap_or_default();
            let req: c6_api::starts::WorktreeEnd = serde_json::from_value(params)?;
            Ok(serde_json::to_value(crate::worktree::end(&req, &labels).await)?)
        }
        "kit.job" => kit_job(worker.clone(), params).await,
        "session.stop_delegation" => {
            let id = params["session_id"].as_str().context("session_id required")?;
            let epoch = params["ownership_epoch"].as_u64().context("ownership_epoch required")?;
            worker.journal.check_ownership(id, epoch).await?;
            let call = params["call_id"].as_str().map(|s| if params["initial"] == true { String::new() } else { s.to_owned() });
            let sent = worker.sessions.stop_delegation(id, call).await;
            Ok(json!({"sent": sent, "detached": !sent}))
        }
        "session.quiescent" => {
            let id = params["session_id"].as_str().context("session_id required")?;
            let epoch = params["ownership_epoch"].as_u64().context("ownership_epoch required")?;
            let seal = params["seal_contexts"] == true;
            match Box::pin(worker.sessions.confirm_delegated_tree(id, epoch, seal)).await {
                Ok(()) => Ok(json!({"status": "confirmed"})),
                Err(e) => Ok(json!({"status": "not_quiescent", "reason": format!("{e:#}")})),
            }
        }
        "session.queue_op" => session_queue_op(worker, &params).await,
        "update.apply" => crate::update::apply(worker, &params).await,
        "update.now" => crate::update::now(worker),
        "pty.open" => {
            let _build_use = worker.journal.build_folder_lifecycle.read().await;
            Ok(serde_json::to_value(worker.terminals.open(serde_json::from_value(params)?)?)?)
        }
        "pty.list" => Ok(serde_json::to_value(worker.terminals.list())?),
        "pty.close" => Ok(json!({ "closed": worker.terminals.close(params["terminal_id"].as_str().unwrap_or_default()) })),
        "pty.attach" => {
            let id = params["terminal_id"].as_str().context("terminal_id required")?.to_owned();
            let token = params["token"].as_str().context("token required")?.to_owned();
            let channel = worker.channel().ok_or_else(|| anyhow!("not connected"))?;
            let w = worker.clone();
            // The stream lives as long as the viewer; reply right away.
            tokio::spawn(async move {
                if let Err(e) = w.terminals.attach(channel, &id, token).await {
                    tracing::warn!(terminal = %id, "terminal attach ended: {e:#}");
                }
            });
            Ok(json!({}))
        }
        _ => match worker.extension() {
            Some(ext) => match ext.handle(method, params).await {
                Some(r) => r,
                None => bail!("unknown method {method}"),
            },
            None => bail!("unknown method {method}"),
        },
    }
}

fn path_param(params: &Value) -> anyhow::Result<PathBuf> {
    let p = params["path"].as_str().filter(|p| !p.is_empty()).context("path required")?;
    Ok(crate::expand_home(p))
}

/// Edit or cancel one of a session's queued inputs before it is delivered.
///
/// `{"session_id", "command_id", "op": "update"|"cancel", "data"?: base64
/// UserInput}`. Answers `{"state": ...}`:
/// - `updated` / `cancelled`: it was in the session's inbox and the change
///   is done.
/// - `in_flight`: it is being sent to the model now (or its turn is
///   starting): the head refuses with 409.
/// - `pending`: not in the inbox and not delivered yet (the worker
///   restarted, or the input was never delivered here): the head's row
///   rewrite takes effect when the command is (re)delivered.
/// - `delivered`: it was already delivered: the head refuses with 409.
///
/// An old worker answers "unknown method"; the head then keeps the row as
/// it is (503), so upgrading the head before the workers changes nothing.
async fn session_queue_op(worker: &Arc<Worker>, p: &Value) -> anyhow::Result<Value> {
    use base64::Engine;
    use prost::Message;
    let b64 = base64::engine::general_purpose::STANDARD;
    let session_id = p["session_id"].as_str().context("session_id required")?.to_owned();
    worker.journal.check_ownership(&session_id, p["ownership_epoch"].as_u64().unwrap_or(0)).await?;
    let command_id = p["command_id"].as_str().context("command_id required")?.to_owned();
    let op = p["op"].as_str().context("op required")?;
    let input = match op {
        "update" => {
            let data = p["data"].as_str().filter(|d| !d.is_empty()).context("data required for an update")?;
            let data = b64.decode(data)?;
            let input: c6_proto::UserInput = c6_proto::UserInput::decode(&data[..])?;
            Some(queued_input(command_id.clone(), input))
        }
        "cancel" => None,
        _ => bail!("op is update or cancel"),
    };
    let result = match input {
        Some(mut input) => {
            commit_queue_edit(
                async {
                    worker.sessions.prepare_attachments(&session_id, &mut input).await?;
                    Ok(input)
                },
                |input| worker.sessions.queue_op(&session_id, &command_id, Some(input)),
            )
            .await?
        }
        None => worker.sessions.queue_op(&session_id, &command_id, None),
    };
    match result {
        crate::session::QueueOp::Updated => Ok(json!({"state": "updated"})),
        crate::session::QueueOp::Cancelled => Ok(json!({"state": "cancelled"})),
        crate::session::QueueOp::Absent => {
            if worker.sessions.is_running(&session_id) {
                // The turn may be draining the inbox as this is answered.
                Ok(json!({"state": "in_flight"}))
            } else if worker.journal.is_applied(&command_id).await? {
                Ok(json!({"state": "delivered"}))
            } else {
                Ok(json!({"state": "pending"}))
            }
        }
    }
}

async fn commit_queue_edit<T>(
    prepare: impl std::future::Future<Output = anyhow::Result<c6_agent::PendingInput>>,
    commit: impl FnOnce(c6_agent::PendingInput) -> T,
) -> anyhow::Result<T> {
    // The head waits five seconds. Cancelling slow preparation must not apply
    // an edit after the caller has been told it failed. Only immutable staged
    // files may outlive cancellation; the inbox commit never does.
    let input = tokio::time::timeout(std::time::Duration::from_secs(2), prepare)
        .await
        .context("attachment preparation took too long; queued input was not changed")??;
    Ok(commit(input))
}

fn queued_input(command_id: String, input: c6_proto::UserInput) -> c6_agent::PendingInput {
    c6_agent::PendingInput {
        command_id,
        text: input.text,
        prompt: input.prompt,
        attachments: input.attachments,
        command: input.command,
        wake: input.wake,
        api_origin: input.api_origin,
        human_origin: input.human_origin,
        ..Default::default()
    }
}

#[derive(Deserialize)]
struct FindParams {
    root: String,
    #[serde(default)]
    q: String,
}

/// Entries walked per search, and results returned.
const FIND_WALK: usize = 50_000;
const FIND_RESULTS: usize = 30;

/// Files and folders under `root` matching `q` (characters in order, case
/// ignored), best first: for @-mentions. Respects .gitignore; skips hidden
/// entries.
async fn fs_find(p: FindParams) -> anyhow::Result<Value> {
    let root = crate::expand_home(&p.root);
    let q = p.q.to_lowercase();
    tokio::task::spawn_blocking(move || {
        let mut hits: Vec<(i64, String, bool)> = Vec::new();
        for entry in ignore::WalkBuilder::new(&root).max_depth(Some(16)).build().filter_map(Result::ok).skip(1).take(FIND_WALK) {
            let Ok(rel) = entry.path().strip_prefix(&root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let dir = entry.file_type().is_some_and(|t| t.is_dir());
            if let Some(score) = fuzzy_score(&q, &rel) {
                hits.push((score, rel, dir));
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())).then(a.1.cmp(&b.1)));
        let paths: Vec<Value> = hits.into_iter().take(FIND_RESULTS).map(|(_, path, dir)| json!({"path": path, "dir": dir})).collect();
        json!({"paths": paths})
    })
    .await
    .context("searching files")
}

/// How well `q` matches `path` (None: not at all): its characters must
/// appear in order; matches in the file name, at word starts and in a row
/// score higher, long paths lower.
fn fuzzy_score(q: &str, path: &str) -> Option<i64> {
    if q.is_empty() {
        return Some(-(path.len() as i64));
    }
    let lower = path.to_lowercase();
    let name_at = lower.rfind('/').map_or(0, |i| i + 1);
    let name = &lower[name_at..];
    if name.starts_with(q) {
        return Some(10_000 - path.len() as i64);
    }
    if name.contains(q) {
        return Some(8_000 - path.len() as i64);
    }
    if lower.contains(q) {
        return Some(6_000 - path.len() as i64);
    }
    let (chars, mut score, mut last) = (lower.as_bytes(), 0i64, None::<usize>);
    let mut from = 0;
    for qc in q.bytes() {
        let i = (from..chars.len()).find(|&i| chars[i] == qc)?;
        score += match last {
            Some(l) if l + 1 == i => 15,
            _ => 0,
        };
        if i == 0 || matches!(chars[i - 1], b'/' | b'_' | b'-' | b'.') {
            score += 10;
        }
        if i >= name_at {
            score += 5;
        }
        last = Some(i);
        from = i + 1;
    }
    Some(score * 10 - path.len() as i64)
}

#[derive(Deserialize)]
struct ListParams {
    path: Option<String>,
    #[serde(default)]
    hidden: bool,
}

async fn fs_list(p: ListParams) -> anyhow::Result<Value> {
    let dir = p.path.filter(|p| !p.is_empty()).map(|p| crate::expand_home(&p)).or_else(dirs::home_dir).context("no path")?;
    let dir = tokio::fs::canonicalize(&dir).await.with_context(|| format!("{} not found", dir.display()))?;
    let mut rd = tokio::fs::read_dir(&dir).await.with_context(|| format!("cannot list {}", dir.display()))?;
    let mut entries = Vec::new();
    while let Some(e) = rd.next_entry().await? {
        let name = e.file_name().to_string_lossy().into_owned();
        if !p.hidden && name.starts_with('.') {
            continue;
        }
        let meta = match tokio::fs::metadata(e.path()).await {
            Ok(m) => m,
            Err(_) => e.metadata().await?, // dangling symlink
        };
        let kind = if meta.is_dir() { "dir" } else { "file" };
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
        entries.push(json!({"name": name, "kind": kind, "size": meta.len(), "mtime": mtime}));
        if entries.len() >= MAX_LIST {
            break;
        }
    }
    entries.sort_by(|a, b| (a["kind"] != "dir", a["name"].as_str()).cmp(&(b["kind"] != "dir", b["name"].as_str())));
    let git_root = dir.ancestors().find(|d| d.join(".git").exists()).map(|d| d.display().to_string());
    Ok(json!({"path": dir.display().to_string(), "entries": entries, "git_root": git_root}))
}

/// Creates one new directory (its parent must exist).
async fn fs_mkdir(path: &Path) -> anyhow::Result<Value> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." {
        bail!("invalid folder name");
    }
    match tokio::fs::create_dir(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!("{} already exists", path.display()),
        Err(e) => return Err(e).with_context(|| format!("cannot create {}", path.display())),
    }
    let path = tokio::fs::canonicalize(path).await?;
    Ok(json!({"path": path.display().to_string()}))
}

#[derive(Deserialize)]
struct ReadParams {
    path: String,
}

async fn fs_read(p: ReadParams) -> anyhow::Result<Value> {
    use tokio::io::AsyncReadExt;

    let path = crate::expand_home(&p.path);
    let meta = tokio::fs::metadata(&path).await.with_context(|| format!("{} not found", path.display()))?;
    if meta.is_dir() {
        bail!("{} is a directory", path.display());
    }
    anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    // Don't block opening a FIFO if the path changed since the metadata check.
    #[cfg(unix)]
    opts.custom_flags(nix::libc::O_NONBLOCK);
    let file = opts.open(&path).await?;
    let meta = file.metadata().await?;
    anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut buf = Vec::with_capacity(meta.len().min(MAX_READ) as usize);
    file.take(MAX_READ).read_to_end(&mut buf).await?;
    let binary = buf[..buf.len().min(8192)].contains(&0);
    let content = if binary { Value::Null } else { Value::String(String::from_utf8_lossy(&buf).into_owned()) };
    Ok(
        json!({"path": path.display().to_string(), "size": meta.len(), "truncated": meta.len() > MAX_READ, "binary": binary, "content": content}),
    )
}

/// A file whole (base64), up to `max` bytes (e.g. a download or watched document).
async fn fs_read_file(p: &Value) -> anyhow::Result<Value> {
    use base64::Engine;
    use tokio::io::AsyncReadExt;

    let path = crate::expand_home(p["path"].as_str().unwrap_or_default());
    let max = p["max"].as_u64().unwrap_or(MAX_READ).min(MAX_FILE);
    let meta = tokio::fs::metadata(&path).await.with_context(|| format!("{} not found", path.display()))?;
    anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let too_large = || format!("{} is larger than {} MiB", path.display(), max >> 20);
    anyhow::ensure!(meta.len() <= max, "{}", too_large());
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    // Don't block opening a FIFO if the path changed since the metadata check.
    #[cfg(unix)]
    opts.custom_flags(nix::libc::O_NONBLOCK);
    let file = opts.open(&path).await?;
    anyhow::ensure!(file.metadata().await?.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    // Metadata alone isn't a bound: the file could grow while we read it.
    file.take(max + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > max {
        bail!("{}", too_large());
    }
    Ok(json!({"data": base64::engine::general_purpose::STANDARD.encode(bytes)}))
}

/// Every file under a folder (hidden ones left out): its full path, size
/// and when it changed, for the knowledge store's watched folders.
async fn fs_walk(p: &Value) -> anyhow::Result<Value> {
    let root = crate::expand_home(p["path"].as_str().unwrap_or_default());
    if !root.is_dir() {
        bail!("{} is not a folder on {}", root.display(), hostname());
    }
    let root2 = root.clone();
    let files = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut stack = vec![root2];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let Ok(meta) = e.metadata() else { continue };
                if meta.is_dir() {
                    stack.push(e.path());
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                out.push(json!([e.path().display().to_string(), meta.len(), mtime]));
                if out.len() >= MAX_WALK {
                    return out;
                }
            }
        }
        out
    })
    .await?;
    Ok(json!({"root": root.display().to_string(), "files": files}))
}

fn hostname() -> String {
    std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "this worker".into())
}

async fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = session_command("git")
        .args(["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0") // never take the index lock for reads
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("running git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether `dir` is inside a git work tree. Errors only if `dir` is missing
/// or git cannot run.
async fn in_repo(dir: &Path) -> anyhow::Result<bool> {
    if !tokio::fs::metadata(dir).await.map(|m| m.is_dir()).unwrap_or(false) {
        bail!("{} is not a directory", dir.display());
    }
    let out = session_command("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .await
        .context("running git (is it installed on this worker?)")?;
    Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
}

/// `git status --porcelain=v2 --branch`, parsed.
async fn git_status(dir: &Path) -> anyhow::Result<Value> {
    let out = git(dir, &["status", "--porcelain=v2", "--branch", "--untracked-files=all"]).await?;
    let root = git(dir, &["rev-parse", "--show-toplevel"]).await?.trim().to_owned();
    let (mut branch, mut upstream, mut ahead, mut behind) = (None, None, 0i64, 0i64);
    let mut commit = None;
    let mut files = Vec::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            commit = (rest != "(initial)").then(|| rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            let mut it = rest.split_whitespace();
            ahead = it.next().and_then(|a| a.trim_start_matches('+').parse().ok()).unwrap_or(0);
            behind = it.next().and_then(|b| b.trim_start_matches('-').parse().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("1 ") {
            // XY sub mH mI mW hH hI path
            let fields: Vec<&str> = rest.splitn(8, ' ').collect();
            if let (Some(xy), Some(path)) = (fields.first(), fields.get(7)) {
                files.push(json!({"path": path, "index": &xy[..1], "worktree": &xy[1..2]}));
            }
        } else if let Some(rest) = line.strip_prefix("2 ") {
            // XY sub mH mI mW hH hI Rscore path\torig
            let fields: Vec<&str> = rest.splitn(9, ' ').collect();
            if let (Some(xy), Some(paths)) = (fields.first(), fields.get(8)) {
                let (path, orig) = paths.split_once('\t').unwrap_or((paths, ""));
                files.push(json!({"path": path, "from": orig, "index": &xy[..1], "worktree": &xy[1..2]}));
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            files.push(json!({"path": path, "index": "?", "worktree": "?"}));
        } else if let Some(rest) = line.strip_prefix("u ") {
            let path = rest.rsplit(' ').next().unwrap_or(rest);
            files.push(json!({"path": path, "index": "U", "worktree": "U"}));
        }
    }
    Ok(json!({"root": root, "branch": branch, "commit": commit, "upstream": upstream, "ahead": ahead, "behind": behind, "files": files}))
}

/// An immutable commit, not the mutable checkout. Limit object sizes before
/// reading blobs; no checkout, fetch, filters, diff drivers or submodule walk.
async fn git_snapshot(dir: &Path, pin: Option<&str>) -> anyhow::Result<Value> {
    let status = git_status(dir).await?;
    let commit = pin.or_else(|| status["commit"].as_str()).context("repository has no commit")?;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("snapshot requires a full commit ID");
    }
    let (tree, truncated) = git_bounded(dir, &["ls-tree", "-rz", "--full-tree", commit], 1024 * 1024).await?;
    let repository = git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?.trim().to_owned();
    let mut content = String::new();
    let mut omitted = usize::from(truncated);
    let mut files = 0;
    for (index, entry) in tree.split_terminator('\0').filter(|e| !e.is_empty()).enumerate() {
        if index >= 100 {
            omitted += 1;
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else { bail!("invalid git tree") };
        let fields: Vec<_> = meta.split_whitespace().collect();
        // Symlinks and gitlinks are metadata, never dereferenced.
        if fields.len() != 3 || !matches!(fields[0], "100644" | "100755") {
            omitted += 1;
            continue;
        }
        let oid = fields[2];
        let size: usize = git(dir, &["cat-file", "-s", oid]).await?.trim().parse()?;
        if files >= 100 || size > 24000 || content.len() + path.len() + size + 32 > 24000 {
            omitted += 1;
            continue;
        }
        let (blob, truncated) = git_bounded(dir, &["cat-file", "blob", oid], 24000).await?;
        if truncated {
            omitted += 1;
            continue;
        }
        if blob.contains('\0') || blob.contains('\u{fffd}') {
            omitted += 1;
            continue;
        }
        content.push_str(&format!("\nFILE {path:?}\n{blob}\n"));
        files += 1;
    }
    let hash = c6_core::sha256_hex(content.as_bytes());
    Ok(json!({"root":status["root"],"repository":repository,"branch":status["branch"],"commit":commit,"content":content,
        "content_hash":hash,"files":files,"omitted":omitted,"dirty":!status["files"].as_array().is_none_or(Vec::is_empty),
        "dirty_snapshot":"unavailable"}))
}

async fn git_bounded(dir: &Path, args: &[&str], limit: usize) -> anyhow::Result<(String, bool)> {
    use tokio::io::AsyncReadExt;
    let mut child = session_command("git")
        .args(["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut bytes = Vec::new();
    child.stdout.take().context("missing git stdout")?.take((limit + 1) as u64).read_to_end(&mut bytes).await?;
    let truncated = bytes.len() > limit;
    if truncated {
        child.kill().await?;
        bytes.truncate(limit);
    }
    let status = child.wait().await?;
    if !truncated && !status.success() {
        bail!("bounded git read failed");
    }
    if truncated && let Some(end) = bytes.iter().rposition(|b| *b == 0) {
        bytes.truncate(end + 1);
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

/// Unified diff of the working tree against HEAD, including untracked files.
async fn git_diff(dir: &Path, file: Option<&str>) -> anyhow::Result<Value> {
    let has_head = git(dir, &["rev-parse", "--verify", "-q", "HEAD"]).await.is_ok();
    let mut args = vec!["diff", "--no-color", "--no-ext-diff", "-M"];
    if has_head {
        args.push("HEAD");
    }
    args.push("--");
    if let Some(f) = file {
        args.push(f);
    }
    let mut diff = git(dir, &args).await?;
    // Untracked files show up as additions.
    let mut untracked_args = vec!["ls-files", "--others", "--exclude-standard", "--"];
    if let Some(f) = file {
        untracked_args.push(f);
    }
    for path in git(dir, &untracked_args).await?.lines().take(200) {
        let out =
            session_command("git").arg("-C").arg(dir).args(["diff", "--no-color", "--no-index", "--", "/dev/null", path]).output().await?;
        diff.push_str(&String::from_utf8_lossy(&out.stdout));
        if diff.len() > MAX_DIFF {
            break;
        }
    }
    let truncated = diff.len() > MAX_DIFF;
    if truncated {
        let mut end = MAX_DIFF;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
    }
    Ok(json!({"diff": diff, "truncated": truncated}))
}

async fn git_log(dir: &Path) -> anyhow::Result<Value> {
    let out = git(dir, &["log", "-n", "50", "--pretty=format:%H%x1f%h%x1f%an%x1f%at%x1f%s"]).await?;
    let commits: Vec<Value> = out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\x1f').collect();
            (f.len() == 5).then(
                || json!({"hash": f[0], "short": f[1], "author": f[2], "time": f[3].parse::<i64>().unwrap_or(0) * 1000, "subject": f[4]}),
            )
        })
        .collect();
    Ok(json!({"commits": commits}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_input_keeps_enriched_model_text_separate_from_original_text_and_human_origin() {
        use prost::Message;

        for prompt in ["", "original text plus scoped mention contents"] {
            let input = c6_proto::UserInput {
                text: "original [@Plan](c6:doc:d1)".into(),
                prompt: prompt.into(),
                human_origin: true,
                wake: true,
                attachments: vec![c6_proto::Attachment { name: "original.txt".into(), mime: "text/plain".into(), data: b"bytes".to_vec() }],
                ..Default::default()
            };
            // The RPC uses the live schema, not the stored-command legacy decoder.
            let decoded = c6_proto::UserInput::decode(input.encode_to_vec().as_slice()).unwrap();
            let pending = queued_input("queued".into(), decoded);
            assert_eq!(pending.command_id, "queued");
            assert_eq!(pending.text, input.text);
            assert_eq!(pending.prompt, prompt);
            assert_eq!(pending.attachments, input.attachments);
            assert!(pending.human_origin && pending.wake);
            assert_eq!(pending.model_text(), if prompt.is_empty() { input.text.as_str() } else { prompt });
        }
    }

    async fn sh(dir: &Path, cmd: &str) {
        let ok = session_command("sh").arg("-c").arg(cmd).current_dir(dir).status().await.unwrap().success();
        assert!(ok, "{cmd}");
    }

    /// A worker told not to run the head's kit jobs neither offers them
    /// (with a container runtime or not) nor runs one it is sent.
    #[tokio::test]
    async fn kit_jobs_can_be_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let meta = crate::identity::IdentityMeta {
            worker_id: c6_core::WorkerId(uuid::Uuid::now_v7()),
            worker_name: "w".into(),
            head_url: String::new(),
            tls_domain: None,
        };
        let identity = crate::Identity { meta, key_pem: String::new(), cert_pem: String::new(), ca_pem: String::new() };
        let worker = Worker::open(dir.path(), identity).await.unwrap();
        worker.overrides.lock().unwrap().kit_jobs = Some(true);
        assert_eq!(
            crate::capabilities(&worker, false, true),
            vec!["queue_ops", "send_now", "user_input_prompt_v1", "same_worker_placement_v1", "quiet_notice_v1", "incognito", "kits"]
        );
        assert_eq!(
            crate::capabilities(&worker, false, false),
            vec!["queue_ops", "send_now", "user_input_prompt_v1", "same_worker_placement_v1", "quiet_notice_v1", "incognito",]
        );
        worker.overrides.lock().unwrap().kit_jobs = Some(false);
        assert_eq!(
            crate::capabilities(&worker, true, true),
            vec![
                "claude_code",
                "claude_rewind",
                "claude_code_subagents_v1",
                "queue_ops",
                "send_now",
                "user_input_prompt_v1",
                "same_worker_placement_v1",
                "quiet_notice_v1",
                "incognito",
            ]
        );
        let e = handle(&worker, "kit.job", json!({"spec": {}, "command": []})).await.unwrap_err();
        assert!(e.to_string().contains("C6_KIT_JOBS=off"), "{e}");
    }

    #[tokio::test]
    async fn snapshot_caps_do_not_read_binary_oversized_or_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        sh(d, "git init -q -b main && git config user.email t@t && git config user.name t").await;
        std::fs::write(d.join("a.txt"), "pinned regular content").unwrap();
        std::fs::write(d.join("big.txt"), "x".repeat(24001)).unwrap();
        std::fs::write(d.join("binary"), b"binary\0content").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("big.txt", d.join("link")).unwrap();
        sh(d, "git add . && git commit -qm fixture").await;
        sh(d, "printf '#!/bin/sh\ntouch fsmonitor-ran\n' > .git/scan-fsmonitor && chmod +x .git/scan-fsmonitor && git config core.fsmonitor .git/scan-fsmonitor").await;
        let snapshot = git_snapshot(d, None).await.unwrap();
        let content = snapshot["content"].as_str().unwrap();
        assert!(content.contains("pinned regular content"));
        assert!(!content.contains("big.txt") && !content.contains("binary") && !content.contains("FILE \"link\""));
        assert!(snapshot["omitted"].as_u64().unwrap() >= 2);
        assert_eq!(snapshot["content_hash"], c6_core::sha256_hex(content.as_bytes()));
        assert!(!d.join("fsmonitor-ran").exists(), "snapshot status must not execute repository fsmonitor hooks");
        assert!(content.len() <= 24000);
    }

    #[tokio::test]
    async fn status_and_diff_include_untracked_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        sh(d, "git init -q -b main && git config user.email t@t && git config user.name t && printf 'a\\n' > a.txt && printf 'keep\\n' > old.txt && git add . && git commit -qm init").await;
        sh(d, "printf 'a\\nb\\n' > a.txt && git mv old.txt new.txt && printf 'n\\n' > untracked.txt").await;

        let st = git_status(d).await.unwrap();
        assert_eq!(st["branch"], "main");
        let pin = git(d, &["rev-parse", "HEAD"]).await.unwrap().trim().to_owned();
        assert_eq!(st["commit"], pin);
        let snapshot = git_snapshot(d, Some(&pin)).await.unwrap();
        assert_eq!(snapshot["commit"], pin);
        assert_eq!(snapshot["dirty"], true);
        assert_eq!(snapshot["dirty_snapshot"], "unavailable");
        assert!(snapshot["content"].as_str().unwrap().contains("old.txt"));
        assert!(!snapshot["content"].as_str().unwrap().contains("untracked.txt"));
        assert!(git_snapshot(d, Some("--all")).await.is_err());
        let files: Vec<(String, String)> = st["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (f["path"].as_str().unwrap().to_owned(), format!("{}{}", f["index"].as_str().unwrap(), f["worktree"].as_str().unwrap()))
            })
            .collect();
        assert!(files.contains(&("a.txt".into(), ".M".into())), "{files:?}");
        assert!(files.contains(&("new.txt".into(), "R.".into())), "{files:?}");
        assert!(files.contains(&("untracked.txt".into(), "??".into())), "{files:?}");

        let diff = git_diff(d, None).await.unwrap()["diff"].as_str().unwrap().to_owned();
        assert!(diff.contains("+b"));
        assert!(diff.contains("rename to new.txt"));
        assert!(diff.contains("+++ b/untracked.txt"));

        let made = fs_mkdir(&d.join("newdir")).await.unwrap();
        assert!(made["path"].as_str().unwrap().ends_with("/newdir"));
        assert!(fs_mkdir(&d.join("newdir")).await.unwrap_err().to_string().contains("already exists"));
        std::fs::remove_dir(d.join("newdir")).unwrap();

        let plain = tempfile::tempdir().unwrap();
        assert!(!in_repo(plain.path()).await.unwrap());
        assert!(in_repo(d).await.unwrap());

        let listing = fs_list(ListParams { path: Some(d.display().to_string()), hidden: false }).await.unwrap();
        let names: Vec<&str> = listing["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["a.txt", "new.txt", "untracked.txt"]);
        assert!(listing["git_root"].as_str().is_some());
    }

    /// A queue operation on a session the worker has not started (or that
    /// restarted away) answers `pending`: the head's row rewrite takes
    /// effect when the command is delivered.
    #[tokio::test]
    async fn queue_op_without_a_live_session_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let meta = crate::identity::IdentityMeta {
            worker_id: c6_core::WorkerId(uuid::Uuid::now_v7()),
            worker_name: "w".into(),
            head_url: String::new(),
            tls_domain: None,
        };
        let identity = crate::Identity { meta, key_pem: String::new(), cert_pem: String::new(), ca_pem: String::new() };
        let worker = Worker::open(dir.path(), identity).await.unwrap();

        let r = session_queue_op(&worker, &json!({"session_id": "s1", "command_id": "c1", "op": "cancel"})).await.unwrap();
        assert_eq!(r["state"], "pending");

        // An update decodes the input before answering.
        let r = session_queue_op(&worker, &json!({"session_id": "s1", "command_id": "c1", "op": "update", "data": "!!not base64!!"}))
            .await
            .unwrap_err();
        assert!(!r.to_string().is_empty());
        let r = session_queue_op(&worker, &json!({"session_id": "s1", "command_id": "c1", "op": "nonsense"})).await.unwrap_err();
        assert!(r.to_string().contains("update or cancel"));
    }

    #[tokio::test(start_paused = true)]
    async fn queue_edit_deadline_never_commits_a_late_preparation() {
        let original = c6_agent::PendingInput { text: "original".into(), ..Default::default() };
        let replacement = c6_agent::PendingInput { text: "edited".into(), ..Default::default() };
        let mut queued = original.clone();
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let error = commit_queue_edit(
            async {
                wait.await.unwrap();
                Ok(replacement.clone())
            },
            |input| queued = input,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("queued input was not changed"));
        assert!(release.send(()).is_err(), "timed-out preparation must be dropped");
        assert_eq!(queued, original);

        commit_queue_edit(async { Ok(replacement.clone()) }, |input| queued = input).await.unwrap();
        assert_eq!(queued, replacement);
    }
}

#[cfg(test)]
mod find_tests {
    use super::fuzzy_score;

    #[test]
    fn file_names_first() {
        let mut paths = ["src/main.rs", "docs/maintenance.md", "crates/x/src/domain.rs", "README.md"];
        paths.sort_by_key(|p| std::cmp::Reverse(fuzzy_score("main", p).unwrap_or(i64::MIN)));
        assert_eq!(&paths[..2], ["src/main.rs", "docs/maintenance.md"]);
        assert!(fuzzy_score("srmn", "src/main.rs").is_some(), "characters in order");
        assert!(fuzzy_score("zz", "src/main.rs").is_none());
    }
}

#[cfg(all(test, unix))]
mod read_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn preview_reads_source_and_rejects_fifo_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("test.rs");
        let text = "fn main() {}\n";
        std::fs::write(&source, text).unwrap();
        let fifo = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let result = runtime.block_on(async {
            let preview = fs_read(ReadParams { path: source.display().to_string() }).await.unwrap();
            assert_eq!(
                preview,
                json!({"path": source.display().to_string(), "size": text.len(), "truncated": false, "binary": false, "content": text})
            );
            tokio::time::timeout(Duration::from_secs(2), fs_read(ReadParams { path: fifo.display().to_string() })).await
        });
        if result.is_err() {
            // A regression can leave a blocking open in flight even after the timeout.
            runtime.shutdown_background();
        }
        let error = result.expect("a preview must not wait for a FIFO writer").unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error:#}");
    }
}

/// Whether an SSH target answers: {ok, system} or {ok: false, error}.
async fn ssh_check(target: &str) -> anyhow::Result<Value> {
    let target = target.trim();
    if target.is_empty() || target.starts_with('-') || target.contains(char::is_whitespace) {
        bail!("an SSH target is user@host or a host alias");
    }
    let host = c6_tools::remote::SshHost::new(target, "");
    Ok(match tokio::time::timeout(std::time::Duration::from_secs(20), host.probe("~")).await {
        Ok(Ok((_, _, system))) => json!({"ok": true, "system": system}),
        Ok(Err(e)) => json!({"ok": false, "error": e.trim()}),
        Err(_) => json!({"ok": false, "error": format!("no answer from {target} in 20 seconds")}),
    })
}

#[cfg(test)]
mod kit_registration_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_and_abandoned_unpolled_jobs_never_reach_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let identity = crate::Identity {
            meta: crate::identity::IdentityMeta {
                worker_id: c6_core::WorkerId::new(),
                worker_name: "kit-test".into(),
                head_url: "https://localhost".into(),
                tls_domain: None,
            },
            key_pem: String::new(),
            cert_pem: String::new(),
            ca_pem: String::new(),
        };
        let worker = Worker::open_with_resource_sampler(dir.path(), identity, || crate::ResourceMeasurement {
            disk_nearly_full: true,
            ..Default::default()
        })
        .await
        .unwrap();
        worker.overrides.lock().unwrap().kit_jobs = Some(true);
        let job = kit_job(worker.clone(), json!({"job_id": "cancelled-job"}));
        let status = handle(&worker, "kit.status", json!({"job_id": "cancelled-job"})).await.unwrap();
        assert_eq!(status["status"], "starting", "registered before the job future is polled");
        assert_eq!(handle(&worker, "kit.cancel", json!({"job_id": "cancelled-job"})).await.unwrap()["cancelled"], true);
        assert!(job.await.unwrap_err().to_string().contains("stopped before it started"));
        assert!(handle(&worker, "kit.status", json!({"job_id": "cancelled-job"})).await.unwrap()["status"].is_null());
        let abandoned = kit_job(worker.clone(), json!({"job_id": "unpolled-job"}));
        drop(abandoned);
        assert!(handle(&worker, "kit.status", json!({"job_id": "unpolled-job"})).await.unwrap()["status"].is_null());
        // No runtime probe, image build or scratch setup is reached.
        assert!(!dir.path().join("kitjobs").exists());
    }
}
