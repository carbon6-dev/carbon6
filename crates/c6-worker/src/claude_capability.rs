//! Native capability reminders through the documented command-hook protocol.
//! No transcript inspection, CLI internals, network or model calls.
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use c6_api::project_contract::{Capability, CapabilityLocation, ProjectContract};
use c6_proto::CreateSession;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const FAILURE_EVENT: &str = "PostToolUseFailure";

/// The process's private, lifetime-managed output root owns this state file.
pub const STATE_ENV: &str = "C6_CAPABILITY_HOOK_STATE";

const NATIVE_COMMAND_TOOLS: &[&str] = &["Bash", "WebFetch", "mcp__carbon6__WebFetch"];

/// Extract only the command or fetch URL from an exact registered tool name.
/// Built-in Codex shell calls carry argv; other shell calls carry a string.
pub(crate) fn command_text(tool: &str, input: &Value) -> Option<String> {
    match tool {
        "Bash" | "bash" => input["command"].as_str().map(str::to_owned),
        "shell" => {
            let args = input["command"].as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?;
            match args.as_slice() {
                [] => None,
                [sh, flag, script]
                    if matches!(*sh, "bash" | "sh" | "zsh" | "/bin/bash" | "/bin/sh") && flag.starts_with('-') && flag.ends_with('c') =>
                {
                    Some((*script).to_owned())
                }
                _ => Some(args.join(" ")),
            }
        }
        "WebFetch" | "web_fetch" | "mcp__carbon6__WebFetch" => input["url"].as_str().map(str::to_owned),
        _ => None,
    }
}

#[derive(Serialize, Deserialize)]
pub struct Policy {
    pub capabilities: Vec<Triggers>,
    pub reminder: String,
}

#[derive(Serialize, Deserialize)]
pub struct Triggers {
    pub name: String,
    pub trigger_phrases: Vec<String>,
    pub command_patterns: Vec<String>,
}

impl Policy {
    fn matches(&self, text: &str, commands: bool) -> Vec<String> {
        let text = text.to_lowercase();
        self.capabilities
            .iter()
            .filter_map(|cap| {
                let mut patterns = cap.trigger_phrases.iter().chain(cap.command_patterns.iter().filter(|_| commands));
                patterns.any(|p| !p.trim().is_empty() && text.contains(&p.to_lowercase())).then(|| cap.name.clone())
            })
            .collect()
    }
}

/// Render each name independently so a result matching two capabilities gives
/// one reminder for each, with the same editable prompt that a single match uses.
pub(crate) fn render_reminders(template: &str, names: impl IntoIterator<Item = String>) -> Option<String> {
    let reminders: Vec<_> = names.into_iter().map(|name| template.replace("{{capabilities}}", &name)).collect();
    (!reminders.is_empty()).then(|| reminders.join("\n\n"))
}

/// A template launch carries its identity in the session spec, independent of
/// the prompt. Only suppress this capability's guards, not other capabilities.
pub(crate) fn needs_reminder(spec: &CreateSession, cap: &Capability) -> bool {
    !spec.running_capabilities.contains(&cap.name)
        && !matches!(&cap.location, CapabilityLocation::Template { name }
            if spec.labels.iter().any(|label| label.strip_prefix("template:") == Some(name.as_str())))
}

/// Append independent entries; never replace the head's or other guards' hooks.
pub(crate) fn configure(settings: &mut Value, spec: &CreateSession, reminder: String) {
    let Some(contract) = spec.project_contract_json.as_deref().and_then(|s| serde_json::from_str::<ProjectContract>(s).ok()) else {
        return;
    };
    // Only capability definitions are needed by this local matcher. Do not put
    // the project's environment, commands, decisions or history in argv.
    let policy = Policy {
        capabilities: contract
            .content
            .capabilities
            .into_iter()
            .filter(|item| needs_reminder(spec, &item.value))
            .map(|item| Triggers {
                name: item.value.name,
                trigger_phrases: item.value.trigger_phrases,
                command_patterns: item.value.command_patterns,
            })
            .collect(),
        reminder,
    };
    if policy.capabilities.is_empty() {
        return;
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "c6w".into());
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let command = format!("{} claude-capability {}", quote(exe), quote(&serde_json::to_string(&policy).expect("policy serializes")));
    if !settings.get("hooks").is_some_and(Value::is_object) {
        settings["hooks"] = json!({});
    }
    for event in [FAILURE_EVENT, "UserPromptSubmit"] {
        let handler = json!({"type":"command","command":command,"timeout":10});
        let group = if event == FAILURE_EVENT {
            json!({"matcher":format!("^({})$", NATIVE_COMMAND_TOOLS.join("|")),"hooks":[handler]})
        } else {
            json!({"hooks":[handler]})
        };
        match settings["hooks"][event].as_array_mut() {
            Some(groups) => groups.push(group),
            None => settings["hooks"][event] = json!([group]),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct TurnState {
    // Documented session/agent IDs separate native subagents from the parent.
    agents: HashMap<String, AgentTurn>,
}

#[derive(Default, Serialize, Deserialize)]
struct AgentTurn {
    prompt_id: Option<String>,
    seen: HashSet<String>,
}

/// CLI boundary kept here so the worker binary needs no JSON dependency.
pub fn command(policy: &str, state_path: &Path, input: &str) -> anyhow::Result<Option<String>> {
    handle(&serde_json::from_str(policy)?, state_path, input)?.map(|output| serde_json::to_string(&output).map_err(Into::into)).transpose()
}

/// Advisory only. Unexpected events (including PreToolUse from an older
/// settings file) do not read or change turn state and never return a verdict.
pub fn handle(policy: &Policy, state_path: &Path, input: &str) -> anyhow::Result<Option<Value>> {
    let input: Value = serde_json::from_str(input)?;
    let event = input["hook_event_name"].as_str().unwrap_or_default();
    if !matches!(event, FAILURE_EVENT | "UserPromptSubmit") {
        return Ok(None);
    }
    let names = if event == "UserPromptSubmit" {
        // Prompt reminders use trigger phrases, not shell-command fragments.
        policy.matches(input["prompt"].as_str().unwrap_or_default(), false)
    } else {
        let tool = input["tool_name"].as_str().unwrap_or_default();
        if !NATIVE_COMMAND_TOOLS.contains(&tool) || input["is_interrupt"].as_bool() == Some(true) {
            return Ok(None);
        }
        // Claude Code documents this first line for a Bash command that ran
        // and exited. A shell launch error instead has no exit-code line.
        if tool == "Bash"
            && !input["error"]
                .as_str()
                .and_then(|s| s.lines().next())
                .and_then(|s| s.strip_prefix("Exit code "))
                .and_then(|s| s.parse::<i32>().ok())
                .is_some_and(|code| code != 0)
        {
            return Ok(None);
        }
        let Some(text) = command_text(tool, &input["tool_input"]) else { return Ok(None) };
        policy.matches(&text, true)
    };
    // File::lock is released on every exit, including a killed hook. Keep the
    // same inode while rewriting so parallel tool hooks cannot both claim it.
    let mut file = std::fs::File::options().read(true).write(true).create(true).truncate(false).open(state_path)?;
    file.lock()?;
    let mut stored = String::new();
    file.read_to_string(&mut stored)?;
    let mut state = if stored.is_empty() {
        TurnState::default()
    } else if event == "UserPromptSubmit" {
        // Recover interrupted writes at the next submitted prompt. A failure
        // hook with unreadable state simply skips advice (no duplicate guess).
        serde_json::from_str(&stored).unwrap_or_default()
    } else {
        serde_json::from_str(&stored)?
    };
    let key = serde_json::to_string(&(input["session_id"].as_str().unwrap_or_default(), input["agent_id"].as_str().unwrap_or_default()))?;
    let agent = state.agents.entry(key).or_default();
    let prompt_id = input["prompt_id"].as_str().map(str::to_owned);
    if prompt_id.as_ref().is_some_and(|id| agent.prompt_id.as_ref() != Some(id)) || (event == "UserPromptSubmit" && prompt_id.is_none()) {
        agent.seen.clear();
        agent.prompt_id = prompt_id;
    }
    let fresh =
        if event == "UserPromptSubmit" { names } else { names.into_iter().filter(|name| agent.seen.insert(name.clone())).collect() };
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&serde_json::to_vec(&state)?)?;
    Ok(render_reminders(&policy.reminder, fresh)
        .map(|context| json!({"hookSpecificOutput":{"hookEventName":event,"additionalContext":context}})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        serde_json::from_value(json!({"capabilities":[{"name":"inspect widget",
            "trigger_phrases":["widget status"],"command_patterns":["widget-check"]}],
            "reminder":"Use capability {{capabilities}}."}))
        .unwrap()
    }

    fn bash_failure(command: &str) -> Value {
        json!({"hook_event_name":FAILURE_EVENT,"tool_name":"Bash","tool_input":{"command":command},"error":"Exit code 1\nsample output"})
    }

    #[test]
    fn pre_tool_use_never_returns_a_capability_verdict_and_success_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        for event in ["PreToolUse", "PostToolUse"] {
            for tool in NATIVE_COMMAND_TOOLS {
                let call = json!({"hook_event_name":event,"tool_name":tool,
                    "tool_input":{"command":"widget-check", "url":"https://example.test/widget-check"}});
                assert!(handle(&policy(), &state, &call.to_string()).unwrap().is_none(), "{event}: {tool}");
            }
        }
        assert!(!state.exists());
    }

    #[test]
    fn failure_context_is_once_per_turn_and_prompt_triggers_still_add_context() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let policy = policy();
        let failure = bash_failure("widget-check").to_string();
        let context =
            |event: &str| json!({"hookSpecificOutput":{"hookEventName":event,"additionalContext":"Use capability inspect widget."}});
        assert_eq!(handle(&policy, &state, &failure).unwrap(), Some(context(FAILURE_EVENT)));
        assert!(handle(&policy, &state, &failure).unwrap().is_none());
        let prompt = json!({"hook_event_name":"UserPromptSubmit","prompt":"WIDGET STATUS please"}).to_string();
        assert_eq!(handle(&policy, &state, &prompt).unwrap(), Some(context("UserPromptSubmit")));
        assert_eq!(handle(&policy, &state, &failure).unwrap(), Some(context(FAILURE_EVENT)));
    }

    #[test]
    fn non_command_tools_metadata_launch_errors_and_interrupts_do_not_claim_a_reminder() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let policy = policy();
        for (tool, input) in [
            ("mcp__carbon6__TaskPropose", json!({"title":"widget status", "prompt":"Run widget-check"})),
            ("mcp__carbon6__SendMessage", json!({"to":"child", "message":"widget status from widget-check"})),
            ("mcp__carbon6__Capability", json!({"input":"widget status"})),
            ("mcp__other__Bash", json!({"command":"widget-check"})),
            ("Write", json!({"file_path":"notes.md", "content":"widget status"})),
            ("Edit", json!({"file_path":"notes.md", "new_string":"widget-check"})),
            ("Bash", json!({"command":"other", "description":"widget status"})),
            ("WebFetch", json!({"url":"https://example.test/other", "prompt":"widget status"})),
        ] {
            let call = json!({"hook_event_name":FAILURE_EVENT,"tool_name":tool,"tool_input":input,"error":"Exit code 1"});
            assert!(handle(&policy, &state, &call.to_string()).unwrap().is_none(), "{tool}");
        }
        let mut call = bash_failure("widget-check");
        call["error"] = json!("Could not start shell");
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_none());
        call["error"] = json!("Exit code 0");
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_none());
        call["error"] = json!("Exit code 130");
        call["is_interrupt"] = json!(true);
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_none());
        assert!(handle(&policy, &state, &bash_failure("widget-check").to_string()).unwrap().is_some());
    }

    #[test]
    fn failed_native_and_bridged_web_fetch_match_the_url() {
        let dir = tempfile::tempdir().unwrap();
        for tool in ["WebFetch", "mcp__carbon6__WebFetch"] {
            let state = dir.path().join(tool);
            let fetch = json!({"hook_event_name":FAILURE_EVENT,"tool_name":tool,
                "tool_input":{"url":"https://example.test/widget-check", "prompt":"ordinary work"},"error":"fetch failed"});
            let context = handle(&policy(), &state, &fetch.to_string()).unwrap().unwrap();
            assert_eq!(context["hookSpecificOutput"]["additionalContext"], "Use capability inspect widget.");
        }
    }

    #[test]
    fn command_text_supports_built_in_profiles_without_reading_other_fields() {
        assert_eq!(command_text("bash", &json!({"command":"widget-check", "description":"ignore"})).as_deref(), Some("widget-check"));
        let script = json!({"command":["bash", "-lc", "widget-check \"ready\""]});
        assert_eq!(command_text("shell", &script).as_deref(), Some("widget-check \"ready\""));
        let argv = json!({"command":["widget-check", "ready"], "workdir":"ignore"});
        assert_eq!(command_text("shell", &argv).as_deref(), Some("widget-check ready"));
        assert_eq!(command_text("web_fetch", &json!({"prompt":"widget-check"})), None);
        assert_eq!(command_text("exec", &json!({"command":"widget-check"})), None);
    }

    #[test]
    fn raw_command_values_and_prompt_phrases_use_their_declared_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let mut policy = policy();
        policy.capabilities[0].command_patterns = vec!["widget-check \"ready\"".into()];
        let prompt = json!({"hook_event_name":"UserPromptSubmit","prompt":"widget-check \"ready\""});
        assert!(handle(&policy, &state, &prompt.to_string()).unwrap().is_none());
        let call = bash_failure("widget-check \"ready\"");
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_some());
    }

    #[test]
    fn documented_prompt_ids_reset_deduplication_without_resetting_duplicate_submit_events() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let policy = policy();
        let mut call = bash_failure("widget-check");
        call["session_id"] = json!("widget");
        call["prompt_id"] = json!("prompt-a");
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_some());
        let prompt = json!({"hook_event_name":"UserPromptSubmit","session_id":"widget","prompt_id":"prompt-a","prompt":"widget status"});
        assert!(handle(&policy, &state, &prompt.to_string()).unwrap().is_some());
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_none());
        call["prompt_id"] = json!("prompt-b");
        assert!(handle(&policy, &state, &call.to_string()).unwrap().is_some());
    }

    #[test]
    fn parallel_calls_claim_a_capability_once_and_native_agents_are_separate() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let policy = std::sync::Arc::new(policy());
        let mut call = bash_failure("widget-check");
        call["session_id"] = json!("widget");
        let call = call.to_string();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (policy, state, call) = (policy.clone(), state.clone(), call.clone());
                std::thread::spawn(move || handle(&policy, &state, &call).unwrap().is_some())
            })
            .collect();
        assert_eq!(threads.into_iter().filter_map(|t| t.join().unwrap().then_some(())).count(), 1);
        let mut child: Value = serde_json::from_str(&call).unwrap();
        child["agent_id"] = json!("widget-child");
        assert!(handle(&policy, &state, &child.to_string()).unwrap().is_some());
        assert!(handle(&policy, &state, &call).unwrap().is_none());
    }

    #[test]
    fn configuration_preserves_other_hook_groups_and_has_no_contract_noop() {
        let mut settings = json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"other-guard"}]}]}});
        let original = settings.clone();
        configure(&mut settings, &CreateSession::default(), "reminder".into());
        assert_eq!(settings, original);
        let contract = json!({"version":1,"provenance":{"by":"you","at":1},"content":{
            "capabilities":[{"value":{"name":"inspect widget","description":"inspect","location":{"kind":"template","name":"inspect"},
                "inputs":{},"result_schema":{},"trigger_phrases":["widget status"],"command_patterns":["widget-check"]}}]}});
        let mut spec = CreateSession {
            project_contract_json: Some(contract.to_string()),
            labels: vec!["template:inspect-other".into()],
            ..Default::default()
        };
        configure(&mut settings, &spec, "reminder".into());
        assert_eq!(settings["hooks"]["PreToolUse"], original["hooks"]["PreToolUse"]);
        assert_eq!(settings["hooks"][FAILURE_EVENT][0]["matcher"], "^(Bash|WebFetch|mcp__carbon6__WebFetch)$");
        assert_eq!(settings["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
        let command = settings["hooks"][FAILURE_EVENT][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(command.contains(" claude-capability "));

        spec.labels = vec!["template:inspect".into()];
        let mut settings = original.clone();
        configure(&mut settings, &spec, "reminder".into());
        // Neither advisory hook is installed for its own template.
        assert_eq!(settings, original);
    }

    #[test]
    fn configuration_excludes_running_capabilities_from_a_stale_full_contract() {
        let contract = json!({"version":1,"provenance":{"by":"you","at":1},"content":{
        "capabilities":[
            {"value":{"name":"inspect widget","description":"inspect","location":{"kind":"template","name":"inspect"},
                "inputs":{},"result_schema":{},"trigger_phrases":["widget status"],"command_patterns":["widget-check"]}},
            {"value":{"name":"inspect gadget","description":"inspect","location":{"kind":"template","name":"inspect"},
                "inputs":{},"result_schema":{},"trigger_phrases":["gadget status"],"command_patterns":["gadget-check"]}}
        ]}});
        let mut spec = CreateSession {
            project_contract_json: Some(contract.to_string()),
            running_capabilities: vec!["inspect widget".into()],
            ..Default::default()
        };
        let mut settings = json!({});
        configure(&mut settings, &spec, "Use capability {{capabilities}}.".into());
        for event in [FAILURE_EVENT, "UserPromptSubmit"] {
            let command = settings["hooks"][event][0]["hooks"][0]["command"].as_str().unwrap();
            for trigger in ["inspect widget", "widget status", "widget-check"] {
                assert!(!command.contains(trigger), "{event}: {trigger}");
            }
            for trigger in ["inspect gadget", "gadget status", "gadget-check"] {
                assert!(command.contains(trigger), "{event}: {trigger}");
            }
        }

        spec.running_capabilities.push("inspect gadget".into());
        let mut settings = json!({});
        configure(&mut settings, &spec, "reminder".into());
        assert_eq!(settings, json!({}));
    }
}
