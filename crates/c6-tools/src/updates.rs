//! Manage the head-owned schedule for user-facing updates in this session.

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub const UPDATES_GUIDANCE: &str = "Set or turn off periodic user-facing updates for this session. When the user asks for periodic updates, \
    use this tool, not wait_for, polling, or a sleep loop. Continue the work after setting the interval. Use wait_for only to observe \
    background work, not to schedule updates for the user.";

pub struct Updates {
    claude: bool,
    guidance: String,
}

impl Updates {
    pub fn new(claude: bool, guidance: String) -> Self {
        Self { claude, guidance }
    }
}

#[async_trait]
impl Tool for Updates {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.claude { "Updates" } else { "updates" }.into(),
            description: self.guidance.clone(),
            parameters: json!({"type": "object", "properties": {
                "every_minutes": {"type": "integer", "minimum": 5, "maximum": 720, "description": "Update interval in minutes; omit when turning updates off"},
                "off": {"type": "boolean", "description": "Set true to turn off updates; omit when setting an interval"}
            }, "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let invalid = || ToolOutput::err("Supply either every_minutes (an integer from 5 to 720) or off: true.");
        let Some(args) = input.as_object().filter(|args| args.len() == 1) else { return invalid() };
        let off = args.get("off").and_then(Value::as_bool) == Some(true);
        let params = if off {
            json!({"off": true})
        } else if let Some(minutes) = args.get("every_minutes").and_then(Value::as_i64).filter(|n| (5..=720).contains(n)) {
            json!({"every_minutes": minutes})
        } else {
            return invalid();
        };
        let Some(head) = ctx.session.head() else { return ToolOutput::err("carbon6's head is not reachable from here") };
        match head.call("session.updates", params).await {
            Ok(_) if off => ToolOutput::ok("Periodic user updates are off for this session."),
            Ok(status) => ToolOutput::ok(status.to_string()),
            Err(e) => ToolOutput::err(e),
        }
    }
}
