//! Records handoffs, evidence and findings on a topology's durable board.
use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub struct Batches(pub bool);

#[async_trait]
impl Tool for Batches {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.0 { "Batches" } else { "batches" }.into(),
            description: "The topology's durable batch board. List the board, get one batch with durations and review rounds, \
                          create a writing batch owned by a role's session id, set its state with a note and durable evidence references, \
                          or record a finding and notify its owner. Allowed transitions: writing→submitted; submitted→accepted or changes_requested; \
                          changes_requested→writing; accepted→integrating; integrating→green or red. The owner records writing or submission, \
                          the lead records review, and a role with may_build records integration. Green and red are terminal; \
                          return findings to the owner for a new batch. The board does not start work or verify evidence."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "action": {"type": "string", "enum": ["list", "get", "create", "set", "finding"]},
                "title": {"type": "string", "description": "For create: batch title"},
                "owner": {"type": "string", "description": "For create: session id of the responsible topology role"},
                "branch": {"type": "string", "description": "Optional on create: the work branch"},
                "commits": {"type": "array", "items": {"type": "string"}, "description": "Optional on create: exact commit references"},
                "batch": {"type": "string", "description": "For get, set or finding: a batch id"},
                "state": {"type": "string", "enum": ["writing", "submitted", "changes_requested", "accepted", "integrating", "green", "red"]},
                "note": {"type": "string", "description": "For set or finding: a self-contained explanation"},
                "evidence": {"type": "array", "items": {"type": "string"}, "description": "Optional on set or finding: durable references, such as commands, commits or logs"}
            }, "required": ["action"], "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else {
            return ToolOutput::err("carbon6's head is not reachable from here");
        };
        let hops = ctx.session.message_hops().saturating_add(1);
        let mut params = json!({"input": input, "hops": hops});
        let topology = ctx.session.batch_topology.lock().unwrap().clone();
        if let Some((id, revision)) = topology {
            params["topology_id"] = json!(id);
            params["topology_revision"] = json!(revision);
        }
        match head.call("session.batches", params).await {
            Ok(result) => ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()),
            Err(error) => ToolOutput::err(error),
        }
    }
}
