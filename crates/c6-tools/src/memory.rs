//! remember / forget: the agent keeps durable notes across sessions. Each
//! note has a scope (one label, e.g. host:db-2; empty for every session);
//! sessions get the notes for their labels in their system prompt.

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

/// A change to a note, for the runtime to record.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryChange {
    /// "remember" or "forget".
    pub op: String,
    pub id: String,
    pub scope: String,
    pub text: String,
}

pub type MemorySink = tokio::sync::mpsc::UnboundedSender<MemoryChange>;

const MAX_TEXT: usize = 2000;

async fn request(ctx: &ToolCtx, method: &str, mut input: Value) -> ToolOutput {
    let Some(head) = ctx.session.head() else { return ToolOutput::err("memory is unavailable") };
    if !input.is_object() {
        return ToolOutput::err("expected a memory request");
    }
    input["request_id"] = json!(ctx.call_id);
    match head.call(method, input).await {
        Ok(v) => ToolOutput::ok(v.to_string()),
        Err(e) => ToolOutput::err(e),
    }
}

pub struct Retrieve(pub bool);
#[async_trait]
impl Tool for Retrieve {
    fn effect(&self, _input: &serde_json::Value) -> crate::Effect {
        crate::Effect::Pure
    }

    fn spec(&self) -> ToolSpec {
        let (name, description, properties) = if self.0 {
            (
                "memory_search",
                "Search eligible memory notes, or browse with an empty query.",
                json!({"q":{"type":"string"},"scope":{"type":"string"},"type":{"type":"string"},"cursor":{"type":"string"}}),
            )
        } else {
            ("memory_read", "Read one memory note by ID or exact name.", json!({"id":{"type":"string"},"name":{"type":"string"}}))
        };
        ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type":"object","properties":properties,"additionalProperties":false}),
        }
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        request(ctx, if self.0 { "session.memory_search" } else { "session.memory_read" }, input).await
    }
}

fn new_id() -> String {
    let mut b = [0u8; 6];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub struct Remember {
    claude: bool,
}

impl Remember {
    pub fn new(claude: bool) -> Self {
        Self { claude }
    }
}

#[async_trait]
impl Tool for Remember {
    fn effect(&self, _input: &serde_json::Value) -> crate::Effect {
        crate::Effect::Idempotent
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.claude { "Remember" } else { "remember" }.into(),
            description: "Saves a note to memory, kept across sessions: durable facts worth knowing next time (how a machine is set \
                          up, where things are, conventions, the user's preferences), not this task's progress. Give it a scope: \
                          one of this session's labels (e.g. host:web1, repo:github.com/acme/app) to keep it to matching sessions, \
                          or empty for every session. To correct a note, pass its id as replaces."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "text": {"type": "string", "description": "The note: one fact, self-contained"},
                "name":{"type":"string","maxLength":60,"description":"Required on create"},
                "description":{"type":"string","maxLength":150,"description":"Required on create: when to retrieve it"},
                "type":{"type":"string","enum":["reference","user","project","feedback"]},
                "rule":{"type":"boolean","description":"Must-follow feedback with Why: and Apply: lines; pending user confirmation unless delegated"},
                "version":{"type":"integer","description":"Required with replaces"},
                "allow_status_like":{"type":"boolean","description":"Explicit exception for durable facts containing revisions or versions"},
                "distinct_reason":{"type":"string","description":"Why a possible duplicate is a separate fact"},
                "links":{"type":"array","items":{"type":"string"}},"pinned":{"type":"boolean"},
                "scope": {"type": "string", "description": "A label, or empty for every session"},
                "replaces": {"type": "string", "description": "The id of a note this one replaces"}
            }, "required": ["text"], "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(sink) = ctx.session.memory() else { return ToolOutput::err("memory is not available here") };
        let text = input["text"].as_str().unwrap_or("").trim();
        if text.is_empty() || text.chars().count() > MAX_TEXT {
            return ToolOutput::err(format!("a note has 1 to {MAX_TEXT} characters"));
        }
        let scope = input["scope"].as_str().unwrap_or("").trim().to_owned();
        if scope.contains(char::is_whitespace) || scope.contains(',') {
            return ToolOutput::err("scope is a single label (or empty)");
        }
        if ctx.session.head().is_some() {
            return request(ctx, "session.memory_remember", input).await;
        }
        let id = input["replaces"].as_str().map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned).unwrap_or_else(new_id);
        let change = MemoryChange { op: "remember".into(), id: id.clone(), scope: scope.clone(), text: text.to_owned() };
        if sink.send(change).is_err() {
            return ToolOutput::err("memory is not available here");
        }
        ToolOutput::ok(format!("Saved note {id} ({}).", if scope.is_empty() { "every session".to_owned() } else { scope }))
    }
}

pub struct Forget {
    claude: bool,
}

impl Forget {
    pub fn new(claude: bool) -> Self {
        Self { claude }
    }
}

#[async_trait]
impl Tool for Forget {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.claude { "Forget" } else { "forget" }.into(),
            description: "Removes a memory note that is wrong or no longer true, by its id (shown in brackets in the Memory section)."
                .into(),
            parameters: json!({"type": "object", "properties": {"id": {"type": "string"},"version":{"type":"integer"}}, "required": ["id","version"], "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(sink) = ctx.session.memory() else { return ToolOutput::err("memory is not available here") };
        let Some(id) = input["id"].as_str().map(str::trim).filter(|i| !i.is_empty()) else { return ToolOutput::err("id is required") };
        if ctx.session.head().is_some() {
            return request(ctx, "session.memory_forget", input).await;
        }
        let change = MemoryChange { op: "forget".into(), id: id.to_owned(), scope: String::new(), text: String::new() };
        if sink.send(change).is_err() {
            return ToolOutput::err("memory is not available here");
        }
        ToolOutput::ok(format!("Forgot note {id}."))
    }
}
