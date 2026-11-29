//! Subagents (Task), named agents and skills (Skill).

use std::sync::Arc;

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

/// Runs a subagent: a child session on the same worker with a fresh
/// conversation. Provided by the runtime for each turn.
#[async_trait]
pub trait Subagents: Send + Sync {
    /// Returns the subagent's final answer. `agent`: a named agent's
    /// instructions, tools and model; `None` for a general-purpose one.
    /// `background`: the background task it runs as, if it does. `choice`:
    /// the connection, model and effort the call asks for (empty: the
    /// agent's, else the session's default for subagents).
    /// `group`: how to batch this background task's completion notice.
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        parent_call_id: &str,
        description: &str,
        prompt: &str,
        agent: Option<&AgentDef>,
        choice: &ModelChoice,
        background: Option<&str>,
        group: Option<&TaskGroup>,
        cancel: CancellationToken,
    ) -> Result<String, String>;

    /// Whether `to` (one of this session's subagents, by session id or
    /// background task id) is running now. `Err`: it is not one of them.
    async fn running(&self, to: &str) -> Result<bool, String>;

    /// Sends `message` to the subagent `to`. If it is running, the message
    /// joins its turn and `Ok(None)` returns at once. Otherwise it starts a
    /// turn, and the turn's report comes back as from `run` (`background`:
    /// the background task it runs as, if it does).
    async fn send(
        &self,
        call_id: &str,
        to: &str,
        message: &str,
        background: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Option<String>, String>;

    /// What the subagent `to` has done so far.
    async fn peek(&self, to: &str) -> Result<String, String>;

    /// Starts template `template` as a remote subagent: a session of its
    /// own that the head starts where the template says, perhaps on
    /// another worker (`on`: which of its places). Its report comes back
    /// as from `run` (docs/remote-subagents.md).
    #[allow(clippy::too_many_arguments)]
    async fn run_template(
        &self,
        _parent_call_id: &str,
        _description: &str,
        _prompt: &str,
        _template: &str,
        _on: &str,
        _background: Option<&str>,
        _group: Option<&TaskGroup>,
        _cancel: CancellationToken,
    ) -> Result<String, String> {
        Err("templates cannot start subagents here".into())
    }
}

/// Fan-in settings for one background Task, in their persisted form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskGroup {
    pub group: String,
    pub wake: String,
}

impl TaskGroup {
    fn from_input(input: &Value, background: bool) -> Result<Option<Self>, &'static str> {
        let (group, wake) = (input.get("group"), input.get("wake"));
        let Some(group) = group else {
            return if wake.is_none() { Ok(None) } else { Err("wake requires a group") };
        };
        if !background {
            return Err("group requires run_in_background: true");
        }
        let group = group.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("group must be a nonempty string")?;
        let invalid = "wake must be all, any, or count:N with a positive integer N";
        let wake = match wake.map_or(Some("all"), Value::as_str) {
            Some(wake @ ("all" | "any")) => wake.to_owned(),
            Some(wake) => {
                let n = wake.strip_prefix("count:").filter(|n| n.bytes().all(|b| b.is_ascii_digit())).ok_or(invalid)?;
                let n = n.parse::<u32>().ok().filter(|&n| n > 0).ok_or(invalid)?;
                format!("count:{n}")
            }
            None => return Err(invalid),
        };
        Ok(Some(Self { group: group.to_owned(), wake }))
    }
}

/// A template `Task` may start as a remote subagent (from the head).
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateInfo {
    pub name: String,
    pub description: String,
    /// Where it runs, for the model.
    pub place: String,
    /// `connection · model`; empty: chosen by routing.
    pub model: String,
    /// Its places when it has several: what `on` picks from.
    pub targets: Vec<String>,
}

/// The connection, model and effort a `Task` call asks its subagent to run
/// on; each empty: decided by the runtime.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelChoice {
    /// A connection's name or id.
    pub connection: String,
    /// A model id, or `<connection>/<model>`.
    pub model: String,
    pub effort: String,
    /// An optional role in the parent session's topology, not a routing choice.
    pub role: String,
}

impl ModelChoice {
    pub fn from_input(input: &Value) -> Self {
        let s = |k: &str| input[k].as_str().unwrap_or_default().trim().to_owned();
        Self { connection: s("connection"), model: s("model"), effort: s("effort"), role: s("role") }
    }

    pub fn is_empty(&self) -> bool {
        self.connection.is_empty() && self.model.is_empty() && self.effort.is_empty() && self.role.is_empty()
    }
}

/// A connection subagents may run on, as `Task` lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionInfo {
    pub name: String,
    pub kind: String,
    pub default_model: String,
}

/// A named subagent (from the head's settings): its instructions, the tools
/// it may use and the model it asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// Tool names it may use (Claude Code's names work in every profile);
    /// empty for all of them.
    pub tools: Vec<String>,
    /// `inherit` (or empty), an alias (`opus`, `sonnet`, `haiku`) or a model id.
    pub model: String,
    pub prompt: String,
}

impl AgentDef {
    /// Whether it may use the tool called `name` (in any profile's naming).
    pub fn allows(&self, name: &str) -> bool {
        crate::tool_allowed(&self.tools, name)
    }
}

pub struct Task {
    claude: bool,
    agents: Arc<Vec<AgentDef>>,
    connections: Arc<Vec<ConnectionInfo>>,
    /// Templates it may start as remote subagents, and the line that
    /// introduces them (an editable prompt).
    templates: Arc<(String, Vec<TemplateInfo>)>,
    /// Offer `run_in_background` (not where nothing could deliver its
    /// notice).
    background: bool,
    group_guidance: String,
    /// The tool that stops a background one, as the model knows it.
    kill_tool: &'static str,
}

impl Task {
    pub fn generic() -> Self {
        Self {
            claude: false,
            agents: Arc::default(),
            connections: Arc::default(),
            templates: Arc::default(),
            background: true,
            group_guidance: String::new(),
            kill_tool: "kill_shell",
        }
    }

    pub fn claude() -> Self {
        Self { claude: true, ..Self::generic().stopped_with("KillShell") }
    }

    /// The same tool, offering these named agents too.
    pub fn with_agents(claude: bool, agents: Vec<AgentDef>) -> Self {
        Self { agents: Arc::new(agents), ..if claude { Self::claude() } else { Self::generic() } }
    }

    /// The same tool, offering these connections for subagents to run on.
    pub fn with_connections(self, connections: Vec<ConnectionInfo>) -> Self {
        Self { connections: Arc::new(connections), ..self }
    }

    /// The same tool, offering these templates for remote subagents,
    /// introduced by `intro`.
    pub fn with_templates(self, intro: &str, templates: Vec<TemplateInfo>) -> Self {
        Self { templates: Arc::new((intro.to_owned(), templates)), ..self }
    }

    /// Editable guidance for grouped background notices, in Task's description.
    pub fn with_group_guidance(self, guidance: impl Into<String>) -> Self {
        Self { group_guidance: guidance.into(), ..self }
    }

    /// The same tool, without `run_in_background`.
    pub fn foreground_only(self) -> Self {
        Self { background: false, ..self }
    }

    /// The same tool, naming `tool` as what stops a background one.
    pub fn stopped_with(self, tool: &'static str) -> Self {
        Self { kill_tool: tool, ..self }
    }

    pub fn is_task(name: &str) -> bool {
        name == "Task" || name == "task"
    }
}

#[async_trait]
impl Tool for Task {
    fn spec(&self) -> ToolSpec {
        let mut description = "Launches a subagent with its own context to handle a self-contained task: broad searches, \
                          investigations, or independent pieces of work. It has the same tools (except launching \
                          further subagents) and returns a single final report. Give it a complete, standalone prompt; \
                          it does not receive this conversation automatically. Launch several in one message to run them in parallel."
            .to_owned();
        let mut properties = json!({
            "description": {"type": "string", "description": "A short (3-5 word) description of the task"},
            "prompt": {"type": "string", "description": "The complete task for the subagent"},
            "model": {"type": "string", "description": "The model to run it on, when the user asks for one (a model id, or connection/model); omit for the default"},
            "effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"], "description": "Its reasoning effort, when the user asks for one; omit for the default"}
        });
        properties["role"] = json!({"type": "string", "description": "Optional role from the current session's topology (not for template or named-agent Tasks)"});
        if self.background {
            properties["run_in_background"] = json!({"type": "boolean", "description": format!("Start it in the background and continue; its report arrives as a notice when it finishes (stop it with {})", self.kill_tool)});
            properties["group"] =
                json!({"type": "string", "description": "Optional name shared by background Tasks whose reports should be grouped"});
            properties["wake"] =
                json!({"type": "string", "description": "With group: all (default), count:N for a positive report count, or any"});
            if !self.group_guidance.is_empty() {
                description.push_str("\n\n");
                description.push_str(&self.group_guidance);
            }
        }
        if !self.connections.is_empty() {
            description.push_str(
                "\n\nIt runs on the session's default model for subagents unless the user asks for another connection or model; \
                 then set connection (and model, else the connection's default) as they said. Connections:\n",
            );
            for c in self.connections.iter() {
                let default = if c.default_model.is_empty() { String::new() } else { format!(", default model {}", c.default_model) };
                description.push_str(&format!("- {} ({}{default})\n", c.name, c.kind));
            }
            let names: Vec<&str> = self.connections.iter().map(|c| c.name.as_str()).collect();
            properties["connection"] = json!({"type": "string", "enum": names, "description": "The connection to run it on, when the user asks for one; omit for the default"});
        }
        if !self.agents.is_empty() {
            description.push_str("\n\nSpecialized agents (set subagent_type; omit it, or use general-purpose, for a general one):\n");
            for a in self.agents.iter() {
                description.push_str(&format!("- {}: {}\n", a.name, a.description));
            }
            let mut names = vec!["general-purpose".to_owned()];
            names.extend(self.agents.iter().map(|a| a.name.clone()));
            properties["subagent_type"] = json!({"type": "string", "enum": names, "description": "Which agent to launch"});
        }
        let (intro, templates) = &*self.templates;
        if !templates.is_empty() {
            description.push_str(&format!("\n\n{intro}\n"));
            for t in templates {
                let about = if t.description.is_empty() { String::new() } else { format!(": {}", t.description) };
                let model = if t.model.is_empty() { String::new() } else { format!(", {}", t.model) };
                description.push_str(&format!("- {} (runs on {}{model}){about}\n", t.name, t.place));
                if !t.targets.is_empty() {
                    description.push_str(&format!("  on: {}\n", t.targets.join(", ")));
                }
            }
            let names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
            properties["template"] = json!({"type": "string", "enum": names, "description": "Start the subagent from this template, where it says (then leave out subagent_type, connection, model and effort)"});
            if templates.iter().any(|t| !t.targets.is_empty()) {
                properties["on"] =
                    json!({"type": "string", "description": "Which of the template's places to run on, when it lists several"});
            }
        }
        ToolSpec {
            name: if self.claude { "Task" } else { "task" }.into(),
            description,
            parameters: json!({"type": "object", "properties": properties, "required": ["description", "prompt"], "additionalProperties": true}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(agents) = ctx.session.subagents() else { return ToolOutput::err("subagents are not available here") };
        let description = input["description"].as_str().unwrap_or("subtask");
        let Some(prompt) = input["prompt"].as_str().filter(|p| !p.trim().is_empty()) else {
            return ToolOutput::err("prompt is required");
        };
        let background = self.background && input["run_in_background"].as_bool() == Some(true);
        let group = match TaskGroup::from_input(&input, background) {
            Ok(group) => group,
            Err(e) => return ToolOutput::err(e),
        };
        let agent = match input["subagent_type"].as_str().filter(|t| !t.is_empty() && *t != "general-purpose") {
            None => None,
            Some(t) => match self.agents.iter().find(|a| a.name == t) {
                Some(a) => Some(a),
                None => {
                    let names: Vec<&str> = self.agents.iter().map(|a| a.name.as_str()).collect();
                    return ToolOutput::err(format!("no agent named {t:?}; available: general-purpose, {}", names.join(", ")));
                }
            },
        };
        if input.get("role").is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty())) {
            return ToolOutput::err("role must be a nonempty topology role name");
        }
        let choice = ModelChoice::from_input(&input);
        if agent.is_some() && !choice.role.is_empty() {
            return ToolOutput::err("choose either a topology role or subagent_type, not both");
        }
        if let Some(template) = input["template"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
            if agent.is_some() || !choice.is_empty() {
                return ToolOutput::err(
                    "a template sets where and on what its subagent runs: leave out role, subagent_type, connection, model and effort",
                );
            }
            let on = input["on"].as_str().unwrap_or_default().trim().to_owned();
            if background {
                let (id, cancel) = ctx.session.background.start_agent(description, true);
                let (session, call_id, description, prompt, template, task) =
                    (ctx.session.clone(), ctx.call_id.clone(), description.to_owned(), prompt.to_owned(), template.to_owned(), id.clone());
                tokio::spawn(async move {
                    let result =
                        agents.run_template(&call_id, &description, &prompt, &template, &on, Some(&task), group.as_ref(), cancel).await;
                    session.background.finish_agent(&task, result);
                });
                return task_launched(&id);
            }
            return match agents.run_template(&ctx.call_id, description, prompt, template, &on, None, None, ctx.cancel.clone()).await {
                Ok(answer) => ToolOutput::limited(answer, false),
                Err(e) => ToolOutput::err(e),
            };
        }
        if background {
            let (id, cancel) = ctx.session.background.start_agent(description, true);
            let (session, call_id, description, prompt, agent, task) =
                (ctx.session.clone(), ctx.call_id.clone(), description.to_owned(), prompt.to_owned(), agent.cloned(), id.clone());
            tokio::spawn(async move {
                let result =
                    agents.run(&call_id, &description, &prompt, agent.as_ref(), &choice, Some(&task), group.as_ref(), cancel).await;
                session.background.finish_agent(&task, result);
            });
            return task_launched(&id);
        }
        match agents.run(&ctx.call_id, description, prompt, agent, &choice, None, None, ctx.cancel.clone()).await {
            Ok(answer) => ToolOutput::limited(answer, false),
            // What it did and how it ended.
            Err(e) => ToolOutput::err(e),
        }
    }
}

fn task_launched(id: &str) -> ToolOutput {
    // Keep the existing launch placeholder recognizable during recovery.
    ToolOutput::ok(format!(
        "Started the subagent in the background as {id}. Its report will arrive as a notice when it finishes; continue with other work meanwhile."
    ))
}

/// Continues one of this session's subagents: a follow-up for one that is
/// idle (with its whole conversation), or a message that joins the turn
/// of one that is running.
pub struct SendMessage {
    claude: bool,
    background: bool,
}

impl SendMessage {
    pub fn generic() -> Self {
        Self { claude: false, background: true }
    }

    pub fn claude() -> Self {
        Self { claude: true, background: true }
    }

    /// The same tool, without `run_in_background`.
    pub fn foreground_only(self) -> Self {
        Self { background: false, ..self }
    }

    pub fn is_send(name: &str) -> bool {
        name == "SendMessage" || name == "send_message"
    }
}

#[async_trait]
impl Tool for SendMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.claude { "SendMessage" } else { "send_message" }.into(),
            description: "Sends a message to a subagent you started, which keeps its whole conversation: to give one that \
                          finished a follow-up task, to continue one that was stopped or lost, or to steer one running in the \
                          background. An idle subagent starts working on it and its report comes back like Task's (or as a \
                          notice, with run_in_background); one that is running sees it at its next step and its report comes \
                          when it finishes."
                .into(),
            parameters: {
                let mut p = json!({"type": "object", "properties": {
                    "to": {"type": "string", "description": "The subagent's id (from Task's result or notice), or its background task id"},
                    "message": {"type": "string", "description": "What to tell it"},
                    "run_in_background": {"type": "boolean", "description": "Continue it in the background; its report arrives as a notice"}
                }, "required": ["to", "message"], "additionalProperties": false});
                if !self.background {
                    p["properties"].as_object_mut().unwrap().remove("run_in_background");
                }
                p
            },
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(agents) = ctx.session.subagents() else { return ToolOutput::err("subagents are not available here") };
        let to = input["to"].as_str().unwrap_or_default().trim();
        let Some(message) = input["message"].as_str().filter(|m| !m.trim().is_empty()) else {
            return ToolOutput::err("message is required");
        };
        let running = match agents.running(to).await {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(e),
        };
        if running {
            return match agents.send(&ctx.call_id, to, message, None, ctx.cancel.clone()).await {
                // The snapshot can become idle before send takes the
                // message. In that case send waited: do not drop its report.
                Ok(Some(answer)) => ToolOutput::limited(answer, false),
                Ok(None) => ToolOutput::ok(format!(
                    "Sent: subagent {to} is running and will see your message at its next step. Its report comes when it finishes."
                )),
                Err(e) => ToolOutput::err(e),
            };
        }
        if self.background && input["run_in_background"].as_bool() == Some(true) {
            let (id, cancel) = ctx.session.background.start_agent(&format!("continue {to}"), true);
            let (session, call_id, to, message, task) =
                (ctx.session.clone(), ctx.call_id.clone(), to.to_owned(), message.to_owned(), id.clone());
            tokio::spawn(async move {
                let result = agents.send(&call_id, &to, &message, Some(&task), cancel).await.map(Option::unwrap_or_default);
                session.background.finish_agent(&task, result);
            });
            return ToolOutput::ok(format!(
                "Continuing the subagent in the background as {id}. Its report will arrive as a notice when it finishes."
            ));
        }
        match agents.send(&ctx.call_id, to, message, None, ctx.cancel.clone()).await {
            Ok(answer) => ToolOutput::limited(answer.unwrap_or_default(), false),
            Err(e) => ToolOutput::err(e),
        }
    }
}

/// A skill: instructions loaded on demand.
#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    /// Where its supporting files live, if it came from disk.
    pub dir: Option<String>,
}

impl Skill {
    /// The index placed in the system prompt.
    pub fn index(skills: &[Skill], tool_name: &str) -> String {
        let mut s = format!(
            "# Skills\n\nThese skills hold instructions for specific kinds of work. When one applies, load it with the {tool_name} tool before starting.\n"
        );
        for k in skills {
            s.push_str(&format!("- {}: {}\n", k.name, k.description));
        }
        s
    }
}

pub struct SkillTool {
    claude: bool,
    skills: Arc<Vec<Skill>>,
}

impl SkillTool {
    pub fn new(claude: bool, skills: Arc<Vec<Skill>>) -> Self {
        Self { claude, skills }
    }

    pub fn tool_name(claude: bool) -> &'static str {
        if claude { "Skill" } else { "load_skill" }
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        let key = if self.claude { "skill" } else { "name" };
        ToolSpec {
            name: Self::tool_name(self.claude).into(),
            description: "Loads a skill's full instructions by name (see the Skills section of the system prompt).".into(),
            parameters: json!({"type": "object", "properties": {key: {"type": "string", "description": "The skill name"}},
                "required": [key], "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, _ctx: &ToolCtx, input: Value) -> ToolOutput {
        let name = input["skill"].as_str().or(input["name"].as_str()).unwrap_or_default();
        match self.skills.iter().find(|s| s.name == name) {
            Some(s) => {
                let mut out = format!("# Skill: {}\n\n{}", s.name, s.body);
                if let Some(d) = &s.dir {
                    out.push_str(&format!("\n\n(This skill's files are in {d}.)"));
                }
                ToolOutput::limited(out, false)
            }
            None => ToolOutput::err(format!("no skill named {name:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_groups_require_background_and_a_valid_wake_policy() {
        assert_eq!(TaskGroup::from_input(&json!({}), false), Ok(None));
        assert_eq!(
            TaskGroup::from_input(&json!({"group": " reviews "}), true),
            Ok(Some(TaskGroup { group: "reviews".into(), wake: "all".into() }))
        );
        for (input, wake) in [("all", "all"), ("any", "any"), ("count:003", "count:3")] {
            assert_eq!(TaskGroup::from_input(&json!({"group": "reviews", "wake": input}), true).unwrap().unwrap().wake, wake);
        }
        assert!(TaskGroup::from_input(&json!({"group": "reviews"}), false).is_err());
        for input in [json!({"wake": "any"}), json!({"group": " "}), json!({"group": 12})] {
            assert!(TaskGroup::from_input(&input, true).is_err(), "{input}");
        }
        for wake in ["count:0", "count:-1", "count:", "count:4294967296", "sometimes", ""] {
            assert!(TaskGroup::from_input(&json!({"group": "reviews", "wake": wake}), true).is_err(), "{wake}");
        }
        let tool = Task::generic().with_group_guidance("Realm instructions.");
        assert!(tool.spec().description.contains("Realm instructions."));
        assert!(tool.foreground_only().spec().parameters["properties"].get("group").is_none());
    }

    struct EndedBeforeSend;

    #[async_trait]
    impl Subagents for EndedBeforeSend {
        async fn run(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Option<&AgentDef>,
            _: &ModelChoice,
            _: Option<&str>,
            _: Option<&TaskGroup>,
            _: CancellationToken,
        ) -> Result<String, String> {
            unreachable!()
        }

        async fn running(&self, _: &str) -> Result<bool, String> {
            Ok(true)
        }

        async fn send(&self, _: &str, _: &str, _: &str, _: Option<&str>, _: CancellationToken) -> Result<Option<String>, String> {
            Ok(Some("The report after the running snapshot became idle.".into()))
        }

        async fn peek(&self, _: &str) -> Result<String, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn send_message_keeps_a_report_returned_after_a_stale_running_check() {
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(crate::SessionTools::new(dir.path().to_owned()));
        session.set_subagents(Some(Arc::new(EndedBeforeSend)));
        let ctx = ToolCtx { session, cancel: Default::default(), output: Arc::new(|_| {}), call_id: "continue".into() };
        for tool in [SendMessage::generic(), SendMessage::claude()] {
            let output = tool.call(&ctx, json!({"to": "child", "message": "finish", "run_in_background": true})).await;
            assert!(!output.is_error);
            assert_eq!(output.content, "The report after the running snapshot became idle.");
        }
    }

    #[test]
    fn skills_index() {
        let skills = vec![Skill { name: "release".into(), description: "Cut a release".into(), body: "1. Bump.".into(), dir: None }];
        assert!(Skill::index(&skills, "Skill").contains("- release: Cut a release"));
    }

    #[test]
    fn named_agents() {
        let r = AgentDef {
            name: "code-reviewer".into(),
            description: "Reviews code".into(),
            tools: vec!["Read".into(), "Grep".into(), "Glob".into()],
            model: "sonnet".into(),
            prompt: "You review code.".into(),
        };
        assert!(r.allows("Read") && r.allows("read") && r.allows("read_file") && r.allows("grep"));
        assert!(!r.allows("Bash") && !r.allows("shell") && !r.allows("Write"));
        let spec = Task::with_agents(true, vec![r]).spec();
        assert!(spec.description.contains("- code-reviewer: Reviews code"));
        assert_eq!(spec.parameters["properties"]["subagent_type"]["enum"], json!(["general-purpose", "code-reviewer"]));
        assert!(spec.parameters["properties"].get("connection").is_none());
        assert!(spec.parameters["properties"]["run_in_background"]["description"].as_str().unwrap().contains("KillShell"));
        let spec = Task::with_agents(false, vec![]).stopped_with("custom_stop").spec();
        assert!(spec.parameters["properties"]["run_in_background"]["description"].as_str().unwrap().contains("custom_stop"));
    }

    #[test]
    fn templates_to_start() {
        let t = |name: &str, targets: &[&str]| TemplateInfo {
            name: name.into(),
            description: "Infra changes".into(),
            place: "worker-b:~/src/infra (new worktree)".into(),
            model: "work · sonnet".into(),
            targets: targets.iter().map(|s| s.to_string()).collect(),
        };
        let spec = Task::claude().with_templates("Templates:", vec![t("infra", &[])]).spec();
        assert!(
            spec.description.contains("Templates:\n- infra (runs on worker-b:~/src/infra (new worktree), work · sonnet): Infra changes")
        );
        assert_eq!(spec.parameters["properties"]["template"]["enum"], json!(["infra"]));
        assert!(spec.parameters["properties"].get("on").is_none());
        let spec = Task::claude().with_templates("Templates:", vec![t("fleet", &["a", "b"])]).spec();
        assert!(spec.description.contains("  on: a, b"));
        assert!(spec.parameters["properties"]["on"].is_object());
        assert!(Task::claude().spec().parameters["properties"].get("template").is_none());
    }

    #[test]
    fn connections_to_run_on() {
        let c = |name: &str, kind: &str, model: &str| ConnectionInfo { name: name.into(), kind: kind.into(), default_model: model.into() };
        let spec = Task::claude().with_connections(vec![c("work", "anthropic", "claude-sonnet-5-5"), c("gpt", "chatgpt", "")]).spec();
        assert!(spec.description.contains("- work (anthropic, default model claude-sonnet-5-5)"));
        assert!(spec.description.contains("- gpt (chatgpt)"));
        assert_eq!(spec.parameters["properties"]["connection"]["enum"], json!(["work", "gpt"]));
        assert!(spec.parameters["properties"]["run_in_background"].is_object());
        let fg = Task::claude().foreground_only().spec();
        assert!(fg.parameters["properties"].get("run_in_background").is_none());
        assert!(SendMessage::claude().foreground_only().spec().parameters["properties"].get("run_in_background").is_none());
        let choice = ModelChoice::from_input(&json!({"connection": " gpt ", "model": "gpt-6.1-sol", "effort": "high"}));
        assert_eq!(
            choice,
            ModelChoice { connection: "gpt".into(), model: "gpt-6.1-sol".into(), effort: "high".into(), ..Default::default() }
        );
        assert!(ModelChoice::from_input(&json!({})).is_empty());
    }
}
