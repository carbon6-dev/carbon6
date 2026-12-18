//! Read only, session-bound evidence. No arbitrary session query or mutations.
use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub struct ObligationsList(pub bool);

#[async_trait]
impl Tool for ObligationsList {
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.0 { "ObligationsList" } else { "obligations_list" }.into(),
            description: "Reads your own obligations as owner or waiter, with evidence stages, due times, authorized references and aggregate counts. Open only by default; history is opt-in. Follow next_cursor for more rows. Queued is not started and delivery is not consumption. This read grants no retry, cancellation, abandonment or other authority.".into(),
            parameters: json!({"type":"object","properties":{"history":{"type":"boolean"},"cursor":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}},"additionalProperties":false}),
        }
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else {
            return ToolOutput::err("The head is not reachable from here");
        };
        match head.call("session.obligations_list", input).await {
            Ok(value) => ToolOutput::ok(serde_json::to_string_pretty(&value).unwrap_or_default()),
            Err(error) => ToolOutput::err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_read_has_no_arbitrary_target_or_mutation_and_aliases_match() {
        let generic = ObligationsList(false).spec();
        let claude = ObligationsList(true).spec();
        assert_eq!(generic.parameters, claude.parameters);
        assert!(crate::tool_allowed(&[generic.name], &claude.name));
        for forbidden in ["session_id", "project_id", "action", "abandon"] {
            assert!(generic.parameters["properties"].get(forbidden).is_none());
        }
    }
}
