//! Local-only Chrome tools. The head authorizes and records each operation;
//! the extension, not the model or worker, owns tab identity and leases.
use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use c6_llm::ToolSpec;
use c6_tools::{Concurrency, SessionTools, Tool, ToolCtx, ToolOutput};
use serde_json::{Value, json};

use crate::browser_bridge::Bridge;

pub(crate) const METHODS: &[&str] = &[
    "browser_tabs",
    "browser_attach",
    "browser_detach",
    "browser_snapshot",
    "browser_screenshot",
    "browser_act",
    "browser_read",
    "browser_wait",
    "browser_eval",
];

fn allowed(spec: &c6_proto::CreateSession, eval: bool, name: &str) -> bool {
    !spec.incognito
        && (name != "browser_eval" || eval)
        && c6_tools::tool_allowed(&spec.tools, name)
        && crate::subagent::agent_tools(spec).is_none_or(|tools| c6_tools::tool_allowed(&tools, name))
}

pub(crate) async fn extend(
    tools: &mut Vec<Arc<dyn Tool>>,
    local: Option<&(Arc<Bridge>, String)>,
    spec: &c6_proto::CreateSession,
    session_id: &str,
    session: &SessionTools,
    claude_code: bool,
) {
    let Some((bridge, worker)) = local else { return };
    if spec.incognito || bridge.capabilities().is_empty() {
        return;
    }
    let Some(head) = session.head() else { return };
    let Ok(access) = head.call("session.browser.policy", json!({})).await else {
        bridge.release(session_id);
        return;
    };
    let prompt = crate::session::spec_prompt(spec, "session.browser_bridge", c6_api::prompts::BROWSER_BRIDGE);
    let choice = if claude_code && (spec.claude_code.is_some() || spec.claude_code_tools_chosen) {
        crate::session::claude_code_choice(spec)
    } else {
        None
    };
    for &name in METHODS {
        if allowed(spec, access["policy"]["eval"] == true, name)
            && choice.as_ref().is_none_or(|list| !list.is_empty() && c6_tools::tool_allowed(list, name))
        {
            tools.push(Arc::new(BrowserTool {
                bridge: bridge.clone(),
                worker: worker.clone(),
                session: session_id.to_owned(),
                name,
                description: c6_api::prompts::fill(&prompt, &[("tool", name)]),
            }));
        }
    }
}

struct BrowserTool {
    bridge: Arc<Bridge>,
    worker: String,
    session: String,
    name: &'static str,
    description: String,
}

pub(crate) fn schema(name: &str) -> Value {
    let mut props = json!({"tabId":{"type":"integer"}});
    let mut required = vec!["tabId"];
    let actions: &[&str] = match name {
        "browser_tabs" => {
            required.clear();
            props["url"] = json!({"type":"string"});
            &["list", "open", "focus", "close"]
        }
        "browser_act" => {
            for key in ["ref", "text", "value", "url", "key"] {
                props[key] = json!({"type":"string"});
            }
            for key in ["deltaX", "deltaY"] {
                props[key] = json!({"type":"number"});
            }
            &["click", "type", "select", "press", "scroll", "navigate"]
        }
        "browser_wait" => {
            props["selector"] = json!({"type":"string"});
            props["timeoutMs"] = json!({"type":"integer","minimum":0,"maximum":60000});
            &["selector", "navigation", "networkIdle"]
        }
        "browser_eval" => {
            props["expression"] = json!({"type":"string"});
            required.push("expression");
            &[]
        }
        _ => &[],
    };
    if !actions.is_empty() {
        props["action"] = json!({"type":"string","enum":actions});
        required.push("action");
    }
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}

#[async_trait::async_trait]
impl Tool for BrowserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.into(), description: self.description.clone(), parameters: schema(self.name) }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let Some(head) = ctx.session.head() else { return ToolOutput::err("Head unavailable") };
        let actions = &schema(self.name)["properties"]["action"]["enum"];
        let action = if let Some(options) = actions.as_array() {
            if !options.contains(&input["action"]) {
                return ToolOutput::err("Invalid browser action");
            }
            format!("{}.{}", self.name, input["action"].as_str().unwrap_or_default())
        } else {
            self.name.to_owned()
        };
        let access = match head.call("session.browser.begin", json!({"action":action})).await {
            Ok(v) if v["auditId"].is_number() && v["policy"]["deny"].is_array() && v["policy"]["readOnly"].is_array() => v,
            Ok(_) => return ToolOutput::err("Missing browser policy or audit id"),
            Err(e) => {
                self.bridge.release(&self.session);
                return ToolOutput::err(e);
            }
        };
        self.bridge.monitor(&self.session, &head);
        let request = json!({"method":self.name,"params":input,"session":self.session,"worker":self.worker,"policy":access["policy"]});
        let reply = match self.bridge.call(request).await {
            Ok(reply) => reply,
            Err(e) => json!({"error":e.to_string()}),
        };
        let finish = json!({"auditId":access["auditId"],"origin":reply["origin"],"ok":reply["error"].is_null()});
        if let Err(e) = head.call("session.browser.finish", finish).await {
            self.bridge.release(&self.session);
            return ToolOutput::err(format!("Action may have completed; audit update failed: {e}"));
        }
        if let Some(error) = reply["error"].as_str() {
            return ToolOutput::err(error);
        }
        if self.name == "browser_screenshot" {
            return match reply["result"]["base64"].as_str().and_then(|s| STANDARD.decode(s).ok()) {
                Some(bytes) => ToolOutput::ok("Screenshot").with_image("image/jpeg", bytes),
                None => ToolOutput::err("Invalid screenshot"),
            };
        }
        ToolOutput::limited(reply["result"].to_string(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_browser_tools_per_route_and_never_for_incognito() {
        let mut spec = c6_proto::CreateSession::default();
        assert!(!allowed(&spec, false, "browser_eval"));
        assert!(allowed(&spec, true, "browser_eval"));
        spec.tools = vec!["browser_read".into()];
        assert!(allowed(&spec, false, "browser_read"));
        assert!(!allowed(&spec, true, "browser_act"));
        spec.incognito = true;
        spec.tools.clear();
        assert!(METHODS.iter().all(|name| !allowed(&spec, true, name)));
    }
}
