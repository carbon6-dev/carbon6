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
                          return findings to the owner for a new batch. List returns batches and cycles. Before building, the integrator uses cycle_create \
                          with all accepted batch ids and planned builds (name, kind red/green/gate, applied batches, tests and command). \
                          Record build_start then build_finish (exit and durable evidence) for each invocation. Use build_plan to append \
                          a rebuild, never overwrite a result; dropped_batches identifies a rebuild excluding batches from a failed build. \
                          Aim for one combined red and one combined green build per cycle, never per-batch builds. \
                          The board does not start work or verify evidence."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "action": {"type": "string", "enum": ["list", "get", "create", "set", "finding", "cycle_create", "build_plan", "build_start", "build_finish"]},
                "cycle": {"type": "string", "description": "For build_plan/start/finish: cycle id"},
                "build": {"type": "string", "description": "For build_start/finish: planned build name"},
                "exit": {"type": "integer", "description": "For build_finish: process exit code"},
                "batches": {"type": "array", "items": {"type": "string"}, "description": "For cycle_create: all accepted batch ids taken together"},
                "builds": {"type": "array", "description": "For cycle_create/build_plan: planned invocations, before starting them", "items": {
                    "type": "object", "properties": {
                        "name": {"type": "string"},
                        "kind": {"type": "string", "enum": ["red", "green", "gate"]},
                        "batches": {"type": "array", "items": {"type": "string"}},
                        "tests": {"type": "array", "items": {"type": "string"}},
                        "command": {"type": "string"},
                        "dropped_batches": {"type": "array", "items": {"type": "string"}, "description": "Only for a rebuild after a failed build: batches excluded from that combination"}
                    }, "required": ["name", "kind", "batches", "command"], "additionalProperties": false
                }},
                "title": {"type": "string", "description": "For create: batch title"},
                "owner": {"type": "string", "description": "For create: session id of the responsible topology role"},
                "branch": {"type": "string", "description": "Optional on create: the work branch"},
                "commits": {"type": "array", "items": {"type": "string"}, "description": "Optional on create: exact commit references"},
                "batch": {"type": "string", "description": "For get, set or finding: a batch id"},
                "state": {"type": "string", "enum": ["writing", "submitted", "changes_requested", "accepted", "integrating", "green", "red"]},
                "note": {"type": "string", "description": "For set or finding: a self-contained explanation"},
                "evidence": {"type": "array", "items": {"type": "string"}, "description": "Durable references, such as commands, commits or logs. Optional on set or finding; required and nonempty on build_finish, with test-level results."}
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
