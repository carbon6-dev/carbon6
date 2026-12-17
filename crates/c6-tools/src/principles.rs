//! Receipts use authenticated session RPC, never catalog writes.
use crate::{Concurrency, Tool, ToolCtx, ToolOutput};
use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

pub struct Principles(pub bool);

pub const ACTIVE_RECALL_GUIDANCE: &str = "At this quiet boundary, read principles_in_scope (all pages), assess the changed rule and submit principle_receipt. Explain what changed or already conforms, why it is not relevant, or the incompatible rule/design with evidence. Injection is not acknowledgment; conflicts require human review and do not waive policy.";

pub const SELF_CHECK_GUIDANCE: &str = "Before presenting a design or plan retrieve all pages of principles_in_scope and check every applicable version. For a head-owned document submit self_check with its exact revision, full policy revision/digest/versions and bends (explicit [] if none). Include reasons, evidence, mitigation and whether an exception is needed. If self_check is unavailable, report the missing check; do not fabricate it. Self-check is not independent review and grants no exceptions. Free-form chat gets this instruction only; never fabricate a receipt or a review baseline.";

pub enum ReviewTool {
    SelfCheck,
    Baseline,
}

#[async_trait]
impl Tool for ReviewTool {
    fn spec(&self) -> ToolSpec {
        let reference = json!({"type":"object","required":["id","version"],"properties":{"id":{"type":"string"},"version":{"type":"integer","minimum":1}},"additionalProperties":false});
        match self {
            Self::SelfCheck => ToolSpec {
                name: "self_check".into(),
                description: "Record an author check of an exact head-owned document revision against every authorized principle (all pages). Required bends: [] explicitly means no bends; this is not independent review or an exception. Project membership and current policy are verified by the head.".into(),
                parameters: json!({"type":"object","required":["project","artifact_ref","artifact_version","policy_revision","policy_digest","principle_versions","bends"],"properties":{
                    "project":{"type":"string"},"artifact_ref":{"type":"string","description":"doc:<id>"},"artifact_version":{"type":"integer","minimum":1},
                    "policy_revision":{"type":"integer"},"policy_digest":{"type":"string"},"principle_versions":{"type":"array","items":reference},
                    "bends":{"type":"array","items":{"type":"object","required":["principle_id","version","reason","evidence_refs","alternative_or_mitigation","exception_needed"],"properties":{
                        "principle_id":{"type":"string"},"version":{"type":"integer","minimum":1},"reason":{"type":"string"},"evidence_refs":{"type":"array","minItems":1,"items":{"type":"string"}},
                        "alternative_or_mitigation":{"type":"string"},"exception_needed":{"type":"boolean"}},"additionalProperties":false}}
                },"additionalProperties":false}),
            },
            Self::Baseline => ToolSpec {
                name: "principle_review_baseline".into(),
                description: "Freeze full head-selected rules/check forms, contract and scope for a later independent review, not a merge gate. Supply exact candidate/base commits and current full policy identity from principles_in_scope. Requires an existing open obligation owned by this author. Rebase names the latest baseline with a reason and cannot silently drop blocking rules. Never captures candidate-weakened rules as a replacement.".into(),
                parameters: json!({"type":"object","required":["realm","project","work","candidate_ref","base_commit","policy_revision","policy_digest","principle_versions","criteria_refs","decision_refs","author_session","review_obligation","previous_baseline","reason"],"properties":{
                    "realm":{"type":"string"},"project":{"type":"string"},"work":{"type":["string","null"]},"candidate_ref":{"type":"string"},"base_commit":{"type":"string"},
                    "policy_revision":{"type":"integer"},"policy_digest":{"type":"string"},"principle_versions":{"type":"array","items":reference},
                    "criteria_refs":{"type":"array","items":{"type":"string"}},"decision_refs":{"type":"array","items":{"type":"string"}},
                    "author_session":{"type":"string"},"review_obligation":{"type":"string"},"previous_baseline":{"type":["string","null"]},"reason":{"type":"string"}
                },"additionalProperties":false}),
            },
        }
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else { return ToolOutput::err("principles are unavailable here") };
        let method = match self {
            Self::SelfCheck => "session.self_check",
            Self::Baseline => "session.principle_review_baseline",
        };
        match head.call(method, args).await {
            Ok(v) if matches!(self, Self::Baseline) => {
                let b = &v["baseline"];
                // Full snapshots can exceed tool output limits. Always return
                // the durable identity and a scoped route to the full evidence.
                ToolOutput::ok(
                    json!({"baseline_id":b["id"],"policy_revision":b["request"]["policy_revision"],
                    "policy_digest":b["request"]["policy_digest"],"rule_count":b["rules"].as_array().map(Vec::len),
                    "contract_version":b["contract"]["version"],"read":{"op":"principles.review_baseline.get","input":{"id":b["id"]}},
                    "integration_gate":false,"obligation_settled":false})
                    .to_string(),
                )
            }
            Ok(v) => ToolOutput::limited(v.to_string(), false),
            Err(e) => ToolOutput::err(e),
        }
    }
}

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
