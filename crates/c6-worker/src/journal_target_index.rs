//! Append-maintained, best-effort target hints for the resource guardian.
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use c6_proto::{CreateSession, SessionEvent, content_block, session_event};
use prost::Message;
use serde_json::Value;
use sqlx::{Row, SqliteConnection};

use super::Journal;
use super::targets::{configured_path, script_paths, shell_paths};

#[derive(Default)]
struct State {
    checkpoint_seq: i64,
    last_event_ms: Option<i64>,
    root: Option<String>,
    delegated: bool,
    parent_session_id: String,
    depth: i64,
    cwd: String,
    repository: String,
    worker_id: String,
    local: bool,
    known: bool,
    blocked: bool,
    shell_cwd: Option<String>,
    home: Option<String>,
    env_target: Option<String>,
    setup_json: Option<String>,
    settings_floor: i64,
}

// Placement is recorded on the worker that made it. Never canonicalize or
// substitute the current process's HOME while replaying another placement.
fn physical_path(path: &str) -> Option<&str> {
    let p = Path::new(path);
    (p.is_absolute() && !path.chars().any(char::is_control) && !p.components().any(|c| c == Component::ParentDir)).then_some(path)
}

fn settings_target(spec: &CreateSession) -> Option<String> {
    let settings = serde_json::from_str::<Value>(&spec.claude_code.as_ref()?.settings_json).ok()?;
    settings["env"]["CARGO_TARGET_DIR"].as_str().filter(|target| target.len() <= 4096).map(str::to_owned)
}

impl State {
    fn from_spec(id: &str, spec: &CreateSession, settings_floor: i64) -> anyhow::Result<Self> {
        let delegation = spec.delegation.as_ref();
        let depth = i64::from(spec.depth.max(delegation.map_or(0, |d| d.depth)));
        let parent_session_id = delegation.map_or_else(String::new, |d| d.parent_session_id.clone());
        let root = delegation.map(|d| &d.root_session_id).filter(|root| !root.is_empty() && root.as_str() != id).cloned();
        let local = spec.ssh_target.is_empty();
        let shell_cwd = physical_path(&spec.cwd).map(str::to_owned);
        let mut state = Self {
            root,
            delegated: delegation.is_some() || depth > 0,
            parent_session_id,
            depth,
            cwd: spec.cwd.clone(),
            local,
            known: !local || shell_cwd.is_some(),
            shell_cwd,
            env_target: settings_target(spec),
            setup_json: spec.worktree_spec.as_ref().map(|tree| serde_json::to_string(&tree.setup)).transpose()?,
            settings_floor,
            ..Self::default()
        };
        state.infer_direct_root(id);
        Ok(state)
    }

    fn infer_direct_root(&mut self, id: &str) {
        if self.root.is_none() && self.depth <= 1 && !self.parent_session_id.is_empty() && self.parent_session_id != id {
            self.root = Some(self.parent_session_id.clone());
        }
    }

    fn reset_cwd(&mut self) {
        self.shell_cwd = physical_path(&self.cwd).map(str::to_owned);
        self.known = !self.local || self.shell_cwd.is_some();
    }

    async fn load(tx: &mut SqliteConnection, id: &str) -> anyhow::Result<Option<Self>> {
        let row = sqlx::query("SELECT * FROM resource_target_state WHERE session_id = ?").bind(id).fetch_optional(tx).await?;
        Ok(row.map(|r| Self {
            checkpoint_seq: r.get("checkpoint_seq"),
            last_event_ms: r.get("last_event_ms"),
            root: r.get("root"),
            delegated: r.get("delegated"),
            parent_session_id: r.get("parent_session_id"),
            depth: r.get("depth"),
            cwd: r.get("cwd"),
            repository: r.get("repository"),
            worker_id: r.get("worker_id"),
            local: r.get("local"),
            known: r.get("known"),
            blocked: r.get("blocked"),
            shell_cwd: r.get("shell_cwd"),
            home: r.get("home"),
            env_target: r.get("env_target"),
            setup_json: r.get("setup_json"),
            settings_floor: r.get("settings_floor"),
        }))
    }

    async fn save(&self, tx: &mut SqliteConnection, id: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE resource_target_state SET checkpoint_seq = ?, last_event_ms = ?, root = ?, delegated = ?, parent_session_id = ?, depth = ?, cwd = ?, repository = ?, worker_id = ?, local = ?, known = ?, blocked = ?, shell_cwd = ?, home = ?, env_target = ?, setup_json = ?, settings_floor = ? WHERE session_id = ?")
            .bind(self.checkpoint_seq).bind(self.last_event_ms).bind(&self.root).bind(self.delegated)
            .bind(&self.parent_session_id).bind(self.depth).bind(&self.cwd).bind(&self.repository).bind(&self.worker_id)
            .bind(self.local).bind(self.known).bind(self.blocked).bind(&self.shell_cwd).bind(&self.home).bind(&self.env_target)
            .bind(&self.setup_json).bind(self.settings_floor).bind(id).execute(tx).await?;
        Ok(())
    }

    async fn apply(&mut self, tx: &mut SqliteConnection, id: &str, event: &SessionEvent) -> anyhow::Result<()> {
        if self.blocked {
            return Ok(());
        }
        let seq = event.seq as i64;
        if self.checkpoint_seq.checked_add(1) != Some(seq) {
            return self.fence(tx, id).await;
        }
        let mut paths = BTreeSet::new();
        let mut settings_changed = seq == 1 || seq == self.settings_floor;
        match &event.kind {
            Some(session_event::Kind::Started(started)) => {
                // The setup commands run at the worktree top, not in the
                // session's corresponding repository subdirectory.
                let setup_cwd = worktree_top(&self.cwd, &started.repo_root, &started.cwd);
                self.cwd.clone_from(&started.cwd);
                self.repository.clone_from(&started.repo_root);
                self.worker_id.clear();
                self.local = started.ssh_target.is_empty();
                self.reset_cwd();
                self.home = physical_path(&started.home).map(str::to_owned);
                if !started.parent_session_id.is_empty() {
                    self.parent_session_id.clone_from(&started.parent_session_id);
                }
                self.depth = self.depth.max(i64::from(started.depth));
                self.delegated |= self.depth > 0 || !self.parent_session_id.is_empty();
                self.infer_direct_root(id);
                let setup = self.setup_json.take();
                clear_refs(tx, id).await?;
                if self.local
                    && self.known
                    && !started.worktree_branch.is_empty()
                    && let Some(setup) = setup
                {
                    for script in serde_json::from_str::<Vec<String>>(&setup)? {
                        paths.extend(script_paths(&script, setup_cwd.as_deref(), self.home.as_deref().map(Path::new)).0);
                    }
                }
                settings_changed = true;
            }
            Some(session_event::Kind::PlaceChanged(change)) => {
                clear_refs(tx, id).await?;
                if let Some(to) = &change.to {
                    if !self.local || (!self.worker_id.is_empty() && self.worker_id != to.worker_id) {
                        self.home = None;
                    }
                    self.cwd.clone_from(&to.cwd);
                    self.repository.clone_from(&to.repo_root);
                    self.worker_id.clone_from(&to.worker_id);
                    self.local = true;
                    self.reset_cwd();
                } else {
                    self.known = false;
                    self.cwd.clear();
                    self.shell_cwd = None;
                    self.home = None;
                }
                settings_changed = true;
            }
            Some(session_event::Kind::SpecRefreshed(refresh)) if seq > self.settings_floor => {
                if let Some(spec) = &refresh.spec {
                    self.env_target = settings_target(spec);
                    settings_changed = true;
                }
            }
            Some(session_event::Kind::Assistant(message)) if self.local && self.known => {
                for block in &message.blocks {
                    if let Some(content_block::Block::ToolUse(call)) = &block.block
                        && matches!(call.name.as_str(), "bash" | "Bash" | "shell")
                    {
                        let (found, preserves_cwd) = command_paths(
                            &call.name,
                            &call.input_json,
                            self.shell_cwd.as_deref().map(Path::new),
                            self.home.as_deref().map(Path::new),
                        );
                        paths.extend(found);
                        if !preserves_cwd {
                            self.shell_cwd = None;
                        }
                    }
                }
            }
            Some(session_event::Kind::SubagentReported(report)) if !report.child_session_id.is_empty() => {
                sqlx::query("INSERT INTO resource_target_reports VALUES (?, ?, ?) ON CONFLICT(reporter_session_id, child_session_id) DO UPDATE SET reported_at_ms = MAX(reported_at_ms, excluded.reported_at_ms)")
                    .bind(id).bind(&report.child_session_id).bind(event.ts_ms).execute(&mut *tx).await?;
            }
            _ => {}
        }
        // The import spec is already current through settings_floor. Do not
        // project it into a historical location before that snapshot applies.
        if settings_changed
            && self.known
            && self.local
            && seq >= self.settings_floor
            && let Some(target) = &self.env_target
            && let Some(path) = configured_path(target, Some(Path::new(&self.cwd)), self.home.as_deref().map(Path::new))
        {
            paths.insert(path);
        }
        if !paths.is_empty() {
            for path in paths {
                if let Some(path) = path.to_str() {
                    sqlx::query("INSERT INTO resource_target_refs VALUES (?, ?, ?, ?) ON CONFLICT(session_id, path) DO UPDATE SET last_used_ms = MAX(last_used_ms, excluded.last_used_ms), last_seq = excluded.last_seq")
                        .bind(id).bind(path).bind(event.ts_ms).bind(seq).execute(&mut *tx).await?;
                }
            }
            sqlx::query("DELETE FROM resource_target_refs WHERE session_id = ? AND path IN (SELECT path FROM resource_target_refs WHERE session_id = ? ORDER BY last_seq DESC, path LIMIT -1 OFFSET 128)")
                .bind(id).bind(id).execute(&mut *tx).await?;
        }
        self.last_event_ms = Some(event.ts_ms);
        self.checkpoint_seq = seq;
        Ok(())
    }

    async fn fence(&mut self, tx: &mut SqliteConnection, id: &str) -> anyhow::Result<()> {
        self.blocked = true;
        self.known = false;
        self.shell_cwd = None;
        clear_refs(tx, id).await?;
        sqlx::query("DELETE FROM resource_target_reports WHERE reporter_session_id = ?").bind(id).execute(tx).await?;
        Ok(())
    }
}

fn worktree_top(original: &str, repository: &str, moved: &str) -> Option<PathBuf> {
    let original = Path::new(physical_path(original)?);
    let original_repo = Path::new(physical_path(repository)?);
    let moved = Path::new(physical_path(moved)?);
    let suffix = original.strip_prefix(original_repo).ok()?;
    if !moved.ends_with(suffix) {
        return None;
    }
    let mut top = moved.to_owned();
    for _ in suffix.components() {
        top.pop();
    }
    Some(top)
}

fn command_paths(name: &str, raw: &str, cwd: Option<&Path>, home: Option<&Path>) -> (Vec<PathBuf>, bool) {
    let Ok(input) = serde_json::from_str::<Value>(raw) else { return (Vec::new(), false) };
    let valid_command = if name == "shell" {
        input["command"].as_array().is_some_and(|args| !args.is_empty() && args.iter().all(Value::is_string))
    } else {
        input["command"].as_str().is_some_and(|command| !command.trim().is_empty())
    };
    if !valid_command {
        return (Vec::new(), false);
    }
    let workdir = input.get("workdir").or_else(|| input.get("cwd"));
    let explicit_cwd =
        workdir.and_then(Value::as_str).and_then(|dir| if dir == "/" { Some(PathBuf::from(dir)) } else { configured_path(dir, cwd, home) });
    if workdir.is_some() && explicit_cwd.is_none() {
        return (Vec::new(), false);
    }
    let command_cwd = explicit_cwd.as_deref().or(cwd);
    let maps = [input.get("env"), input.get("environment")];
    // A declared HOME override makes the recorded placement HOME unsuitable
    // for expansions in this command. Never infer it from the machine today.
    let command_home = home.filter(|_| !maps.iter().flatten().any(|map| map.get("HOME").is_some()));
    // Pass a resolved override exactly once; the native shell parser otherwise
    // resolves workdir itself. Its command syntax is unchanged.
    let normalized;
    let parser_input = if name == "shell" && input.get("workdir").is_some() {
        normalized = serde_json::json!({"command": input["command"]}).to_string();
        normalized.as_str()
    } else {
        raw
    };
    let (mut paths, preserves_cwd) = shell_paths(name, parser_input, command_cwd, command_home);
    for map in maps.into_iter().flatten() {
        if let Some(target) = map["CARGO_TARGET_DIR"].as_str()
            && let Some(path) = configured_path(target, command_cwd, command_home)
        {
            paths.push(path);
        }
    }
    // A valid one-off directory override must not change the persistent shell
    // cwd, even if the command cannot prove the override's final cwd.
    (paths, explicit_cwd.is_some() || preserves_cwd)
}

async fn clear_refs(tx: &mut SqliteConnection, id: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM resource_target_refs WHERE session_id = ?").bind(id).execute(tx).await?;
    Ok(())
}

pub(super) async fn initialize(tx: &mut SqliteConnection, id: &str, spec: &CreateSession, settings_floor: i64) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO resource_target_state (session_id) VALUES (?)").bind(id).execute(&mut *tx).await?;
    State::from_spec(id, spec, settings_floor)?.save(tx, id).await
}

pub(super) async fn append(tx: &mut SqliteConnection, id: &str, event: &SessionEvent) -> anyhow::Result<()> {
    if let Some(mut state) = State::load(tx, id).await?
        && !state.blocked
    {
        // A legacy session can receive work while historical indexing is
        // pending. Leave its complete prefix for the background replay; a
        // real missing event still fences attribution rather than skipping it.
        if state.checkpoint_seq.checked_add(1) != Some(event.seq as i64)
            && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ? AND seq = ?)")
                .bind(id)
                .bind(state.checkpoint_seq + 1)
                .fetch_one(&mut *tx)
                .await?
        {
            return Ok(());
        }
        state.apply(tx, id, event).await?;
        state.save(tx, id).await?;
    }
    Ok(())
}

impl Journal {
    pub(crate) async fn backfill_target_index(&self) -> anyhow::Result<()> {
        let mut after: Option<String> = None;
        loop {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT s.id FROM sessions s LEFT JOIN resource_target_state t ON t.session_id = s.id
                 WHERE (? IS NULL OR s.id > ?) AND (t.session_id IS NULL OR (NOT t.blocked AND t.checkpoint_seq < s.last_seq))
                 ORDER BY s.id LIMIT 64",
            )
            .bind(&after)
            .bind(&after)
            .fetch_all(&mut *self.checkout(&self.pool, "backfill_target_index_candidates").await?)
            .await?;
            if ids.is_empty() {
                break;
            }
            for id in &ids {
                loop {
                    let mut tx = self.begin_write().await?;
                    let mut state = if let Some(state) = State::load(&mut tx, id).await? {
                        state
                    } else {
                        let Some((data, floor)) =
                            sqlx::query_as::<_, (Vec<u8>, i64)>("SELECT spec, imported_through FROM sessions WHERE id = ?")
                                .bind(id)
                                .fetch_optional(&mut *tx)
                                .await?
                        else {
                            break;
                        };
                        sqlx::query("INSERT INTO resource_target_state (session_id) VALUES (?)").bind(id).execute(&mut *tx).await?;
                        match CreateSession::decode(data.as_slice()) {
                            Ok(spec) => State::from_spec(id, &spec, floor)?,
                            Err(_) => State { blocked: true, ..State::default() },
                        }
                    };
                    let Some(last_seq) = sqlx::query_scalar::<_, i64>("SELECT last_seq FROM sessions WHERE id = ?")
                        .bind(id)
                        .fetch_optional(&mut *tx)
                        .await?
                    else {
                        break;
                    };
                    if !state.blocked && state.checkpoint_seq < last_seq {
                        let page: Vec<(i64, Vec<u8>)> = sqlx::query_as(
                            "SELECT seq, data FROM events WHERE session_id = ? AND seq > ? AND seq <= ? ORDER BY seq LIMIT 128",
                        )
                        .bind(id)
                        .bind(state.checkpoint_seq)
                        .bind(last_seq)
                        .fetch_all(&mut *tx)
                        .await?;
                        if page.is_empty() {
                            state.fence(&mut tx, id).await?;
                        }
                        for (seq, data) in page {
                            if let Ok(event) = SessionEvent::decode(data.as_slice())
                                && event.seq as i64 == seq
                            {
                                state.apply(&mut tx, id, &event).await?;
                            } else {
                                state.fence(&mut tx, id).await?;
                            }
                            if state.blocked {
                                break;
                            }
                        }
                    }
                    state.save(&mut tx, id).await?;
                    tx.commit().await?;
                    tokio::task::yield_now().await;
                    if state.blocked || state.checkpoint_seq >= last_seq {
                        break;
                    }
                }
            }
            after = ids.into_iter().last();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{AssistantMessage, ClaudeCodeToolChoice, ContentBlock, SessionStarted, ToolResult, ToolUse};
    use serde_json::json;

    fn event(seq: u64, kind: session_event::Kind) -> SessionEvent {
        SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) }
    }

    fn started() -> SessionEvent {
        event(1, session_event::Kind::Started(SessionStarted { cwd: "/workspace".into(), ..Default::default() }))
    }

    fn shell(seq: u64, command: &str, large: bool) -> SessionEvent {
        let mut blocks = Vec::new();
        if large {
            blocks.push(ContentBlock {
                block: Some(content_block::Block::Text(format!("cargo check --target-dir /fake-text {}", "x".repeat(70_000)))),
                ..Default::default()
            });
        }
        blocks.push(ContentBlock {
            block: Some(content_block::Block::ToolUse(ToolUse {
                id: seq.to_string(),
                name: "Bash".into(),
                input_json: json!({"command": command}).to_string(),
            })),
            ..Default::default()
        });
        event(seq, session_event::Kind::Assistant(AssistantMessage { blocks, ..Default::default() }))
    }

    async fn refs(journal: &Journal, id: &str) -> Vec<(String, i64, i64)> {
        sqlx::query_as("SELECT path, last_used_ms, last_seq FROM resource_target_refs WHERE session_id = ? ORDER BY path")
            .bind(id)
            .fetch_all(&journal.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn records_only_explicit_command_env_and_keeps_physical_cwd_separate() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        let start = event(
            1,
            session_event::Kind::Started(SessionStarted { cwd: "/workspace".into(), home: "/recorded-home".into(), ..Default::default() }),
        );
        journal.create_session("s", &CreateSession::default(), &start).await.unwrap();
        let call = |seq, name: &str, input_json: Value| {
            event(
                seq,
                session_event::Kind::Assistant(AssistantMessage {
                    blocks: vec![ContentBlock {
                        block: Some(content_block::Block::ToolUse(ToolUse {
                            id: seq.to_string(),
                            name: name.into(),
                            input_json: input_json.to_string(),
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            )
        };
        journal
            .append(
                "s",
                &call(2, "Bash", json!({"command":"cargo check", "cwd":"/override", "environment":{"CARGO_TARGET_DIR":"env-out"}})),
            )
            .await
            .unwrap();
        journal
            .append("s", &call(3, "Bash", json!({"command":"cargo check", "env":{"CARGO_TARGET_DIR":"${HOME}/home-out"}})))
            .await
            .unwrap();
        journal
            .append("s", &call(4, "Read", json!({"command":"cargo check --target-dir /fake", "env":{"CARGO_TARGET_DIR":"/fake"}})))
            .await
            .unwrap();
        journal.append("s", &shell(5, "cargo check --target-dir session-out", false)).await.unwrap();
        journal.append("s", &shell(6, "cd /elsewhere", false)).await.unwrap();
        journal.append("s", &shell(7, "cargo check --target-dir unknown-relative", false)).await.unwrap();
        let paths: Vec<_> = refs(&journal, "s").await.into_iter().map(|row| row.0).collect();
        assert_eq!(paths, ["/override/env-out", "/recorded-home/home-out", "/workspace/session-out"]);
        let state = State::load(&mut journal.pool.acquire().await.unwrap(), "s").await.unwrap().unwrap();
        assert!(state.known && state.shell_cwd.is_none());
        assert_eq!(state.cwd, "/workspace");
    }

    #[tokio::test]
    async fn pending_historical_prefix_allows_live_append_without_fencing() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        journal.create_session("s", &CreateSession::default(), &started()).await.unwrap();
        journal.append("s", &shell(2, "cargo check --target-dir /synthetic/old", false)).await.unwrap();
        // Simulate a committed first replay page while a later historical
        // event already exists. Live append must not mistake lag for a gap.
        sqlx::query("UPDATE resource_target_state SET checkpoint_seq = 1 WHERE session_id = 's'").execute(&journal.pool).await.unwrap();
        sqlx::query("DELETE FROM resource_target_refs").execute(&journal.pool).await.unwrap();
        journal.append("s", &shell(3, "cargo check --target-dir /synthetic/new", false)).await.unwrap();
        assert!(refs(&journal, "s").await.is_empty());
        let state = State::load(&mut journal.pool.acquire().await.unwrap(), "s").await.unwrap().unwrap();
        assert!(!state.blocked);
        assert_eq!(state.checkpoint_seq, 1);
        journal.backfill_target_index().await.unwrap();
        assert_eq!(refs(&journal, "s").await, [("/synthetic/new".into(), 3, 3), ("/synthetic/old".into(), 2, 2)]);
    }

    #[tokio::test]
    async fn migration_on_large_synthetic_copy_defers_replay_and_preserves_every_event() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("synthetic-v12.db");
        let copy = dir.path().join("scratch-v13.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&original).create_if_missing(true))
            .await
            .unwrap();
        let mut older = sqlx::migrate!("./migrations");
        older.migrations = std::borrow::Cow::Owned(older.iter().filter(|m| m.version < 13).cloned().collect());
        older.run(&pool).await.unwrap();
        let spec = CreateSession { cwd: "/synthetic/workspace".into(), ..Default::default() }.encode_to_vec();
        let events: Vec<_> = (1..=128)
            .map(|seq| {
                match seq {
                    1 => started(),
                    2 => shell(seq, "cargo check --target-dir /synthetic/output", false),
                    _ => event(
                        seq,
                        session_event::Kind::Assistant(AssistantMessage {
                            blocks: vec![ContentBlock { block: Some(content_block::Block::Text("x".repeat(4096))), ..Default::default() }],
                            ..Default::default()
                        }),
                    ),
                }
                .encode_to_vec()
            })
            .collect();
        let mut tx = pool.begin().await.unwrap();
        for n in 0..256 {
            let id = format!("synthetic-{n:03}");
            sqlx::query("INSERT INTO sessions (id, spec, created_at, last_seq, acked_seq) VALUES (?, ?, 1, 128, 64)")
                .bind(&id)
                .bind(&spec)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("INSERT INTO session_ownership (session_id, epoch) VALUES (?, 7)").bind(&id).execute(&mut *tx).await.unwrap();
            for (i, data) in events.iter().enumerate() {
                sqlx::query("INSERT INTO events (session_id, seq, data) VALUES (?, ?, ?)")
                    .bind(&id)
                    .bind((i + 1) as i64)
                    .bind(data)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
        }
        tx.commit().await.unwrap();
        pool.close().await;
        std::fs::copy(&original, &copy).unwrap();
        assert!(std::fs::metadata(&copy).unwrap().len() > 128 * 1024 * 1024);
        let started_at = Instant::now();
        let journal = tokio::time::timeout(Duration::from_secs(60), Journal::open(&copy)).await.unwrap().unwrap();
        let open_elapsed = started_at.elapsed();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_target_state").fetch_one(&journal.pool).await.unwrap();
        assert_eq!(count, 0, "opening a legacy journal must not replay historical events");
        let replay_at = Instant::now();
        let live = shell(129, "cargo check --target-dir /synthetic/live-output", false);
        let (replayed, appended) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(180), journal.backfill_target_index()),
            tokio::time::timeout(Duration::from_secs(30), journal.append_owned("synthetic-255", &live, 7)),
        );
        replayed.unwrap().unwrap();
        appended.unwrap().unwrap();
        eprintln!("synthetic 128MiB migration open={open_elapsed:?}, background replay={:?}", replay_at.elapsed());
        let states: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_target_state t JOIN sessions s ON s.id = t.session_id WHERE t.checkpoint_seq = s.last_seq AND NOT t.blocked")
            .fetch_one(&journal.pool)
            .await
            .unwrap();
        assert_eq!(states, 256);
        let targets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_target_refs WHERE path = '/synthetic/output'")
            .fetch_one(&journal.pool)
            .await
            .unwrap();
        assert_eq!(targets, 256);
        // Byte-for-byte comparison is stronger than comparing a digest. Read
        // one session at a time, keeping the validation's memory bounded.
        for n in 0..256 {
            let id = format!("synthetic-{n:03}");
            let data: Vec<Vec<u8>> = sqlx::query_scalar("SELECT data FROM events WHERE session_id = ? ORDER BY seq")
                .bind(&id)
                .fetch_all(&journal.pool)
                .await
                .unwrap();
            if n == 255 {
                let mut expected = events.clone();
                expected.push(live.encode_to_vec());
                assert_eq!(data, expected);
                assert_eq!(refs(&journal, &id).await, [("/synthetic/live-output".into(), 129, 129), ("/synthetic/output".into(), 2, 2)]);
            } else {
                assert_eq!(data, events);
            }
            let metadata: (Vec<u8>, i64, i64, i64) = sqlx::query_as(
                "SELECT s.spec, s.last_seq, s.acked_seq, o.epoch FROM sessions s JOIN session_ownership o ON o.session_id = s.id WHERE s.id = ?")
                .bind(&id).fetch_one(&journal.pool).await.unwrap();
            assert_eq!(metadata, (spec.clone(), if n == 255 { 129 } else { 128 }, 64, 7));
        }
        journal.backfill_target_index().await.unwrap();
        assert_eq!(refs(&journal, "synthetic-000").await, [("/synthetic/output".into(), 2, 2)]);
        journal.pool.close().await;
        let reopened = Journal::open(&copy).await.unwrap();
        assert_eq!(refs(&reopened, "synthetic-000").await, [("/synthetic/output".into(), 2, 2)]);
    }

    #[tokio::test]
    async fn reopens_legacy_events_across_pages_without_interpreting_text_or_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let journal = Journal::open(&path).await.unwrap();
        let spec = CreateSession {
            base_prompt: "x".repeat(70_000),
            claude_code: Some(ClaudeCodeToolChoice {
                settings_json: json!({"env":{"CARGO_TARGET_DIR":"configured"}}).to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut tx = journal.begin_write().await.unwrap();
        sqlx::query("INSERT INTO sessions (id, spec, created_at, last_seq) VALUES ('legacy', ?, 0, 300)")
            .bind(spec.encode_to_vec())
            .execute(&mut *tx)
            .await
            .unwrap();
        for seq in 1..=300 {
            let event = match seq {
                1 => started(),
                2 => shell(seq, "cargo check --target-dir old", true),
                3 => event(
                    seq,
                    session_event::Kind::ToolResult(ToolResult {
                        tool: "Bash".into(),
                        output: "CARGO_TARGET_DIR=/fake-output cargo check".into(),
                        ..Default::default()
                    }),
                ),
                299 => shell(seq, "cargo check --target-dir /later", false),
                _ => SessionEvent { seq, ts_ms: seq as i64, ..Default::default() },
            };
            sqlx::query("INSERT INTO events (session_id, seq, data) VALUES ('legacy', ?, ?)")
                .bind(seq as i64)
                .bind(event.encode_to_vec())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        assert!(refs(&journal, "legacy").await.is_empty());
        drop(journal);

        let expected =
            vec![("/later".to_owned(), 299, 299), ("/workspace/configured".to_owned(), 1, 1), ("/workspace/old".to_owned(), 2, 2)];
        let journal = Journal::open(&path).await.unwrap();
        journal.backfill_target_index().await.unwrap();
        let state = State::load(&mut journal.pool.acquire().await.unwrap(), "legacy").await.unwrap().unwrap();
        assert_eq!((state.checkpoint_seq, state.last_event_ms), (300, Some(300)));
        assert_eq!(refs(&journal, "legacy").await, expected);
        // First append following replay uses the durable, proved shell cwd.
        journal.append("legacy", &shell(301, "cargo check --target-dir /later", false)).await.unwrap();
        drop(journal);
        let journal = Journal::open(&path).await.unwrap();
        assert_eq!(refs(&journal, "legacy").await[0], ("/later".to_owned(), 301, 301));
    }

    #[tokio::test]
    async fn refs_keep_recent_distinct_paths_and_refresh_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        journal.create_session("s", &CreateSession::default(), &started()).await.unwrap();
        for seq in 2..=129 {
            journal.append("s", &shell(seq, &format!("cargo check --target-dir /target-{seq}"), false)).await.unwrap();
        }
        journal.append("s", &shell(130, "cargo check --target-dir /target-2", false)).await.unwrap();
        journal.append("s", &shell(131, "cargo check --target-dir /target-131", false)).await.unwrap();
        for seq in 132..432 {
            journal.append("s", &SessionEvent { seq, ts_ms: seq as i64, ..Default::default() }).await.unwrap();
        }
        let rows = refs(&journal, "s").await;
        assert_eq!(rows.len(), 128);
        assert!(rows.contains(&("/target-2".to_owned(), 130, 130)));
        assert!(rows.contains(&("/target-131".to_owned(), 131, 131)));
        assert!(!rows.iter().any(|(path, _, _)| path == "/target-3"));
    }

    #[tokio::test]
    async fn move_starts_new_epoch_with_latest_settings_and_reports_are_source_owned() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        let settings = |target: &str| CreateSession {
            claude_code: Some(ClaudeCodeToolChoice {
                settings_json: json!({"env":{"CARGO_TARGET_DIR":target}}).to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        journal.create_session("s", &settings("initial"), &started()).await.unwrap();
        journal.append("s", &shell(2, "cargo check --target-dir /absolute", false)).await.unwrap();
        journal
            .append(
                "s",
                &event(
                    3,
                    session_event::Kind::SpecRefreshed(c6_proto::SpecRefreshed { spec: Some(settings("updated")), ..Default::default() }),
                ),
            )
            .await
            .unwrap();
        journal
            .append(
                "s",
                &event(
                    4,
                    session_event::Kind::PlaceChanged(c6_proto::PlaceChanged {
                        to: Some(c6_proto::SessionPlace {
                            cwd: "/new".into(),
                            repo_root: "/repository".into(),
                            worker_id: "worker".into(),
                            ..Default::default()
                        }),
                        setup_log: "cargo check --target-dir /fake-setup-output".into(),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap();
        journal
            .append(
                "s",
                &event(
                    5,
                    session_event::Kind::SubagentReported(c6_proto::SubagentReported {
                        child_session_id: "child".into(),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(refs(&journal, "s").await, [("/new/updated".to_owned(), 4, 4)]);
        let mut conn = journal.pool.acquire().await.unwrap();
        let state = State::load(&mut conn, "s").await.unwrap().unwrap();
        assert_eq!((state.worker_id.as_str(), state.repository.as_str()), ("worker", "/repository"));
        let reported: i64 = sqlx::query_scalar("SELECT reported_at_ms FROM resource_target_reports WHERE child_session_id = 'child'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(reported, 5);
        sqlx::query("DELETE FROM sessions WHERE id = 's'").execute(&mut *conn).await.unwrap();
        assert!(State::load(&mut conn, "s").await.unwrap().is_none());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_target_reports").fetch_one(&mut *conn).await.unwrap();
        assert_eq!(count, 0);
        drop(conn);
        assert!(refs(&journal, "s").await.is_empty());
    }

    #[tokio::test]
    async fn rollback_and_gaps_never_expose_suffix_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let journal = Journal::open(&path).await.unwrap();
        journal.create_session("s", &CreateSession::default(), &started()).await.unwrap();
        let mut tx = journal.begin_write().await.unwrap();
        super::super::write_event_in(&mut tx, "s", &shell(2, "cargo check --target-dir /rollback", false)).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(refs(&journal, "s").await.is_empty());
        journal.append("s", &shell(2, "cargo check --target-dir /before-gap", false)).await.unwrap();
        journal.append("s", &shell(4, "cargo check --target-dir /after-gap", false)).await.unwrap();
        assert!(refs(&journal, "s").await.is_empty());
        drop(journal);
        let journal = Journal::open(&path).await.unwrap();
        journal.append("s", &shell(5, "cargo check --target-dir /still-fenced", false)).await.unwrap();
        assert!(refs(&journal, "s").await.is_empty());
        let state = State::load(&mut journal.pool.acquire().await.unwrap(), "s").await.unwrap().unwrap();
        assert_eq!(state.checkpoint_seq, 2);
        assert!(state.blocked && !state.known);
    }
}
