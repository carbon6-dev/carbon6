//! Per-command duration history. The monitor owns completion deduplication and persistence.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

const WINDOW: usize = 20;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct History(BTreeMap<String, VecDeque<u64>>);

#[derive(Clone, PartialEq)]
pub(super) struct Basis {
    pub(super) budget_ms: u64,
    pub(super) p95_ms: Option<u64>,
    pub(super) samples: usize,
}

impl History {
    pub(super) fn record(&mut self, class: &str, duration_ms: u64) {
        let durations = self.0.entry(class.to_owned()).or_default();
        durations.push_back(duration_ms);
        durations.drain(..durations.len().saturating_sub(WINDOW));
    }

    pub(super) fn budget(&self, class: &str, minimum_ms: u64) -> Basis {
        let mut durations: Vec<u64> = self.0.get(class).into_iter().flatten().rev().take(WINDOW).copied().collect();
        durations.sort_unstable();
        let samples = durations.len();
        let p95_ms = (samples != 0).then(|| durations[(95 * samples).div_ceil(100) - 1]);
        let budget_ms = p95_ms.map_or(minimum_ms, |p95| minimum_ms.max(p95.saturating_mul(2)));
        Basis { budget_ms, p95_ms, samples }
    }
}

/// Executable basename and, for common multi-command tools, a known verb or
/// shell script basename. Paths, other arguments and environment values do not
/// enter the key; shell setup commands do not become the executable.
pub(super) fn command_class(command: &str) -> String {
    let mut command = command.to_owned();
    'scripts: for _ in 0..16 {
        let Some((words, remaining)) = shell_words(&command) else { break };
        let mut argv = words.as_slice();
        loop {
            while argv.first().is_some_and(|arg| assignment(&arg.text)) {
                argv = &argv[1..];
            }
            let Some((exe, rest)) = argv.split_first() else {
                if let Some(remaining) = remaining {
                    command = remaining.to_owned();
                    continue 'scripts;
                }
                break 'scripts;
            };
            let Some(name) = exe.literal().and_then(|s| s.rsplit('/').next()).filter(|s| label(s)) else { break 'scripts };
            let literal = |i: usize| rest.get(i).and_then(Word::literal);
            match name {
                "cd" | "umask" | "export" | "source" | "." => {
                    let Some(remaining) = remaining else { return name.into() };
                    command = remaining.to_owned();
                    continue 'scripts;
                }
                "set" if literal(0).is_some_and(|arg| arg.starts_with('-')) => {
                    let Some(remaining) = remaining else { return name.into() };
                    command = remaining.to_owned();
                    continue 'scripts;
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
                        command = script.to_owned();
                        continue 'scripts;
                    }
                    if rest.is_empty() || rest[0].text.starts_with('-') {
                        return name.into();
                    }
                    argv = rest;
                }
                "bash" | "sh" if matches!(literal(0), Some("-lc" | "-cl" | "-c")) => {
                    let Some(script) = literal(1) else { return name.into() };
                    command = script.to_owned();
                    continue 'scripts;
                }
                "bash" | "sh" => {
                    let script =
                        after_options(rest, &["--noprofile", "--norc", "-e", "-u", "-x", "-v", "-E", "-T", "-f", "-n"], &["-o", "-O"])
                            .and_then(|args| args.first())
                            .and_then(Word::literal)
                            .and_then(|script| script.rsplit('/').next())
                            .filter(|script| label(script));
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
                            Some(
                                verb @ ("clone" | "fetch" | "push" | "pull" | "status" | "diff" | "log" | "checkout" | "switch" | "rebase"),
                            ),
                        )
                        | ("npm" | "pnpm" | "yarn", Some(verb @ ("install" | "ci" | "build" | "test" | "run" | "exec")))
                        | ("docker" | "podman", Some(verb @ ("build" | "pull" | "push" | "run" | "compose"))) => format!("{name} {verb}"),
                        _ => name.into(),
                    };
                }
            }
        }
    }
    "shell".into()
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
}

impl Word {
    fn literal(&self) -> Option<&str> {
        (!self.dynamic).then_some(self.text.as_str())
    }
}

/// Literal argv of the first simple command, without expansion, and the rest
/// only after a sequential or successful-command separator. Do not cross pipes,
/// background jobs or fallbacks; reject shell substitutions without evaluating.
fn shell_words(input: &str) -> Option<(Vec<Word>, Option<&str>)> {
    let mut args = Vec::new();
    let mut word = Word::default();
    let mut started = false;
    let mut quote = None;
    let mut remaining = None;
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
            '#' if quote.is_none() && !started && !args.is_empty() => break,
            '#' if quote.is_none() && !started => {
                chars.by_ref().take_while(|&(_, c)| c != '\n').for_each(drop);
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
            '|' | '&' | '<' | '>' | '(' | ')' if quote.is_none() => break,
            '`' => return None,
            '$' if chars.peek().is_some_and(|&(_, c)| c == '{') => {
                // Accept simple ${NAME}, not shell parameter operators that
                // may themselves contain expansions, commands, or quotes.
                chars.next();
                let mut count = 0;
                loop {
                    match chars.next()?.1 {
                        '}' if count != 0 => break,
                        b if b.is_ascii_alphabetic() || b == '_' || (count != 0 && b.is_ascii_digit()) => count += 1,
                        _ => return None,
                    }
                }
                word.dynamic = true;
                word.text.push('$');
                started = true;
            }
            '$' if matches!(chars.peek().map(|&(_, c)| c), Some('(' | '\'' | '"')) => return None,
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
            ("cd /tmp/work && cat status.log; bash /tmp/check.sh", "cat"),
            ("cd /tmp/work && false; cargo test", "false"),
            ("cd /tmp/work || cargo test", "cd"),
            ("cd /tmp/work | cargo test", "cd"),
            ("cd /tmp/work & cargo test", "cd"),
            ("export MODE=$(unknown); cargo test", "shell"),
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
