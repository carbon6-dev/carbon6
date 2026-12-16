//! Best-effort literal Cargo output hints; never a proof of ownership.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

#[cfg(test)]
use c6_proto::{CreateSession, SessionEvent, content_block, session_event};
use serde_json::Value;
use sqlx::Row;

use super::Journal;
use crate::machines::build_folders::Reference;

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
        let rows = sqlx::query(
            "SELECT s.id, t.root, t.delegated, COALESCE(o.blocked, 0) != 0 AS blocked
            FROM sessions s JOIN resource_target_state t ON t.session_id = s.id AND t.checkpoint_seq = s.last_seq
            LEFT JOIN session_ownership o ON o.session_id = s.id ORDER BY s.id",
        )
        .fetch_all(&mut *self.checkout(&self.pool, "resource_scope_owners").await?)
        .await?;
        let states: BTreeMap<String, (Option<String>, bool, bool)> =
            rows.into_iter().map(|row| (row.get("id"), (row.get("root"), row.get("delegated"), row.get("blocked")))).collect();
        let mut owners = BTreeMap::new();
        for (id, (root, _, _)) in &states {
            let root = root.as_deref().filter(|root| !root.is_empty()).unwrap_or(id);
            if let Some((_, delegated, blocked)) = states.get(root)
                && !blocked
                && !delegated
                && archives.get(root) == Some(&None)
            {
                owners.insert(id.clone(), root.to_owned());
            }
        }
        Ok(owners)
    }

    pub(crate) async fn resource_session_ids(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT id FROM sessions ORDER BY id")
            .fetch_all(&mut *self.checkout(&self.pool, "resource_session_ids").await?)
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
        // Pressure-time attribution reads only the append-maintained bounded
        // index, never command/event history or potentially large session specs.
        let mut tx = self.begin_tracked(&self.pool, "resource_target_references_with_archives", false).await?;
        let rows = sqlx::query(
            "SELECT s.id, s.last_seq, t.root, t.delegated, t.last_event_ms,
                    t.repository, t.local, t.known, t.checkpoint_seq, t.worker_id,
                    (a.archived_at_ms IS NOT NULL OR COALESCE(o.blocked, 0) != 0) AS unavailable,
                    COALESCE(o.blocked, 0) != 0 AS blocked,
                    (s.open_turn IS NOT NULL OR s.open_tasks > 0
                     OR EXISTS (SELECT 1 FROM claude_processes c WHERE c.session_id = s.id)
                     OR EXISTS (SELECT 1 FROM shell_writers w WHERE w.absent = 0 AND w.session_id = s.id)
                     OR EXISTS (SELECT 1 FROM shell_writers w WHERE w.absent = 0 AND w.root_session_id = s.id)) AS active
             FROM sessions s JOIN resource_target_state t ON t.session_id = s.id
             LEFT JOIN build_folder_archives a ON a.session_id = s.id
             LEFT JOIN session_ownership o ON o.session_id = s.id
             ORDER BY s.last_activity DESC, s.id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let reports: BTreeMap<String, i64> =
            sqlx::query_as("SELECT child_session_id, MAX(reported_at_ms) FROM resource_target_reports GROUP BY child_session_id")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
        let mut indexed = BTreeMap::<String, BTreeMap<PathBuf, i64>>::new();
        for row in sqlx::query("SELECT session_id, path, last_used_ms FROM resource_target_refs ORDER BY session_id, path")
            .fetch_all(&mut *tx)
            .await?
        {
            indexed.entry(row.get("session_id")).or_default().insert(PathBuf::from(row.get::<String, _>("path")), row.get("last_used_ms"));
        }
        tx.commit().await?;

        let mut sessions = BTreeMap::new();
        for row in rows {
            let id: String = row.get("id");
            let last_seq: i64 = row.get("last_seq");
            let placed_worker: Option<String> = row.get("worker_id");
            let local = row.get::<Option<bool>, _>("local") == Some(true)
                && row.get::<Option<bool>, _>("known") == Some(true)
                && row.get::<Option<i64>, _>("checkpoint_seq") == Some(last_seq)
                && placed_worker.as_deref().is_some_and(|w| w.is_empty() || w == worker);
            let root: Option<String> = row.get("root");
            let session = Session {
                root: root.filter(|root| !root.is_empty() && root != &id),
                delegated: row.get("delegated"),
                active: row.get("active"),
                unavailable: row.get::<bool, _>("blocked")
                    || archives.get(&id).map_or_else(|| !archives.is_empty() || row.get("unavailable"), Option::is_some),
                last_event_ms: row.get("last_event_ms"),
                repository: row.get::<Option<String>, _>("repository").unwrap_or_default(),
                paths: if local { indexed.remove(&id).unwrap_or_default() } else { BTreeMap::new() },
            };
            sessions.insert(id, session);
        }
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

pub(super) fn configured_path(value: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    for prefix in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(suffix) = value.strip_prefix(prefix) {
            // Keep it anchored even if the suffix begins with another slash.
            return literal_path(&format!("{}/{}", home.filter(|p| p.is_absolute())?.to_str()?, suffix), None);
        }
    }
    literal_path(value, cwd)
}

pub(super) fn shell_paths(name: &str, input: &str, cwd: Option<&Path>, home: Option<&Path>) -> (Vec<PathBuf>, bool) {
    if input.len() > 65_536 {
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
        [program, ..] if !program.contains('=') => {
            let words: Vec<_> = args.iter().map(|arg| Word::argv(arg)).collect();
            cargo_path(&words, cwd, true, None).map_or((Vec::new(), false), |path| (path.into_iter().collect(), true))
        }
        _ => (Vec::new(), false),
    };
    (paths, preserves_cwd && workdir.is_none())
}

#[derive(Clone)]
struct ScriptContext {
    cwd: Option<PathBuf>,
    exported: Option<String>,
    home_known: bool,
    guarded_cwd: bool,
    guarded_export: bool,
    preserves_cwd: bool,
}

impl ScriptContext {
    fn forget_cwd(&mut self) {
        self.cwd = None;
        self.preserves_cwd = false;
    }

    fn join(&mut self, edge: Edge) {
        if matches!(edge, Edge::Sequence | Edge::Or | Edge::Background) {
            // && proves a cd or export succeeded in its RHS only. A later
            // list or || can run even if one of the earlier commands failed.
            if std::mem::take(&mut self.guarded_cwd) {
                self.forget_cwd();
            }
            if std::mem::take(&mut self.guarded_export) {
                self.exported = None;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Sequence,
    And,
    Or,
    Pipe,
    Background,
    Close,
}

/// Walk simple command positions without interpreting or executing the script.
/// Subshells get a scoped context; substitutions and redirection operands are
/// opaque. Unsupported grammar stops the walk rather than inventing commands.
pub(super) fn script_paths(script: &str, cwd: Option<&Path>, home: Option<&Path>) -> (Vec<PathBuf>, bool) {
    if script.len() > 65_536 {
        return (Vec::new(), false);
    }
    let mut context = ScriptContext {
        cwd: cwd.map(Path::to_owned),
        exported: None,
        home_known: true,
        guarded_cwd: false,
        guarded_export: false,
        preserves_cwd: true,
    };
    let mut groups = Vec::new();
    let mut paths = Vec::new();
    let mut chars = script.chars().peekable();
    let mut words = Vec::<Word>::new();
    let mut incoming = Edge::Sequence;
    let mut redirect = false;
    let mut heredoc = false;
    let mut completed_group = false;
    let mut incomplete = false;
    while let Some(c) = chars.next() {
        let edge = match c {
            ' ' | '\t' => continue,
            '#' => {
                while chars.peek().is_some_and(|&c| c != '\n') {
                    chars.next();
                }
                continue;
            }
            '(' if words.is_empty() && !redirect && !completed_group => {
                groups.push((context.clone(), incoming));
                incoming = Edge::Sequence;
                continue;
            }
            '(' if words.last().is_some_and(|word| word.key.is_some() && word.text.ends_with('=')) => {
                words.last_mut().unwrap().opaque = true; // Bash array assignment
                if !skip_expansion(&mut chars, ')') {
                    incomplete = true;
                    break;
                }
                continue;
            }
            '(' => {
                incomplete = true; // function definition or other non-command grammar
                break;
            }
            ')' => Edge::Close,
            '\n' | ';' => Edge::Sequence,
            '&' if take(&mut chars, '&') => Edge::And,
            '|' if take(&mut chars, '|') => Edge::Or,
            '|' => {
                take(&mut chars, '&');
                Edge::Pipe
            }
            '&' if chars.peek() != Some(&'>') => Edge::Background,
            '<' | '>' if chars.peek() == Some(&'(') => {
                let Some(word) = read_word(c, &mut chars, home) else {
                    incomplete = true;
                    break;
                };
                if !std::mem::take(&mut redirect) {
                    words.push(word);
                }
                continue;
            }
            '<' | '>' | '&' => {
                if redirect {
                    incomplete = true;
                    break;
                }
                redirect = true;
                // Never lex here-doc bodies as commands. Still inspect the
                // header, then stop at the newline (<<< is a here-string).
                if c == '<' && take(&mut chars, '<') {
                    heredoc |= !take(&mut chars, '<');
                    take(&mut chars, '-');
                } else if c == '&' {
                    chars.next(); // &>
                    take(&mut chars, '>');
                } else if !take(&mut chars, '&') && !take(&mut chars, '>') && c == '>' {
                    take(&mut chars, '|');
                }
                continue;
            }
            c => {
                let Some(word) = read_word(c, &mut chars, home) else {
                    incomplete = true;
                    break;
                };
                if !word.present {
                    continue;
                }
                if std::mem::take(&mut redirect) {
                    continue;
                }
                if completed_group || words.is_empty() && word.keyword() {
                    incomplete = true; // branch, loop, brace group, etc.
                    break;
                }
                if word.plain
                    && !word.text.is_empty()
                    && word.text.bytes().all(|b| b.is_ascii_digit())
                    && matches!(chars.peek(), Some('<' | '>'))
                {
                    continue; // numeric file descriptor adjacent to redirection
                }
                words.push(word);
                continue;
            }
        };
        if redirect {
            incomplete = true;
            break;
        }
        if !words.is_empty() {
            read_command(&words, incoming, edge, &mut context, &mut paths);
            words.clear();
        } else if completed_group {
            context.join(edge);
        } else if c == '\n' && !completed_group && !heredoc {
            continue; // a line break after |, || or && doesn't end the list
        }
        if edge == Edge::Close {
            let Some((outer, outer_edge)) = groups.pop() else {
                incomplete = true;
                break;
            };
            context = outer;
            incoming = outer_edge;
            completed_group = true;
        } else {
            incoming = edge;
            completed_group = false;
        }
        if heredoc && c == '\n' {
            incomplete = true;
            break;
        }
    }
    if !incomplete && !words.is_empty() && !redirect {
        read_command(&words, incoming, Edge::Sequence, &mut context, &mut paths);
    }
    paths.sort();
    paths.dedup();
    (paths, context.preserves_cwd && groups.is_empty() && !redirect && !incomplete)
}

fn read_command(words: &[Word], incoming: Edge, edge: Edge, context: &mut ScriptContext, paths: &mut Vec<PathBuf>) {
    let home = context.home_known;
    let export_visible =
        !matches!(incoming, Edge::Or | Edge::Pipe) && (edge == Edge::And || incoming == Edge::Sequence && edge == Edge::Sequence);
    let leading = || {
        let offset = if words[0].literal(home) == Some("env") { 1 } else { 0 };
        words[offset..].iter().take_while(|word| word.key.is_some())
    };
    let isolated = matches!(edge, Edge::Pipe | Edge::Background);
    let before = isolated.then(|| context.clone());
    match words[0].literal(home) {
        Some("cd") => {
            let old_cwd = context.cwd.take();
            context.preserves_cwd = false;
            context.guarded_cwd = edge == Edge::And;
            if let [_, path] = words
                && edge == Edge::And
                && !matches!(incoming, Edge::Or | Edge::Pipe)
                && let Some(path) = path.literal(home).filter(|path| !path.starts_with('-'))
            {
                context.cwd = literal_path(path, old_cwd.as_deref());
            }
        }
        Some("export") if words.len() > 1 && words[1..].iter().all(|word| word.key.is_some()) => {
            for word in &words[1..] {
                match word.key() {
                    Some(TARGET_ENV) => {
                        let value = word.value(home);
                        paths.extend(value.and_then(|value| literal_path(value, None)));
                        context.exported = value.filter(|_| export_visible).map(str::to_owned);
                        context.guarded_export = edge == Edge::And;
                    }
                    Some("HOME" | "IFS") => context.home_known = false,
                    _ => {}
                }
            }
        }
        _ if words.iter().all(|word| word.key.is_some()) => {
            for word in words {
                match word.key() {
                    Some(TARGET_ENV) => {
                        let value = word.value(home);
                        if context.exported.is_some() {
                            context.exported = value.filter(|_| export_visible).map(str::to_owned);
                            context.guarded_export = edge == Edge::And;
                        }
                        paths.extend(value.and_then(|value| literal_path(value, None)));
                    }
                    Some("HOME" | "IFS") => context.home_known = false,
                    _ => {}
                }
            }
        }
        Some("echo" | ":" | "true" | "false" | "cat" | "head" | "tail" | "tee") => {}
        _ => match cargo_path(words, context.cwd.as_deref(), home, context.exported.as_deref()) {
            Some(found) => paths.extend(found),
            None => {
                // An explicit absolute assignment is still a hint for a
                // wrapper. Its internal cwd and use of the value are unknown.
                if let Some(word) = leading().filter(|word| word.key() == Some(TARGET_ENV)).last() {
                    paths.extend(word.value(home).and_then(|value| literal_path(value, None)));
                }
                // A sourced script or wrapper can change cwd and environment.
                // Later absolute literals don't need that context.
                context.forget_cwd();
                context.exported = None;
                context.home_known = false;
            }
        },
    }
    if let Some(before) = before {
        *context = before;
    }
    context.join(edge);
}

fn cargo_path<'a>(words: &'a [Word], cwd: Option<&Path>, home: bool, mut target: Option<&'a str>) -> Option<Option<PathBuf>> {
    let mut args = words;
    if args.first().and_then(|word| word.literal(home)) == Some("env") {
        args = &args[1..];
    }
    while let Some((word, rest)) = args.split_first() {
        let Some(key) = word.key() else { break };
        if key == TARGET_ENV {
            target = word.value(home);
        }
        args = rest;
    }
    let (program, mut options) = args.split_first()?;
    let program = program.literal(home)?;
    if program != "cargo" && !(program.starts_with('/') && Path::new(program).file_name().is_some_and(|p| p == "cargo")) {
        return None;
    }
    while let Some((word, rest)) = options.split_first() {
        options = rest;
        // An opaque explicit value still overrides an env hint.
        if word.text.starts_with("--target-dir=") {
            target = word.literal(home).and_then(|option| option.strip_prefix("--target-dir="));
            continue;
        }
        if word.text.starts_with("--config=") || word.text.starts_with("-C") {
            return Some(None);
        }
        let Some(option) = word.literal(home) else { continue };
        match option {
            "--" => break,
            "--config" => return Some(None),
            "--target-dir" => {
                let Some((value, rest)) = options.split_first() else { return Some(None) };
                target = value.literal(home).filter(|value| !value.starts_with('-'));
                options = rest;
            }
            _ => {}
        }
    }
    Some(target.and_then(|value| literal_path(value, cwd)))
}

#[derive(Default)]
struct Word {
    // Only keep the statically known prefix of an opaque word.
    text: String,
    key: Option<usize>,
    opaque: bool,
    home: bool,
    plain: bool,
    present: bool,
}

impl Word {
    fn argv(arg: &str) -> Self {
        Self { text: arg.to_owned(), key: arg.find('=').filter(|&eq| assignment_key(&arg[..eq])), ..Self::default() }
    }

    fn key(&self) -> Option<&str> {
        self.key.map(|eq| &self.text[..eq])
    }

    fn value(&self, home: bool) -> Option<&str> {
        Some(&self.literal(home)?[self.key? + 1..])
    }

    fn literal(&self, home: bool) -> Option<&str> {
        (!self.opaque && (!self.home || home)).then_some(self.text.as_str())
    }

    fn keyword(&self) -> bool {
        self.plain
            && matches!(
                self.text.as_str(),
                "if" | "then"
                    | "elif"
                    | "else"
                    | "fi"
                    | "case"
                    | "esac"
                    | "for"
                    | "select"
                    | "while"
                    | "until"
                    | "do"
                    | "done"
                    | "function"
                    | "{"
                    | "}"
                    | "[["
                    | "!"
                    | "time"
                    | "coproc"
            )
    }
}

fn assignment_key(key: &str) -> bool {
    !key.is_empty() && !key.as_bytes()[0].is_ascii_digit() && key.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

type ShellChars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn take(chars: &mut ShellChars<'_>, c: char) -> bool {
    chars.next_if_eq(&c).is_some()
}

fn read_word(first: char, chars: &mut ShellChars<'_>, home: Option<&Path>) -> Option<Word> {
    let mut word = Word { plain: true, ..Word::default() };
    let mut quote = None;
    let mut next = Some(first);
    while let Some(c) = next {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.plain = false;
            }
            (None | Some('"'), '\\') => {
                // Inside double quotes, backslash only escapes these bytes.
                if quote.is_none() || matches!(chars.peek(), Some('$' | '`' | '"' | '\\' | '\n')) {
                    let escaped = chars.next()?;
                    if escaped != '\n' {
                        word.plain = false;
                        if !word.opaque {
                            word.text.push(escaped);
                        }
                    } else {
                        next = next_word_char(chars, quote);
                        continue;
                    }
                } else if !word.opaque {
                    word.text.push(c);
                }
            }
            (None | Some('"'), '$') => {
                word.plain = false;
                if let Some(path) = read_home(chars, home, quote.is_some()) {
                    word.home = true;
                    if !word.opaque {
                        word.text.push_str(path);
                    }
                } else {
                    word.opaque = true;
                    if take(chars, '(') {
                        skip_expansion(chars, ')').then_some(())?;
                    } else if take(chars, '{') {
                        skip_expansion(chars, '}').then_some(())?;
                    } else if take(chars, '[') {
                        skip_expansion(chars, ']').then_some(())?;
                    } else if quote.is_none() && take(chars, '\'') {
                        skip_legacy_quote(chars, '\'').then_some(())?;
                    } else if quote.is_none() && take(chars, '"') {
                        skip_expansion(chars, '"').then_some(())?;
                    }
                }
            }
            (None | Some('"'), '`') => {
                word.plain = false;
                word.opaque = true;
                skip_legacy_quote(chars, '`').then_some(())?;
            }
            (None, '<' | '>') if take(chars, '(') => {
                word.opaque = true;
                skip_expansion(chars, ')').then_some(())?;
            }
            (None, '~') if !word.present || word.text == "CARGO_TARGET_DIR=" => {
                word.plain = false;
                word.home = true;
                if let Some(path) = home.filter(|p| p.is_absolute()).and_then(Path::to_str).filter(|_| chars.peek() == Some(&'/')) {
                    if !word.opaque {
                        word.text.push_str(path);
                    }
                } else {
                    word.opaque = true;
                }
            }
            (None, '*' | '?' | '+' | '@' | '!') if take(chars, '(') => {
                word.opaque = true;
                skip_expansion(chars, ')').then_some(())?;
            }
            (None, '*' | '?') => word.opaque = true,
            _ if !word.opaque => {
                if c == '=' && word.plain && word.key.is_none() && assignment_key(&word.text) {
                    word.key = Some(word.text.len());
                }
                word.text.push(c);
            }
            _ => {}
        }
        word.present = true;
        next = next_word_char(chars, quote);
    }
    quote.is_none().then_some(word)
}

fn next_word_char(chars: &mut ShellChars<'_>, quote: Option<char>) -> Option<char> {
    if quote.is_none() && matches!(chars.peek(), Some('<' | '>')) && chars.clone().nth(1) == Some('(') {
        return chars.next();
    }
    chars.next_if(|&c| quote.is_some() || !matches!(c, ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'))
}

fn read_home<'a>(chars: &mut ShellChars<'_>, home: Option<&'a Path>, quoted: bool) -> Option<&'a str> {
    let mut probe = chars.clone();
    let variable = if probe.peek() == Some(&'{') { "{HOME}" } else { "HOME" };
    if !variable.chars().all(|c| probe.next() == Some(c)) || probe.peek() != Some(&'/') {
        return None;
    }
    let path = home.filter(|p| p.is_absolute())?.to_str()?;
    if !quoted && path.chars().any(char::is_whitespace) {
        return None;
    }
    *chars = probe;
    Some(path)
}

fn skip_legacy_quote(chars: &mut ShellChars<'_>, end: char) -> bool {
    while let Some(c) = chars.next() {
        if c == end {
            return true;
        }
        if c == '\\' {
            chars.next();
        }
    }
    false
}

/// Consume (not evaluate) an expansion, including nested expansions and
/// quoted operators. A stack avoids recursion on long untrusted commands.
fn skip_expansion(chars: &mut ShellChars<'_>, end: char) -> bool {
    let mut frames = vec![(end, None, true)];
    while let Some(c) = chars.next() {
        let (end, quote, at_boundary) = frames.last_mut().unwrap();
        let previous_boundary = std::mem::replace(at_boundary, matches!(c, ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>'));
        if *quote == Some(c) {
            *quote = None;
        } else if *quote == Some('\'') {
            continue;
        } else if *quote == Some('"') || *end == '"' {
            match c {
                '"' if *end == '"' => {
                    frames.pop();
                }
                '\\' if matches!(chars.peek(), Some('$' | '`' | '"' | '\\' | '\n')) => {
                    chars.next();
                }
                '`' if !skip_legacy_quote(chars, '`') => return false,
                '$' if take(chars, '(') => frames.push((')', None, true)),
                '$' if take(chars, '{') => frames.push(('}', None, false)),
                _ => {}
            }
        } else if c == *end {
            frames.pop();
        } else {
            match c {
                '\'' | '"' => *quote = Some(c),
                '\\' => {
                    if chars.next() == Some('\n') {
                        *at_boundary = previous_boundary;
                    }
                }
                '`' if !skip_legacy_quote(chars, '`') => return false,
                '$' if take(chars, '{') => frames.push(('}', None, false)),
                '$' if take(chars, '[') => frames.push((']', None, false)),
                '$' if take(chars, '\'') && !skip_legacy_quote(chars, '\'') => return false,
                '(' => frames.push((')', None, true)),
                '#' if *end == ')' && previous_boundary => {
                    while chars.peek().is_some_and(|&c| c != '\n') {
                        chars.next();
                    }
                }
                '<' if *end == ')' && chars.peek() == Some(&'<') => return false, // possibly a here-doc
                '[' if *end == ')' && previous_boundary && chars.peek() == Some(&'[') => return false,
                'c' if *end == ')' && previous_boundary => {
                    let mut probe = chars.clone();
                    if "ase".chars().all(|c| probe.next() == Some(c)) && matches!(probe.peek(), Some(' ' | '\t' | '\n')) {
                        return false; // a case pattern may contain an unmatched ')'
                    }
                }
                _ => {}
            }
        }
        if frames.is_empty() {
            return true;
        }
    }
    false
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
        assert_eq!(paths("export CARGO_TARGET_DIR=out && cargo check | head"), [PathBuf::from("/workspace/out")]);
        assert_eq!(paths("CARGO_TARGET_DIR=/fixture/wrapper ./run-checks | tee log"), [PathBuf::from("/fixture/wrapper")]);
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
    fn compound_commands_keep_literal_targets_without_guessing_shell_state() {
        let cwd = Some(Path::new("/workspace"));
        let home = Some(Path::new("/known-home"));
        let script = "CARGO_TARGET_DIR='/fixture/first target' cargo test 2>&1 | head -n 20 && \
            (cd /other && cargo build --target-dir ./build >\"$LOG\"); \
            export CARGO_TARGET_DIR=$HOME/check; cargo check > /tmp/log; \
            cargo check --target-dir relative > >(cat)";
        let (paths, preserves_cwd) = script_paths(script, cwd, home);
        assert_eq!(paths, ["/fixture/first target", "/known-home/check", "/other/build", "/workspace/relative"].map(PathBuf::from));
        assert!(preserves_cwd, "a subshell's cd does not change the outer directory");
        assert_eq!(
            script_paths(
                "cd /maybe && cargo check --target-dir inside; cargo check --target-dir not-known; cargo check --target-dir /absolute",
                cwd,
                home
            )
            .0,
            ["/absolute", "/maybe/inside"].map(PathBuf::from)
        );
        assert!(script_paths("true || cd /maybe && cargo check --target-dir ambiguous", cwd, home).0.is_empty());
    }

    #[test]
    fn unsupported_tokens_are_not_new_commands_or_paths() {
        let cwd = Some(Path::new("/workspace"));
        let home = Some(Path::new("/known-home"));
        let script = "echo 'cargo test --target-dir /echo'; \
            echo \"$(printf '%s' \"$(echo '; cargo test --target-dir /nested')\")\"; \
            echo $( # )\ncargo test --target-dir /commented-close\n); \
            echo <(cargo test --target-dir /process); \
            cargo run -- --target-dir /program; \
            cargo test --target-dir \"${UNKNOWN:-/variable}\"; \
            cargo test --target-dir=/prefix>(echo anything); \
            cargo test --features \"$FEATURES\" --target-dir ~/literal | cat";
        assert_eq!(script_paths(script, cwd, home).0, [PathBuf::from("/known-home/literal")]);
        assert_eq!(
            script_paths("cargo check --target-dir /known <<'EOF'\ncargo test --target-dir /heredoc\nEOF\n", cwd, home).0,
            [PathBuf::from("/known")]
        );
    }

    #[test]
    fn extraction_never_executes_substitutions_and_bounds_oversized_commands() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("must-not-exist");
        for command in [
            format!("cargo check --target-dir $(touch {})", sentinel.display()),
            format!("cargo check --target-dir `touch {}`", sentinel.display()),
        ] {
            assert!(script_paths(&command, Some(dir.path()), None).0.is_empty());
            assert!(!sentinel.exists());
        }
        let oversized = format!("{}; cargo check --target-dir /synthetic/output", "x".repeat(65_537));
        assert_eq!(script_paths(&oversized, Some(dir.path()), None), (Vec::new(), false));
        assert_eq!(shell_paths("Bash", &json!({"command": oversized}).to_string(), Some(dir.path()), None), (Vec::new(), false));
    }

    #[test]
    fn large_shell_tool_envelopes_are_not_truncated() {
        let script = format!("echo '{}'; cargo check --target-dir /after-large-prefix | cat", "x".repeat(20 * 1024));
        let expected = [PathBuf::from("/after-large-prefix")];
        assert_eq!(shell_paths("Bash", &json!({"command": script}).to_string(), None, None).0, expected);
        assert_eq!(shell_paths("shell", &json!({"command": ["bash", "-lc", script]}).to_string(), None, None).0, expected);
    }

    #[test]
    fn opaque_environment_and_wrapper_commands_require_unowned_discovery() {
        // Attribution never executes user scripts or trusts a path scraped
        // from shell syntax it cannot interpret. Pressure advice must still
        // review independently discovered output without an owner.
        for script in ["source .envrc; cargo test", "direnv exec . cargo test", "bash ./run-checks"] {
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
    async fn durable_history_fences_moves_without_aging_out_older_commands() {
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
        assert_eq!(
            bounded.iter().map(|r| r.path.as_path()).collect::<Vec<_>>(),
            [Path::new("/known"), Path::new("/new/ambiguous"), Path::new("/new/relative")]
        );
    }
}
