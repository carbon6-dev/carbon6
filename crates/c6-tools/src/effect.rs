use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effect {
    Pure,
    Idempotent,
    #[default]
    Effectful,
}

pub(crate) fn operation(name: &str, input: &Value) -> Effect {
    let action = input["action"].as_str();
    match name {
        "mail_threads" | "mail_thread" | "requests" | "chat_messages" | "chat_thread" | "calendar_events" | "claims" | "records_query"
        | "records_get" | "series_query" | "knowledge_list" => Effect::Pure,
        "work" if action.is_none() || action == Some("get") => Effect::Pure,
        "doc" if matches!(action, Some("read" | "list" | "history" | "guide" | "look")) => Effect::Pure,
        "carbon6"
            if input.get("find").is_some()
                || input["describe"] == true
                || matches!(
                    input["op"].as_str(),
                    Some("sessions.list" | "sessions.get" | "projects.list" | "projects.get" | "skills.list")
                ) =>
        {
            Effect::Pure
        }
        _ => Effect::Effectful,
    }
}

pub(crate) fn shell(input: &Value) -> Effect {
    if input["run_in_background"] == true {
        return Effect::Effectful;
    }
    let cmd = &input["command"];
    if let Some(s) = cmd.as_str() {
        return bash_effect(s);
    }
    let Some(args) = cmd.as_array().and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>()) else { return Effect::Effectful };
    match args.as_slice() {
        ["bash" | "sh", "-lc" | "-c", s] => bash_effect(s),
        _ => bash_effect(&args.join(" ")),
    }
}

/// Intentionally not a shell parser. Even quoted shell syntax is uncertain.
pub fn bash_effect(command: &str) -> Effect {
    if !command.bytes().all(|c| c.is_ascii_alphanumeric() || b" \t-./_:@=,+".contains(&c)) {
        return Effect::Effectful;
    }
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    let ok = match words.as_slice() {
        ["ls" | "cat" | "grep" | "pwd" | "which", ..] => true,
        ["rg", args @ ..] => !args.iter().any(|s| s.starts_with("--pre") || s.starts_with("--hostname-bin")),
        ["cargo", "check" | "metadata", args @ ..] => args.iter().all(|s| {
            matches!(*s, "--locked" | "--offline" | "--no-deps" | "--workspace" | "--all-targets" | "--all-features" | "--quiet" | "-q")
        }),
        ["git", "status" | "log" | "diff" | "show", args @ ..] => args.iter().all(|s| {
            !s.starts_with('-')
                || matches!(
                    *s,
                    "--" | "--short"
                        | "--branch"
                        | "--porcelain"
                        | "-sb"
                        | "-s"
                        | "--stat"
                        | "--oneline"
                        | "--name-only"
                        | "--cached"
                        | "--staged"
                        | "-n"
                        | "-p"
                )
                || s.strip_prefix('-').is_some_and(|n| n.parse::<u32>().is_ok())
        }),
        _ => false,
    };
    if ok { Effect::Pure } else { Effect::Effectful }
}

#[test]
fn only_simple_reads() {
    for s in [
        "git status -sb",
        "git log -5",
        "git diff --stat",
        "git show HEAD",
        "cargo check",
        "cargo metadata --no-deps",
        "ls -la",
        "rg foo src",
        "pwd",
        "which rustc",
    ] {
        assert_eq!(bash_effect(s), Effect::Pure, "{s}");
    }
    for s in [
        "git push",
        "git diff --output=x",
        "rg --pre=app foo",
        "ls >x",
        "cat a | tee b",
        "pwd;ls",
        "ls && cat b",
        "ls $(pwd)",
        "ls `pwd`",
        "ls\nrm x",
        "(pwd)",
    ] {
        assert_eq!(bash_effect(s), Effect::Effectful, "{s}");
    }
}
