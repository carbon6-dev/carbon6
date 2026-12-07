//! Running capabilities declared in the session's project contract.

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde_json::{Value, json};

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub struct Capability {
    claude: bool,
}

impl Capability {
    pub fn new(claude: bool) -> Self {
        Self { claude }
    }
}

#[async_trait]
impl Tool for Capability {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.claude { "Capability" } else { "capability" }.into(),
            description: "Runs a capability declared by the session's project by launching its configured template as a subagent. Pass \
                          its name and any input it requires. Use action 'list' to discover declared capabilities. The run may be queued; \
                          use wait_for with its run_id as capability_run to receive phase or completion notices without polling."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "name": {"type": "string", "description": "The declared capability to run; required when starting a run"},
                "input": {"type": "object", "description": "The input object matching the capability's declared input schema"},
                "run_id": {"type": "string", "description": "Check this existing run instead of starting a new one"},
                "action": {"type": "string", "enum": ["list"], "description": "List declared capabilities instead of starting a run"}
            }, "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else {
            return ToolOutput::err("The head is not reachable from here");
        };
        match head.call("session.capability", input.clone()).await {
            Ok(v) => {
                if let Some(run) = v["run_id"].as_str().or_else(|| v["details"]["run_id"].as_str()).or_else(|| input["run_id"].as_str()) {
                    ctx.session.background.observe_capability_result(
                        run,
                        input["name"].as_str().unwrap_or("Project capability"),
                        v["status"].as_str().unwrap_or("unknown"),
                        &v["details"].to_string(),
                    );
                }
                ToolOutput::ok(serde_json::to_string_pretty(&v).unwrap_or_default())
            }
            Err(e) => ToolOutput::err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{HeadCaller, SessionTools};

    struct ExpectedCall(Value, Result<Value, String>);

    #[async_trait]
    impl HeadCaller for ExpectedCall {
        async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(method, "session.capability");
            assert_eq!(params, self.0);
            self.1.clone()
        }
    }

    #[test]
    fn profile_names_match_tool_lists() {
        let generic = Capability::new(false).spec();
        let claude = Capability::new(true).spec();
        assert_eq!(generic.name, "capability");
        assert_eq!(claude.name, "Capability");
        assert!(crate::tool_allowed(&[generic.name], &claude.name));
        assert_eq!(generic.parameters, claude.parameters);
    }

    #[tokio::test]
    async fn capability_tool_registers_a_run_and_structured_changes_wake_each_wait_once() {
        let session = Arc::new(SessionTools::new(".".into()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        session.background.set_sink(Some(tx));
        let ctx = ToolCtx { session, cancel: CancellationToken::new(), output: Arc::new(|_| {}), call_id: "start".into() };
        let input = json!({"name":"widget","input":{}});
        ctx.session.set_head(Some(Arc::new(ExpectedCall(
            input.clone(),
            Ok(json!({
                "status":"queued","run_id":"run-a","details":{"run_id":"other-id","sessions":["child-a"]}
            })),
        ))));
        assert!(!Capability::new(false).call(&ctx, input).await.is_error);
        assert_eq!(ctx.session.background.subscription_target("capability:run-a").unwrap(), "capability:run-a");
        while rx.try_recv().is_ok() {}
        let wait = crate::subscriptions::WaitFor::default();
        assert!(!wait.call(&ctx, json!({"capability_run":"run-a","until":"phase:running","timeout":60})).await.is_error);
        ctx.session.background.observe_capability_result("run-a", "widget", "running", "{}");
        let changes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(changes.iter().filter(|e| e.notify).count(), 1);
        assert!(changes.iter().any(|e| e.state == crate::TaskState::Subscription && e.output.contains("phase:running")));
        assert!(!wait.call(&ctx, json!({"capability_run":"run-a","until":"failure","timeout":60})).await.is_error);
        let status_query = json!({"run_id":"run-a"});
        let terminal = json!({"status":"product-failed","run_id":"run-a","details":{"finding":"Schema-validated failure"}});
        ctx.session.set_head(Some(Arc::new(ExpectedCall(status_query.clone(), Ok(terminal.clone())))));
        let result = Capability::new(false).call(&ctx, status_query).await;
        assert!(!result.is_error);
        assert_eq!(serde_json::from_str::<Value>(&result.content).unwrap(), terminal);
        let changes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(changes.iter().filter(|e| e.notify).count(), 1, "terminal phase must not add a second wake");
        assert!(changes.iter().any(|e| e.state == crate::TaskState::Failed && e.exit_code.is_none()));
        assert!(changes.iter().any(|e| e.state == crate::TaskState::Subscription && e.output.contains("Schema-validated failure")));
        ctx.session.background.observe_capability_result("run-a", "widget", "product-failed", "Schema-validated failure");
        ctx.session.background.observe_capability_result("run-a", "widget", "queued", "Late start response");
        assert!(rx.try_recv().is_err(), "redelivery and delayed starts cannot reopen or wake a terminal run");
    }

    #[tokio::test]
    async fn inconclusive_capability_results_wake_the_caller_once_per_run() {
        for status in ["unknown", "infrastructure-failed"] {
            let session = Arc::new(SessionTools::new(".".into()));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            session.background.set_sink(Some(tx));
            let ctx = ToolCtx { session, cancel: CancellationToken::new(), output: Arc::new(|_| {}), call_id: "start".into() };
            ctx.session.background.observe_capability_result("run-a", "check CI", "running", "Checking");
            while rx.try_recv().is_ok() {}
            let wait = crate::subscriptions::WaitFor::default();
            assert!(!wait.call(&ctx, json!({"capability_run":"run-a","until":"finished","timeout":60})).await.is_error);
            for _ in 0..3 {
                ctx.session.background.observe_capability_result("run-a", "check CI", status, "No conclusive result");
            }
            ctx.session.background.observe_capability_result("run-a", "check CI", "running", "Late retry");
            let changes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
            assert_eq!(changes.iter().filter(|event| event.notify).count(), 1, "{status}");
            assert!(!ctx.session.background.list().iter().any(|task| task.running));
        }
    }

    #[tokio::test]
    async fn forwards_run_status_and_list_without_rewriting() {
        let ctx = ToolCtx {
            session: Arc::new(SessionTools::new(".".into())),
            cancel: CancellationToken::new(),
            output: Arc::new(|_| {}),
            call_id: "call-a".into(),
        };
        let tool = Capability::new(false);
        let run = json!({"name": "widget", "input": {"parts": ["a", "b"], "count": 2}});
        for (params, response) in [
            (run.clone(), json!({"status": "queued", "details": {"run_id": "run-a", "sessions": ["session-a"], "errors": []}})),
            (json!({"run_id": "run-a"}), json!({"status": "running", "details": {"run_id": "run-a", "session": "session-a"}})),
            (json!({"action": "list"}), json!({"version": 1, "capabilities": [{"value": {"name": "widget"}}]})),
        ] {
            ctx.session.set_head(Some(Arc::new(ExpectedCall(params.clone(), Ok(response.clone())))));
            let result = tool.call(&ctx, params).await;
            assert!(!result.is_error);
            assert_eq!(serde_json::from_str::<Value>(&result.content).unwrap(), response);
        }

        ctx.session.set_head(Some(Arc::new(ExpectedCall(run.clone(), Err("not allowed".into())))));
        assert_eq!(tool.call(&ctx, run.clone()).await, ToolOutput::err("not allowed"));
        ctx.session.set_head(None);
        assert!(tool.call(&ctx, run).await.is_error);
    }
}
