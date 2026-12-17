//! Per-command duration history. The monitor owns completion deduplication and persistence.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

const WINDOW: usize = 20;
// Not part of any executable, verb or script label.
const JOIN: &str = " -> ";

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct History(BTreeMap<String, VecDeque<u64>>);

#[derive(Clone, PartialEq)]
pub(super) struct Basis {
    pub(super) class: String,
    pub(super) budget_ms: u64,
    pub(super) p95_ms: Option<u64>,
    pub(super) samples: usize,
}

impl History {
    pub(super) fn record(&mut self, class: &str, duration_ms: u64) {
        // Preserve the legacy first-program history as well as the exact chain.
        if let Some((first, _)) = class.split_once(JOIN) {
            self.push(first, duration_ms);
        }
        self.push(class, duration_ms);
    }

    fn push(&mut self, class: &str, duration_ms: u64) {
        let durations = self.0.entry(class.to_owned()).or_default();
        durations.push_back(duration_ms);
        durations.drain(..durations.len().saturating_sub(WINDOW));
    }

    pub(super) fn budget(&self, class: &str, minimum_ms: u64) -> Basis {
        let mut best = self.basis(class, minimum_ms);
        if class.contains(JOIN) {
            for step in class.split(JOIN) {
                let candidate = self.basis(step, minimum_ms);
                if candidate.p95_ms > best.p95_ms {
                    best = candidate;
                }
            }
        }
        best
    }

    fn basis(&self, class: &str, minimum_ms: u64) -> Basis {
        let mut durations: Vec<u64> = self.0.get(class).into_iter().flatten().rev().take(WINDOW).copied().collect();
        durations.sort_unstable();
        let samples = durations.len();
        let p95_ms = (samples != 0).then(|| durations[(95 * samples).div_ceil(100) - 1]);
        let budget_ms = p95_ms.map_or(minimum_ms, |p95| minimum_ms.max(p95.saturating_mul(2)));
        Basis { class: class.into(), budget_ms, p95_ms, samples }
    }
}

/// Executable basename and, for common multi-command tools, a known verb or
/// shell script basename. Paths, other arguments and environment values do not
/// enter the key; shell setup commands do not become the executable.
pub(super) fn command_class(command: &str) -> String {
    classify(command, 16)
}

fn classify(mut command: &str, depth: usize) -> String {
    if depth == 0 {
        return "shell".into();
    }
    let mut classes = Vec::new();
    loop {
        let Some((words, remaining)) = shell_words(command) else {
            classes.push("shell".into());
            break;
        };
        let standalone = classes.is_empty() && remaining.is_none();
        let class = step_class(&words, standalone, depth);
        if !class.is_empty() {
            classes.push(class);
        }
        let Some(rest) = remaining else { break };
        command = rest;
    }
    if classes.is_empty() { "shell".into() } else { classes.join(JOIN) }
}

fn step_class(mut argv: &[Word], standalone: bool, depth: usize) -> String {
    loop {
        while argv.first().is_some_and(|arg| assignment(&arg.text)) {
            argv = &argv[1..];
        }
        let Some((exe, rest)) = argv.split_first() else { return String::new() };
        let Some(name) = exe.literal().and_then(|s| s.rsplit('/').next()).filter(|s| label(s)) else { return "shell".into() };
        let literal = |i: usize| rest.get(i).and_then(Word::literal);
        match name {
            "cd" | "umask" | "export" | "source" | "." => {
                return if standalone { name.into() } else { String::new() };
            }
            "set" if literal(0).is_some_and(|arg| arg.starts_with('-')) => {
                return if standalone { name.into() } else { String::new() };
            }
            "direnv" if literal(0) == Some("exec") && rest.len() > 2 => argv = &rest[2..],
            "env" => {
                let Some(rest) = after_options(rest, &["-i", "--ignore-environment"], &["-u", "--unset", "-C", "--chdir"]) else {
                    return name.into();
                };
                if rest.is_empty() {
                    return name.into();
                }
                argv = rest;
            }
            "flock" => {
                let Some(rest) = after_options(
                    rest,
                    &[
                        "-s",
                        "--shared",
                        "-x",
                        "--exclusive",
                        "-u",
                        "--unlock",
                        "-n",
                        "--nonblock",
                        "-o",
                        "--close",
                        "-F",
                        "--no-fork",
                        "--verbose",
                        "--fcntl",
                    ],
                    &["-w", "--wait", "--timeout", "-E", "--conflict-exit-code", "--start", "--length"],
                ) else {
                    return name.into();
                };
                let Some((_, rest)) = rest.split_first() else { return name.into() };
                if let [flag, script] = rest
                    && matches!(flag.literal(), Some("-c" | "--command"))
                    && let Some(script) = script.literal()
                {
                    return classify(script, depth - 1);
                }
                if rest.is_empty() || rest[0].text.starts_with('-') {
                    return name.into();
                }
                argv = rest;
            }
            "bash" | "sh" if matches!(literal(0), Some("-lc" | "-cl" | "-c")) => {
                let Some(script) = literal(1) else { return name.into() };
                return classify(script, depth - 1);
            }
            "bash" | "sh" | "python" | "python3" => {
                let args = if name.starts_with("python") {
                    after_options(rest, &["-u", "-B", "-I", "-O", "-s", "-S", "-E"], &["-W", "-X"])
                } else {
                    after_options(rest, &["--noprofile", "--norc", "-e", "-u", "-x", "-v", "-E", "-T", "-f", "-n"], &["-o", "-O"])
                };
                let Some(script) = args.and_then(|args| args.first()) else { return name.into() };
                if script.substitution || (name.starts_with("python") && script.dynamic) {
                    return "shell".into();
                }
                let script = script.literal().and_then(|script| script.rsplit('/').next()).filter(|script| label(script));
                return script.map_or_else(|| name.into(), |script| format!("{name} {script}"));
            }
            _ => {
                let verb = rest.iter().find(|arg| !arg.text.starts_with(['-', '+'])).and_then(Word::literal);
                return match (name, verb) {
                    (
                        "cargo",
                        Some(
                            verb @ ("build" | "check" | "clippy" | "test" | "nextest" | "run" | "bench" | "fmt" | "doc" | "rustc"
                            | "install"),
                        ),
                    )
                    | (
                        "git",
                        Some(verb @ ("clone" | "fetch" | "push" | "pull" | "status" | "diff" | "log" | "checkout" | "switch" | "rebase")),
                    )
                    | ("npm" | "pnpm" | "yarn", Some(verb @ ("install" | "ci" | "build" | "test" | "run" | "exec")))
                    | ("docker" | "podman", Some(verb @ ("build" | "pull" | "push" | "run" | "compose"))) => format!("{name} {verb}"),
                    _ => name.into(),
                };
            }
        }
    }
}

fn label(name: &str) -> bool {
    !name.is_empty() && name.len() <= 80 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else { return false };
    let mut bytes = key.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn after_options<'a>(mut args: &'a [Word], flags: &[&str], values: &[&str]) -> Option<&'a [Word]> {
    while let Some((arg, rest)) = args.split_first() {
        let Some(option) = arg.literal() else { return (!arg.text.starts_with('-')).then_some(args) };
        if option == "--" {
            return Some(rest);
        }
        if !option.starts_with('-') || option == "-" {
            break;
        }
        args = if flags.contains(&option) || option.split_once('=').is_some_and(|(key, _)| values.contains(&key)) {
            rest
        } else if values.contains(&option) {
            rest.get(1..)?
        } else if !option.starts_with("--") && option.is_ascii() {
            // Short options may be grouped, and the final one may take an attached value.
            let mut next = rest;
            for (i, byte) in option.bytes().enumerate().skip(1) {
                let flag = [b'-', byte];
                let flag = std::str::from_utf8(&flag).ok()?;
                if values.contains(&flag) {
                    next = if i + 1 < option.len() { rest } else { rest.get(1..)? };
                    break;
                }
                if !flags.contains(&flag) {
                    return None;
                }
            }
            next
        } else {
            return None;
        };
    }
    Some(args)
}

#[derive(Default)]
struct Word {
    text: String,
    dynamic: bool,
    substitution: bool,
}

impl Word {
    fn literal(&self) -> Option<&str> {
        (!self.dynamic).then_some(self.text.as_str())
    }
}

/// Skip an opaque expansion without treating its separators as chain steps.
fn skip_expansion(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>, end: char, depth: usize) -> Option<()> {
    if depth == 0 {
        return None;
    }
    let mut quote = None;
    while let Some((_, c)) = chars.next() {
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
        } else if c == '\\' {
            chars.next()?;
        } else if c == end && quote.is_none() {
            return Some(());
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '`' && end != '`' {
            skip_expansion(chars, '`', depth - 1)?;
        } else if c == '$' && chars.peek().is_some_and(|&(_, c)| matches!(c, '(' | '{')) {
            let close = if chars.next()?.1 == '(' { ')' } else { '}' };
            skip_expansion(chars, close, depth - 1)?;
        } else if c == '(' && end == ')' && quote.is_none() {
            skip_expansion(chars, ')', depth - 1)?;
        }
    }
    None
}

/// Literal argv of the first simple command, without expansion, and the rest
/// only after a sequential or successful-command separator. Do not cross pipes,
/// background jobs or fallbacks; never evaluate shell substitutions.
fn shell_words(input: &str) -> Option<(Vec<Word>, Option<&str>)> {
    let mut args = Vec::new();
    let mut word = Word::default();
    let mut started = false;
    let mut quote = None;
    let mut remaining = None;
    let mut redirect = None;
    let mut chars = input.char_indices().peekable();
    while let Some((offset, c)) = chars.next() {
        if c == '\0' {
            return None;
        }
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.text.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                started = true;
            }
            '"' if quote == Some('"') => quote = None,
            '\\' => {
                let (_, next) = chars.next()?;
                if next != '\n' {
                    if quote == Some('"') && !matches!(next, '$' | '`' | '"' | '\\') {
                        word.text.push('\\');
                    }
                    word.text.push(next);
                    started = true;
                }
            }
            ' ' | '\t' if quote.is_none() => {
                if started {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '#' if quote.is_none() && !started => {
                while chars.peek().is_some_and(|&(_, c)| c != '\n') {
                    chars.next();
                }
            }
            '\n' if quote.is_none() && !started && args.is_empty() => {}
            '\n' | ';' if quote.is_none() => {
                remaining = Some(&input[offset + c.len_utf8()..]);
                break;
            }
            '&' if quote.is_none() && chars.peek().is_some_and(|&(_, c)| c == '&') => {
                chars.next();
                remaining = Some(&input[offset + 2..]);
                break;
            }
            // Don't parse here-doc contents as commands.
            '<' if quote.is_none() && chars.peek().is_some_and(|&(_, c)| c == '<') => break,
            // Keep scanning for separators after redirection, but don't
            // classify the path as an argument. In particular, >& isn't a job.
            '>' | '<' if quote.is_none() => {
                if started {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
                redirect.get_or_insert(args.len());
                chars.next_if(|&(_, c)| c == '&');
            }
            '|' | '&' | '(' | ')' if quote.is_none() => break,
            '`' | '$' if c == '`' || chars.peek().is_some_and(|&(_, c)| matches!(c, '(' | '{')) => {
                let end = if c == '`' {
                    '`'
                } else if chars.next()?.1 == '(' {
                    ')'
                } else {
                    '}'
                };
                skip_expansion(&mut chars, end, 32)?;
                word.substitution |= end != '}';
                word.dynamic = true;
                word.text.push('$');
                started = true;
            }
            _ => {
                word.dynamic |= c == '$' || (quote.is_none() && matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '~'));
                word.text.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        args.push(word);
    }
    if let Some(len) = redirect {
        args.truncate(len);
    }
    Some((args, remaining))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_classes_ignore_wrappers_and_arguments() {
        for (input, class) in [
            ("/opt/rust/bin/cargo +nightly test -p a", "cargo test"),
            ("PATH=${PATH} cargo test", "cargo test"),
            ("FLAG='a b' RUSTFLAGS=\"$FLAGS\" direnv exec . /usr/bin/env -i -u TERM ./env X=y cargo test --all", "cargo test"),
            ("flock -xn -w5 '/tmp/a b' bash -lc 'MODE=ci cargo test --workspace'", "cargo test"),
            ("flock --timeout=8 lock -c 'cargo build'", "cargo build"),
            ("bash -lc \"cargo check\"", "cargo check"),
            ("\n# comment\n  './tool' a\\ b | another-tool", "tool"),
            ("grep private-arg file", "grep"),
            ("cargo --version", "cargo"),
            ("flock -x 9", "flock"),
            ("bash -lc \"$SCRIPT\"", "bash"),
            (r#"bash /x/watch.sh "$(git rev-parse HEAD)" ci"#, "bash watch.sh"),
            (r#"cargo test "$FILTER""#, "cargo test"),
            (r#"python3 -u /x/watch.py "$(echo "$(git status; echo ')')")" && cargo test"#, "python3 watch.py -> cargo test"),
            ("$(which bash) watch.sh", "shell"),
            ("bash $(choose-script) ci", "shell"),
            ("bash watch.sh `git rev-parse HEAD` ${FILTER:-all}", "bash watch.sh"),
            ("$EXECUTABLE test", "shell"),
            ("cargo 'unfinished", "shell"),
        ] {
            assert_eq!(command_class(input), class, "{input}");
        }
    }

    #[test]
    fn command_classes_skip_shell_setup_but_not_real_programs() {
        for (input, class) in [
            ("cd '/tmp/a b; c && d' && cargo test --workspace", "cargo test"),
            ("cd /tmp/work; cargo check", "cargo check"),
            ("umask 077; cargo build", "cargo build"),
            ("export MODE=ci TOKEN=\"$TOKEN\"; cargo test", "cargo test"),
            ("set -euo pipefail; cargo clippy", "cargo clippy"),
            ("source \"$HOME/setup.sh\" && cargo nextest run", "cargo nextest"),
            (". '/tmp/setup file'; cargo fmt", "cargo fmt"),
            ("MODE=ci; cargo test", "cargo test"),
            ("MODE=\"$MODE\"\ncargo test", "cargo test"),
            ("cd /tmp/work && umask 077; export MODE=ci; set -eu; source ./setup; . ./other; FLAG=1; env cargo test", "cargo test"),
            ("bash -lc 'cd /tmp/work && export MODE=ci; cargo test'", "cargo test"),
            ("cd /tmp/work && bash -eu /tmp/run-check.sh --private-arg", "bash run-check.sh"),
            ("sh '/tmp/check file.sh'", "sh"),
            ("bash \"$SCRIPT\"", "bash"),
            ("cd /tmp/work && cat status.log; bash /tmp/check.sh", "cat -> bash check.sh"),
            ("cd /tmp/work && false; cargo test", "false -> cargo test"),
            ("bash -lc 'git status; env cargo test' && echo done", "git status -> cargo test -> echo"),
            ("cat < input # ignore; cargo build\ncargo check", "cat -> cargo check"),
            ("cd /tmp/work || cargo test", "cd"),
            ("cd /tmp/work | cargo test", "cd"),
            ("cd /tmp/work & cargo test", "cd"),
            ("export MODE=$(unknown); cargo test", "cargo test"),
            ("MODE=ci", "shell"),
            ("cd /tmp/work", "cd"),
        ] {
            assert_eq!(command_class(input), class, "{input}");
        }
    }

    #[test]
    fn integration_watch_command_uses_the_script_class_after_shell_prefixes() {
        // The incident's command shape, with synthetic paths and commit ID.
        let command = "cd /synthetic/integration/worktree && umask 077; export GH_REPO=carbon6-dev/carbon6; \
                       bash /synthetic/integration/bin/c6-integration-watch.sh 0123456789abcdef capability \
                       > /synthetic/integration/logs/capability-remote.log 2>&1";
        assert_eq!(command_class(command), "bash c6-integration-watch.sh");
        let wrapped = format!("bash -lc '{}'", command);
        assert_eq!(command_class(&wrapped), "bash c6-integration-watch.sh");
    }

    #[test]
    fn chain_uses_watch_history_even_after_redirects_and_fast_steps() {
        let command = "cd W && git commit -m 'fix; a && b' > log; bash push.sh >> log 2>&1; \
                       bash c6-integration-watch.sh \"$(git rev-parse HEAD)\" bwrap > watch.log 2>&1; echo done";
        let chain = command_class(command);
        assert_eq!(chain, "git -> bash push.sh -> bash c6-integration-watch.sh -> echo");
        let mut history = History::default();
        history.record("git", 9_000);
        history.record("bash c6-integration-watch.sh", 2_400_000);
        let basis = history.budget(&chain, 600_000);
        assert_eq!(basis.class, "bash c6-integration-watch.sh");
        assert_eq!(basis.budget_ms, 4_800_000);
    }

    #[test]
    fn fast_chain_keeps_floor_and_completion_updates_first_and_chain_keys() {
        let chain = command_class("env MODE=ci git status && cd W\nflock lock cargo fmt; echo done");
        assert_eq!(chain, "git status -> cargo fmt -> echo");
        let mut history = History::default();
        history.record("git status", 500);
        history.record("cargo fmt", 1_000);
        assert_eq!(history.budget(&chain, 600_000).budget_ms, 600_000);
        history.record(&chain, 400_000);
        assert_eq!(history.basis("git status", 0).samples, 2);
        assert_eq!(history.basis(&chain, 0).samples, 1);
        // Age the long completion out of the first step's window only.
        for _ in 0..WINDOW {
            history.record("git status", 500);
        }
        let basis = history.budget(&chain, 600_000);
        assert_eq!(basis.class, chain);
        assert_eq!(basis.budget_ms, 800_000);
        history.record("cargo fmt", 500_000);
        assert_eq!(history.budget(&chain, 600_000).budget_ms, 1_000_000);
    }

    #[test]
    fn nearest_rank_p95_uses_only_latest_twenty_samples() {
        let mut history = History::default();
        let missing = history.budget("cargo test", 30);
        assert_eq!((missing.budget_ms, missing.p95_ms, missing.samples), (30, None, 0));

        history.record("cargo test", u64::MAX);
        let saturated = history.budget("cargo test", 30);
        assert_eq!((saturated.budget_ms, saturated.p95_ms, saturated.samples), (u64::MAX, Some(u64::MAX), 1));

        for duration in (1..=20).rev() {
            history.record("cargo test", duration);
        }
        history.record("cargo build", 5);
        let twenty = history.budget("cargo test", 30);
        assert_eq!((twenty.budget_ms, twenty.p95_ms, twenty.samples), (38, Some(19), 20));
        let floored = history.budget("cargo build", 30);
        assert_eq!((floored.budget_ms, floored.p95_ms, floored.samples), (30, Some(5), 1));

        let restored: History = serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
        assert!(restored == history);
    }
}
