//! Best-effort literal Cargo output hints; never a proof of ownership.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use c6_proto::{CreateSession, SessionEvent, content_block, session_event};
use prost::Message;
use serde_json::Value;
use sqlx::Row;

use super::Journal;
use crate::machines::build_folders::Reference;

const SESSIONS: i64 = 256;
const EVENTS_PER_SESSION: i64 = 8;
const EVENTS_TOTAL: i64 = 256;
const MAX_COMMAND: usize = 8192;
const TARGET_ENV: &str = "CARGO_TARGET_DIR";

struct Session {
    root: Option<String>,
    delegated: bool,
    active: bool,
    unavailable: bool,
    last_event_ms: Option<i64>,
    repository: String,
    paths: BTreeMap<PathBuf, i64>,
}

impl Journal {
    pub(crate) async fn resource_scope_owners(&self, archives: &BTreeMap<String, Option<i64>>) -> anyhow::Result<BTreeMap<String, String>> {
        let rows = sqlx::query("SELECT s.id, CASE WHEN length(s.spec) <= 65536 THEN s.spec END AS spec, COALESCE(o.blocked, 0) != 0 AS blocked FROM sessions s LEFT JOIN session_ownership o ON o.session_id = s.id ORDER BY s.last_activity DESC, s.id LIMIT ?")
            .bind(SESSIONS).fetch_all(&self.pool).await?;
        let specs: BTreeMap<String, (CreateSession, bool)> = rows
            .into_iter()
            .filter_map(|row| {
                let data: Option<Vec<u8>> = row.get("spec");
                Some((row.get("id"), (CreateSession::decode(data?.as_slice()).ok()?, row.get("blocked"))))
            })
            .collect();
        let mut owners = BTreeMap::new();
        for (id, (spec, _)) in &specs {
            let root = spec.delegation.as_ref().map(|d| d.root_session_id.as_str()).filter(|id| !id.is_empty()).unwrap_or(id);
            if let Some((lead, blocked)) = specs.get(root)
                && !blocked
                && lead.depth == 0
                && lead.delegation.is_none()
                && archives.get(root) == Some(&None)
            {
                owners.insert(id.clone(), root.to_owned());
            }
        }
        Ok(owners)
    }

    pub(crate) async fn resource_session_ids(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT id FROM sessions ORDER BY last_activity DESC, id LIMIT ?")
            .bind(SESSIONS)
            .fetch_all(&self.pool)
            .await?)
    }

    #[cfg(test)]
    pub(crate) async fn resource_target_references(&self, worker: &str) -> anyhow::Result<Vec<Reference>> {
        self.resource_target_references_with_archives(worker, &BTreeMap::new()).await
    }

    /// Fresh archive context need not be written to a completely full disk
    /// before it can exclude an owner or redirect its output to a live lead.
    pub(crate) async fn resource_target_references_with_archives(
        &self,
        worker: &str,
        archives: &BTreeMap<String, Option<i64>>,
    ) -> anyhow::Result<Vec<Reference>> {
        let home = dirs::home_dir();
        // Read a consistent journal snapshot while writers continue in WAL.
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "WITH recent AS MATERIALIZED (SELECT id, last_activity FROM sessions ORDER BY last_activity DESC, id LIMIT ?),
                  sizes AS (
                    SELECT r.id, SUM(CASE WHEN length(s.spec) <= 65536 THEN length(s.spec) ELSE 0 END)
                        OVER (ORDER BY r.last_activity DESC, r.id ROWS UNBOUNDED PRECEDING) AS spec_bytes
                    FROM recent r JOIN sessions s ON s.id = r.id
                  )
             SELECT s.id, s.last_seq, s.last_activity, s.imported_through,
                    CASE WHEN sizes.spec_bytes <= 2097152 AND length(s.spec) <= 65536 THEN s.spec END AS spec,
                    p.cwd, p.repository, p.local, p.known, p.checkpoint_seq, p.worker_id,
                    (a.archived_at_ms IS NOT NULL OR COALESCE(o.blocked, 0) != 0) AS unavailable,
                    COALESCE(o.blocked, 0) != 0 AS blocked,
                    (s.open_turn IS NOT NULL OR s.open_tasks > 0
                     OR EXISTS (SELECT 1 FROM claude_processes c WHERE c.session_id = s.id)
                     OR EXISTS (SELECT 1 FROM shell_writers w WHERE w.absent = 0 AND w.session_id = s.id)
                     OR EXISTS (SELECT 1 FROM shell_writers w WHERE w.absent = 0 AND w.root_session_id = s.id)) AS active
             FROM sizes JOIN sessions s ON s.id = sizes.id
             LEFT JOIN build_folder_places p ON p.session_id = s.id
             LEFT JOIN build_folder_archives a ON a.session_id = s.id
             LEFT JOIN session_ownership o ON o.session_id = s.id
             ORDER BY s.last_activity DESC, s.id",
        )
        .bind(SESSIONS)
        .fetch_all(&mut *tx)
        .await?;
        let mut sessions = BTreeMap::new();
        let mut reports = BTreeMap::<String, i64>::new();
        let mut events_remaining = EVENTS_TOTAL;
        for row in rows {
            let id: String = row.get("id");
            let Some(mut spec) = row.get::<Option<Vec<u8>>, _>("spec").and_then(|data| CreateSession::decode(data.as_slice()).ok()) else {
                continue;
            };
            let last_seq: i64 = row.get("last_seq");
            let last_activity = row.get("last_activity");
            let placed_worker: Option<String> = row.get("worker_id");
            let local = row.get::<Option<bool>, _>("local") == Some(true)
                && row.get::<Option<bool>, _>("known") == Some(true)
                && row.get::<Option<i64>, _>("checkpoint_seq") == Some(last_seq)
                && placed_worker.as_deref().is_some_and(|w| w.is_empty() || w == worker);
            let mut session = Session {
                root: spec.delegation.as_ref().map(|d| d.root_session_id.clone()).filter(|root| !root.is_empty() && root != &id),
                delegated: spec.delegation.is_some() || spec.depth > 0,
                active: row.get("active"),
                unavailable: row.get::<bool, _>("blocked")
                    || archives.get(&id).map_or_else(|| !archives.is_empty() || row.get("unavailable"), Option::is_some),
                last_event_ms: None,
                repository: row.get::<Option<String>, _>("repository").unwrap_or_default(),
                paths: BTreeMap::new(),
            };
            let history = if events_remaining > 0 && last_seq > 0 {
                sqlx::query_as::<_, (i64, Option<Vec<u8>>)>(
                    "SELECT seq, CASE WHEN length(data) <= 16384 THEN data END FROM events WHERE session_id = ? ORDER BY seq DESC LIMIT ?",
                )
                .bind(&id)
                .bind(EVENTS_PER_SESSION.min(events_remaining))
                .fetch_all(&mut *tx)
                .await?
            } else {
                Vec::new()
            };
            events_remaining -= history.len() as i64;
            let mut suffix = Vec::new();
            for (seq, data) in (1..=last_seq).rev().zip(history).take_while(|(expected, (seq, _))| expected == seq).map(|(_, row)| row) {
                let Some(event) = data.and_then(|data| SessionEvent::decode(data.as_slice()).ok()).filter(|e| e.seq as i64 == seq) else {
                    // In particular we cannot prove which side of a move older calls came from.
                    break;
                };
                session.last_event_ms.get_or_insert(event.ts_ms);
                let anchor = matches!(event.kind, Some(session_event::Kind::Started(_) | session_event::Kind::PlaceChanged(_)));
                suffix.push(event);
                if anchor {
                    break;
                }
            }

            // A report ends a particular child's use, not a lead's ordinary turn.
            let mut cwd = None;
            let settings_floor: i64 = row.get("imported_through");
            for event in suffix.into_iter().rev() {
                match event.kind {
                    Some(session_event::Kind::Started(started)) if local => {
                        cwd = literal_path(&started.cwd, None);
                        session.delegated |= started.depth > 0 || !started.parent_session_id.is_empty();
                        if !started.worktree_branch.is_empty()
                            && let Some(worktree) = &spec.worktree_spec
                        {
                            for line in &worktree.setup {
                                record(&mut session.paths, event.ts_ms, script_paths(line, cwd.as_deref(), home.as_deref()).0);
                            }
                        }
                    }
                    Some(session_event::Kind::PlaceChanged(change)) if local => {
                        cwd = change.to.and_then(|to| literal_path(&to.cwd, None));
                    }
                    Some(session_event::Kind::SpecRefreshed(refresh)) if event.seq as i64 > settings_floor => {
                        if let Some(fresh) = refresh.spec {
                            spec.apply_derived(&fresh);
                        }
                    }
                    Some(session_event::Kind::SubagentReported(report)) if !report.child_session_id.is_empty() => {
                        reports.entry(report.child_session_id).and_modify(|ts| *ts = (*ts).max(event.ts_ms)).or_insert(event.ts_ms);
                    }
                    Some(session_event::Kind::Assistant(message)) if local => {
                        for block in message.blocks {
                            if let Some(content_block::Block::ToolUse(call)) = block.block
                                && matches!(call.name.as_str(), "bash" | "Bash" | "shell")
                            {
                                let (paths, preserves_cwd) = shell_paths(&call.name, &call.input_json, cwd.as_deref(), home.as_deref());
                                record(&mut session.paths, event.ts_ms, paths);
                                if !preserves_cwd {
                                    cwd = None;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if local && let Some(raw) = spec.claude_code.as_ref().map(|c| c.settings_json.as_str()) {
                // This is a declared hint only. The current Claude launch policy
                // strips user settings.env; legacy/imported specs can still carry it.
                if let Ok(settings) = serde_json::from_str::<Value>(raw)
                    && let Some(value) = settings["env"][TARGET_ENV].as_str()
                    && let Some(path) =
                        configured_path(value, row.get::<Option<String>, _>("cwd").as_deref().map(Path::new), home.as_deref())
                {
                    record(&mut session.paths, last_activity, [path]);
                }
            }
            sessions.insert(id, session);
        }
        tx.commit().await?;

        let mut refs = BTreeMap::<(PathBuf, String), Reference>::new();
        for (id, source) in &sessions {
            let owner = if source.delegated {
                source.root.as_ref().and_then(|root| {
                    let lead = sessions.get(root)?;
                    // An idle lead is still an available owner. A completed
                    // child turn or an archived child never owns the output.
                    (!lead.delegated && !lead.unavailable && !is_reported_ended(root, lead, &reports)).then_some((root, lead))
                })
            } else {
                (!source.unavailable && !is_reported_ended(id, source, &reports)).then_some((id, source))
            };
            for (path, &used) in &source.paths {
                let session_id = owner.map_or_else(String::new, |(id, _)| id.clone());
                let repository = owner.map_or_else(String::new, |_| source.repository.clone());
                let active = source.active || owner.is_some_and(|(_, lead)| lead.active);
                refs.entry((path.clone(), session_id.clone()))
                    .and_modify(|r| {
                        r.last_used_ms = r.last_used_ms.max(Some(used));
                        r.active |= active;
                        if r.repository.is_empty() {
                            r.repository.clone_from(&repository);
                        }
                    })
                    .or_insert(Reference {
                        path: path.clone(),
                        session_id,
                        repository,
                        active,
                        scope: false,
                        carbon6_owned: false,
                        archived_at_ms: None,
                        last_used_ms: Some(used),
                    });
            }
        }
        Ok(refs.into_values().collect())
    }
}

fn is_reported_ended(id: &str, session: &Session, reports: &BTreeMap<String, i64>) -> bool {
    !session.active && reports.get(id).zip(session.last_event_ms).is_some_and(|(&reported_at, last_event)| reported_at >= last_event)
}

fn record(paths: &mut BTreeMap<PathBuf, i64>, ts: i64, found: impl IntoIterator<Item = PathBuf>) {
    for path in found {
        paths.entry(path).and_modify(|last| *last = (*last).max(ts)).or_insert(ts);
    }
}

fn literal_path(value: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if value.is_empty() || value.len() > 4096 || value.starts_with('~') || value.chars().any(|c| c.is_control() || "$`*?[]{}".contains(c)) {
        return None;
    }
    let path = Path::new(value);
    let absolute = if path.is_absolute() { path.to_owned() } else { cwd?.join(path) };
    // Do not collapse '..': a preceding component may be a symlink. Do not
    // accept filesystem roots. Collecting components only drops '.' and '//'.
    (absolute.is_absolute() && absolute.parent().is_some() && !absolute.components().any(|p| p == Component::ParentDir))
        .then(|| absolute.components().collect())
}

fn configured_path(value: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    for prefix in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(suffix) = value.strip_prefix(prefix) {
            // Keep it anchored even if the suffix begins with another slash.
            return literal_path(&format!("{}/{}", home.filter(|p| p.is_absolute())?.to_str()?, suffix), None);
        }
    }
    literal_path(value, cwd)
}

fn shell_paths(name: &str, input: &str, cwd: Option<&Path>, home: Option<&Path>) -> (Vec<PathBuf>, bool) {
    if input.len() > MAX_COMMAND {
        return (Vec::new(), false);
    }
    let Ok(input) = serde_json::from_str::<Value>(input) else { return (Vec::new(), false) };
    if name != "shell" {
        return input["command"].as_str().map_or((Vec::new(), false), |command| script_paths(command, cwd, home));
    }
    let workdir = input.get("workdir");
    let cwd_override = workdir
        .and_then(Value::as_str)
        .and_then(|dir| if dir.starts_with("~/") { configured_path(dir, cwd, home) } else { literal_path(dir, cwd) });
    if workdir.is_some() && cwd_override.is_none() {
        return (Vec::new(), false);
    }
    let cwd = if workdir.is_some() { cwd_override.as_deref() } else { cwd };
    let Some(args) = input["command"].as_array().and_then(|array| array.iter().map(Value::as_str).collect::<Option<Vec<_>>>()) else {
        return (Vec::new(), false);
    };
    let (paths, preserves_cwd) = match args.as_slice() {
        [sh, flag, script]
            if matches!(*sh, "bash" | "sh" | "zsh" | "/bin/bash" | "/bin/sh") && flag.starts_with('-') && flag.ends_with('c') =>
        {
            script_paths(script, cwd, home)
        }
        [program, ..] if !program.contains('=') => cargo_paths(&args, cwd, None).map_or((Vec::new(), false), |paths| (paths, true)),
        _ => (Vec::new(), false),
    };
    (paths, preserves_cwd && workdir.is_none())
}

/// A deliberately small literal shell subset: quotes, simple commands, a
/// literal `cd ... &&`, and `export ...; cargo ...`. Never execute or expand.
fn script_paths(script: &str, cwd: Option<&Path>, home: Option<&Path>) -> (Vec<PathBuf>, bool) {
    let Some(clauses) = clauses(script, home) else { return (Vec::new(), false) };
    if clauses.iter().any(|(words, _)| words.iter().any(|word| word.starts_with("HOME="))) {
        // Do not guess which HOME a sourced config or a wrapper would see.
        return (Vec::new(), false);
    }
    let mut cwd = cwd.map(Path::to_owned);
    let mut paths = Vec::new();
    let mut exported = None;
    let mut preserves_cwd = true;
    for (words, and_then) in &clauses {
        let args: Vec<_> = words.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["cd", path] if *and_then && !path.starts_with('-') => {
                cwd = literal_path(path, cwd.as_deref());
                preserves_cwd = false;
            }
            ["export", assignment] => {
                let Some(value) = assignment.strip_prefix("CARGO_TARGET_DIR=") else { return (paths, false) };
                exported = Some(value.to_owned());
                paths.extend(literal_path(value, None));
            }
            [assignment] if assignment.starts_with("CARGO_TARGET_DIR=") => {
                let value = &assignment[TARGET_ENV.len() + 1..];
                // An assignment without export is not necessarily visible to Cargo.
                if exported.is_some() {
                    exported = Some(value.to_owned());
                }
                paths.extend(literal_path(value, None));
            }
            args => {
                if let Some(found) = cargo_paths(args, cwd.as_deref(), exported.as_deref()) {
                    paths.extend(found);
                } else {
                    // Setup/wrapper commands can change cwd. Later absolute
                    // target hints remain attributable without guessing cwd.
                    cwd = None;
                    exported = None;
                    preserves_cwd = false;
                }
            }
        }
    }
    // An absolute exported hint and Cargo's use of it refer to one output,
    // not two consumers. Keep the bounded parser result deterministic.
    paths.sort();
    paths.dedup();
    (paths, preserves_cwd)
}

fn cargo_paths<'a>(mut args: &[&'a str], cwd: Option<&Path>, mut target: Option<&'a str>) -> Option<Vec<PathBuf>> {
    if args.first() == Some(&"env") {
        args = &args[1..];
    }
    while let Some(((key, value), rest)) = args.split_first().and_then(|(word, rest)| Some((word.split_once('=')?, rest))) {
        if key.is_empty() || key.as_bytes()[0].is_ascii_digit() || !key.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()) {
            return None;
        }
        if key == TARGET_ENV {
            target = Some(value);
        }
        args = rest;
    }
    let (program, mut options) = args.split_first()?;
    if *program != "cargo" && !(program.starts_with('/') && Path::new(program).file_name().is_some_and(|p| p == "cargo")) {
        return None;
    }
    let mut explicit = None;
    while let Some((&option, rest)) = options.split_first() {
        options = rest;
        if option == "--" {
            break;
        }
        if option.starts_with("-C") || option == "--config" || option.starts_with("--config=") {
            // A working-directory or Cargo configuration override needs a richer parser.
            return Some(Vec::new());
        }
        if option == "--target-dir" {
            let (&value, rest) = options.split_first()?;
            if value.starts_with('-') {
                return None;
            }
            options = rest;
            explicit = Some(value);
        } else if let Some(value) = option.strip_prefix("--target-dir=") {
            explicit = Some(value);
        }
    }
    Some(explicit.or(target).and_then(|value| literal_path(value, cwd)).into_iter().collect())
}

/// Quote removal and known HOME expansions only, without matching the full
/// shell grammar. Other operators, escapes, expansions and comments are omitted.
fn clauses(script: &str, home: Option<&Path>) -> Option<Vec<(Vec<String>, bool)>> {
    if script.len() > MAX_COMMAND {
        return None;
    }
    let mut clauses = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted_assignment_key = false;
    let mut quote = None;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '$' {
                append_home(&mut word, &mut chars, home, true)?;
            } else if c.is_control() || (q == '"' && "`\\".contains(c)) {
                return None;
            } else {
                word.push(c);
            }
        } else {
            match c {
                ' ' | '\t' | '\n' | '&' | ';' => {
                    if in_word {
                        if quoted_assignment_key && word.starts_with("CARGO_TARGET_DIR=") {
                            return None;
                        }
                        words.push(std::mem::take(&mut word));
                        in_word = false;
                        quoted_assignment_key = false;
                    }
                    if c == '\n' && !words.is_empty() {
                        clauses.push((std::mem::take(&mut words), false));
                    } else if c == '&' || c == ';' {
                        if (c == '&' && chars.next() != Some('&')) || words.is_empty() {
                            return None;
                        }
                        clauses.push((std::mem::take(&mut words), c == '&'));
                    }
                }
                '"' | '\'' => {
                    quoted_assignment_key |= !word.contains('=');
                    quote = Some(c);
                    in_word = true;
                }
                '$' => {
                    append_home(&mut word, &mut chars, home, false)?;
                    in_word = true;
                }
                '~' if (!in_word || word == "CARGO_TARGET_DIR=") && chars.peek() == Some(&'/') => {
                    word.push_str(home.filter(|p| p.is_absolute())?.to_str()?);
                    in_word = true;
                }
                c if c.is_control() || "$`\\|<>()*?[]{}#!~".contains(c) => return None,
                c => {
                    word.push(c);
                    in_word = true;
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        if quoted_assignment_key && word.starts_with("CARGO_TARGET_DIR=") {
            return None;
        }
        words.push(word);
    }
    if !words.is_empty() {
        clauses.push((words, false));
    } else if clauses.last().is_some_and(|(_, and_then)| *and_then) {
        return None;
    }
    Some(clauses)
}

fn append_home(word: &mut String, chars: &mut std::iter::Peekable<std::str::Chars<'_>>, home: Option<&Path>, quoted: bool) -> Option<()> {
    // A `/` terminator forces the entire variable name to be HOME and
    // makes this a path prefix, not arbitrary shell interpolation.
    let mut probe = chars.clone();
    let prefix = if probe.peek() == Some(&'{') { "{HOME}" } else { "HOME" };
    if !prefix.chars().all(|c| probe.next() == Some(c)) || probe.peek() != Some(&'/') {
        return None;
    }
    let home = home.filter(|p| p.is_absolute())?.to_str()?;
    if !quoted && home.chars().any(char::is_whitespace) {
        return None; // unquoted shell word splitting would be ambiguous
    }
    *chars = probe;
    word.push_str(home);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{
        AssistantMessage, ClaudeCodeToolChoice, ContentBlock, Delegation, SessionStarted, SubagentReported, ToolUse, TurnStarted,
    };
    use serde_json::json;

    #[test]
    fn literal_target_parser_uses_cargo_context_and_known_cwd() {
        let cwd = Some(Path::new("/workspace"));
        let home = Some(Path::new("/known-home"));
        let paths = |script| script_paths(script, cwd, home).0;
        assert_eq!(paths("CARGO_TARGET_DIR='build artifacts' cargo test"), [PathBuf::from("/workspace/build artifacts")]);
        assert_eq!(paths("cd /other && cd nested && cargo build --target-dir=./out"), [PathBuf::from("/other/nested/out")]);
        assert_eq!(paths("export CARGO_TARGET_DIR=out; cd /other && cargo check"), [PathBuf::from("/other/out")]);
        assert_eq!(paths("CARGO_TARGET_DIR=$HOME/targets/child cargo check"), [PathBuf::from("/known-home/targets/child")]);
        assert_eq!(paths("cargo check --target-dir=\"${HOME}/child-target\""), [PathBuf::from("/known-home/child-target")]);
        assert_eq!(paths("cargo check --target-dir ~/targets/child"), [PathBuf::from("/known-home/targets/child")]);
        assert_eq!(paths("export CARGO_TARGET_DIR=$HOME/targets/child\ncargo check"), [PathBuf::from("/known-home/targets/child")]);
        assert_eq!(
            shell_paths(
                "shell",
                &json!({"command":["cargo", "build", "--target-dir", "a b"], "workdir":"/explicit"}).to_string(),
                None,
                home
            )
            .0,
            [PathBuf::from("/explicit/a b")]
        );
        for script in [
            "echo 'cargo check --target-dir /fake'",
            "'CARGO_TARGET_DIR=/fake' cargo check",
            "cargo run -- --target-dir /flag-for-program",
            "cargo check --target-dir '$HOME/target'",
            "cargo check --target-dir $OTHER_HOME/target",
            "export HOME=/overridden; cargo check --target-dir $HOME/target",
            "cargo check --target-dir '../target'",
            "cargo check --target-dir /",
            "cargo check --target-dir /x | cat",
            "cargo check --target-dir=$(pwd)",
            "cd /bad; cargo check --target-dir relative",
            "if false; then cargo check --target-dir /fake; fi",
        ] {
            assert!(paths(script).is_empty(), "{script}");
        }
        assert!(script_paths("cargo check --target-dir relative", None, home).0.is_empty());
        assert!(script_paths("cargo check --target-dir $HOME/target", cwd, None).0.is_empty());
    }

    #[test]
    fn opaque_environment_and_wrapper_commands_require_unowned_discovery() {
        // Attribution never executes user scripts or trusts a path scraped
        // from shell syntax it cannot interpret. Pressure advice must still
        // review independently discovered output without an owner.
        for script in [
            "source .envrc; cargo test",
            "direnv exec . cargo test",
            "bash ./run-checks",
            "CARGO_TARGET_DIR=/fixture/output cargo test | head -n 20",
        ] {
            assert!(script_paths(script, Some(Path::new("/fixture/workspace")), Some(Path::new("/fixture/home"))).0.is_empty());
        }
    }

    fn event(seq: u64, ts_ms: i64, kind: session_event::Kind) -> SessionEvent {
        SessionEvent { seq, ts_ms, kind: Some(kind) }
    }

    fn started(cwd: &str) -> SessionEvent {
        event(1, 1, session_event::Kind::Started(SessionStarted { cwd: cwd.into(), ..Default::default() }))
    }

    fn shell(seq: u64, command: &str) -> SessionEvent {
        event(
            seq,
            seq as i64,
            session_event::Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock {
                    block: Some(content_block::Block::ToolUse(ToolUse {
                        id: seq.to_string(),
                        name: "Bash".into(),
                        input_json: json!({"command": command}).to_string(),
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        )
    }

    #[tokio::test]
    async fn references_use_lead_then_fallback_only_to_an_active_lead() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        journal.create_session("lead", &CreateSession::default(), &started("/lead")).await.unwrap();
        let spec = CreateSession {
            delegation: Some(Delegation { root_session_id: "lead".into(), parent_session_id: "intermediate".into(), ..Default::default() }),
            claude_code: Some(ClaudeCodeToolChoice {
                settings_json: json!({"env": {"CARGO_TARGET_DIR": "settings-out"}}).to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        journal.create_session("child", &spec, &started("/child")).await.unwrap();
        journal.append("child", &shell(2, "cargo check --target-dir /output")).await.unwrap();
        let initial = journal.resource_target_references("worker").await.unwrap();
        assert_eq!(initial.iter().map(|r| r.path.as_path()).collect::<Vec<_>>(), [Path::new("/child/settings-out"), Path::new("/output")]);
        assert!(initial.iter().all(|r| r.session_id == "lead" && !r.carbon6_owned && !r.scope && !r.active));
        // Fresh head context still protects archived owners when a full disk
        // prevents persisting the archive projection locally.
        let archives = BTreeMap::from([("lead".to_owned(), Some(99)), ("child".to_owned(), None)]);
        let fresh = journal.resource_target_references_with_archives("worker", &archives).await.unwrap();
        assert!(fresh.iter().all(|r| r.session_id.is_empty()));
        let archives = BTreeMap::from([("lead".to_owned(), None), ("child".to_owned(), Some(99))]);
        let fresh = journal.resource_target_references_with_archives("worker", &archives).await.unwrap();
        assert!(fresh.iter().all(|r| r.session_id == "lead"));
        let scopes = journal.resource_scope_owners(&archives).await.unwrap();
        assert_eq!(scopes.get("child").map(String::as_str), Some("lead"));

        journal
            .append(
                "lead",
                &event(
                    2,
                    3,
                    session_event::Kind::SubagentReported(SubagentReported {
                        child_session_id: "child".into(),
                        status: "completed".into(),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap();
        let ended = journal.resource_target_references("worker").await.unwrap();
        assert_eq!(ended.len(), 2);
        assert!(ended.iter().all(|r| r.session_id == "lead" && !r.active));

        journal
            .append("lead", &event(3, 4, session_event::Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() })))
            .await
            .unwrap();
        sqlx::query("UPDATE build_folder_archives SET archived_at_ms = 5 WHERE session_id = 'child'").execute(&journal.pool).await.unwrap();
        let fallback = journal.resource_target_references("worker").await.unwrap();
        assert!(fallback.iter().all(|r| r.session_id == "lead" && r.active));

        sqlx::query("UPDATE build_folder_archives SET archived_at_ms = 6 WHERE session_id = 'lead'").execute(&journal.pool).await.unwrap();
        let archived = journal.resource_target_references("worker").await.unwrap();
        assert!(archived.iter().all(|r| r.session_id.is_empty() && r.archived_at_ms.is_none()));
    }

    #[tokio::test]
    async fn recent_history_does_not_rebase_commands_across_moves_or_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        journal.create_session("moved", &CreateSession::default(), &started("/old")).await.unwrap();
        journal.append("moved", &shell(2, "cargo build --target-dir /old-out")).await.unwrap();
        journal
            .append(
                "moved",
                &event(
                    3,
                    3,
                    session_event::Kind::PlaceChanged(c6_proto::PlaceChanged {
                        to: Some(c6_proto::SessionPlace { cwd: "/new".into(), worker_id: "worker".into(), ..Default::default() }),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap();
        journal.append("moved", &shell(4, "cargo build --target-dir relative")).await.unwrap();
        let moved = journal.resource_target_references("worker").await.unwrap();
        assert_eq!(moved.iter().map(|r| r.path.as_path()).collect::<Vec<_>>(), [Path::new("/new/relative")]);
        assert!(journal.resource_target_references("other").await.unwrap().is_empty());

        for seq in 5..13 {
            journal.append("moved", &SessionEvent { seq, ts_ms: seq as i64, ..Default::default() }).await.unwrap();
        }
        journal.append("moved", &shell(13, "cargo build --target-dir ambiguous")).await.unwrap();
        journal.append("moved", &shell(14, "cargo build --target-dir /known")).await.unwrap();
        let bounded = journal.resource_target_references("worker").await.unwrap();
        assert_eq!(bounded.iter().map(|r| r.path.as_path()).collect::<Vec<_>>(), [Path::new("/known")]);
    }
}
