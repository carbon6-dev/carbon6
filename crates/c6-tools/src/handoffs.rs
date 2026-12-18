//! Explicit artifact hand-offs, not transcript-phrase inference.
use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub struct Handoff(pub bool);

#[async_trait]
impl Tool for Handoff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.0 { "Handoff" } else { "handoff" }.into(),
            description: "Hands an exact artifact version to a session or a role in your original topology instance. Create names the intended action and recipient; it does not start work. The receiver explicitly claims, declines or completes it; only the issuer acknowledges its outcome. Mutations after create require the current expected_revision. Get reads one hand-off. Reassignment is explicit, never inferred from a message. Artifacts are versioned carbon6 documents or one of your published Outputs (session_id and journal seq). A hand-off grants no build, push or document-write permission.".into(),
            parameters: json!({"type":"object","properties":{
                "action":{"type":"string","enum":["create","get","claim","decline","reassign","complete","acknowledge"]},
                "id":{"type":"string"},"expected_revision":{"type":"integer","minimum":1},
                "to_session":{"type":"string"},"to_role":{"type":"string"},
                "artifact":{"type":"object","properties":{
                    "kind":{"type":"string","enum":["document","output"]},"id":{"type":"string"},
                    "revision":{"type":"integer","minimum":1},"session_id":{"type":"string"},"seq":{"type":"integer","minimum":1}
                },"required":["kind"],"additionalProperties":false},
                "intended_action":{"type":"string"},"deadline_at":{"type":"integer","description":"Optional UTC Unix milliseconds; not a cancellation deadline"},
                "outcome":{"type":"string","enum":["completed","failed","cancelled"]},
                "summary":{"type":"string","description":"Outcome, decline or reassignment explanation; never authority for a side effect"}
            },"required":["action"],"additionalProperties":false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, mut input: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else {
            return ToolOutput::err("The head is not reachable from here");
        };
        input["source_id"] = json!(ctx.call_id);
        match head.call("session.handoff", input).await {
            Ok(value) => ToolOutput::ok(serde_json::to_string_pretty(&value).unwrap_or_default()),
            Err(error) => ToolOutput::err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HeadCaller, SessionTools};
    use std::sync::Arc;

    struct ExpectedCall;
    #[async_trait]
    impl HeadCaller for ExpectedCall {
        async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(method, "session.handoff");
            assert_eq!(params, json!({"action":"create","source_id":"actual-call"}));
            Ok(json!({"state":"created"}))
        }
    }

    #[tokio::test]
    async fn handoff_tool_binds_source_identity_and_profile_names_without_authorizing_work() {
        let generic = Handoff(false).spec();
        let claude = Handoff(true).spec();
        assert_eq!(generic.name, "handoff");
        assert_eq!(claude.name, "Handoff");
        assert_eq!(generic.parameters, claude.parameters);
        assert!(crate::tool_allowed(&[generic.name], &claude.name));
        assert!(generic.parameters["properties"].get("source_id").is_none());
        let session = Arc::new(SessionTools::new(".".into()));
        session.set_head(Some(Arc::new(ExpectedCall)));
        let ctx = ToolCtx {
            session,
            cancel: tokio_util::sync::CancellationToken::new(),
            output: Arc::new(|_| {}),
            call_id: "actual-call".into(),
        };
        assert!(!Handoff(false).call(&ctx, json!({"action":"create","source_id":"caller-spoof"})).await.is_error);
        ctx.session.set_head(None);
        assert!(Handoff(false).call(&ctx, json!({"action":"get"})).await.is_error);
    }
}
