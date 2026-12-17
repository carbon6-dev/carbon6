//! Receipts use authenticated session RPC, never catalog writes.
use crate::{Concurrency, Tool, ToolCtx, ToolOutput};
use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

pub struct Principles(pub bool);

pub const ACTIVE_RECALL_GUIDANCE: &str = "At this quiet boundary, read principles_in_scope (all pages), assess the changed rule and submit principle_receipt. Explain what changed or already conforms, why it is not relevant, or the incompatible rule/design with evidence. Injection is not acknowledgment; conflicts require human review and do not waive policy.";

#[async_trait]
impl Tool for Principles {
    fn spec(&self) -> ToolSpec {
        if self.0 {
            ToolSpec {
                name: "principles_in_scope".into(),
                description: "Read the complete authorized policy set and check forms, paged by cursor. Prompt selection is not the full set. Continue until cursor is null; injection is not acknowledgment.".into(),
                parameters: json!({"type":"object","properties":{"cursor":{"type":"string"}},"additionalProperties":false}),
            }
        } else {
            ToolSpec {
                name: "principle_receipt".into(),
                description: "Acknowledge a recalled exact principle version using its obligation and epoch. Explain what changed/already conforms, why not relevant, or the incompatible rule/design. Conflicts queue human review, never an exception. Retry identical payloads if delivery is not yet confirmed.".into(),
                parameters: json!({"type":"object","required":["obligation_id","principle_id","version","epoch","outcome","detail","evidence_refs"],"properties":{
                    "obligation_id":{"type":"string"},"principle_id":{"type":"string"},"version":{"type":"integer"},"epoch":{"type":"integer"},
                    "outcome":{"type":"string","enum":["applied","not_relevant","conflicts"]},"detail":{"type":"string","maxLength":8000},
                    "evidence_refs":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"string"}}
                },"additionalProperties":false}),
            }
        }
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else { return ToolOutput::err("principles are unavailable here") };
        match head.call(if self.0 { "session.principles_in_scope" } else { "session.principle_receipt" }, args).await {
            Ok(v) => ToolOutput::ok(v.to_string()),
            Err(e) => ToolOutput::err(e),
        }
    }
}
